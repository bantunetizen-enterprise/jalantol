//! Syncing soon after a change instead of only at the next interval: changes
//! in the local folder come from the system, changes in the share from its
//! event stream. `sync --watch` does it for one folder; `schedules --watch`
//! does it for the scheduled syncs, and tells when one needs attention.

use crate::{client::Peer, runlog, schedule};
use anyhow::{Result, ensure};
use notify::Watcher as _;
use std::{
    collections::HashMap,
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

/// Tells about changes in one folder and in the share it syncs with.
pub struct Changes {
    heard: Receiver<()>,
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

impl Changes {
    /// Watches `folder` when it is sent from, and the share when it is read.
    pub fn new(host: &str, folder: &Path, push: bool, pull: bool) -> Self {
        let (tell, heard) = channel();
        let over = Arc::new(AtomicBool::new(false));
        let local = push.then(|| local(folder, tell.clone())).and_then(|w| {
            w.inspect_err(|e| {
                eprintln!("Changes in this folder wait for the next interval: {e:#}");
            })
            .ok()
        });
        if pull {
            let (host, over) = (host.to_owned(), over.clone());
            std::thread::spawn(move || listen(&host, &tell, &over));
        }
        Self {
            heard,
            _local: local,
            over,
        }
    }

    /// Waits for a change and for the folder to be quiet again after it.
    /// False when `limit` passed without one.
    pub fn wait(&self, limit: Duration) -> bool {
        match self.heard.recv_timeout(limit) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => return false,
            Err(RecvTimeoutError::Disconnected) => {
                // Nothing can be watched: the interval alone counts.
                std::thread::sleep(limit);
                return false;
            }
        }
        let began = Instant::now();
        while began.elapsed() < AT_MOST && self.heard.recv_timeout(QUIET).is_ok() {}
        while self.heard.try_recv().is_ok() {}
        true
    }
}

fn local(folder: &Path, tell: Sender<()>) -> Result<notify::RecommendedWatcher> {
    let root = folder.canonicalize()?;
    let mut watcher = notify::recommended_watcher({
        let root = root.clone();
        move |event: notify::Result<notify::Event>| {
            let quiet = event.is_ok_and(|e| {
                e.kind.is_access()
                    || (!e.need_rescan()
                        && !e.paths.is_empty()
                        && e.paths.iter().all(|p| own(&root, p)))
            });
            if !quiet {
                let _ = tell.send(());
            }
        }
    })?;
    watcher.watch(&root, notify::RecursiveMode::Recursive)?;
    Ok(watcher)
}

/// Passes on every change the share tells about, until `over`. A share that
/// was away may have changed meanwhile, so coming back counts as a change.
fn listen(host: &str, tell: &Sender<()>, over: &AtomicBool) {
    let mut wait = 5;
    let mut first = true;
    while !over.load(Ordering::Relaxed) {
        let heard = Peer::new(host.to_owned()).and_then(|peer| {
            peer.changes(|| {
                wait = 5;
                if !std::mem::take(&mut first) {
                    let _ = tell.send(());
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
fn problem(outcome: Option<&str>, ok_since: Option<Duration>) -> String {
    let Some(outcome) = outcome else {
        return String::new();
    };
    let (what, cause) = outcome.split_once(": ").unwrap_or((outcome, ""));
    if what.starts_with("ok") {
        return cause.to_owned();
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

/// Runs one scheduled sync after every change, until `over`.
fn follow(job: &schedule::Scheduled, over: &AtomicBool) {
    let has = |flag: &str| job.args.iter().any(|a| a == flag);
    let push = has("--push") || has("--two-way");
    let changes = Changes::new(&job.host, &job.folder, push, !has("--push"));
    let mut rest = 10;
    while !over.load(Ordering::Relaxed) {
        if !changes.wait(Duration::from_secs(60)) || over.load(Ordering::Relaxed) {
            continue;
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
        // A run that failed is not repeated at once by the next change.
        rest = match ran {
            Ok(status) if status.success() => 10,
            // The share coming back counts as a change, so look again soon.
            Ok(status) if status.code() == Some(i32::from(runlog::exit::UNREACHABLE)) => 30,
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

    #[test]
    fn a_change_is_heard_once_it_is_quiet_and_own_files_are_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("sub"))?;
        let changes = Changes::new("127.0.0.1:1", dir.path(), true, false);
        std::thread::sleep(Duration::from_millis(300));
        while changes.heard.try_recv().is_ok() {}
        std::fs::write(dir.path().join(".jalantol-sync.lock"), "x")?;
        assert!(!changes.wait(Duration::from_millis(700)));
        std::fs::write(dir.path().join("sub").join("a.txt"), "x")?;
        assert!(changes.wait(Duration::from_secs(10)));
        assert!(!changes.wait(Duration::from_millis(300)));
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
    }
}
