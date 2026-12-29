//! Sending from the desktop: the right-click picker and the transfer list.
//!
//! Every transfer is a job in the outbox of `jalantol`. Pausing stops the
//! program that runs it, and running the job again continues where it was, so
//! nothing here has to remember which files arrived.

use crate::{Result, error, executable, job, reveal, save, words};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

pub type Shared = Arc<Mutex<Sends>>;

/// Jobs that run at the same time, each for another device.
const ACTIVE: usize = 3;
/// Finished transfers kept in the list.
const FINISHED: usize = 50;
const RECENT: usize = 6;
/// Time to take a transfer back before it starts.
const UNDO: Duration = Duration::from_secs(5);
/// How often Jalantol looks whether a device is back, while a job waits for it.
const LOOK: Duration = Duration::from_secs(15);
/// How often a job for an unreachable device is tried again, at most.
const LONGEST_WAIT: Duration = Duration::from_secs(600);

#[derive(Default)]
pub struct Sends {
    /// What the person right-clicked, dropped or chose.
    picked: Vec<PathBuf>,
    live: HashMap<String, Live>,
    /// The outbox as `jalantol outbox list` last gave it.
    waiting: Vec<Waiting>,
    memory: Memory,
    /// Failed attempts per job, and when the next one is due.
    tries: HashMap<String, (u32, Instant)>,
    listed: Option<Instant>,
    /// Jobs that can still be taken back, and until when.
    grace: HashMap<String, Instant>,
    /// Names the other device gave files whose own was taken, per job.
    renamed: HashMap<String, Vec<String>>,
    quitting: bool,
    /// Finished or failed since the last notification.
    unsaid: Vec<String>,
}

/// Kept between runs of the app.
#[derive(Default, Serialize, Deserialize)]
struct Memory {
    /// Jobs that wait for the person rather than the device, and why.
    #[serde(default)]
    held: BTreeMap<String, String>,
    /// Devices sent to, newest first.
    #[serde(default)]
    recent: Vec<String>,
    /// What was sent, newest first.
    #[serde(default)]
    finished: VecDeque<Waiting>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Waiting {
    id: String,
    host: String,
    files: usize,
    done: usize,
    /// Files still to send that are no longer on this computer.
    #[serde(default)]
    missing: usize,
    bytes: u64,
    names: Vec<String>,
    /// The folder the files came from, for "Show in folder".
    #[serde(default)]
    from: Option<PathBuf>,
    /// Whether the device answered when it was last looked for.
    #[serde(default)]
    reachable: Option<bool>,
    /// What was chosen, for "Send again".
    #[serde(default)]
    picked: Vec<PathBuf>,
    /// When it was finished, in Unix seconds.
    #[serde(default)]
    at: u64,
    /// Files that got another name there because theirs was taken.
    #[serde(default)]
    renamed: Vec<String>,
}
impl Waiting {
    /// Nothing is left to send: every file that did not arrive is gone here.
    fn gone(&self) -> bool {
        self.missing > 0 && self.done + self.missing >= self.files
    }
}

struct Live {
    child: Child,
    host: String,
    done: u64,
    files: usize,
    asking: bool,
    speed: Speed,
}

/// Bytes per second over the last few seconds.
#[derive(Default)]
struct Speed(VecDeque<(Instant, u64)>);
impl Speed {
    fn add(&mut self, at: Instant, moved: u64) {
        if self
            .0
            .back()
            .is_some_and(|(t, _)| at.duration_since(*t) < Duration::from_millis(400))
        {
            return;
        }
        self.0.push_back((at, moved));
        while self.0.len() > 12 {
            self.0.pop_front();
        }
    }
    fn now(&self) -> u64 {
        match (self.0.front(), self.0.back()) {
            (Some((from, a)), Some((to, b))) if to > from => {
                (b.saturating_sub(*a) as f64 / to.duration_since(*from).as_secs_f64()) as u64
            }
            _ => 0,
        }
    }
}

/// The files named after `--send`, made absolute from the folder the file
/// manager started in. `None` when the app was opened normally.
pub fn arguments(args: impl IntoIterator<Item = OsString>, cwd: &Path) -> Option<Vec<PathBuf>> {
    let mut args = args.into_iter().skip_while(|a| a != "--send");
    args.next()?;
    Some(
        args.filter(|a| !a.is_empty())
            .map(|a| cwd.join(a))
            .collect(),
    )
}

/// `jalantol` with one path list on its standard input, so no file name is
/// ever part of a command line.
fn run(args: &[&str], input: Option<&[u8]>, limit: Duration) -> Result<String> {
    run_with(executable()?, args, input, limit)
}
fn run_with(
    mut cmd: Command,
    args: &[&str],
    input: Option<&[u8]>,
    limit: Duration,
) -> Result<String> {
    cmd.args(args)
        .env_remove("JALANTOL_TOKEN")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(error)?;
    job::assign(&child);
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.by_ref().take(4 << 20).read_to_end(&mut kept);
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            }
            String::from_utf8_lossy(&kept).into_owned()
        })
    };
    let out = read(child.stdout.take().map(|p| Box::new(p) as _));
    let err = read(child.stderr.take().map(|p| Box::new(p) as _));
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        let _ = pipe.write_all(input);
    }
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(error)? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("This took too long and was stopped.".into());
        }
        thread::sleep(Duration::from_millis(20));
    };
    let (out, err) = (
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    );
    if status.success() {
        return Ok(out);
    }
    Err(reason(&err))
}
/// The error line of `jalantol`, as a sentence for the window.
pub fn reason(stderr: &str) -> String {
    let text = stderr
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("Error: "))
        .or(stderr.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("Jalantol could not do this.")
        .trim();
    let mut chars = text.chars();
    let first = chars.next().into_iter().flat_map(char::to_uppercase);
    first.chain(chars).take(300).collect()
}

fn joined(paths: &[PathBuf]) -> Result<Vec<u8>> {
    if paths.is_empty() {
        return Err("Choose a file or folder first.".into());
    }
    let mut all = Vec::new();
    for path in paths {
        all.extend(
            path.to_str()
                .ok_or("A file name here cannot be read as text. Rename it first.")?
                .as_bytes(),
        );
        all.push(0);
    }
    Ok(all)
}

fn memory_file() -> Result<PathBuf> {
    Ok(crate::base()?.with_file_name("sends.json"))
}
fn remember(memory: &Memory) {
    if let Ok(path) = memory_file() {
        let _ = save(&path, &serde_json::to_vec(memory).unwrap_or_default());
    }
}

fn list(probe: bool) -> Result<Vec<Waiting>> {
    let mut args = vec!["outbox", "list", "--json"];
    if probe {
        args.push("--probe");
    }
    let out = run(&args, None, Duration::from_secs(20))?;
    serde_json::from_str(&out).map_err(error)
}
/// Reads the outbox again and forgets notes about jobs that are gone.
fn refresh(state: &Shared) {
    let probe = !state.lock().unwrap().tries.is_empty();
    let Ok(waiting) = list(probe) else { return };
    let mut s = state.lock().unwrap();
    s.back(&waiting);
    let known = |id: &String| waiting.iter().any(|w| w.id == *id);
    let before = s.memory.held.len();
    s.memory.held.retain(|id, _| known(id));
    s.tries.retain(|id, _| known(id));
    if s.memory.held.len() != before {
        remember(&s.memory);
    }
    s.waiting = waiting;
    s.listed = Some(Instant::now());
}

impl Sends {
    pub fn pick(&mut self, paths: Vec<PathBuf>) {
        self.picked = paths;
    }
    /// Takes a finished transfer out of the history; says how many files it had.
    fn forget(&mut self, id: &str) -> Option<usize> {
        let at = self.memory.finished.iter().position(|w| w.id == id)?;
        let job = self.memory.finished.remove(at)?;
        remember(&self.memory);
        Some(job.files)
    }
    fn hold(&mut self, id: &str, why: &str) {
        self.memory.held.insert(id.into(), why.into());
        remember(&self.memory);
    }
    /// Tries again at once for each device that answers now and did not before.
    fn back(&mut self, now: &[Waiting]) {
        for w in now.iter().filter(|w| w.reachable == Some(true)) {
            let before = self.waiting.iter().find(|b| b.id == w.id);
            if before.is_none_or(|b| b.reachable != Some(true)) {
                self.tries.remove(&w.id);
            }
        }
    }
    /// The next job to start on its own, if any.
    fn due(&self, now: Instant) -> Option<String> {
        if self.quitting || self.live.len() >= ACTIVE {
            return None;
        }
        self.waiting
            .iter()
            .find(|w| {
                !self.live.contains_key(&w.id)
                    && !self.memory.held.contains_key(&w.id)
                    && !self.grace.contains_key(&w.id)
                    && !self.live.values().any(|l| l.host == w.host)
                    && self.tries.get(&w.id).is_none_or(|(_, at)| *at <= now)
            })
            .map(|w| w.id.clone())
    }
    /// Holds a job that failed, and says so: nobody may be looking.
    fn stop(&mut self, id: &str, why: &str) {
        self.hold(id, why);
        self.unsaid.extend(self.failed(id, why));
    }
    fn failed(&self, id: &str, why: &str) -> Option<String> {
        let job = self.waiting.iter().find(|w| w.id == id)?;
        let what = describe(&job.names, job.files);
        let why = words::why(why);
        Some(words::either(
            format!("Not sent to {}: {what}. {why}", job.host),
            format!("Tidak terkirim ke {}: {what}. {why}", job.host),
        ))
    }
    fn retry_later(&mut self, id: &str) {
        let tries = self.tries.get(id).map_or(0, |(n, _)| *n);
        let wait = Duration::from_secs(20 << tries.min(5)).min(LONGEST_WAIT);
        self.tries
            .insert(id.into(), (tries + 1, Instant::now() + wait));
    }
}

/// Starts one job and follows it until it ends.
fn start(state: &Shared, id: &str) -> Result<()> {
    let mut s = state.lock().unwrap();
    if s.quitting || s.live.contains_key(id) {
        return Ok(());
    }
    let host = s
        .waiting
        .iter()
        .find(|w| w.id == id)
        .map(|w| w.host.clone())
        .ok_or("This transfer is no longer in the list.")?;
    let mut child = executable()?
        .args(["outbox", "run", id, "--json"])
        .env_remove("JALANTOL_TOKEN")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(error)?;
    job::assign(&child);
    let out = child.stdout.take();
    s.live.insert(
        id.into(),
        Live {
            child,
            host,
            done: 0,
            files: 0,
            asking: false,
            speed: Speed::default(),
        },
    );
    drop(s);
    let (state, id) = (state.clone(), id.to_owned());
    thread::spawn(move || {
        let mut end = None;
        let mut refused = String::new();
        if let Some(out) = out {
            for line in BufReader::new(out).lines().map_while(|l| l.ok()) {
                let Ok(event) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let mut s = state.lock().unwrap();
                let Some(live) = s.live.get_mut(&id) else {
                    continue;
                };
                match event["event"].as_str() {
                    Some("waiting") => live.asking = true,
                    Some("arrived") => {
                        live.asking = false;
                        live.files += 1;
                        let at = event["at"].as_str().unwrap_or_default();
                        if !at.is_empty() && event["path"] != at {
                            let names = s.renamed.entry(id.clone()).or_default();
                            if names.len() < 5 {
                                names.push(at.to_owned());
                            }
                        }
                    }
                    Some("progress") => {
                        live.asking = false;
                        live.done = event["done"].as_u64().unwrap_or(live.done);
                        live.speed
                            .add(Instant::now(), event["moved"].as_u64().unwrap_or(0));
                    }
                    Some("failed") if refused.is_empty() => {
                        refused = format!(
                            "{}: {}",
                            event["path"].as_str().unwrap_or_default(),
                            event["error"].as_str().unwrap_or_default()
                        );
                    }
                    Some("end" | "error") => end = Some(event),
                    _ => {}
                }
            }
        }
        finish(&state, &id, end, refused);
    });
    Ok(())
}

fn finish(state: &Shared, id: &str, end: Option<Value>, refused: String) {
    let mut s = state.lock().unwrap();
    if let Some(mut live) = s.live.remove(id) {
        let _ = live.child.wait();
    }
    let paused = s.memory.held.contains_key(id) || s.quitting;
    let end = end.unwrap_or_default();
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    match (end["event"].as_str(), end["failed"].as_u64()) {
        (Some("end"), Some(0)) => {
            if let Some(i) = s.waiting.iter().position(|w| w.id == id) {
                let mut job = s.waiting.remove(i);
                let what = describe(&job.names, job.files);
                s.unsaid.push(words::either(
                    format!("Sent {what} to {}", job.host),
                    format!("{what} terkirim ke {}", job.host),
                ));
                job.at = std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_secs());
                job.renamed = s.renamed.remove(id).unwrap_or_default();
                s.memory.finished.push_front(job);
                s.memory.finished.truncate(FINISHED);
            }
            s.memory.held.remove(id);
            remember(&s.memory);
        }
        _ if paused => {}
        (Some("end"), Some(failed)) => {
            let failed = failed as usize;
            let files = if failed == 1 {
                "file was"
            } else {
                "files were"
            };
            s.stop(id, &format!("{failed} {files} not sent. {refused}"));
        }
        _ if end["kind"] == "unreachable" => s.retry_later(id),
        (Some("error"), _) => {
            let why = text(&end["error"]);
            s.stop(id, &reason(&why));
        }
        // It was killed or crashed: try again later instead of at once.
        _ => s.retry_later(id),
    }
    drop(s);
    refresh(state);
}

fn describe(names: &[String], files: usize) -> String {
    match (names.first(), files) {
        (Some(name), 0 | 1) => name.clone(),
        (Some(name), n) => words::either(
            format!("{name} and {} more", n - 1),
            format!("{name} dan {} lagi", n - 1),
        ),
        _ => words::either("files".into(), "file".into()),
    }
}

/// Runs waiting jobs when their device is back, and reports finished ones.
pub fn tick(state: &Shared) -> Option<String> {
    let (stale, note) = {
        let mut s = state.lock().unwrap();
        if s.quitting {
            return None;
        }
        let unsaid = std::mem::take(&mut s.unsaid);
        let note = match unsaid.len() {
            0 => None,
            1..=3 => Some(unsaid.join("\n")),
            n => Some(words::either(
                format!("{n} transfers ended. Open Jalantol to see them."),
                format!("{n} transfer selesai. Buka Jalantol untuk melihatnya."),
            )),
        };
        // Jobs also come from `jalantol send --later` in a terminal.
        let every = if s.tries.is_empty() {
            Duration::from_secs(60)
        } else {
            LOOK
        };
        let stale = s.listed.is_none_or(|t| t.elapsed() >= every);
        (stale, note)
    };
    if stale {
        refresh(state);
    }
    let due = state.lock().unwrap().due(Instant::now());
    if let Some(id) = due {
        let _ = start(state, &id);
    }
    note
}

pub fn load(state: &Shared) {
    let memory = memory_file()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|v| serde_json::from_slice(&v).ok());
    if let Some(memory) = memory {
        state.lock().unwrap().memory = memory;
    }
}

/// Stops running transfers; their jobs continue the next time.
pub fn shutdown(state: &Shared) {
    let live: Vec<Live> = {
        let mut s = state.lock().unwrap();
        s.quitting = true;
        s.live.drain().map(|(_, l)| l).collect()
    };
    for mut l in live {
        let _ = l.child.kill();
        let _ = l.child.wait();
    }
}

async fn off_thread<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(error)?
}

/// What is chosen, with the actions that fit it.
#[tauri::command]
pub fn send_selection(state: tauri::State<Shared>) -> Value {
    let s = state.lock().unwrap();
    let config = crate::settings()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|v| serde_json::from_slice::<crate::Config>(&v).ok());
    // Inside the backup folder: its path there, as the dashboard wants it.
    let backup = match (s.picked.as_slice(), &config) {
        ([one], Some(c)) => inside(one, &c.source),
        _ => None,
    };
    let folder = matches!(s.picked.as_slice(), [one] if one.is_dir());
    json!({"paths": s.picked, "folder": folder, "backup": backup, "drive": config.is_some(),
        "recent": s.memory.recent})
}
/// `path` relative to `root`, with forward slashes.
fn inside(path: &Path, root: &Path) -> Option<String> {
    let (path, root) = (path.canonicalize().ok()?, root.canonicalize().ok()?);
    Some(path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/"))
}
#[tauri::command]
pub fn send_choose(state: tauri::State<Shared>, paths: Vec<PathBuf>) {
    state.lock().unwrap().pick(paths);
}
#[tauri::command]
pub async fn send_browse(app: tauri::AppHandle, folder: bool) -> Vec<PathBuf> {
    use tauri_plugin_dialog::DialogExt;
    let dialog = app.dialog().file().set_title("Choose what to send");
    let picked = if folder {
        dialog.blocking_pick_folders()
    } else {
        dialog.blocking_pick_files()
    };
    picked
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| p.into_path().ok())
        .collect()
}
/// Size, likely secrets and photos in a selection.
#[tauri::command]
pub async fn send_survey(paths: Vec<PathBuf>) -> Result<Value> {
    off_thread(move || {
        let out = run(
            &["outbox", "survey", "--paths-from", "-"],
            Some(&joined(&paths)?),
            Duration::from_secs(120),
        )?;
        serde_json::from_str(&out).map_err(error)
    })
    .await
}
#[tauri::command]
pub async fn send_devices() -> Result<Value> {
    off_thread(|| {
        let out = run(&["devices", "--json"], None, Duration::from_secs(20))?;
        serde_json::from_str(&out).map_err(error)
    })
    .await
}
/// Checks a key with the device, then keeps it in the credential store.
#[tauri::command]
pub async fn send_save_key(host: String, key: String) -> Result<()> {
    off_thread(move || {
        let host = plain(&host)?;
        let key = zeroize::Zeroizing::new(format!("{}\n", key.trim()));
        run(
            &["key", "save", &host],
            Some(key.as_bytes()),
            Duration::from_secs(40),
        )
        .map(drop)
    })
    .await
}
/// A device name or address; never something the command would read as an option.
fn plain(host: &str) -> Result<String> {
    let host = host.trim();
    let fine = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_');
    if host.is_empty() || host.len() > 200 || host.starts_with('-') || !host.chars().all(fine) {
        return Err("Enter a device name or address, such as laptop or laptop:7433.".into());
    }
    Ok(host.into())
}

#[derive(Deserialize)]
pub struct Options {
    host: String,
    paths: Vec<PathBuf>,
    #[serde(default)]
    clean: bool,
    #[serde(default)]
    secrets: bool,
}
#[tauri::command]
pub async fn send_start(state: tauri::State<'_, Shared>, options: Options) -> Result<String> {
    let state = state.inner().clone();
    off_thread(move || {
        let host = plain(&options.host)?;
        let mut args = vec!["outbox", "add", &host, "--paths-from", "-", "--keep-both"];
        if options.clean {
            args.push("--strip-location");
        }
        if options.secrets {
            args.push("--allow-secrets");
        }
        let id = run(
            &args,
            Some(&joined(&options.paths)?),
            Duration::from_secs(120),
        )?;
        let id = id.trim().to_owned();
        // Before the list is read, so the job does not start on its own.
        let until = Instant::now() + UNDO;
        state.lock().unwrap().grace.insert(id.clone(), until);
        refresh(&state);
        {
            let mut s = state.lock().unwrap();
            s.memory.recent.retain(|h| *h != host);
            s.memory.recent.insert(0, host.clone());
            s.memory.recent.truncate(RECENT);
            remember(&s.memory);
            s.picked.clear();
        }
        let (state, job) = (state.clone(), id.clone());
        thread::spawn(move || {
            thread::sleep(UNDO);
            // Not when it was taken back, paused or started meanwhile.
            if state.lock().unwrap().grace.remove(&job).is_some() {
                let _ = start(&state, &job);
            }
        });
        Ok(id)
    })
    .await
}

/// The transfer list, running first.
#[tauri::command]
pub fn send_jobs(state: tauri::State<Shared>) -> Value {
    jobs(&state.lock().unwrap())
}
fn jobs(s: &Sends) -> Value {
    let row = |w: &Waiting, more: Value| {
        let mut row = json!({"id": w.id, "host": w.host, "files": w.files, "bytes": w.bytes,
            "name": describe(&w.names, w.files)});
        if let (Some(row), Value::Object(more)) = (row.as_object_mut(), more) {
            row.extend(more);
        }
        row
    };
    let mut rows = vec![];
    let mut rest = vec![];
    for w in &s.waiting {
        if let Some(l) = s.live.get(&w.id) {
            let state = if l.asking { "asking" } else { "sending" };
            rows.push(row(
                w,
                json!({"state": state, "done": l.done, "speed": l.speed.now(), "sent": w.done + l.files}),
            ));
        } else if w.gone() {
            rest.push(row(w, json!({"state": "gone", "sent": w.done})));
        } else if let Some(why) = s.memory.held.get(&w.id) {
            let state = if why == PAUSED { "paused" } else { "stopped" };
            rest.push(row(w, json!({"state": state, "why": why, "sent": w.done})));
        } else {
            if let Some(until) = s.grace.get(&w.id) {
                let left = until.saturating_duration_since(Instant::now());
                let left = left.as_secs_f64().ceil() as u64;
                rows.push(row(
                    w,
                    json!({"state": "soon", "left": left, "sent": w.done}),
                ));
                continue;
            }
            let away = s.tries.contains_key(&w.id);
            rest.push(row(
                w,
                json!({"state": if away { "away" } else { "queued" }, "sent": w.done}),
            ));
        }
    }
    rows.extend(rest);
    rows.extend(s.memory.finished.iter().map(|w| {
        row(
            w,
            json!({"state": "done", "sent": w.files, "shown": w.from.is_some(), "at": w.at,
                "renamed": w.renamed, "again": !w.picked.is_empty()}),
        )
    }));
    json!(rows)
}

const PAUSED: &str = "Paused";
#[tauri::command]
pub fn send_pause(state: tauri::State<Shared>, id: String) {
    let mut s = state.lock().unwrap();
    s.grace.remove(&id);
    s.hold(&id, PAUSED);
    if let Some(live) = s.live.get_mut(&id) {
        // The reader thread notices the end and takes it out of the list.
        let _ = live.child.kill();
    }
}
#[tauri::command]
pub async fn send_retry(state: tauri::State<'_, Shared>, id: String) -> Result<()> {
    let state = state.inner().clone();
    off_thread(move || {
        {
            let mut s = state.lock().unwrap();
            s.memory.held.remove(&id);
            s.grace.remove(&id);
            s.tries.remove(&id);
            remember(&s.memory);
        }
        start(&state, &id)
    })
    .await
}
/// Takes a transfer out of the list and says what had happened by then: whether
/// it had `started`, and how many files were `sent`. Those stay there.
#[tauri::command]
pub async fn send_remove(state: tauri::State<'_, Shared>, id: String) -> Result<Value> {
    let state = state.inner().clone();
    off_thread(move || {
        let waited;
        {
            let mut s = state.lock().unwrap();
            if let Some(sent) = s.forget(&id) {
                return Ok(json!({"started": true, "sent": sent}));
            }
            waited = s.grace.remove(&id).is_some();
            s.hold(&id, PAUSED);
            if let Some(live) = s.live.get_mut(&id) {
                let _ = live.child.kill();
            }
        }
        // The job file is free once its program is gone.
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.lock().unwrap().live.contains_key(&id) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        // The last file may have arrived in the meantime.
        if let Some(sent) = state.lock().unwrap().forget(&id) {
            return Ok(json!({"started": true, "sent": sent}));
        }
        let sent = (list(false)?.iter().find(|w| w.id == id)).map_or(0, |w| w.done);
        run(&["outbox", "remove", &id], None, Duration::from_secs(20))?;
        state.lock().unwrap().renamed.remove(&id);
        refresh(&state);
        Ok(json!({"started": !waited, "sent": sent}))
    })
    .await
}
/// Empties the history. Transfers under way or waiting stay.
#[tauri::command]
pub fn send_clear(state: tauri::State<Shared>) {
    let mut s = state.lock().unwrap();
    s.memory.finished.clear();
    remember(&s.memory);
}
/// What an earlier transfer sent, to choose it again.
#[tauri::command]
pub fn send_again(state: tauri::State<Shared>, id: String) -> Result<Vec<PathBuf>> {
    let s = state.lock().unwrap();
    let job = s.memory.finished.iter().find(|w| w.id == id);
    let picked = job.map(|w| w.picked.clone()).unwrap_or_default();
    if picked.iter().any(|p| !p.exists()) || picked.is_empty() {
        return Err("Some of these files are no longer on this computer.".into());
    }
    Ok(picked)
}
#[tauri::command]
pub fn send_reveal(state: tauri::State<Shared>, id: String) -> Result<()> {
    let s = state.lock().unwrap();
    let folder = s
        .memory
        .finished
        .iter()
        .find(|w| w.id == id)
        .and_then(|w| w.from.clone())
        .ok_or("The folder is not known any more.")?;
    reveal(&folder);
    Ok(())
}
/// SHA-256 of the chosen files, one line each.
#[tauri::command]
pub async fn send_hash(paths: Vec<PathBuf>) -> Result<String> {
    off_thread(move || {
        let mut args = vec!["hash", "--"];
        for path in &paths {
            args.push(path.to_str().ok_or("A file name here is not text.")?);
        }
        run(&args, None, Duration::from_secs(3600))
    })
    .await
}
/// Copies a folder to the device on a schedule, without deleting anything there.
#[tauri::command]
pub async fn send_schedule(host: String, folder: PathBuf, every: String) -> Result<String> {
    off_thread(move || {
        let host = plain(&host)?;
        if !["15m", "1h", "1d"].contains(&every.as_str()) {
            return Err("Choose how often to sync.".into());
        }
        let folder = folder.to_str().ok_or("This folder's name is not text.")?;
        run(
            &["sync", "--push", "--schedule", &every, "--", &host, folder],
            None,
            Duration::from_secs(120),
        )
    })
    .await
}

/// The right-click entry: `installed`, `outdated` or `missing`.
#[tauri::command]
pub async fn menu_status() -> Result<String> {
    off_thread(|| {
        Ok(run(&["menu", "status"], None, Duration::from_secs(30))?
            .trim()
            .into())
    })
    .await
}
#[tauri::command]
pub async fn menu_set(enable: bool) -> Result<String> {
    off_thread(move || {
        let action = if enable { "install" } else { "remove" };
        run(&["menu", action], None, Duration::from_secs(60))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(id: &str, host: &str) -> Waiting {
        Waiting {
            id: id.into(),
            host: host.into(),
            files: 2,
            done: 0,
            missing: 0,
            bytes: 10,
            names: vec!["a.txt".into(), "b.txt".into()],
            from: None,
            reachable: None,
            picked: vec![],
            at: 0,
            renamed: vec![],
        }
    }

    #[test]
    fn a_job_can_be_taken_back_before_it_starts() {
        let mut s = Sends {
            waiting: vec![waiting("a", "laptop")],
            ..Default::default()
        };
        s.grace.insert("a".into(), Instant::now() + UNDO);
        assert_eq!(s.due(Instant::now()), None);
        let rows = jobs(&s);
        assert_eq!(
            (&rows[0]["state"], &rows[0]["left"]),
            (&json!("soon"), &json!(5))
        );
        s.grace.clear();
        assert_eq!(s.due(Instant::now()).as_deref(), Some("a"));
    }

    #[test]
    fn a_job_goes_out_when_its_device_is_back() {
        let seen = |up| Waiting {
            reachable: Some(up),
            ..waiting("a", "laptop")
        };
        let mut s = Sends {
            waiting: vec![waiting("a", "laptop")],
            ..Default::default()
        };
        s.retry_later("a");
        for up in [false, true] {
            assert_eq!(s.due(Instant::now()), None);
            s.back(&[seen(up)]);
            s.waiting = vec![seen(up)];
        }
        assert_eq!(s.due(Instant::now()).as_deref(), Some("a"));
        // It answers but the transfer fails again: wait, do not hammer it.
        s.retry_later("a");
        s.back(&[seen(true)]);
        assert_eq!(s.due(Instant::now()), None);
    }

    #[test]
    fn a_failed_transfer_is_said() {
        let s = Sends {
            waiting: vec![waiting("a", "laptop")],
            ..Default::default()
        };
        let said = s.failed("a", "Disk full").unwrap();
        assert_eq!(said, "Not sent to laptop: a.txt and 1 more. Disk full");
        assert!(s.failed("gone", "").is_none());
    }

    #[test]
    fn a_job_whose_files_are_gone_says_so() {
        let mut job = waiting("a", "laptop");
        (job.done, job.missing) = (1, 1);
        let mut s = Sends::default();
        s.memory
            .held
            .insert("a".into(), "1 file was not sent.".into());
        s.waiting = vec![job];
        assert_eq!(jobs(&s)[0]["state"], "gone");
        s.waiting[0].done = 0;
        assert_eq!(jobs(&s)[0]["state"], "stopped");
    }

    #[test]
    fn what_was_sent_is_kept_for_the_next_run() {
        // As written by a version without a history.
        let mut memory: Memory = serde_json::from_str(r#"{"held":{},"recent":["a"]}"#).unwrap();
        let mut job = waiting("a", "laptop");
        job.picked = vec!["/tmp".into()];
        memory.finished.push_front(job);
        let text = serde_json::to_string(&memory).unwrap();
        let s = Sends {
            memory: serde_json::from_str(&text).unwrap(),
            ..Default::default()
        };
        let row = &jobs(&s)[0];
        assert_eq!(
            (&row["state"], &row["again"]),
            (&json!("done"), &json!(true))
        );
    }

    #[test]
    fn reads_the_files_a_second_launch_names() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let cwd = Path::new("/home/me/Pictures");
        assert_eq!(arguments(args(&["app"]), cwd), None);
        assert_eq!(arguments(args(&["app", "--startup"]), cwd), None);
        assert_eq!(arguments(args(&["app", "--send"]), cwd), Some(vec![]));
        assert_eq!(
            arguments(args(&["app", "--send", "a b.jpg", "/x/--send", "-rf"]), cwd),
            Some(vec![
                cwd.join("a b.jpg"),
                "/x/--send".into(),
                cwd.join("-rf")
            ])
        );
    }

    #[test]
    fn waiting_jobs_start_one_per_device_and_back_off() {
        let mut s = Sends {
            waiting: vec![waiting("a", "laptop"), waiting("b", "phone")],
            ..Default::default()
        };
        assert_eq!(s.due(Instant::now()).as_deref(), Some("a"));
        s.memory.held.insert("a".into(), PAUSED.into());
        assert_eq!(s.due(Instant::now()).as_deref(), Some("b"));
        s.retry_later("b");
        assert_eq!(s.due(Instant::now()), None);
        assert!(s.due(Instant::now() + Duration::from_secs(21)).is_some());
        for _ in 0..40 {
            s.retry_later("b");
        }
        let later = Instant::now() + LONGEST_WAIT + Duration::from_secs(1);
        assert_eq!(s.due(later).as_deref(), Some("b"));
        let rows = jobs(&s);
        assert_eq!(rows[0]["state"], "paused");
        assert_eq!(rows[1]["state"], "away");
        assert_eq!(rows[0]["name"], "a.txt and 1 more");
        s.quitting = true;
        assert_eq!(s.due(later), None);
    }

    #[test]
    fn device_names_cannot_be_options() {
        for bad in ["", "-h", "--push", "a b", "a;b", "a/b"] {
            assert!(plain(bad).is_err(), "{bad}");
        }
        assert_eq!(plain(" laptop:7433 ").unwrap(), "laptop:7433");
    }

    #[test]
    fn speed_is_measured_over_recent_samples() {
        let mut speed = Speed::default();
        assert_eq!(speed.now(), 0);
        let t = Instant::now();
        for i in 0..20u32 {
            speed.add(t + Duration::from_secs(i.into()), u64::from(i) * 1000);
        }
        assert_eq!(speed.now(), 1000);
    }

    #[test]
    fn errors_become_sentences() {
        assert_eq!(
            reason("Not sent: 1\nError: the host is gone\n"),
            "The host is gone"
        );
        assert_eq!(reason(""), "Jalantol could not do this.");
    }
}
