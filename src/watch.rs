//! Syncing soon after a change instead of only at the next interval: changes
//! in the local folder come from the system, changes in the share from its
//! event stream. `sync --watch` does it for one folder; `schedules --watch`
//! does it for the scheduled syncs, and tells when one needs attention.

use crate::{
    client::{Change, Peer, Wrote},
    files, runlog, schedule,
};
use anyhow::{Context, Result, ensure};
use notify::Watcher as _;
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    time::{Duration, Instant, SystemTime},
};

/// A folder is left alone this long after a change, so that saving many
/// files is one sync, but never longer than `AT_MOST`.
const QUIET: Duration = Duration::from_secs(2);
const AT_MOST: Duration = Duration::from_secs(30);
/// The share's event stream is opened again after this long: a connection
/// that died in silence is not noticed otherwise.
pub const STREAM: Duration = Duration::from_secs(600);

/// Makes a client for the share's event stream, with the key the sync uses,
/// so it never asks for one itself.
pub type Listener = Box<dyn Fn() -> Result<Peer> + Send>;

/// One change: paths in the local folder (none: it does not say which), or
/// a path in the share.
enum Heard {
    Here(Vec<String>),
    Share(Option<String>),
}

/// Tells about changes in one folder and in the share it syncs with.
pub struct Changes {
    heard: Receiver<Heard>,
    /// A change heard while a sync ran, that the sync did not make itself.
    held: Cell<bool>,
    _local: Option<notify::RecommendedWatcher>,
    over: Arc<AtomicBool>,
}

impl Drop for Changes {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
    }
}

/// Jalantol's own files inside a synced folder change with every sync.
fn own(root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut names = rel.components();
    names.any(|c| c.as_os_str().to_string_lossy().starts_with(".jalantol-"))
}

/// `path` as a sync names it, if a sync would look at it: not Jalantol's
/// own files, hidden ones or what the exclude rules leave out.
fn relevant(root: &Path, rules: &files::IgnoreRules, path: &Path) -> Option<String> {
    if own(root, path) {
        return None;
    }
    let Ok(rel) = path.strip_prefix(root) else {
        return Some(String::new());
    };
    let names: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let rel = names.join("/");
    // The folder itself, and the rules of what to leave out.
    if rel.is_empty() || rel == ".jalantolignore" {
        return Some(rel);
    }
    if files::validate(&rel).is_err() || rules.is_ignored(&rel, path.is_dir()) {
        return None;
    }
    Some(rel)
}

/// `paths` and the folders they are in, with the top folder ("").
fn with_folders(paths: &HashSet<String>) -> HashSet<String> {
    let mut all = paths.clone();
    for path in paths {
        let mut at = path.as_str();
        while let Some((up, _)) = at.rsplit_once('/') {
            all.insert(up.to_owned());
            at = up;
        }
    }
    if !paths.is_empty() {
        all.insert(String::new());
    }
    all
}

impl Changes {
    /// Watches `folder` when it is sent from (`push`), and the share when it
    /// is read (`listen`). Changes `rules` leaves out do not count.
    pub fn new(
        folder: &Path,
        push: bool,
        listen: Option<Listener>,
        rules: files::IgnoreRules,
    ) -> Self {
        let (tell, heard) = channel();
        let over = Arc::new(AtomicBool::new(false));
        let local = push
            .then(|| local(folder, rules, tell.clone()))
            .and_then(|w| {
                w.inspect_err(|e| {
                    eprintln!("Changes in this folder wait for the next interval: {e:#}");
                })
                .ok()
            });
        if let Some(make) = listen {
            let over = over.clone();
            std::thread::spawn(move || self::listen(&*make, &tell, &over));
        }
        Self {
            heard,
            held: Cell::new(false),
            _local: local,
            over,
        }
    }

    /// Waits for a change and for the folder to be quiet again after it.
    /// False when `limit` passed without one.
    pub fn wait(&self, limit: Duration) -> bool {
        if !self.held.take() {
            match self.heard.recv_timeout(limit) {
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return false,
                Err(RecvTimeoutError::Disconnected) => {
                    // Nothing can be watched: the interval alone counts.
                    std::thread::sleep(limit);
                    return false;
                }
            }
        }
        let began = Instant::now();
        while began.elapsed() < AT_MOST && self.heard.recv_timeout(QUIET).is_ok() {}
        while self.heard.try_recv().is_ok() {}
        true
    }

    /// After a sync: the changes it made itself are no reason for another.
    /// Others heard meanwhile still count.
    pub fn settle(&self, wrote: &Wrote) {
        if wrote.here.is_empty() && wrote.share.is_empty() {
            return;
        }
        // What the sync wrote last may still be on its way.
        std::thread::sleep(Duration::from_secs(1));
        let (here, share) = (with_folders(&wrote.here), with_folders(&wrote.share));
        while let Ok(heard) = self.heard.try_recv() {
            let other = match heard {
                Heard::Here(paths) => paths.is_empty() || paths.iter().any(|p| !here.contains(p)),
                Heard::Share(Some(path)) => !share.contains(&path),
                Heard::Share(None) => true,
            };
            if other {
                self.held.set(true);
            }
        }
    }
}

fn local(
    folder: &Path,
    rules: files::IgnoreRules,
    tell: Sender<Heard>,
) -> Result<notify::RecommendedWatcher> {
    let root = folder.canonicalize()?;
    let mut watcher = notify::recommended_watcher({
        let root = root.clone();
        move |event: notify::Result<notify::Event>| {
            let heard = match event {
                Ok(e) if e.kind.is_access() => return,
                Ok(e) if e.need_rescan() || e.paths.is_empty() => vec![],
                Ok(e) => {
                    let paths: Vec<String> = e
                        .paths
                        .iter()
                        .filter_map(|p| relevant(&root, &rules, p))
                        .collect();
                    // Only files that no sync looks at changed.
                    if paths.is_empty() {
                        return;
                    }
                    paths
                }
                Err(_) => vec![],
            };
            let _ = tell.send(Heard::Here(heard));
        }
    })?;
    watcher.watch(&root, notify::RecursiveMode::Recursive)?;
    Ok(watcher)
}

/// Passes on every change the share tells about, until `over`. A share that
/// was away may have changed meanwhile, so coming back counts as a change.
fn listen(make: &dyn Fn() -> Result<Peer>, tell: &Sender<Heard>, over: &AtomicBool) {
    let mut wait = 5;
    let mut first = true;
    while !over.load(Ordering::Relaxed) {
        let heard = make().and_then(|peer| {
            peer.changes(|change| {
                wait = 5;
                let heard = match change {
                    Some(Change::At(path)) => Some(Heard::Share(Some(path))),
                    Some(Change::Unknown) => Some(Heard::Share(None)),
                    // Connected again: a change, except the first time.
                    None => (!first).then_some(Heard::Share(None)),
                };
                first = false;
                if let Some(heard) = heard {
                    let _ = tell.send(heard);
                }
                !over.load(Ordering::Relaxed)
            })
        });
        // An older host has no such stream; the interval still counts.
        if heard.is_ok_and(|known| !known) {
            return;
        }
        std::thread::sleep(Duration::from_secs(wait));
        wait = (wait * 2).min(60);
    }
}

/// How a scheduled sync's last run ended, if someone should look at it.
#[derive(serde::Serialize, Clone, PartialEq, Debug)]
pub struct State {
    pub host: String,
    pub folder: String,
    /// Empty when all is well.
    pub problem: String,
}

/// What of `outcome` (see [`runlog::last_outcome`]) needs attention. A share
/// that is off now and then is normal: only when it stays away for a day.
/// A run that found another sync of its folder running is no problem.
fn problem(outcome: Option<&str>, ok_since: Option<Duration>) -> String {
    let Some(outcome) = outcome else {
        return String::new();
    };
    let (what, cause) = outcome.split_once(": ").unwrap_or((outcome, ""));
    if what.starts_with("ok") {
        return cause.to_owned();
    }
    if what.starts_with(&format!("exit code {} ", runlog::exit::BUSY)) {
        return String::new();
    }
    let away = what.starts_with(&format!("exit code {}", runlog::exit::UNREACHABLE));
    if away && ok_since.is_some_and(|d| d < Duration::from_secs(24 * 3600)) {
        return String::new();
    }
    if cause.is_empty() { what } else { cause }.to_owned()
}

/// `jalantol schedules --watch`: runs every sync scheduled with `--watch`
/// soon after a change, and prints a line of JSON whenever the state of a
/// scheduled sync changes. Runs until its input closes (`child`) or Ctrl+C.
pub fn schedules(child: bool) -> Result<()> {
    if child {
        std::thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            std::process::exit(0);
        });
    }
    let mut running: HashMap<String, (schedule::Scheduled, Arc<AtomicBool>)> = HashMap::new();
    let mut told: HashMap<String, State> = HashMap::new();
    let mut read: HashMap<String, SystemTime> = HashMap::new();
    loop {
        let all = schedule::list();
        running.retain(|name, (job, over)| {
            let same = all.iter().any(|j| j.name == *name && j == job);
            if !same {
                over.store(true, Ordering::Relaxed);
            }
            same
        });
        for job in &all {
            if job.watch && !job.args.is_empty() && !running.contains_key(&job.name) {
                let over = Arc::new(AtomicBool::new(false));
                running.insert(job.name.clone(), (job.clone(), over.clone()));
                let job = job.clone();
                std::thread::spawn(move || follow(&job, &over));
            }
            let changed = job.log.metadata().and_then(|m| m.modified()).ok();
            if let Some(changed) = changed
                && read.insert(job.name.clone(), changed) == Some(changed)
                && told.get(&job.name).is_some_and(|s| s.problem.is_empty())
            {
                continue;
            }
            let state = State {
                host: job.host.clone(),
                folder: crate::server::shown(&job.folder),
                problem: problem(
                    runlog::last_outcome(&job.log).as_deref(),
                    runlog::last_ok(&job.log),
                ),
            };
            if told.get(&job.name) != Some(&state) {
                println!("Sync state: {}", serde_json::to_string(&state)?);
                told.insert(job.name.clone(), state);
            }
        }
        told.retain(|name, state| {
            let there = all.iter().any(|j| j.name == *name);
            if !there && !state.problem.is_empty() {
                state.problem.clear();
                if let Ok(line) = serde_json::to_string(state) {
                    println!("Sync state: {line}");
                }
            }
            there
        });
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// The exclude rules a scheduled sync runs with, from its arguments.
fn rules_of(job: &schedule::Scheduled) -> files::IgnoreRules {
    let mut patterns = vec![];
    let mut args = job.args.iter();
    while let Some(arg) = args.next() {
        if let Some(pattern) = arg.strip_prefix("--exclude=") {
            patterns.push(pattern.to_owned());
        } else if arg == "--exclude" {
            patterns.extend(args.next().cloned());
        }
    }
    let junk = job.args.iter().any(|a| a == "--exclude-junk");
    let root = job
        .folder
        .canonicalize()
        .unwrap_or_else(|_| job.folder.clone());
    files::IgnoreRules::load(&root, &patterns, junk)
}

/// Runs one scheduled sync after every change, until `over`.
fn follow(job: &schedule::Scheduled, over: &AtomicBool) {
    let has = |flag: &str| job.args.iter().any(|a| a == flag);
    let push = has("--push") || has("--two-way");
    // A scheduled sync has its key stored: nobody is there to type one.
    let listen: Option<Listener> = (!has("--push")).then(|| {
        let host = job.host.clone();
        Box::new(move || {
            let addr = crate::devices::resolve(&host)?;
            let key = crate::stored_key(&addr).context("no key is stored for this share")?;
            Peer::with_key(&host, key)
        }) as Listener
    });
    let changes = Changes::new(&job.folder, push, listen, rules_of(job));
    let mut rest = 10;
    while !over.load(Ordering::Relaxed) {
        if !changes.wait(Duration::from_secs(60)) || over.load(Ordering::Relaxed) {
            continue;
        }
        // The scheduled run of the same folder is under way: its own writes
        // are what was heard, or it takes in the change anyway. Go after it
        // instead of waiting for its lock.
        while crate::client::SyncLock::busy(&job.folder) && !over.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(2));
        }
        if over.load(Ordering::Relaxed) {
            break;
        }
        let ran = std::env::current_exe()
            .map(crate::child::command)
            .and_then(|mut c| {
                c.args(&job.args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
            });
        let code = ran.as_ref().ok().and_then(std::process::ExitStatus::code);
        let busy = code == Some(i32::from(runlog::exit::BUSY));
        // A run that failed is not repeated at once by the next change.
        rest = match ran {
            Ok(status) if status.success() || busy => 10,
            // The share coming back counts as a change, so look again soon.
            Ok(_) if code == Some(i32::from(runlog::exit::UNREACHABLE)) => 30,
            _ => (rest * 2).clamp(30, 900),
        };
        std::thread::sleep(Duration::from_secs(rest));
    }
}

pub fn check(interval: Duration) -> Result<()> {
    ensure!(interval.as_secs() >= 5, "use --every 5s or more");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(changes: &Changes) -> bool {
        changes.wait(Duration::from_millis(700))
    }

    #[test]
    fn a_change_is_heard_once_it_is_quiet_and_own_files_are_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("sub"))?;
        let rules = files::IgnoreRules::load(dir.path(), &[], false);
        let changes = Changes::new(dir.path(), true, None, rules);
        std::thread::sleep(Duration::from_millis(300));
        while changes.heard.try_recv().is_ok() {}
        std::fs::write(dir.path().join(".jalantol-sync.lock"), "x")?;
        assert!(!heard(&changes));
        std::fs::write(dir.path().join("sub").join("a.txt"), "x")?;
        assert!(changes.wait(Duration::from_secs(10)));
        assert!(!changes.wait(Duration::from_millis(300)));
        Ok(())
    }

    #[test]
    fn excluded_and_hidden_files_and_own_writes_are_no_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for sub in ["node_modules", ".git", "docs"] {
            std::fs::create_dir(dir.path().join(sub))?;
        }
        let rules = files::IgnoreRules::load(dir.path(), &["node_modules/".into()], false);
        let changes = Changes::new(dir.path(), true, None, rules);
        std::thread::sleep(Duration::from_millis(300));
        while changes.heard.try_recv().is_ok() {}
        std::fs::write(dir.path().join("node_modules").join("x.js"), "x")?;
        std::fs::write(dir.path().join(".git").join("index"), "x")?;
        assert!(!heard(&changes));
        // What a sync wrote itself.
        std::fs::write(dir.path().join("docs").join("got.txt"), "x")?;
        let wrote = Wrote {
            here: HashSet::from(["docs/got.txt".to_owned()]),
            share: HashSet::new(),
        };
        changes.settle(&wrote);
        assert!(!heard(&changes));
        // Something else, while a sync ran.
        std::fs::write(dir.path().join("docs").join("mine.txt"), "x")?;
        std::thread::sleep(Duration::from_millis(300));
        changes.settle(&wrote);
        assert!(changes.wait(Duration::from_millis(100)));
        Ok(())
    }

    #[test]
    fn only_what_someone_should_look_at_is_a_problem() {
        let day = Duration::from_secs(24 * 3600);
        assert_eq!(problem(None, None), "");
        assert_eq!(problem(Some("ok at 2026-12-30 10:00:00"), None), "");
        let unread = "ok at 2026-12-30 10:00:00: 1 file or folder could not be read: a.txt";
        assert_eq!(
            problem(Some(unread), None),
            "1 file or folder could not be read: a.txt"
        );
        let away = "exit code 2 (host unreachable) at 2026-12-30 10:00:00: cannot reach spark";
        assert_eq!(problem(Some(away), Some(day / 2)), "");
        assert_eq!(problem(Some(away), Some(day * 2)), "cannot reach spark");
        assert_eq!(problem(Some(away), None), "cannot reach spark");
        let refused = "exit code 3 (access key refused) at 2026-12-30 10:00:00";
        assert_eq!(
            problem(Some(refused), Some(day / 9)),
            "exit code 3 (access key refused) at 2026-12-30 10:00:00"
        );
        let busy = format!(
            "{} at 2026-12-30 10:00:00: another Jalantol sync is already running for /x",
            runlog::outcome(runlog::exit::BUSY)
        );
        assert_eq!(problem(Some(&busy), None), "");
    }
}
