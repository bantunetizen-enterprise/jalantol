//! What each kind of key may do on a running share: inbox keys only add files,
//! device keys stop when revoked, links open one file, and an inbox that asks
//! takes nothing its owner did not accept.

use reqwest::blocking::{Client, RequestBuilder, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, channel},
    time::Duration,
};
use tempfile::{TempDir, tempdir};

const BIN: &str = env!("CARGO_BIN_EXE_jalantol");
const KEY: &str = "1234567890abcdef1234567890abcdef";

struct Share {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    url: String,
    state: TempDir,
    root: TempDir,
}
impl Drop for Share {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Share {
    fn start(flags: &[&str]) -> Self {
        let (root, state) = (tempdir().unwrap(), tempdir().unwrap());
        let mut child = Command::new(BIN)
            .env("JALANTOL_TOKEN", KEY)
            .env("JALANTOL_STATE_DIR", state.path())
            .env("JALANTOL_CACHE_DIR", state.path().join("cache"))
            .args(["serve", "--port", "0"])
            .args(flags)
            .arg(root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, lines) = channel();
        let out = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let mut share = Self {
            stdin: child.stdin.take(),
            child,
            lines,
            url: String::new(),
            state,
            root,
        };
        let open = share.wait("Open: ");
        share.url = open.trim_end_matches('/').to_owned();
        share.wait("Press Ctrl");
        share
    }
    /// The rest of the next output line that starts with `start`.
    fn wait(&self, start: &str) -> String {
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("no line starts with {start:?}"));
            if let Some(rest) = line.strip_prefix(start) {
                return rest.to_owned();
            }
        }
    }
    fn say(&mut self, line: &str) {
        writeln!(self.stdin.as_mut().unwrap(), "{line}").unwrap();
    }
    fn get(&self, key: &str, path: &str) -> Response {
        self.send(key, client().get(format!("{}{path}", self.url)))
    }
    fn put(&self, key: &str, query: &str, body: &str) -> Response {
        let url = format!("{}/file?{query}", self.url);
        self.send(key, client().put(url).body(body.to_owned()))
    }
    fn send(&self, key: &str, request: RequestBuilder) -> Response {
        request.bearer_auth(key).send().unwrap()
    }
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.path().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
    /// Runs `jalantol ARGS` against the same state.
    fn cli(&self, args: &[&str]) -> String {
        let out = Command::new(BIN)
            .env("JALANTOL_STATE_DIR", self.state.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
    fn folder(&self) -> &str {
        self.root.path().to_str().unwrap()
    }
    fn add_key(&self, name: &str, args: &[&str]) -> String {
        let folder = self.folder();
        let out = self.cli(&[&["access", "add", folder, name], args].concat());
        let line = out.lines().next().unwrap();
        line.rsplit(' ').next().unwrap().to_owned()
    }
    /// The access log once it holds `count` entries of kind `what`.
    fn log(&self, what: &str, count: usize) -> Vec<Value> {
        for _ in 0..100 {
            let text = self.cli(&["access", "log", self.folder(), "--json"]);
            let all: Vec<Value> = serde_json::from_str(&text).unwrap();
            let found: Vec<Value> = all.into_iter().filter(|e| e["what"] == what).collect();
            if found.len() >= count {
                return found;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the log never held {count} {what:?} entries");
    }
}

fn client() -> Client {
    Client::builder().no_proxy().build().unwrap()
}
fn sha(data: &str) -> String {
    hex::encode(Sha256::digest(data))
}

#[test]
fn an_inbox_key_adds_files_and_nothing_else() {
    let s = Share::start(&["--inbox"]);
    fs::write(s.root.path().join("private.txt"), "secret").unwrap();
    // Asking for a list tells the folder's name, and nothing that is in it.
    for path in ["/list?path=", "/list?tree=true", "/list?recursive=true"] {
        let res = s.get(KEY, path);
        assert_eq!(res.status(), 200, "{path}");
        let list: Value = res.json().unwrap();
        assert_eq!(list["entries"], json!([]), "{path}");
        assert!(!list.to_string().contains("private"), "{list}");
    }
    for path in ["/file?path=private.txt", "/chunks?path=private.txt"] {
        let res = s.get(KEY, path);
        assert_eq!(res.status(), 403, "{path}");
        assert!(!res.text().unwrap().contains("secret"));
    }
    for (path, form) in [
        ("/download", [("key", KEY), ("path", "private.txt")]),
        ("/archive", [("key", KEY), ("paths", "[\"private.txt\"]")]),
    ] {
        let res = client()
            .post(format!("{}{path}", s.url))
            .form(&form)
            .send()
            .unwrap();
        assert_eq!(res.status(), 403, "{path}");
    }
    // Replacing needs the old hash; an inbox refuses even with the right one.
    let replace = format!("path=private.txt&old={}", sha("secret"));
    assert_eq!(s.put(KEY, &replace, "gone").status(), 403);
    let delta = client().post(format!("{}/delta?path=private.txt", s.url));
    assert_eq!(s.send(KEY, delta.body("x")).status(), 403);
    assert_eq!(s.read("private.txt"), "secret");

    // A taken name keeps both, and the sender is not told it was taken.
    let res = s.put(KEY, "path=private.txt", "mine");
    assert_eq!(res.status(), 201);
    assert!(!res.headers().contains_key("x-jalantol-saved"));
    assert_eq!(s.read("private.txt"), "secret");
    assert_eq!(s.read("private (2).txt"), "mine");
    // The same file again is the same file.
    assert_eq!(s.put(KEY, "path=private.txt", "mine").status(), 201);
    assert_eq!(s.names(), ["private (2).txt", "private.txt"]);
    let who: Value = s.get(KEY, "/whoami").json().unwrap();
    assert_eq!(who["role"], "drop");
    let sent = s.log("upload", 2);
    assert_eq!(sent[0]["path"], "private (2).txt");
}

#[test]
fn device_keys_stop_the_moment_they_are_revoked() {
    let s = Share::start(&["--write"]);
    fs::write(s.root.path().join("a.txt"), "a").unwrap();
    let reader = s.add_key("mac", &[]);
    let sender = s.add_key("phone", &["--role", "drop"]);
    let writer = s.add_key("pc", &["--role", "write"]);
    assert_eq!(s.get(&reader, "/file?path=a.txt").text().unwrap(), "a");
    assert_eq!(s.put(&reader, "path=b.txt", "b").status(), 403);
    let list = s.get(&sender, "/list?path=").text().unwrap();
    assert!(!list.contains("a.txt"), "{list}");
    assert_eq!(s.get(&sender, "/file?path=a.txt").status(), 403);
    assert_eq!(s.put(&sender, "path=c.txt", "c").status(), 201);
    let res = s.put(&writer, "path=c.txt&keep=true", "d");
    assert_eq!(res.headers()["x-jalantol-saved"], "c%20%282%29%2Etxt");
    // Without `keep`, a taken name is still refused.
    assert_eq!(s.put(&writer, "path=c.txt", "d").status(), 409);

    let list = s.cli(&["access", "list", s.folder()]);
    assert!(list.contains("mac  read only"), "{list}");
    assert!(!list.contains(&reader));
    s.cli(&["access", "revoke", s.folder(), "mac"]);
    assert_eq!(s.get(&reader, "/file?path=a.txt").status(), 401);
    assert_eq!(s.get(&writer, "/file?path=a.txt").text().unwrap(), "a");
    assert_eq!(s.log("download", 2)[0]["key"], "mac");
}

#[test]
fn keys_cannot_write_to_a_read_only_share() {
    let s = Share::start(&[]);
    for (name, role) in [("a", "write"), ("b", "drop")] {
        let key = s.add_key(name, &["--role", role]);
        assert_eq!(s.put(&key, "path=x", "x").status(), 403, "{role}");
    }
    assert!(s.names().is_empty());
}

#[test]
fn a_link_opens_one_file_once() {
    let s = Share::start(&["--write"]);
    fs::write(s.root.path().join("a b.txt"), "linked").unwrap();
    fs::write(s.root.path().join("other.txt"), "other").unwrap();
    let url = s.cli(&["link", s.folder(), "a b.txt", "--once"]);
    let (at, key) = url.trim().split_once("/#k=").unwrap();
    assert_eq!(at, s.url);
    let who: Value = s.get(key, "/whoami").json().unwrap();
    assert_eq!(
        (&who["path"], &who["size"], &who["once"]),
        (&json!("a b.txt"), &json!(6), &json!(true))
    );
    assert_eq!(s.get(key, "/file?path=other.txt").status(), 403);
    assert_eq!(s.get(key, "/list?path=").status(), 403);
    assert_eq!(s.put(key, "path=new", "x").status(), 403);
    // Looking does not use it up.
    let head = client().head(format!("{}/file?path=a%20b.txt", s.url));
    assert_eq!(s.send(key, head).status(), 403);
    let fetch = || {
        client()
            .post(format!("{}/download", s.url))
            .form(&[("key", key), ("path", "a b.txt")])
            .send()
            .unwrap()
    };
    assert_eq!(fetch().text().unwrap(), "linked");
    s.log("download", 1);
    for _ in 0..100 {
        if fetch().status() == 401 {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the link still works after its download");
}

#[test]
fn an_inbox_that_asks_takes_only_what_was_accepted() {
    let mut s = Share::start(&["--inbox", "--ask", "--desktop-child"]);
    assert_eq!(s.put(KEY, "path=a.txt", "hello").status(), 428);
    let offer = |s: &Share, files: u64, bytes: u64| -> Value {
        let body = json!({"files": files, "bytes": bytes, "names": ["a\nb.txt"]});
        let request = client().post(format!("{}/offer", s.url)).json(&body);
        s.send(KEY, request).json().unwrap()
    };
    let made = offer(&s, 1, 5);
    assert_eq!(made["state"], "waiting");
    let shown: Value = serde_json::from_str(&s.wait("Offer: ")).unwrap();
    assert_eq!(shown["id"], made["id"]);
    assert_eq!(shown["from"], "this computer");
    assert_eq!(shown["names"][0], "ab.txt", "no control characters");
    let id = made["id"].as_str().unwrap().to_owned();
    assert_eq!(
        s.put(KEY, &format!("path=a.txt&offer={id}"), "hello")
            .status(),
        428
    );
    s.say(&format!("accept {id}"));
    let state: Value = s.get(KEY, &format!("/offer?offer={id}")).json().unwrap();
    assert_eq!(state["state"], "accepted");
    let put = |s: &Share, name: &str, body: &str| {
        s.put(KEY, &format!("path={name}&offer={id}"), body)
            .status()
    };
    assert_eq!(put(&s, "a.txt", "too long"), 428);
    assert_eq!(put(&s, "a.txt", "hello"), 201);
    assert_eq!(put(&s, "b.txt", ""), 428, "one file was accepted");
    let got: Value = serde_json::from_str(&s.wait("Received: ")).unwrap();
    assert_eq!(got["path"], "a.txt");

    let no = offer(&s, 1, 5)["id"].as_str().unwrap().to_owned();
    s.say(&format!("decline {no}"));
    let state: Value = s.get(KEY, &format!("/offer?offer={no}")).json().unwrap();
    assert_eq!(state["state"], "declined");

    // "Always" remembers the device, until it is revoked.
    let yes = offer(&s, 1, 5)["id"].as_str().unwrap().to_owned();
    s.say(&format!("always {yes}"));
    s.get(KEY, &format!("/offer?offer={yes}"));
    assert_eq!(s.put(KEY, "path=c.txt", "c").status(), 201);
    assert_eq!(offer(&s, 9, 9)["state"], "accepted");
    s.cli(&["access", "revoke", s.folder(), "this computer"]);
    assert_eq!(s.put(KEY, "path=d.txt", "d").status(), 428);
}

#[test]
fn streamed_uploads_are_checked_against_the_checksum_that_ends_them() {
    let s = Share::start(&["--write"]);
    let text = "streamed bytes";
    let good = format!("{text}{}", sha(text));
    assert_eq!(s.put(KEY, "path=a&stream=t1", &good).status(), 201);
    assert_eq!(s.read("a"), text);
    let bad = format!("{text}{}", "0".repeat(64));
    assert_eq!(s.put(KEY, "path=b&stream=t2", &bad).status(), 422);
    assert_eq!(s.put(KEY, "path=b&stream=t2", "short").status(), 400);
    // Resumed: the first half is already there, from a connection that broke.
    let addr = &s.url[7..];
    let mut socket = std::net::TcpStream::connect(addr).unwrap();
    write!(
        socket,
        "PUT /file?path=c&stream=t3&offset=0&size=14 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {KEY}\r\nContent-Length: 78\r\n\r\nstreamed"
    )
    .unwrap();
    drop(socket);
    let have = |token: &str| -> u64 {
        let at: Value = s
            .get(KEY, &format!("/resume?path=c&stream={token}"))
            .json()
            .unwrap();
        at["offset"].as_u64().unwrap()
    };
    for _ in 0..100 {
        if have("t3") == 8 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!((have("t3"), have("other")), (8, 0));
    let rest = format!(" bytes{}", sha(text));
    let query = "path=c&stream=t3&offset=8&size=14";
    assert_eq!(s.put(KEY, query, &rest).status(), 201);
    assert_eq!(s.read("c"), text);
    // A wrong checksum also clears the part, so a retry starts clean.
    let query = "path=c2&stream=t4&offset=0&size=14";
    assert_eq!(s.put(KEY, query, &bad).status(), 422);
    assert_eq!(s.names(), ["a", "c"]);
}

#[test]
fn a_batch_reports_each_file_on_its_own() {
    let s = Share::start(&["--write"]);
    fs::write(s.root.path().join("taken"), "old").unwrap();
    let body = |files: &[(&str, &str, &str)]| {
        let mut out = vec![];
        for (path, data, hash) in files {
            let head = json!({"path": path, "size": data.len(), "hash": hash}).to_string();
            out.extend((head.len() as u32).to_be_bytes());
            out.extend(head.as_bytes());
            out.extend(data.as_bytes());
        }
        out
    };
    let mut files = vec![
        ("dir/a", "aa", sha("aa")),
        ("taken", "new", sha("new")),
        ("bad", "x", sha("y")),
        ("../out", "x", sha("x")),
        ("empty", "", sha("")),
    ];
    let send = |files: &[(&str, &str, String)], query: &str| -> Vec<Value> {
        let files: Vec<_> = files.iter().map(|(p, d, h)| (*p, *d, h.as_str())).collect();
        let request = client().post(format!("{}/batch{query}", s.url));
        s.send(KEY, request.body(body(&files))).json().unwrap()
    };
    let codes = |out: Vec<Value>| -> Vec<u64> {
        out.iter().map(|o| o["status"].as_u64().unwrap()).collect()
    };
    assert_eq!(codes(send(&files, "")), [0, 409, 422, 400, 0]);
    assert_eq!(
        (s.read("dir/a"), s.read("empty"), s.read("taken")),
        ("aa".into(), String::new(), "old".into())
    );
    files.truncate(2);
    assert_eq!(codes(send(&files, "?keep=true")), [0, 0]);
    assert_eq!(s.read("taken (2)"), "new");
    assert_eq!(s.names(), ["dir", "empty", "taken", "taken (2)"]);
}

#[test]
fn repeated_wrong_keys_are_reported() {
    let s = Share::start(&["--desktop-child"]);
    for _ in 0..12 {
        assert_eq!(s.get("wrong", "/list?path=").status(), 401);
    }
    assert!(s.wait("Alert: ").contains("wrong access keys"));
    assert_eq!(s.log("refused", 1).len(), 1);
}

#[test]
fn a_home_folder_cannot_be_an_inbox() {
    let home = dirs::home_dir().unwrap();
    let out = Command::new(BIN)
        .args(["serve", "--inbox", "--port", "0"])
        .arg(Path::new(&home))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("made for received files"));
}

/// A guest link and a preview address work without a key, so neither may
/// outlive the device key behind it.
#[test]
fn a_device_key_leaves_nothing_behind() {
    let s = Share::start(&["--write"]);
    fs::write(s.root.path().join("a.txt"), "inside").unwrap();
    let writer = s.add_key("pc", &["--role", "write"]);
    let reader = s.add_key("mac", &[]);
    let sender = s.add_key("phone", &["--role", "drop"]);
    let ask = |key: &str, path: &str| {
        let body = json!({"path": "a.txt"}).to_string();
        let post = client().post(format!("{}{path}", s.url)).body(body);
        s.send(key, post.header("content-type", "application/json"))
    };
    for key in [&writer, &reader, &sender] {
        assert_eq!(ask(key, "/guest-link").status(), 403);
        assert_eq!(s.get(key, "/guest-links").status(), 403);
        let end = client().delete(format!("{}/guest-link/{}", s.url, "ab".repeat(24)));
        assert_eq!(s.send(key, end).status(), 403);
    }
    let link: Value = ask(KEY, "/guest-link").json().unwrap();
    assert!(link.to_string().contains("/g/"), "{link}");

    assert_eq!(ask(&sender, "/media-ticket").status(), 403);
    let ticket: Value = ask(&reader, "/media-ticket").json().unwrap();
    let ticket = ticket["ticket"].as_str().unwrap();
    let view = || client().get(format!("{}/stream/{ticket}", s.url)).send();
    assert_eq!(view().unwrap().text().unwrap(), "inside");
    assert_eq!(s.log("preview", 1)[0]["key"], "mac");
    s.cli(&["access", "revoke", s.folder(), "mac"]);
    assert_eq!(view().unwrap().status(), 401);

    // Deleting needs a key that may change files.
    let sum = sha("inside");
    let gone = || client().delete(format!("{}/file?path=a.txt&old={sum}", s.url));
    assert_eq!(s.send(&sender, gone()).status(), 403);
    assert_eq!(s.read("a.txt"), "inside");
    assert_eq!(s.send(&writer, gone()).status(), 204);
}

#[test]
fn a_send_only_key_hears_of_changes_without_names() {
    let s = Share::start(&["--write"]);
    let hear = |key: &str| {
        let events = s.get(key, "/events");
        assert_eq!(events.status(), 200);
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(events).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        rx
    };
    let next = |rx: &Receiver<String>| loop {
        let line = rx.recv_timeout(Duration::from_secs(20)).expect("an event");
        if line.contains("upload") {
            return line;
        }
    };
    let sender = hear(&s.add_key("phone", &["--role", "drop"]));
    let reader = hear(&s.add_key("mac", &[]));
    assert_eq!(s.put(KEY, "path=private.txt", "x").status(), 201);
    let (blind, seen) = (next(&sender), next(&reader));
    assert!(!blind.contains("private"), "{blind}");
    assert!(seen.contains("private.txt"), "{seen}");
}

fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1d_u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}
/// The bytes `from..=to` of a file.
fn part(s: &Share, key: &str, name: &str, from: usize, to: usize) -> Response {
    let request = client()
        .get(format!("{}/file?path={name}", s.url))
        .header("range", format!("bytes={from}-{to}"));
    s.send(key, request)
}
/// Four whole downloads at the same time: how many got the whole file.
fn four_at_once(s: &Share, key: &str, size: usize) -> usize {
    let gate = std::sync::Barrier::new(4);
    let url = format!("{}/file?path=big.bin", s.url);
    std::thread::scope(|scope| {
        let all: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    let res = client().get(&url).bearer_auth(key).send().unwrap();
                    let good = res.status() == 200;
                    good && res.bytes().is_ok_and(|b| b.len() == size)
                })
            })
            .collect();
        all.into_iter()
            .map(|t| t.join().unwrap())
            .filter(|g| *g)
            .count()
    })
}

#[test]
fn a_one_time_link_gives_one_copy_however_it_is_asked() {
    let s = Share::start(&["--limit", "8M"]);
    let size = 4 << 20;
    fs::write(s.root.path().join("big.bin"), noise(size)).unwrap();
    let link = |args: &[&str]| {
        let url = s.cli(&[&["link", s.folder(), "big.bin"], args].concat());
        url.trim().split_once("/#k=").unwrap().1.to_owned()
    };
    let key = link(&["--once"]);
    assert_eq!(four_at_once(&s, &key, size), 1);
    // The client can have the last byte before the link is marked as used.
    s.log("download", 1);
    assert_eq!(s.get(&key, "/file?path=big.bin").status(), 401);

    // All but the last byte is a copy too.
    let key = link(&["--once"]);
    let most = part(&s, &key, "big.bin", 0, size - 2);
    assert_eq!(most.bytes().unwrap().len(), size - 1);
    s.log("download", 2);
    assert_eq!(s.get(&key, "/file?path=big.bin").status(), 401);

    // A download that stops halfway goes on where it was.
    let key = link(&["--once"]);
    let half = part(&s, &key, "big.bin", 0, size / 2 - 1);
    assert_eq!(half.bytes().unwrap().len(), size / 2);
    let noted = s.log("part", 1);
    assert_eq!(noted[0]["bytes"], json!(size / 2));
    #[cfg(target_os = "linux")]
    {
        let other = Client::builder()
            .no_proxy()
            .local_address(std::net::IpAddr::from([127, 0, 0, 2]))
            .build()
            .unwrap();
        let request = other.get(format!("{}/file?path=big.bin", s.url));
        assert_eq!(s.send(&key, request).status(), 403, "another device");
    }
    let rest = part(&s, &key, "big.bin", size / 2, size - 1);
    assert_eq!(rest.bytes().unwrap().len(), size / 2);
    s.log("download", 3);
    assert_eq!(s.get(&key, "/file?path=big.bin").status(), 401);

    // A limit above one counts down.
    let key = link(&["--downloads", "2"]);
    for left in [2, 1] {
        let who: Value = s.get(&key, "/whoami").json().unwrap();
        assert_eq!(who["left"], json!(left));
        let whole = s.get(&key, "/file?path=big.bin");
        assert_eq!(whole.bytes().unwrap().len(), size);
        s.log("download", 6 - left);
    }
    assert_eq!(s.get(&key, "/file?path=big.bin").status(), 401);
}

#[test]
fn a_share_with_a_download_limit_does_not_exceed_it() {
    let s = Share::start(&["--max-downloads", "1", "--limit", "8M"]);
    let size = 4 << 20;
    fs::write(s.root.path().join("big.bin"), noise(size)).unwrap();
    assert_eq!(four_at_once(&s, KEY, size), 1);

    let mut s = Share::start(&["--max-downloads", "1"]);
    fs::write(s.root.path().join("big.bin"), noise(size)).unwrap();
    // Many files in one answer would each need a place.
    let many = client().post(format!("{}/files", s.url));
    assert_eq!(s.send(KEY, many.json(&["big.bin"])).status(), 409);
    let most = part(&s, KEY, "big.bin", 0, size - 2);
    assert_eq!(most.bytes().unwrap().len(), size - 1);
    for _ in 0..100 {
        if s.child.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the share still runs after its last download");
}

/// The bytes of a preview are the file, so it uses up a download; a player that
/// reads the file in pieces uses up one, not many.
#[test]
fn a_preview_counts_on_a_share_with_a_download_limit() {
    let size = 300_000;
    let ticket = |s: &Share, name: &str| {
        let post = client().post(format!("{}/media-ticket", s.url));
        let made: Value = s
            .send(KEY, post.json(&json!({"path": name})))
            .json()
            .unwrap();
        format!("{}/stream/{}", s.url, made["ticket"].as_str().unwrap())
    };
    let read = |url: &str, range: &str| {
        let got = client().get(url).header("range", range).send().unwrap();
        (got.status().as_u16(), got.bytes().unwrap().len())
    };
    let mut s = Share::start(&["--max-downloads", "2"]);
    for name in ["a.mp4", "b.mp4", "c.mp4"] {
        fs::write(s.root.path().join(name), noise(size)).unwrap();
    }
    let left = |s: &Share| {
        let answer = s.get(KEY, "/list?path=");
        let left = answer.headers()["x-jalantol-downloads"].to_str().unwrap();
        left.to_owned()
    };
    let a = ticket(&s, "a.mp4");
    // The index at the end, then the rest: one viewing.
    assert_eq!(read(&a, "bytes=290000-"), (206, 10_000));
    assert_eq!(left(&s), "2/2");
    assert_eq!(read(&a, "bytes=0-289999"), (206, 290_000));
    s.log("preview", 1);
    // Watching the same again costs nothing more.
    assert_eq!(read(&a, "bytes=0-"), (206, size));
    assert_eq!(left(&s), "1/2");
    assert_eq!(read(&ticket(&s, "b.mp4"), "bytes=0-"), (206, size));
    for _ in 0..200 {
        if s.child.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the share still runs after its last download");
}

/// The desktop app turns this line into a notification.
#[test]
fn the_owner_hears_when_a_link_is_used() {
    let s = Share::start(&["--desktop-child"]);
    fs::write(s.root.path().join("a.txt"), "inside").unwrap();
    let url = s.cli(&["link", s.folder(), "a.txt", "--downloads", "2"]);
    let link = url
        .trim()
        .split_once("/#k=")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap();
    // The owner's own key says nothing.
    assert_eq!(s.get(KEY, "/file?path=a.txt").text().unwrap(), "inside");
    assert_eq!(s.get(link, "/file?path=a.txt").text().unwrap(), "inside");
    let used: Value = serde_json::from_str(&s.wait("Link used: ")).unwrap();
    assert_eq!((&used["path"], &used["left"]), (&json!("a.txt"), &json!(1)));
}

#[test]
fn many_small_files_come_in_one_answer() {
    let s = Share::start(&[]);
    fs::write(s.root.path().join("a.txt"), "first").unwrap();
    fs::write(s.root.path().join("empty"), "").unwrap();
    fs::write(s.root.path().join("big.bin"), noise(2 << 20)).unwrap();
    let ask = |key: &str, paths: &[&str]| {
        let request = client().post(format!("{}/files", s.url)).json(paths);
        s.send(key, request)
    };
    let paths = ["a.txt", "../a.txt", "gone", "empty", "big.bin", "a.txt"];
    let raw = ask(KEY, &paths).bytes().unwrap();
    let mut rest = &raw[..];
    let mut got = vec![];
    while !rest.is_empty() {
        let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        let head: Value = serde_json::from_slice(&rest[4..4 + len]).unwrap();
        let size = head["size"].as_u64().unwrap() as usize;
        rest = &rest[4 + len..];
        got.push((
            head["error"] == "",
            String::from_utf8(rest[..size].to_vec()).unwrap(),
        ));
        rest = &rest[size..];
    }
    let good: Vec<_> = got.iter().map(|(ok, text)| (*ok, text.as_str())).collect();
    let no = (false, "");
    assert_eq!(
        good,
        [(true, "first"), no, no, (true, ""), no, (true, "first")]
    );
    assert_eq!(s.log("download", 3).len(), 3);
    assert_eq!(ask(KEY, &[]).status(), 400);
    // Neither a link nor a key that only sends opens other files this way.
    let url = s.cli(&["link", s.folder(), "a.txt"]);
    let link = url.trim().split_once("/#k=").unwrap().1;
    assert_eq!(ask(link, &["empty"]).status(), 403);
    let sender = s.add_key("phone", &["--role", "drop"]);
    assert_eq!(ask(&sender, &["a.txt"]).status(), 403);
}
