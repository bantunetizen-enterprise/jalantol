//! Sending files and folders to another device, now or when it is back.
//!
//! A send is a job: a list of files with a note of which arrived. Pausing stops
//! the program, and retrying or sending later runs the same job again, which
//! skips what arrived and continues a large file where it stopped.

use crate::{
    access::{self, Answer, Proposal},
    awake,
    client::{self, Peer, SMALL, WORKERS},
    files, photo, sensitive,
    server::{BATCH_FILES, Item},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const BATCH_BYTES: u64 = 8 << 20;
/// How long a sender waits for the inbox's owner to answer.
const ANSWER_WAIT: Duration = Duration::from_secs(300);

#[derive(Clone, Serialize, Deserialize)]
pub struct Piece {
    pub src: PathBuf,
    /// Its path in the share.
    pub path: String,
    pub size: u64,
    /// An empty folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dir: bool,
}

/// Files to send, and how.
#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub host: String,
    /// Unix seconds.
    pub created: i64,
    /// Keep both files when a name is taken, instead of refusing.
    pub keep: bool,
    /// Remove location and camera data from photos.
    pub clean: bool,
    /// Bytes per second, at most.
    #[serde(default)]
    pub limit: Option<u64>,
    pub pieces: Vec<Piece>,
    /// What was chosen, so the same can be sent again.
    #[serde(default)]
    pub picked: Vec<PathBuf>,
}

impl Job {
    pub fn peer(&self) -> Result<Peer> {
        let mut peer = Peer::new(self.host.clone())?;
        peer.set_limit(self.limit);
        Ok(peer)
    }
}

/// What a selection holds, before anything is sent.
#[derive(Default, Serialize)]
pub struct Survey {
    pub files: usize,
    /// Empty folders, which are sent as such.
    pub folders: usize,
    pub bytes: u64,
    /// Files that look like secrets, and why.
    pub secrets: Vec<(String, &'static str)>,
    /// Photos whose location can be removed.
    pub photos: usize,
    /// Photos and videos that may hold a location this cannot remove.
    pub uncleanable: Vec<String>,
    /// Links, special and hidden files, and names another system cannot store.
    pub skipped: usize,
    pub unreadable: Vec<String>,
}

/// Lists the files under `paths`. A folder keeps its name and layout. With one
/// path, `remote` is its new name in the share.
pub fn gather(paths: &[PathBuf], remote: Option<&str>) -> Result<(Vec<Piece>, Survey)> {
    ensure!(!paths.is_empty(), "choose a file or folder to send");
    ensure!(
        remote.is_none() || paths.len() == 1,
        "a new name works with one file or folder"
    );
    let mut pieces = vec![];
    let mut survey = Survey::default();
    let mut taken = HashSet::new();
    for given in paths {
        // A link the person picked is followed; links inside a folder are not.
        let src = given
            .canonicalize()
            .with_context(|| format!("open {}", given.display()))?;
        let name = given.file_name().or(src.file_name());
        let name = match remote {
            Some(remote) => remote.trim_end_matches('/').to_owned(),
            None => name
                .and_then(|n| n.to_str())
                .with_context(|| format!("unsupported name: {}", given.display()))?
                .to_owned(),
        };
        files::validate(&name)?;
        // Two picked folders can hold the same name; each file needs its own.
        let name = free(&name, &mut taken);
        let meta = fs::metadata(&src)?;
        if meta.is_file() {
            pieces.push(Piece {
                src,
                path: name,
                size: meta.len(),
                dir: false,
            });
            continue;
        }
        ensure!(meta.is_dir(), "{} is not a file or folder", given.display());
        let source = files::Source::Ambient;
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            let listing = match files::list_from(&source, &src, &folder, false, false, None) {
                Ok(listing) => listing,
                Err(e) if folder.is_empty() => return Err(e),
                Err(_) => {
                    survey.unreadable.push(format!("{name}/{folder}"));
                    continue;
                }
            };
            survey.skipped += listing.skipped;
            survey
                .unreadable
                .extend(listing.unreadable.iter().map(|p| format!("{name}/{p}")));
            if listing.entries.is_empty() {
                pieces.push(Piece {
                    src: src.join(&folder),
                    path: if folder.is_empty() {
                        name.clone()
                    } else {
                        format!("{name}/{folder}")
                    },
                    size: 0,
                    dir: true,
                });
            }
            for entry in listing.entries {
                if entry.dir {
                    folders.push(entry.path);
                    continue;
                }
                pieces.push(Piece {
                    src: src.join(&entry.path),
                    path: format!("{name}/{}", entry.path),
                    size: entry.size,
                    dir: false,
                });
            }
        }
    }
    survey.folders = pieces.iter().filter(|p| p.dir).count();
    survey.files = pieces.len() - survey.folders;
    survey.bytes = pieces.iter().map(|p| p.size).sum();
    for piece in pieces.iter().filter(|p| !p.dir) {
        if let Some(why) = sensitive::why(&piece.src) {
            survey.secrets.push((piece.path.clone(), why));
        }
        match photo::kind(&piece.src) {
            photo::Kind::Cleanable => survey.photos += 1,
            photo::Kind::Uncleanable => survey.uncleanable.push(piece.path.clone()),
            photo::Kind::Other => {}
        }
    }
    Ok((pieces, survey))
}

fn free(name: &str, taken: &mut HashSet<String>) -> String {
    let found = (1..)
        .map(|n| files::beside(name, n))
        .find(|n| !taken.contains(&files::fold(n)))
        .expect("numbers do not run out");
    taken.insert(files::fold(&found));
    found
}

/// How a run reports: lines for people, or JSON for the desktop app.
pub trait Report: Sync {
    fn waiting(&self) {}
    /// `at` is where the piece is now: another name when its own was taken.
    fn arrived(&self, _index: usize, _piece: &Piece, _at: &str) {}
    fn failed(&self, _piece: &Piece, _why: &str) {}
    /// Bytes delivered so far, including earlier runs, and bytes sent by this one.
    fn progress(&self, _done: u64, _moved: u64) {}
}

/// The person at the other end said no, or nobody answered.
#[derive(Debug)]
pub struct Declined(bool);
impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0 {
            "the other device declined these files"
        } else {
            "nobody on the other device answered in time; send again when someone is there"
        })
    }
}
impl std::error::Error for Declined {}

/// Sends every piece not in `done`. Returns how many could not be sent; an
/// error means the whole run stopped, for example because the host is gone.
pub fn deliver(
    peer: &Peer,
    job: &Job,
    done: &HashSet<usize>,
    report: &dyn Report,
) -> Result<usize> {
    let left: Vec<(usize, &Piece)> = job
        .pieces
        .iter()
        .enumerate()
        .filter(|(i, _)| !done.contains(i))
        .collect();
    if left.is_empty() {
        return Ok(0);
    }
    let mut failed = 0;
    // Sizes now, not when the job was made: the offer has to cover them.
    let mut ready = vec![];
    for (index, piece) in left {
        match fs::metadata(&piece.src) {
            Ok(m) if piece.dir && m.is_dir() => ready.push((index, piece, 0)),
            Ok(m) if !piece.dir && m.is_file() => ready.push((index, piece, m.len())),
            Ok(_) => {
                failed += 1;
                report.failed(piece, "it is something else now");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                failed += 1;
                report.failed(piece, "it is no longer on this computer");
            }
            Err(e) => {
                failed += 1;
                report.failed(piece, &e.to_string());
            }
        }
    }
    if ready.is_empty() {
        return Ok(failed);
    }
    // An offline device ends here, before this computer is kept awake for it.
    peer.check()?;
    if ready.iter().any(|(_, p, _)| p.dir) && !peer.takes_folders() {
        // An older host would make a file of it. Nothing is lost: it is empty.
        eprintln!("Empty folders were left out: the other device runs an older Jalantol.");
        ready.retain(|(index, piece, _)| {
            if piece.dir {
                report.arrived(*index, piece, &piece.path);
            }
            !piece.dir
        });
        if ready.is_empty() {
            return Ok(failed);
        }
    }
    let _awake = awake::start();
    let offer = ask(peer, &ready, report)?;
    let how = client::How {
        keep: job.keep,
        offer,
    };
    let earlier: u64 = done
        .iter()
        .filter_map(|i| job.pieces.get(*i))
        .map(|p| p.size)
        .sum();
    let arrived = AtomicU64::new(earlier);
    // Bytes under way in each worker's current file, so one large file moves
    // the progress too.
    let under_way: [Arc<AtomicU64>; WORKERS] = Default::default();
    let all: u64 = earlier + ready.iter().map(|(_, _, size)| size).sum::<u64>();
    let before = client::moved();
    let over = AtomicBool::new(false);
    std::thread::scope(|scope| {
        struct Over<'a>(&'a AtomicBool);
        impl Drop for Over<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _over = Over(&over);
        scope.spawn(|| {
            let mut last = Instant::now();
            while !over.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(100));
                if last.elapsed() >= Duration::from_millis(500) {
                    last = Instant::now();
                    let moved = client::moved().saturating_sub(before);
                    let now: u64 = under_way.iter().map(|b| b.load(Ordering::Relaxed)).sum();
                    let done = arrived.load(Ordering::Relaxed) + now;
                    report.progress(done.min(all), moved);
                    awake::touch();
                }
            }
        });
        let (small, large): (Vec<_>, Vec<_>) =
            ready.into_iter().partition(|(_, _, size)| *size <= SMALL);
        let mut rest = small.as_slice();
        while !rest.is_empty() {
            let mut bytes = 0;
            let count = rest
                .iter()
                .take(BATCH_FILES)
                .take_while(|(_, _, size)| {
                    bytes += size;
                    bytes <= BATCH_BYTES
                })
                .count()
                .max(1);
            let (now, later) = rest.split_at(count);
            rest = later;
            failed += send_small(peer, job, now, &how, report, &arrived)?;
        }
        // Several at once: each waits for its own disk flush at the end.
        let (next, bad, stop) = (AtomicUsize::new(0), AtomicUsize::new(0), Mutex::new(None));
        std::thread::scope(|workers| {
            for at in under_way.iter().take(large.len()) {
                let (next, bad, stop, large) = (&next, &bad, &stop, &large);
                let (how, arrived) = (&how, &arrived);
                workers.spawn(move || {
                    let stopped = || {
                        let stop = stop.lock().unwrap_or_else(PoisonError::into_inner);
                        Option::<anyhow::Error>::is_some(&stop)
                    };
                    while !stopped()
                        && let Some((index, piece, size)) =
                            large.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        let sent = send_large(peer, job, piece, how, at);
                        if sent.is_ok() {
                            arrived.fetch_add(*size, Ordering::Relaxed);
                        }
                        at.store(0, Ordering::Relaxed);
                        match sent {
                            Ok(at) => {
                                report.arrived(*index, piece, at.as_deref().unwrap_or(&piece.path));
                            }
                            Err(e) if fatal(&e) => {
                                let mut stop = stop.lock().unwrap_or_else(PoisonError::into_inner);
                                stop.get_or_insert(e);
                            }
                            Err(e) => {
                                bad.fetch_add(1, Ordering::Relaxed);
                                report.failed(piece, &format!("{e:#}"));
                            }
                        }
                    }
                });
            }
        });
        match stop.into_inner().unwrap_or_else(PoisonError::into_inner) {
            Some(e) => Err(e),
            None => Ok(failed + bad.into_inner()),
        }
    })
}

/// Errors that would repeat for every file.
fn fatal(e: &anyhow::Error) -> bool {
    client::unauthorized(e) || client::unreachable_error(e) || client::must_ask(e)
}

fn ask(peer: &Peer, ready: &[(usize, &Piece, u64)], report: &dyn Report) -> Result<Option<String>> {
    let want = Proposal {
        files: ready.len() as u64,
        bytes: ready.iter().map(|(_, _, size)| size).sum(),
        names: ready
            .iter()
            .take(5)
            .map(|(_, p, _)| p.path.clone())
            .collect(),
    };
    let Some((id, mut state)) = peer.offer(&want)? else {
        return Ok(None);
    };
    let since = Instant::now();
    if state == Answer::Waiting {
        report.waiting();
    }
    while state == Answer::Waiting && since.elapsed() < ANSWER_WAIT {
        state = peer.offer_state(&id)?;
    }
    match state {
        Answer::Accepted => Ok(Some(id)),
        Answer::Declined if since.elapsed() < ANSWER_WAIT - Duration::from_secs(5) => {
            bail!(Declined(true))
        }
        _ => bail!(Declined(false)),
    }
}

/// The bytes to send for a small file, or for any photo that is cleaned.
fn load(job: &Job, piece: &Piece) -> Result<Vec<u8>> {
    if piece.dir {
        return Ok(vec![]);
    }
    let data = fs::read(&piece.src)?;
    if job.clean && photo::kind(&piece.src) == photo::Kind::Cleanable {
        return photo::clean(&data);
    }
    Ok(data)
}

fn send_small(
    peer: &Peer,
    job: &Job,
    group: &[(usize, &Piece, u64)],
    how: &client::How,
    report: &dyn Report,
    arrived: &AtomicU64,
) -> Result<usize> {
    let mut failed = 0;
    let mut items = vec![];
    let mut sent = vec![];
    for (index, piece, size) in group {
        match load(job, piece) {
            Ok(data) if data.len() as u64 <= crate::server::BATCH_FILE => {
                items.push((
                    Item {
                        path: piece.path.clone(),
                        size: data.len() as u64,
                        hash: hex::encode(Sha256::digest(&data)),
                        dir: piece.dir,
                    },
                    data,
                ));
                sent.push((*index, *piece, *size));
            }
            Ok(_) => {
                failed += 1;
                report.failed(piece, "the file grew while it was sent");
            }
            Err(e) => {
                failed += 1;
                report.failed(piece, &format!("{e:#}"));
            }
        }
    }
    if items.is_empty() {
        return Ok(failed);
    }
    for ((index, piece, size), result) in sent.into_iter().zip(peer.put_batch(items, how)?) {
        match result {
            Ok(at) => {
                arrived.fetch_add(size, Ordering::Relaxed);
                report.arrived(index, piece, at.as_deref().unwrap_or(&piece.path));
            }
            Err(e) if fatal(&e) => return Err(e),
            Err(e) => {
                failed += 1;
                report.failed(piece, &format!("{e:#}"));
            }
        }
    }
    Ok(failed)
}

fn send_large(
    peer: &Peer,
    job: &Job,
    piece: &Piece,
    how: &client::How,
    at: &Arc<AtomicU64>,
) -> Result<Option<String>> {
    if job.clean && photo::kind(&piece.src) == photo::Kind::Cleanable {
        ensure!(
            fs::metadata(&piece.src)?.len() <= photo::MAX,
            "too large to remove its location data"
        );
        let mut tmp = tempfile::NamedTempFile::new()?;
        tmp.write_all(&load(job, piece)?)?;
        // The same photo cleans to the same bytes, so a retry still resumes.
        return peer.put_streamed(tmp.path(), &piece.path, &token(piece)?, how, at);
    }
    peer.put_streamed(&piece.src, &piece.path, &token(piece)?, how, at)
}

/// Names a file's upload across runs, so a retry finds the part that arrived.
/// A file that changed since gets a new name and starts over.
fn token(piece: &Piece) -> Result<String> {
    let stamp = serde_json::to_string(&files::Stamp::of_path(&piece.src)?)?;
    let name = format!("{}\0{}\0{stamp}", piece.src.display(), piece.path);
    Ok(hex::encode(Sha256::digest(name)))
}

fn gone(piece: &Piece) -> bool {
    matches!(fs::symlink_metadata(&piece.src), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Jobs that wait for their device, one file each beside a note of which
/// pieces arrived.
pub struct Outbox(PathBuf);

/// A job as `outbox list` shows it.
#[derive(Serialize)]
pub struct Waiting {
    pub id: String,
    pub host: String,
    pub created: i64,
    pub files: usize,
    pub done: usize,
    /// Files still to send that are no longer on this computer.
    pub missing: usize,
    pub bytes: u64,
    pub names: Vec<String>,
    /// The folder the first file is in.
    pub from: Option<PathBuf>,
    /// What was chosen, so the same can be sent again.
    pub picked: Vec<PathBuf>,
    /// Whether the device answers now, when that was asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reachable: Option<bool>,
}

/// Sets `reachable` on every job, looking at each device once.
pub fn probe(jobs: &mut [Waiting]) {
    let hosts: HashSet<String> = jobs.iter().map(|j| j.host.clone()).collect();
    let answers: Mutex<HashSet<String>> = Mutex::default();
    std::thread::scope(|scope| {
        for host in &hosts {
            scope.spawn(|| {
                let up = crate::devices::resolve(host).is_ok_and(|at| {
                    std::net::TcpStream::connect_timeout(&at.into(), Duration::from_secs(2)).is_ok()
                });
                if up {
                    let mut answers = answers.lock().unwrap_or_else(PoisonError::into_inner);
                    answers.insert(host.clone());
                }
            });
        }
    });
    let answers = answers.into_inner().unwrap_or_else(PoisonError::into_inner);
    for job in jobs {
        job.reachable = Some(answers.contains(&job.host));
    }
}

impl Outbox {
    pub fn open() -> Result<Self> {
        let dir = access::state_dir()?.join("outbox");
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn file(&self, id: &str, ending: &str) -> Result<PathBuf> {
        ensure!(
            id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid id; see `jalantol outbox list`"
        );
        Ok(self.0.join(format!("{id}.{ending}")))
    }

    pub fn add(&self, job: &Job) -> Result<String> {
        let mut raw = [0; 6];
        getrandom::fill(&mut raw).map_err(|e| anyhow!("{e}"))?;
        let id = hex::encode(raw);
        files::durable_write(&self.file(&id, "json")?, &serde_json::to_vec(job)?)?;
        Ok(id)
    }

    pub fn load(&self, id: &str) -> Result<(Job, HashSet<usize>)> {
        let text = fs::read(self.file(id, "json")?)
            .with_context(|| format!("no job {id}; see `jalantol outbox list`"))?;
        let done = fs::read_to_string(self.file(id, "done")?).unwrap_or_default();
        Ok((
            serde_json::from_slice(&text)?,
            // A line cut short by a crash is a file that is sent again.
            done.split_inclusive('\n')
                .filter_map(|l| l.strip_suffix('\n')?.parse().ok())
                .collect(),
        ))
    }

    pub fn list(&self) -> Result<Vec<Waiting>> {
        let mut all = vec![];
        for entry in fs::read_dir(&self.0)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            let Ok((job, done)) = self.load(id) else {
                continue;
            };
            all.push(Waiting {
                id: id.to_owned(),
                host: job.host,
                created: job.created,
                files: job.pieces.len(),
                done: done.len(),
                missing: (job.pieces.iter().enumerate())
                    .filter(|(i, p)| !done.contains(i) && gone(p))
                    .count(),
                bytes: job.pieces.iter().map(|p| p.size).sum(),
                names: job.pieces.iter().take(3).map(|p| p.path.clone()).collect(),
                from: job
                    .pieces
                    .first()
                    .and_then(|p| Some(PathBuf::from(crate::server::shown(p.src.parent()?)))),
                picked: job.picked,
                reachable: None,
            });
        }
        all.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
        Ok(all)
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        fs::remove_file(self.file(id, "json")?)
            .with_context(|| format!("no job {id}; see `jalantol outbox list`"))?;
        for ending in ["done", "lock"] {
            let _ = fs::remove_file(self.file(id, ending)?);
        }
        Ok(())
    }

    /// Runs one job. It leaves the outbox once every file arrived.
    pub fn run(&self, id: &str, report: &dyn Report) -> Result<usize> {
        // One program at a time: the desktop app and a terminal share these.
        let lock = fs::File::create(self.file(id, "lock")?)?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| anyhow!("job {id} is running"))?;
        let (job, done) = self.load(id)?;
        let notes = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.file(id, "done")?)?;
        let noted = Noted { report, notes };
        let failed = deliver(&job.peer()?, &job, &done, &noted)?;
        if failed == 0 {
            drop(lock);
            self.remove(id)?;
        }
        Ok(failed)
    }
}

/// Notes each arrival on disk before reporting it.
struct Noted<'a> {
    report: &'a dyn Report,
    notes: fs::File,
}
impl Report for Noted<'_> {
    fn waiting(&self) {
        self.report.waiting();
    }
    fn arrived(&self, index: usize, piece: &Piece, at: &str) {
        let _ = (&self.notes).write_all(format!("{index}\n").as_bytes());
        self.report.arrived(index, piece, at);
    }
    fn failed(&self, piece: &Piece, why: &str) {
        self.report.failed(piece, why);
    }
    fn progress(&self, done: u64, moved: u64) {
        self.report.progress(done, moved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_keep_their_layout_and_equal_names_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["a/deep", "b"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        for name in ["a/note.txt", "a/deep/x.jpg", "a/.hidden", "b/note.txt"] {
            fs::write(dir.path().join(name), "1").unwrap();
        }
        let pick =
            |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|n| dir.path().join(n)).collect() };
        let (pieces, survey) = gather(&pick(&["a", "a/note.txt", "b/note.txt"]), None).unwrap();
        let mut paths: Vec<_> = pieces.iter().map(|p| p.path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            ["a/deep/x.jpg", "a/note.txt", "note (2).txt", "note.txt"]
        );
        assert_eq!((survey.files, survey.bytes), (4, 4));
        assert_eq!((survey.skipped, survey.photos), (1, 1));
        let (pieces, _) = gather(&pick(&["a/note.txt"]), Some("in/new.txt")).unwrap();
        assert_eq!(pieces[0].path, "in/new.txt");
        assert!(gather(&pick(&["a", "b"]), Some("x")).is_err());
        assert!(gather(&pick(&["missing"]), None).is_err());
        assert!(gather(&pick(&["a/note.txt"]), Some("../x")).is_err());
    }
}
