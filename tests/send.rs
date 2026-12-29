//! Sending files and folders: names, secrets, photo cleaning, and jobs that
//! survive being stopped or a device that is away.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};

const BIN: &str = env!("CARGO_BIN_EXE_jalantol");
const KEY: &str = "1234567890abcdef1234567890abcdef";

struct Bench {
    host: Option<Child>,
    port: u16,
    dir: TempDir,
}
impl Drop for Bench {
    fn drop(&mut self) {
        self.stop();
    }
}
impl Bench {
    fn new(flags: &[&str]) -> Self {
        let dir = tempdir().unwrap();
        for name in ["inbox", "mine"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut bench = Self {
            host: None,
            port: 0,
            dir,
        };
        bench.start(flags);
        bench
    }
    /// Starts the receiving share, on the same port as before if it ran.
    fn start(&mut self, flags: &[&str]) {
        let mut child = self
            .command(&["serve", "--port", &self.port.to_string()])
            .args(flags)
            .arg(self.inbox())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.starts_with("Press Ctrl") {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "the share ended");
            if let Some(url) = line.strip_prefix("Open: http://127.0.0.1:") {
                self.port = url.trim().trim_end_matches('/').parse().unwrap();
            }
        }
        // Keep the pipe open: received files are announced on it.
        std::thread::spawn(move || for _ in out.lines() {});
        self.host = Some(child);
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.host.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .env("JALANTOL_TOKEN", KEY)
            .env("JALANTOL_STATE_DIR", self.dir.path().join("state"))
            .env("JALANTOL_CACHE_DIR", self.dir.path().join("cache"))
            .args(args);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
    fn refused(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    }
    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
    fn inbox(&self) -> PathBuf {
        self.dir.path().join("inbox")
    }
    fn mine(&self, name: &str, data: &[u8]) -> String {
        let path = self.dir.path().join("mine").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path.to_str().unwrap().to_owned()
    }
    fn got(&self, name: &str) -> Vec<u8> {
        fs::read(self.inbox().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }
}

fn noise(len: usize) -> Vec<u8> {
    let mut x = 88_172_645_463_325_252u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}
fn count(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

#[test]
fn a_folder_and_files_arrive_whole() {
    let b = Bench::new(&["--write"]);
    let big = noise(9 << 20);
    b.mine("trip/clip.bin", &big);
    b.mine("trip/middle.bin", &big[..1 << 20]);
    b.mine("trip/empty", b"");
    for i in 0..300 {
        b.mine(&format!("trip/day {}/n{i}.txt", i % 3), &[i as u8; 40]);
    }
    let folder = b.dir.path().join("mine/trip");
    for empty in ["later", "a/b"] {
        fs::create_dir_all(folder.join(empty)).unwrap();
    }
    let one = b.mine("one.txt", b"1");
    let host = b.host();
    b.ok(&["send", &host, folder.to_str().unwrap(), "--add", &one]);
    assert_eq!(b.got("trip/clip.bin"), big);
    assert_eq!(b.got("trip/middle.bin"), &big[..1 << 20]);
    assert_eq!(b.got("trip/day 2/n299.txt"), [43; 40]);
    assert_eq!(
        (b.got("trip/empty"), b.got("one.txt")),
        (vec![], vec![b'1'])
    );
    assert_eq!(count(&b.inbox().join("trip/day 0")), 100);
    for empty in ["trip/later", "trip/a/b"] {
        assert!(b.inbox().join(empty).is_dir(), "{empty}");
    }

    // A taken name is refused, unless both are to be kept.
    let two = b.mine("other/one.txt", b"2");
    let error = b.refused(&["send", &host, &two]);
    assert!(error.contains("already exists"), "{error}");
    let said = b.ok(&["send", &host, &two, "--keep-both"]);
    assert!(
        said.contains("Sent one.txt  (saved as one (2).txt)"),
        "{said}"
    );
    assert_eq!(b.got("one.txt"), b"1");
    assert_eq!(b.got("one (2).txt"), b"2");
    b.ok(&["send", &host, &two, "in/renamed.txt"]);
    assert_eq!(b.got("in/renamed.txt"), b"2");
}

#[test]
fn secrets_are_not_sent_by_accident() {
    let b = Bench::new(&["--inbox"]);
    let host = b.host();
    b.mine("project/readme.txt", b"hello");
    b.mine("project/id_ed25519", b"x");
    let folder = b.dir.path().join("mine/project");
    let folder = folder.to_str().unwrap();
    let error = b.refused(&["send", &host, folder]);
    assert!(
        error.contains("project/id_ed25519  (SSH private key)"),
        "{error}"
    );
    assert_eq!(count(&b.inbox()), 0, "nothing was sent");
    b.ok(&["send", &host, folder, "--allow-secrets"]);
    assert_eq!(b.got("project/readme.txt"), b"hello");
}

#[test]
fn photos_can_leave_their_location_behind() {
    let b = Bench::new(&["--inbox"]);
    let host = b.host();
    let mut photo = b"\xff\xd8\xff\xe1\x00\x10Exif\0\0GPS-HERE".to_vec();
    photo.extend(b"\xff\xda\x00\x02pixels\xff\xd9");
    let path = b.mine("photo.jpg", &photo);
    b.ok(&["send", &host, &path, "--strip-location"]);
    assert_eq!(
        b.got("photo.jpg"),
        b"\xff\xd8\xff\xda\x00\x02pixels\xff\xd9"
    );
    assert_eq!(fs::read(&path).unwrap(), photo, "the original stays");
    // A format it cannot clean is refused, not passed off as clean.
    let heic = b.mine("photo.heic", b"GPS-HERE");
    let error = b.refused(&["send", &host, &heic, "--strip-location"]);
    assert!(error.contains("photo.heic"), "{error}");
    // So is a photo that is not what its name says.
    let odd = b.mine("odd.jpg", b"GPS-HERE");
    b.refused(&["send", &host, &odd, "--strip-location"]);
    assert_eq!(count(&b.inbox()), 1);
}

#[test]
fn files_for_a_device_that_is_away_wait_in_the_outbox() {
    let mut b = Bench::new(&["--inbox"]);
    b.stop();
    let host = b.host();
    let path = b.mine("late.txt", b"later");
    b.refused(&["send", &host, &path]);
    let said = b.ok(&["send", &host, &path, "--later"]);
    assert!(said.contains("Kept in the outbox"), "{said}");
    let error = b.refused(&["outbox", "run"]);
    assert!(error.contains("still waits"), "{error}");
    b.start(&["--inbox"]);
    b.ok(&["outbox", "run"]);
    assert_eq!(b.got("late.txt"), b"later");
    assert!(b.ok(&["outbox", "list"]).contains("empty"));

    // A file that is gone meanwhile is named, and the job can be removed.
    b.stop();
    let path = b.mine("gone.txt", b"x");
    b.ok(&["send", &host, &path, "--later"]);
    fs::remove_file(&path).unwrap();
    let list = b.ok(&["outbox", "list"]);
    assert!(
        list.contains("1 file is no longer on this computer"),
        "{list}"
    );
    let jobs: serde_json::Value =
        serde_json::from_str(&b.ok(&["outbox", "list", "--json"])).unwrap();
    assert_eq!(jobs[0]["missing"], 1);
    assert!(jobs[0]["picked"][0].as_str().unwrap().ends_with("gone.txt"));
    let error = b.refused(&["outbox", "run"]);
    assert!(error.contains("no longer on this computer"), "{error}");
    b.ok(&["outbox", "remove", jobs[0]["id"].as_str().unwrap()]);
    assert!(b.ok(&["outbox", "list"]).contains("empty"));
}

#[test]
fn a_stopped_transfer_continues_where_it_was() {
    // Slow enough to be stopped halfway.
    let mut b = Bench::new(&["--inbox", "--limit", "60M"]);
    let host = b.host();
    let (small, big) = (b.mine("a.txt", b"small"), noise(300 << 20));
    let large = b.mine("big.bin", &big);
    let list = b.dir.path().join("list");
    fs::write(&list, format!("{small}\0{large}\0")).unwrap();
    let list = list.to_str().unwrap();
    let id = b.ok(&["outbox", "add", &host, "--paths-from", list, "--keep-both"]);
    let id = id.trim();
    let part = |b: &Bench| -> u64 {
        fs::read_dir(b.inbox())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            // Not the entry's own size: Windows updates that one late.
            .filter_map(|e| Some(fs::metadata(e.path()).ok()?.len()))
            .sum()
    };
    // Stopped as the desktop app pauses it, once part of the file arrived.
    let mut child = b
        .command(&["outbox", "run", id, "--json"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while part(&b) < 20 << 20 {
        assert!(start.elapsed() < Duration::from_secs(30), "no part file");
        assert!(child.try_wait().unwrap().is_none(), "finished too soon");
    }
    child.kill().unwrap();
    child.wait().unwrap();
    // Also across a restart of the receiving side.
    b.stop();
    let kept = part(&b);
    let there: Vec<_> = fs::read_dir(b.inbox()).unwrap().flatten().collect();
    assert!(kept > 0 && kept < 300 << 20, "{kept} bytes, {there:?}");
    let listed = b.ok(&["outbox", "list"]);
    assert!(listed.contains("1 of 2 files sent"), "{listed}");
    b.start(&["--inbox"]);
    let said = b.ok(&["outbox", "run", id]);
    assert!(said.contains("RESUME  big.bin"), "{said}");
    assert!(b.got("big.bin") == big);
    assert_eq!(count(&b.inbox()), 2, "nothing arrived twice");
}

/// Waits until `dir` holds a part file of at least `size` bytes.
fn wait_for_part(dir: &Path, size: u64, child: &mut Child) {
    let start = Instant::now();
    loop {
        let there = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .filter_map(|e| Some(fs::metadata(e.path()).ok()?.len()))
            .sum::<u64>();
        if there >= size {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "no part file");
        assert!(child.try_wait().unwrap().is_none(), "finished too soon");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Nobody has to start a transfer again because the other side restarted.
#[test]
fn transfers_go_on_when_the_share_comes_back() {
    let mut b = Bench::new(&["--write", "--limit", "20M"]);
    let data = noise(40 << 20);
    let large = b.mine("big.bin", &data);
    let away = Duration::from_millis(1500);

    let mut child = b.command(&["send", &b.host(), &large]).spawn().unwrap();
    wait_for_part(&b.inbox(), 4 << 20, &mut child);
    b.stop();
    std::thread::sleep(away);
    b.start(&["--write", "--limit", "20M"]);
    assert!(child.wait().unwrap().success());
    assert!(b.got("big.bin") == data);

    let back = b.dir.path().join("back");
    fs::create_dir(&back).unwrap();
    let mut get = b.command(&["get", &b.host(), "big.bin"]);
    let mut child = get.current_dir(&back).spawn().unwrap();
    wait_for_part(&back, 4 << 20, &mut child);
    b.stop();
    std::thread::sleep(away);
    b.start(&["--write"]);
    assert!(child.wait().unwrap().success());
    assert!(fs::read(back.join("big.bin")).unwrap() == data);
    assert_eq!(count(&back), 1, "no part file is left");
}

#[test]
fn a_transfer_gives_up_on_a_share_that_stays_away() {
    let mut b = Bench::new(&["--write", "--limit", "10M"]);
    let large = b.mine("big.bin", &noise(40 << 20));
    let mut send = b.command(&["send", &b.host(), &large]);
    let send = send.env("JALANTOL_PATIENCE", "2").stderr(Stdio::piped());
    let mut child = send.spawn().unwrap();
    wait_for_part(&b.inbox(), 1 << 20, &mut child);
    b.stop();
    let since = Instant::now();
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(since.elapsed() < Duration::from_secs(25), "{said}");
    assert!(said.contains("Connection lost"), "{said}");
    // The address of an upload holds its path and a token.
    assert!(!said.contains("stream="), "{said}");
    // One that never answered is not waited for.
    let since = Instant::now();
    b.refused(&["ls", &b.host()]);
    assert!(since.elapsed() < Duration::from_secs(10));
}

#[test]
fn get_takes_folders_and_says_why_it_cannot() {
    let b = Bench::new(&["--write"]);
    for (name, text) in [
        ("trip/day 1/a.txt", "a"),
        ("trip/b.txt", "b"),
        ("c.txt", "c"),
    ] {
        let at = b.inbox().join(name);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, text).unwrap();
    }
    let here = b.dir.path().join("here");
    fs::create_dir(&here).unwrap();
    let get = |args: &[&str]| {
        let mut command = b.command(&["get", &b.host()]);
        let out = command.args(args).current_dir(&here).output().unwrap();
        let said = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(said).unwrap())
    };
    let read = |name: &str| fs::read_to_string(here.join(name)).unwrap();
    let (ok, said) = get(&["trip"]);
    assert!(ok, "{said}");
    assert_eq!(
        (read("trip/day 1/a.txt"), read("trip/b.txt")),
        ("a".into(), "b".into())
    );
    assert!(!here.join("c.txt").exists());
    // Again: what is missing comes, a changed file stays unless asked.
    fs::remove_file(here.join("trip/b.txt")).unwrap();
    fs::write(here.join("trip/day 1/a.txt"), "mine").unwrap();
    let (ok, said) = get(&["trip"]);
    assert!(ok, "{said}");
    assert_eq!(
        (read("trip/day 1/a.txt"), read("trip/b.txt")),
        ("mine".into(), "b".into())
    );
    let (ok, said) = get(&["trip", "--replace"]);
    assert!(ok, "{said}");
    assert_eq!(read("trip/day 1/a.txt"), "a");
    let (ok, said) = get(&["trip/day 1", "other"]);
    assert!(ok, "{said}");
    assert_eq!(read("other/a.txt"), "a");
    assert_eq!(count(&here), 2);

    let (ok, said) = get(&["nothing"]);
    assert!(
        !ok && said.contains("no file or folder named nothing"),
        "{said}"
    );
    let (ok, said) = get(&["trip", "-"]);
    assert!(!ok && said.contains("is a folder"), "{said}");
    // Another file is not overwritten.
    let (ok, said) = get(&["c.txt", "trip/b.txt"]);
    assert!(!ok && said.contains("already exists"), "{said}");
}

/// The desktop's progress bar and time left come from these numbers.
#[test]
fn one_large_file_reports_its_progress() {
    let b = Bench::new(&["--drop-only", "--limit", "8M"]);
    let large = b.mine("big.bin", &noise(24 << 20));
    let id = b.ok(&["outbox", "add", &b.host(), &large]);
    let said = b.ok(&["outbox", "run", id.trim(), "--json"]);
    let done: Vec<u64> = said
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|e| e["event"] == "progress")
        .map(|e| e["done"].as_u64().unwrap())
        .collect();
    let size = 24 << 20;
    assert!(done.iter().any(|d| (1..size).contains(d)), "{done:?}");
    assert!(
        done.is_sorted() && done.iter().all(|d| *d <= size),
        "{done:?}"
    );
}

#[test]
fn large_files_travel_together() {
    let b = Bench::new(&["--drop-only", "--limit", "8M"]);
    let files: Vec<String> = (0..4)
        .map(|i| b.mine(&format!("{i}.bin"), &noise(5 << 20)))
        .collect();
    let list = b.dir.path().join("list");
    fs::write(&list, files.join("\0")).unwrap();
    let mut child = b
        .command(&["send", &b.host(), "--paths-from", list.to_str().unwrap()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut most = 0;
    while child.try_wait().unwrap().is_none() {
        let parts = fs::read_dir(b.inbox()).unwrap().flatten();
        let parts = parts.filter(|e| e.file_name().to_string_lossy().ends_with(".part"));
        most = most.max(parts.count());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(child.wait().unwrap().success());
    assert!((2..=4).contains(&most), "{most} at once");
    assert_eq!(count(&b.inbox()), 4);
}

#[test]
fn a_file_that_changes_while_it_is_sent_is_not_kept() {
    let b = Bench::new(&["--inbox"]);
    let path = b.mine("growing.bin", &noise(400 << 20));
    let mut child = b
        .command(&["send", &b.host(), &path])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while count(&b.inbox()) == 0 && start.elapsed() < Duration::from_secs(20) {
        std::thread::yield_now();
    }
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"more").unwrap();
    drop(file);
    let status = child.wait().unwrap();
    // The first try is refused; a retry sends the file as it is now.
    if status.success() {
        assert!(b.got("growing.bin").ends_with(b"more"));
    } else {
        assert!(!b.inbox().join("growing.bin").exists());
    }
}
