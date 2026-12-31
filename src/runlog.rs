//! How a sync reports when nobody is watching: fewer lines (`--quiet`), a log
//! file instead of the console (`--log`), timestamps, and a time limit.

use anyhow::{Context, Result, bail};
use std::{
    fs::{self, OpenOptions},
    io::{IsTerminal, Read, Seek, SeekFrom},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// Logs are cut back to their newest half once they pass this size.
pub(crate) const LOG_MAX: u64 = 1 << 20;

static QUIET: AtomicBool = AtomicBool::new(false);
static STAMPED: AtomicBool = AtomicBool::new(false);
static LOGGING: AtomicBool = AtomicBool::new(false);
/// The file `--log` sends output to, for trimming while a long run goes on.
static LOG_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
static CLEANUP_LOCK: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Registers a legacy `.jalantol-sync.lock` to remove if `--max-time` exits the process.
pub fn register_cleanup(path: std::path::PathBuf) {
    if let Ok(mut g) = CLEANUP_LOCK.lock() {
        *g = Some(path);
    }
}

pub fn clear_cleanup() {
    if let Ok(mut g) = CLEANUP_LOCK.lock() {
        *g = None;
    }
}

/// The line that ends every run written to a log, read back by
/// `--schedule-status` (Task Scheduler only sees the hidden console's result).
pub const FINISHED: &str = "] Finished: ";

/// True once output goes to a `--log` file.
pub fn logging() -> bool {
    LOGGING.load(Ordering::Relaxed)
}

/// What an exit code means, for the log's last line.
pub fn outcome(code: u8) -> String {
    match code {
        0 => "ok".into(),
        exit::UNREACHABLE => format!("exit code {code} (host unreachable)"),
        exit::UNAUTHORIZED => format!("exit code {code} (access key refused)"),
        exit::TIMED_OUT => format!("exit code {code} (stopped by --max-time)"),
        exit::TOO_MANY_CHANGES => format!("exit code {code} (stopped by --max-change)"),
        exit::NEEDS_ATTENTION => format!("exit code {code} (needs attention)"),
        exit::CONFLICTS => format!("exit code {code} (conflicts to resolve)"),
        exit::BUSY => format!("exit code {code} (another sync was running)"),
        _ => format!("exit code {code} (failed)"),
    }
}

/// Separates a run's outcome from its cause on a `Finished` line.
const BECAUSE: &str = "; because: ";

static REMARK: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Something a run that went well should still say on its last line.
pub fn remark(text: String) {
    if let Ok(mut r) = REMARK.lock() {
        *r = Some(text);
    }
}
pub fn remarked() -> Option<String> {
    REMARK.lock().ok()?.take()
}

/// The `[time] Finished: …` line that ends a logged run, with the first line
/// of the error that ended it, so `--schedule-status` can say what happened.
pub fn finished(code: u8, cause: Option<&str>) -> String {
    let mut line = format!("[{}{FINISHED}{}", now(), outcome(code));
    if let Some(cause) = cause.and_then(|c| c.lines().next()) {
        let cause: String = cause.chars().take(200).collect();
        line.push_str(BECAUSE);
        line.push_str(cause.trim());
    }
    line
}

/// The last `Finished` line of a log: `ok at TIME`, or
/// `exit code 2 (host unreachable) at TIME: CAUSE`.
pub fn last_outcome(log: &Path) -> Option<String> {
    let mut f = fs::File::open(log).ok()?;
    let len = f.metadata().ok()?.len();
    let tail = len.min(64 * 1024);
    if len > tail {
        let _ = f.seek(SeekFrom::Start(len - tail));
    }
    let mut buf = Vec::with_capacity(tail as usize);
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    // A run that found another sync of the folder running did nothing: the
    // outcome is that of the run that did the work.
    let busy = outcome(exit::BUSY);
    let line = text.lines().rev().find(|l| {
        l.split_once(FINISHED)
            .is_some_and(|(_, what)| !what.starts_with(&busy))
    })?;
    let (at, what) = line.trim_start_matches('[').split_once(FINISHED)?;
    Some(match what.split_once(BECAUSE) {
        Some((what, cause)) => format!("{what} at {at}: {cause}"),
        None => format!("{what} at {at}"),
    })
}

/// How long ago the last run that went well ended, as far as the log tells.
pub fn last_ok(log: &Path) -> Option<Duration> {
    let bytes = fs::read(log).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text.lines().rev().find(|l| {
        let end = l.split_once(FINISHED).map(|(_, what)| what);
        end.is_some_and(|what| what.starts_with("ok"))
    })?;
    let (at, _) = line.trim_start_matches('[').split_once(']')?;
    let at = chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M:%S").ok()?;
    (chrono::Local::now().naive_local() - at).to_std().ok()
}

/// Leave out one line per file; summaries, skips, conflicts and errors stay.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}
pub fn quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

/// Prints a line about one file, unless `--quiet`.
macro_rules! item {
    ($($t:tt)*) => {
        if !$crate::runlog::quiet() {
            println!($($t)*);
        }
    };
}
pub(crate) use item;

/// Timestamps on every run when output goes to a log, a pipe or a file.
pub fn set_stamped(on: bool) {
    STAMPED.store(on || !std::io::stderr().is_terminal(), Ordering::Relaxed);
}
pub fn stamped() -> bool {
    STAMPED.load(Ordering::Relaxed)
}
pub fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Sends standard output and error to the end of `path`, after trimming it
/// to its newest half if it grew past 1 MiB.
pub fn redirect(path: &Path) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    trim(path, LOG_MAX)?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("open the log {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        let _ = crate::service::restrict_windows_acl(path);
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::System::Console::{
            STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        // The handle stays open for the life of the process; the standard
        // streams look up their handle on every write.
        let handle = file.into_raw_handle();
        // SAFETY: a valid, owned file handle that is never closed.
        let ok = unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, handle) != 0
                && SetStdHandle(STD_ERROR_HANDLE, handle) != 0
        };
        if !ok {
            bail!("could not write to the log {}", path.display());
        }
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let fd = file.as_raw_fd();
        // SAFETY: duplicates a valid descriptor onto stdout and stderr.
        let ok = unsafe { libc::dup2(fd, 1) >= 0 && libc::dup2(fd, 2) >= 0 };
        if !ok {
            bail!("could not write to the log {}", path.display());
        }
        // If stdout/stderr started closed, `open()` may have assigned fd 1 or 2;
        // dropping `file` would immediately close the redirected stream (never leak fd 0).
        if fd == 1 || fd == 2 {
            std::mem::forget(file);
        }
    }
    LOGGING.store(true, Ordering::Relaxed);
    let _ = LOG_PATH.set(path.to_owned());
    Ok(())
}

/// Keeps the newest half of a log that is larger than `max`, from a line start.
/// Cuts the `--log` file back to its newest half once it passes 1 MiB, for a
/// process that runs for months (a share started by a service). The output
/// handle appends, so writes go on at the new end.
pub fn keep_log_small() {
    if let Some(path) = LOG_PATH.get() {
        let _ = trim(path, LOG_MAX);
    }
}

pub(crate) fn trim(path: &Path, max: u64) -> Result<()> {
    let Ok(mut file) = fs::File::open(path) else {
        return Ok(());
    };
    let len = file.metadata()?.len();
    if len <= max {
        return Ok(());
    }
    file.seek(SeekFrom::Start(len - max / 2))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let start = tail.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
    drop(file);
    fs::write(path, &tail[start..]).with_context(|| format!("trim {}", path.display()))
}

/// A length of time: `90` or `90s`, `30m`, `12h`, `1d`.
pub fn duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let (number, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => text.split_at(i),
        None => (text, "s"),
    };
    let n: u64 = number
        .parse()
        .map_err(|_| format!("{text:?} is not a length of time such as 90s, 30m, 12h or 1d"))?;
    let seconds = match unit {
        "s" => n,
        "m" => n.saturating_mul(60),
        "h" => n.saturating_mul(3600),
        "d" => n.saturating_mul(86_400),
        _ => return Err(format!("unknown unit {unit:?}: use s, m, h or d")),
    };
    if seconds == 0 {
        return Err("use a length of time above zero".into());
    }
    Ok(Duration::from_secs(seconds))
}

/// Exit codes that tell a scheduler what went wrong.
pub mod exit {
    /// The host could not be reached: it may be asleep or restarting.
    pub const UNREACHABLE: u8 = 2;
    /// The host refused the access key: someone has to give the current one.
    pub const UNAUTHORIZED: u8 = 3;
    /// The sync ran past `--max-time` and was stopped.
    pub const TIMED_OUT: u8 = 4;
    /// `--max-change`: the run would have overwritten too many files.
    pub const TOO_MANY_CHANGES: u8 = 5;
    /// `drive status --check`: an upload is held, backups went missing, or
    /// versions failed a check.
    pub const NEEDS_ATTENTION: u8 = 6;
    /// `sync --two-way`: conflicts are left for someone to resolve.
    pub const CONFLICTS: u8 = 7;
    /// Another sync of the same folder was running, so this one did not:
    /// no failure, the other one does the work.
    pub const BUSY: u8 = 8;
}

/// `drive status --check` found something a person has to look at.
#[derive(Debug)]
pub struct NeedsAttention(pub String);
impl std::fmt::Display for NeedsAttention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NeedsAttention {}

static STOPPING: AtomicBool = AtomicBool::new(false);
static LIMIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// True once `--max-time` has passed: transfers finish the file in progress
/// and take no new one.
pub fn stopping() -> bool {
    STOPPING.load(Ordering::Relaxed)
}

/// A run that `--max-time` ended.
#[derive(Debug)]
pub struct TimedOut;
impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stopped after --max-time {} s; the next sync continues where this one stopped",
            LIMIT.load(Ordering::Relaxed)
        )
    }
}
impl std::error::Error for TimedOut {}

/// After `limit`, asks transfers to stop between files, so the run ends with
/// its hash cache and sync state saved. A transfer or listing that is still
/// stuck after a grace period ends the process; downloads keep their `.part`
/// file and continue on the next run.
pub fn limit(limit: Duration) {
    LIMIT.store(limit.as_secs(), Ordering::Relaxed);
    let grace = (limit / 4).clamp(Duration::from_secs(1), Duration::from_secs(60));
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        STOPPING.store(true, Ordering::Relaxed);
        std::thread::sleep(grace);
        let why = format!(
            "stopped after --max-time {} s in the middle of a transfer or listing; a download in progress resumes on the next run",
            limit.as_secs()
        );
        eprintln!("[{}] S{}", now(), &why[1..]);
        if logging() {
            eprintln!("{}", finished(exit::TIMED_OUT, Some(&why)));
        }
        if let Ok(mut g) = CLEANUP_LOCK.lock()
            && let Some(path) = g.take()
        {
            let _ = fs::remove_file(path);
        }
        std::process::exit(i32::from(exit::TIMED_OUT));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_like_people_write_them() {
        assert_eq!(duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("30m"), Ok(Duration::from_secs(1800)));
        assert_eq!(duration("12h"), Ok(Duration::from_secs(43_200)));
        assert_eq!(duration("1d"), Ok(Duration::from_secs(86_400)));
        assert!(duration("0").is_err());
        assert!(duration("1w").is_err());
        assert!(duration("h").is_err());
    }

    #[test]
    fn the_last_outcome_is_read_back_from_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("sync.log");
        assert_eq!(last_outcome(&log), None);
        fs::write(
            &log,
            format!(
                "[2026-12-25 10:00:00{FINISHED}ok\n[2026-12-25 11:00:00] Sync started\nError: x\n[2026-12-25 11:00:03{FINISHED}{}\n",
                outcome(exit::UNREACHABLE)
            ),
        )
        .unwrap();
        assert_eq!(
            last_outcome(&log).as_deref(),
            Some("exit code 2 (host unreachable) at 2026-12-25 11:00:03")
        );
        let mut busy = fs::read_to_string(&log).unwrap();
        busy.push_str(&format!(
            "[2026-12-25 11:05:00{FINISHED}{}\n",
            outcome(exit::BUSY)
        ));
        fs::write(&log, busy).unwrap();
        assert_eq!(
            last_outcome(&log).as_deref(),
            Some("exit code 2 (host unreachable) at 2026-12-25 11:00:03"),
            "a run that found another one running says nothing about the folder"
        );
        let line = finished(
            exit::UNREACHABLE,
            Some("nothing is listening at 100.64.0.10:7433\nmore"),
        );
        assert!(line.ends_with("] Finished: exit code 2 (host unreachable); because: nothing is listening at 100.64.0.10:7433"), "{line}");
        fs::write(&log, format!("{line}\n")).unwrap();
        let read = last_outcome(&log).unwrap();
        assert!(
            read.starts_with("exit code 2 (host unreachable) at 20"),
            "{read}"
        );
        assert!(
            read.ends_with(": nothing is listening at 100.64.0.10:7433"),
            "{read}"
        );
    }

    #[test]
    fn long_logs_keep_their_newest_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("sync.log");
        let lines: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
        fs::write(&log, &lines).unwrap();
        trim(&log, 4096).unwrap();
        assert_eq!(fs::read(&log).unwrap(), lines.as_bytes(), "small logs stay");
        trim(&log, 1000).unwrap();
        let kept = fs::read_to_string(&log).unwrap();
        assert!(kept.len() <= 500, "{}", kept.len());
        assert!(kept.starts_with("line "), "starts at a line: {kept:?}");
        assert!(kept.ends_with("line 199\n"));
    }

    #[test]
    fn a_log_trimmed_while_written_goes_on_at_its_end() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("share.log");
        // As the redirected output of a running share holds it.
        let mut out = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        for i in 0..200 {
            writeln!(out, "line {i:03}").unwrap();
        }
        trim(&log, 1000).unwrap();
        writeln!(out, "after the trim").unwrap();
        let kept = fs::read_to_string(&log).unwrap();
        assert!(kept.len() < 600, "{}", kept.len());
        assert!(kept.ends_with("line 199\nafter the trim\n"), "{kept:?}");
        assert!(!kept.contains('\0'), "no gap where the old content was");
    }
}
