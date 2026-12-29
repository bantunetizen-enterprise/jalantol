//! Random and damaged requests against a running share. Whatever arrives, the
//! share answers, stays up, never reads or writes outside its folder and never
//! changes a file without a matching checksum.
//!
//! A few seconds here; CI runs it longer with JALANTOL_FUZZ_SECONDS. A failure
//! prints the seed: set JALANTOL_FUZZ_SEED to repeat it.

use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

const KEY: &str = "1234567890abcdef1234567890abcdef";
const OUTSIDE: &str = "must never leave the folder above the share";
const INSIDE: &str = "the original contents, long enough to copy ranges from";

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// xorshift64*: small, and the same everywhere for the same seed.
struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn pick<'a, T: ?Sized>(&mut self, all: &[&'a T]) -> &'a T {
        all[self.below(all.len())]
    }
}

/// A path built from the pieces that path checks get wrong.
fn path(r: &mut Random) -> String {
    let pieces = [
        "..",
        ".",
        "",
        "a.txt",
        "sub",
        "outside.txt",
        "/",
        "\\",
        "%2e%2e",
        "%2f",
        "%5c",
        "%00",
        "C:",
        "CON",
        "nul.txt",
        "a.txt.",
        "a.txt ",
        "a.txt:stream",
        ".env",
        "~",
        "\u{202e}txt",
        "é",
        "e\u{301}",
        "\u{ff0e}\u{ff0e}",
        "a\nb",
        "new",
        "%",
        "%zz",
        "-rf",
        "$(id)",
    ];
    let mut out = String::new();
    for i in 0..1 + r.below(5) {
        if i > 0 {
            out.push_str(r.pick(&["/", "/", "\\", "//", "%2f"]));
        }
        out.push_str(r.pick(&pieces));
    }
    out
}

/// Percent-encodes what a request line cannot hold; keeps some raw on purpose.
fn line_safe(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'!'..=b'~' if !matches!(b, b'#' | b'&') => (b as char).to_string(),
            b => format!("%{b:02x}"),
        })
        .collect()
}

fn damage(r: &mut Random, body: &mut Vec<u8>) {
    for _ in 0..r.below(4) {
        if body.is_empty() {
            return;
        }
        let at = r.below(body.len());
        match r.below(5) {
            0 => body[at] = r.next() as u8,
            1 => body.truncate(at),
            2 => body.insert(at, r.next() as u8),
            3 => body[at] ^= 1 << r.below(8),
            _ => {
                // Numbers at the edges, where lengths overflow.
                let edge = r.pick(&[
                    "0",
                    "-1",
                    "18446744073709551615",
                    "9223372036854775807",
                    "4294967296",
                    "1e9",
                ]);
                if let Some(start) = body[at..].iter().position(u8::is_ascii_digit) {
                    let start = at + start;
                    let end = body[start..]
                        .iter()
                        .position(|b| !b.is_ascii_digit())
                        .map_or(body.len(), |n| start + n);
                    body.splice(start..end, edge.bytes());
                }
            }
        }
    }
}

fn hash(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}
fn framed(head: &str, data: &[u8]) -> Vec<u8> {
    let mut body = (head.len() as u32).to_be_bytes().to_vec();
    body.extend(head.as_bytes());
    body.extend(data);
    body
}

/// One request: its method, target and body.
fn request(r: &mut Random, original: &str) -> (&'static str, String, Vec<u8>) {
    let name = path(r);
    let p = line_safe(&name);
    let new = "the original changed";
    match r.below(13) {
        0 => ("GET", format!("/file?path={p}"), vec![]),
        1 => ("GET", format!("/list?path={p}&hash=true&tree=true"), vec![]),
        2 => ("GET", format!("/chunks?path={p}"), vec![]),
        3 => {
            let (body, sum) = (b"hello".to_vec(), hash(b"hello"));
            let how = r.pick(&[
                "",
                "&keep=true",
                "&old=00",
                "&offset=3",
                "&offset=18446744073709551615",
            ]);
            (
                "PUT",
                format!("/file?path={p}&hash={sum}&size=5{how}"),
                body,
            )
        }
        4 => {
            let item = format!(
                r#"{{"path":{},"size":5,"hash":"{}"}}"#,
                serde_json::json!(name),
                hash(b"hello")
            );
            let mut body = framed(&item, b"hello");
            damage(r, &mut body);
            ("POST", "/batch".into(), body)
        }
        5 => {
            let target = r.pick(&["/archive", "/download"]);
            let list = line_safe(&serde_json::json!([name]).to_string());
            let mut body = format!("path={p}&paths={list}&key={KEY}").into_bytes();
            damage(r, &mut body);
            ("POST", target.into(), body)
        }
        6 => (
            "GET",
            format!("/resume?path={p}&stream={}", "ab".repeat(16)),
            vec![],
        ),
        8 => (
            "DELETE",
            format!("/file?path={p}&old={}", "00".repeat(32)),
            vec![],
        ),
        9 => {
            let target = r.pick(&["/guest-link", "/media-ticket", "/files"]);
            let body = if target == "/files" {
                serde_json::json!([name, "a.txt", name]).to_string()
            } else {
                serde_json::json!({"path": name, "ttl_secs": 60}).to_string()
            };
            let mut body = body.into_bytes();
            if r.below(3) == 0 {
                body.truncate(r.below(body.len()));
            }
            ("POST", target.into(), body)
        }
        10 => {
            let kind = r.pick(&["g", "stream"]);
            let ticket = r.pick(&["00", "", "%00", "..%2f"]).repeat(24);
            ("GET", format!("/{kind}/{ticket}?inline=1"), vec![])
        }
        11 => ("DELETE", format!("/guest-link/{p}"), vec![]),
        7 => {
            // A streamed upload ends with its own checksum.
            let mut body = [b"hello".as_slice(), hash(b"hello").as_bytes()].concat();
            damage(r, &mut body);
            let at = r.pick(&["0", "0", "3", "18446744073709551615"]);
            let target = format!(
                "/file?path={p}&stream={}&size=5&offset={at}",
                "ab".repeat(16)
            );
            ("PUT", target, body)
        }
        _ => {
            let recipe = format!(
                r#"{{"ops":[{{"copy":[0,12]}},{{"data":{}}}]}}"#,
                new.len() - 12
            );
            let mut body = framed(&recipe, &new.as_bytes()[12..]);
            damage(r, &mut body);
            let target = format!(
                "/delta?path=a.txt&old={original}&hash={}&size={}",
                hash(new.as_bytes()),
                new.len()
            );
            ("POST", target, body)
        }
    }
}

/// Sends raw bytes, so nothing tidies the path on the way.
fn send(address: &str, method: &str, target: &str, body: &[u8], short: bool) -> Vec<u8> {
    let mut stream = TcpStream::connect(address).expect("the share went away");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    // Only the browser's forms look at it.
    let kind = if matches!(target, "/guest-link" | "/media-ticket" | "/files") {
        "application/json"
    } else {
        "application/x-www-form-urlencoded"
    };
    let head = format!(
        "{method} {target} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {KEY}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len() + usize::from(short)
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    if short {
        // The sender disappears in the middle of its body.
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    let mut answer = vec![];
    let _ = stream.read_to_end(&mut answer);
    answer
}

fn names(dir: &Path) -> Vec<String> {
    let mut all: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    all.sort();
    all
}

#[test]
fn damaged_requests_are_refused_and_harmless() {
    let number = |name| std::env::var(name).ok().and_then(|v| v.parse().ok());
    let seconds = number("JALANTOL_FUZZ_SECONDS").unwrap_or(3);
    let seed = number("JALANTOL_FUZZ_SEED").unwrap_or_else(|| {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        now.unwrap().as_nanos() as u64 | 1
    });
    println!("JALANTOL_FUZZ_SEED={seed}");
    let mut r = Random(seed);
    let above = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let root = above.path().join("share");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(above.path().join("outside.txt"), OUTSIDE).unwrap();
    fs::write(root.join("a.txt"), INSIDE).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_jalantol"))
        .env("JALANTOL_TOKEN", KEY)
        .env("JALANTOL_STATE_DIR", state.path())
        .env("JALANTOL_CACHE_DIR", state.path().join("cache"))
        .args(["serve", "--port", "0", "--write"])
        .arg(&root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut errors = child.stderr.take().unwrap();
    let mut server = Server(child);
    let address = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|l| {
            Some(
                l.strip_prefix("Open: http://")?
                    .trim_end_matches('/')
                    .to_owned(),
            )
        })
        .unwrap();
    std::thread::spawn(move || lines.for_each(drop));

    let (original, changed) = (hash(INSIDE.as_bytes()), hash(b"the original changed"));
    let until = Instant::now() + Duration::from_secs(seconds);
    // Accepted per endpoint: zero would mean its parser is never reached.
    let mut accepted = BTreeMap::<String, u64>::new();
    let mut sent = 0u64;
    while Instant::now() < until {
        let (method, target, body) = request(&mut r, &original);
        let short = r.below(20) == 0;
        let answer = send(&address, method, &target, &body, short);
        let shown = String::from_utf8_lossy(&answer);
        let what = || format!("{method} {target} {body:?}");
        // An empty answer is a handler that crashed, unless the body was cut.
        assert!(
            short || shown.starts_with("HTTP/1.1 "),
            "no answer: {}",
            what()
        );
        assert!(!shown.contains(OUTSIDE), "left the folder: {}", what());
        assert!(!shown.starts_with("HTTP/1.1 500"), "{}", what());
        // "/guest-link/ANYTHING" counts as one endpoint.
        let endpoint = target.split('?').next().unwrap_or_default();
        let endpoint = endpoint.trim_start_matches('/').split('/').next();
        let endpoint = endpoint.unwrap_or_default();
        *accepted.entry(format!("{method} /{endpoint}")).or_default() +=
            u64::from(shown.starts_with("HTTP/1.1 2"));
        sent += 1;
        // Either untouched or exactly what a valid delta makes of it.
        let now = hash(&fs::read(root.join("a.txt")).unwrap());
        assert!(
            now == original || now == changed,
            "a.txt changed: {}",
            what()
        );
        if now == changed {
            fs::write(root.join("a.txt"), INSIDE).unwrap();
        }
    }
    println!("{sent} requests, accepted: {accepted:?}");
    assert!(sent > 50 && accepted.values().sum::<u64>() > 0);
    assert_eq!(names(above.path()), ["outside.txt", "share"]);
    assert_eq!(
        fs::read_to_string(above.path().join("outside.txt")).unwrap(),
        OUTSIDE
    );
    assert!(server.0.try_wait().unwrap().is_none(), "the share stopped");
    drop(server);
    let mut text = String::new();
    errors.read_to_string(&mut text).unwrap();
    assert!(!text.contains("panicked"), "{text}");
}
