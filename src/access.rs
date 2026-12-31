//! Who may use a share, and what they did with it.
//!
//! Besides the key a share prints, its owner can hand out keys per device and
//! links to one file, each with its own permission, expiry and off switch. Only
//! the SHA-256 of such a key is stored, beside the devices an inbox accepts
//! files from without asking, and a log of who opened or sent what.

use crate::{files, harden::Secret};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, mpsc},
    time::{Duration, Instant},
};

/// What a key may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Add new files only: no listing, reading or replacing.
    Drop,
    /// List and download.
    Read,
    /// List, download, upload and replace.
    Write,
}

impl Role {
    pub fn says(self) -> &'static str {
        match self {
            Self::Drop => "send files only",
            Self::Read => "read only",
            Self::Write => "read and write",
        }
    }
}

/// A key handed to one device, or a link to one file.
#[derive(Clone, Serialize, Deserialize)]
pub struct Grant {
    pub name: String,
    pub role: Role,
    /// SHA-256 of the key. The key itself is shown once and never stored.
    hash: String,
    /// The only Tailscale address that may use this key. Tailscale ties an
    /// address to one device, so a copied key is useless anywhere else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<Ipv4Addr>,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    /// A link: the only file this key opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// A link that stops working after its next complete download. Kept beside
    /// `left`, because a share of an older Jalantol only knows this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    once: bool,
    /// Complete downloads a link still allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    left: Option<u32>,
}

impl Grant {
    /// Complete downloads this link still allows, if it has a limit.
    pub fn left(&self) -> Option<u32> {
        self.left.or(self.once.then_some(1))
    }
    pub fn expired(&self) -> bool {
        self.expires.is_some_and(|t| now() >= t)
    }
}

/// A device whose files an inbox takes without asking.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Trusted {
    pub address: IpAddr,
    pub name: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Book {
    pub grants: Vec<Grant>,
    pub trusted: Vec<Trusted>,
}

/// The owner of a request, once its key was accepted.
#[derive(Clone, Debug)]
pub struct Caller {
    /// The device key's name, or empty for the share's own key.
    pub name: String,
    pub role: Role,
    pub ip: IpAddr,
    /// Set for a link: the only file it may open.
    pub path: Option<String>,
    /// Complete downloads a link still allows, if it has a limit.
    pub left: Option<u32>,
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn digest(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// A fresh random key in the share key format.
pub fn new_key() -> Result<Secret> {
    let mut bytes = zeroize::Zeroizing::new([0; 24]);
    getrandom::fill(&mut *bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(hex::encode(*bytes).into())
}

/// Where Jalantol keeps per-share state: outside every share, readable only by
/// this account. `JALANTOL_STATE_DIR` overrides it.
pub fn state_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("JALANTOL_STATE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => dirs::data_local_dir()
            .context("no local app data folder")?
            .join(".jalantol"),
    };
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// The access list of one shared folder.
pub struct Access {
    /// `None` when there is no place to keep state: only the share's key works.
    base: Option<PathBuf>,
    /// Shared, so a request that only looks does not copy the whole list.
    seen: Mutex<(Option<files::Stamp>, Arc<Book>)>,
}

impl Access {
    /// The state of the share at `root`, which must be canonical.
    pub fn of(root: &Path) -> Result<Self> {
        let id = hex::encode(Sha256::digest(root.as_os_str().as_encoded_bytes()));
        let dir = state_dir()?.join("shares");
        fs::create_dir_all(&dir)?;
        Ok(Self {
            base: Some(dir.join(&id[..16])),
            seen: Mutex::default(),
        })
    }

    /// No stored state, for when there is nowhere to keep it.
    pub fn none() -> Self {
        Self {
            base: None,
            seen: Mutex::default(),
        }
    }

    fn file(&self, ending: &str) -> Option<PathBuf> {
        Some(self.base.as_ref()?.with_extension(ending))
    }

    /// The current list, read again only when its file changed, so revoking a
    /// key works at once on a running share.
    pub fn book(&self) -> Arc<Book> {
        let Some(path) = self.file("json") else {
            return Arc::default();
        };
        let stamp = files::Stamp::of_path(&path).ok();
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.0 != stamp || stamp.is_none() {
            // An unreadable list grants nothing.
            let book = fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            *seen = (stamp, Arc::new(book));
        }
        seen.1.clone()
    }

    /// Changes the list, one program at a time.
    pub fn update<T>(&self, change: impl FnOnce(&mut Book) -> Result<T>) -> Result<T> {
        let path = self.file("json").context("no local app data folder")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        // Never write over a list that could not be read: that would drop keys.
        let mut book: Book = match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .with_context(|| format!("{} is damaged", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Book::default(),
            Err(e) => return Err(e.into()),
        };
        let done = change(&mut book)?;
        files::durable_write(&path, &serde_json::to_vec_pretty(&book)?)?;
        Ok(done)
    }

    /// Adds a key and returns it: the only time it can be seen.
    pub fn add(&self, new: NewGrant) -> Result<Secret> {
        let name = new.name.trim().to_owned();
        ensure!(
            (1..=64).contains(&name.chars().count()) && !name.chars().any(char::is_control),
            "use a name of 1 to 64 characters"
        );
        let key = new_key()?;
        self.update(|book| {
            book.grants.retain(|g| !g.expired());
            ensure!(
                !book.grants.iter().any(|g| g.name == name),
                "a key named {name:?} exists; revoke it first or choose another name"
            );
            book.grants.push(Grant {
                name,
                role: new.role,
                hash: digest(&key),
                address: new.address,
                expires: new.lasts.map(|d| now() + d.as_secs() as i64),
                path: new.path,
                once: new.downloads == Some(1),
                left: new.downloads,
            });
            Ok(())
        })?;
        Ok(key)
    }

    /// Removes a key by name. True if there was one.
    pub fn revoke(&self, name: &str) -> Result<bool> {
        self.update(|book| {
            let before = book.grants.len();
            book.grants.retain(|g| g.name != name);
            Ok(book.grants.len() != before)
        })
    }

    /// Complete downloads the link `name` still allows, if it exists and has a limit.
    pub fn left(&self, name: &str) -> Option<u32> {
        let book = self.book();
        let grant = book.grants.iter().find(|g| g.name == name)?;
        grant.left().filter(|_| !grant.expired())
    }

    /// Uses up one download of the link `name`; the last one removes it.
    pub fn spend(&self, name: &str) -> Result<()> {
        self.update(|book| {
            book.grants.retain_mut(|g| {
                if g.name != name {
                    return true;
                }
                match g.left() {
                    Some(0 | 1) => return false,
                    Some(n) => {
                        g.left = Some(n - 1);
                        g.once = n == 2;
                    }
                    None => {}
                }
                true
            });
            Ok(())
        })
    }

    /// The live grant that `key` opens from `ip`.
    pub fn find(&self, key: &str, ip: IpAddr) -> Option<Grant> {
        let hash = digest(key);
        self.book()
            .grants
            .iter()
            .find(|g| g.hash == hash)
            .filter(|g| !g.expired() && g.address.is_none_or(|a| IpAddr::V4(a) == ip))
            .cloned()
    }

    /// True while the device key `name` works; the share's own key has no name.
    pub fn holds(&self, name: &str) -> bool {
        name.is_empty() || (self.book().grants.iter()).any(|g| g.name == name && !g.expired())
    }

    pub fn trusts(&self, ip: IpAddr) -> bool {
        self.book().trusted.iter().any(|t| t.address == ip)
    }

    pub fn trust(&self, device: Trusted) -> Result<()> {
        self.update(|book| {
            book.trusted.retain(|t| t.address != device.address);
            book.trusted.push(device);
            Ok(())
        })
    }

    pub fn distrust(&self, name: &str) -> Result<bool> {
        self.update(|book| {
            let before = book.trusted.len();
            book.trusted
                .retain(|t| t.name != name && t.address.to_string() != name);
            Ok(book.trusted.len() != before)
        })
    }

    /// Notes the address of a running share, so `link` can print a whole link.
    /// The note goes away with the returned value.
    pub fn running(&self, host: &str) -> Option<Running> {
        let path = self.file("run")?;
        files::durable_write(&path, host.as_bytes()).ok()?;
        Some(Running(path))
    }

    pub fn host(&self) -> Option<String> {
        let host = fs::read_to_string(self.file("run")?).ok()?;
        let addr = host.trim().parse::<std::net::SocketAddr>().ok()?;
        // A killed share leaves its note behind.
        std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
        Some(host.trim().to_owned())
    }

    pub fn log_path(&self) -> Option<PathBuf> {
        self.file("log")
    }
}

pub struct NewGrant {
    pub name: String,
    pub role: Role,
    pub address: Option<Ipv4Addr>,
    pub lasts: Option<Duration>,
    pub path: Option<String>,
    /// A link stops working after so many complete downloads.
    pub downloads: Option<u32>,
}

pub struct Running(PathBuf);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// One line of the access log.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Event {
    /// Unix seconds.
    pub at: i64,
    /// `open`, `download`, `upload`, `offer`, `refused`…
    pub what: String,
    /// The device's Tailscale name, or its address.
    pub device: String,
    /// The device key used; empty for the share's own key.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// Writes the access log on its own thread, so a transfer never waits for it.
/// JSON keeps a file name with a line break in it from forging an entry.
pub struct Log {
    send: Option<mpsc::Sender<(IpAddr, Event)>>,
    writer: Option<std::thread::JoinHandle<()>>,
}

impl Log {
    pub fn open(path: Option<PathBuf>) -> Self {
        let Some(path) = path else {
            return Self {
                send: None,
                writer: None,
            };
        };
        let (send, events) = mpsc::channel::<(IpAddr, Event)>();
        let writer = std::thread::spawn(move || {
            while let Ok(first) = events.recv() {
                // Take what queued up meanwhile, then open the file once.
                let mut text = Vec::new();
                for (ip, mut event) in std::iter::once(first).chain(events.try_iter().take(4096)) {
                    event.device = crate::devices::name_of(ip);
                    if serde_json::to_writer(&mut text, &event).is_ok() {
                        text.push(b'\n');
                    }
                }
                let _ = crate::runlog::trim(&path, crate::runlog::LOG_MAX);
                if let Ok(mut file) = private_append(&path) {
                    let _ = file.write_all(&text);
                }
            }
        });
        Self {
            send: Some(send),
            writer: Some(writer),
        }
    }

    pub fn write(&self, ip: IpAddr, event: Event) {
        if let Some(send) = &self.send {
            let _ = send.send((ip, event));
        }
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        // Ends the thread once the queue is written.
        self.send.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn private_append(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// The newest `count` entries of an access log, oldest first.
pub fn read_log(path: &Path, count: usize) -> Vec<Event> {
    let Ok(text) = fs::read_to_string(path) else {
        return vec![];
    };
    let mut events: Vec<Event> = text
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str(l).ok())
        .take(count)
        .collect();
    events.reverse();
    events
}

/// Wrong keys per address. Guessing a 192-bit key is hopeless, but someone
/// trying is worth knowing about.
#[derive(Default)]
pub struct Refusals(Mutex<HashMap<IpAddr, (u32, Instant)>>);

const REFUSALS: u32 = 10;
const REFUSAL_WINDOW: Duration = Duration::from_secs(60);

impl Refusals {
    /// Counts a wrong key; true when `ip` just reached the limit within a minute.
    pub fn count(&self, ip: IpAddr) -> bool {
        let mut each = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        each.retain(|_, (_, since)| since.elapsed() < REFUSAL_WINDOW);
        let entry = each.entry(ip).or_insert((0, Instant::now()));
        entry.0 += 1;
        entry.0 == REFUSALS
    }
}

/// Files a device asked to send, waiting for or holding the owner's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    Waiting,
    Accepted,
    Declined,
}

struct Offer {
    ip: IpAddr,
    device: String,
    answer: Answer,
    /// Bytes and files still allowed under this offer.
    bytes: u64,
    files: u64,
    since: Instant,
}

/// What a sender wants to deliver, as shown to the owner.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Proposal {
    pub files: u64,
    pub bytes: u64,
    /// The first few names.
    pub names: Vec<String>,
}

#[derive(Default)]
pub struct Offers(Mutex<HashMap<String, Offer>>);

/// An unanswered question is a no.
const OFFER_WAIT: Duration = Duration::from_secs(300);
/// An accepted offer covers a long transfer, with pauses.
const OFFER_LIFE: Duration = Duration::from_secs(24 * 3600);
/// Questions one device may have open, so it cannot flood the owner.
const OFFERS_EACH: usize = 3;

impl Offers {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Offer>> {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, o| match o.answer {
            Answer::Waiting => o.since.elapsed() < OFFER_WAIT,
            _ => o.since.elapsed() < OFFER_LIFE,
        });
        map
    }

    pub fn make(&self, ip: IpAddr, device: &str, want: &Proposal, yes: bool) -> Result<String> {
        let mut raw = [0; 8];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("{e}"))?;
        let id = hex::encode(raw);
        let mut map = self.map();
        let open = map
            .values()
            .filter(|o| o.ip == ip && o.answer == Answer::Waiting)
            .count();
        ensure!(yes || open < OFFERS_EACH, "too many unanswered requests");
        map.insert(
            id.clone(),
            Offer {
                ip,
                device: device.to_owned(),
                answer: if yes {
                    Answer::Accepted
                } else {
                    Answer::Waiting
                },
                bytes: want.bytes,
                files: want.files,
                since: Instant::now(),
            },
        );
        Ok(id)
    }

    /// The state of an offer made from `ip`. One that expired was declined.
    pub fn state(&self, id: &str, ip: IpAddr) -> Answer {
        self.map()
            .get(id)
            .filter(|o| o.ip == ip)
            .map_or(Answer::Declined, |o| o.answer)
    }

    /// The device behind an offer that waits for an answer.
    pub fn asker(&self, id: &str) -> Option<Trusted> {
        let map = self.map();
        let offer = map.get(id).filter(|o| o.answer == Answer::Waiting)?;
        Some(Trusted {
            address: offer.ip,
            name: offer.device.clone(),
        })
    }

    /// Records the owner's answer. False when it was answered before or expired.
    pub fn answer(&self, id: &str, yes: bool) -> bool {
        let mut map = self.map();
        let Some(offer) = map.get_mut(id).filter(|o| o.answer == Answer::Waiting) else {
            return false;
        };
        offer.answer = if yes {
            Answer::Accepted
        } else {
            Answer::Declined
        };
        offer.since = Instant::now();
        true
    }

    /// Takes one file of `bytes` out of an accepted offer: the owner said yes
    /// to an amount, not to whatever follows.
    pub fn spend(&self, id: &str, ip: IpAddr, bytes: u64) -> bool {
        let mut map = self.map();
        let Some(offer) = map
            .get_mut(id)
            .filter(|o| o.ip == ip && o.answer == Answer::Accepted)
        else {
            return false;
        };
        if offer.files == 0 || offer.bytes < bytes {
            return false;
        }
        offer.files -= 1;
        offer.bytes -= bytes;
        true
    }

    /// Gives a file back that did not arrive, so it can be sent again.
    pub fn refund(&self, id: &str, bytes: u64) {
        if let Some(offer) = self.map().get_mut(id) {
            offer.files += 1;
            offer.bytes += bytes;
        }
    }
}

/// A folder that may be an inbox. Anyone with its key can add files there, so
/// it must not be one where a new file changes how the computer behaves.
pub fn check_inbox(root: &Path) -> Result<()> {
    if let Some(home) = dirs::home_dir().and_then(|h| h.canonicalize().ok())
        && home.starts_with(root)
    {
        bail!("choose a folder made for received files, not your home folder or one above it");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access() -> (tempfile::TempDir, Access) {
        let dir = tempfile::tempdir().unwrap();
        let access = Access {
            base: Some(dir.path().join("share")),
            seen: Mutex::default(),
        };
        (dir, access)
    }
    fn grant(name: &str) -> NewGrant {
        NewGrant {
            name: name.into(),
            role: Role::Read,
            address: None,
            lasts: None,
            path: None,
            downloads: None,
        }
    }
    const A: IpAddr = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10));
    const B: IpAddr = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 11));

    #[test]
    fn keys_work_until_revoked_and_are_never_stored() {
        let (dir, access) = access();
        let key = access.add(grant("mac")).unwrap();
        assert!(access.add(grant("mac")).is_err(), "names are unique");
        assert_eq!(access.find(&key, A).unwrap().name, "mac");
        assert!(access.find("wrong", A).is_none());
        let stored = fs::read_to_string(dir.path().join("share.json")).unwrap();
        assert!(!stored.contains(&*key), "{stored}");
        assert!(access.revoke("mac").unwrap());
        assert!(!access.revoke("mac").unwrap());
        assert!(access.find(&key, A).is_none(), "revoked at once");
    }

    #[test]
    fn a_key_for_one_device_fails_on_another_and_expires() {
        let (_dir, access) = access();
        let key = access
            .add(NewGrant {
                address: Some(Ipv4Addr::new(100, 64, 0, 10)),
                ..grant("mac")
            })
            .unwrap();
        assert!(access.find(&key, A).is_some());
        assert!(access.find(&key, B).is_none());
        let old = access
            .add(NewGrant {
                lasts: Some(Duration::ZERO),
                ..grant("old")
            })
            .unwrap();
        assert!(access.find(&old, A).is_none());
    }

    #[test]
    fn a_damaged_list_grants_nothing_and_is_not_overwritten() {
        let (dir, access) = access();
        let key = access.add(grant("mac")).unwrap();
        fs::write(dir.path().join("share.json"), "{broken").unwrap();
        assert!(access.find(&key, A).is_none());
        assert!(access.add(grant("other")).is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join("share.json")).unwrap(),
            "{broken"
        );
    }

    #[test]
    fn an_offer_covers_only_what_was_agreed() {
        let offers = Offers::default();
        let want = Proposal {
            files: 2,
            bytes: 10,
            names: vec![],
        };
        let id = offers.make(A, "mac", &want, false).unwrap();
        assert_eq!(offers.state(&id, A), Answer::Waiting);
        assert_eq!(offers.state(&id, B), Answer::Declined, "someone else's");
        assert!(!offers.spend(&id, A, 1), "not answered yet");
        assert_eq!(offers.asker(&id).unwrap().name, "mac");
        assert!(offers.answer(&id, true));
        assert!(!offers.answer(&id, false), "answered once");
        assert!(!offers.spend(&id, B, 1));
        assert!(offers.spend(&id, A, 6));
        assert!(!offers.spend(&id, A, 5), "over the agreed size");
        offers.refund(&id, 6);
        assert!(offers.spend(&id, A, 6) && offers.spend(&id, A, 4));
        assert!(!offers.spend(&id, A, 0), "over the agreed count");
    }

    #[test]
    fn one_device_cannot_flood_the_owner_with_questions() {
        let offers = Offers::default();
        let want = Proposal::default();
        for _ in 0..OFFERS_EACH {
            offers.make(A, "mac", &want, false).unwrap();
        }
        assert!(offers.make(A, "mac", &want, false).is_err());
        assert!(offers.make(B, "pc", &want, false).is_ok());
    }

    #[test]
    fn the_log_survives_odd_names_and_stays_in_order() {
        let (dir, _access) = access();
        let path = dir.path().join("share.log");
        let log = Log::open(Some(path.clone()));
        for name in ["a", "b\n{\"what\":\"forged\"}", "c"] {
            let event = Event {
                at: 1,
                what: "upload".into(),
                path: name.into(),
                ..Event::default()
            };
            log.write(IpAddr::from([127, 0, 0, 1]), event);
        }
        drop(log);
        let events = read_log(&path, 10);
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|e| e.what == "upload"));
        assert_eq!(read_log(&path, 1)[0].path, "c");
    }

    #[test]
    fn wrong_keys_raise_one_alert() {
        let refusals = Refusals::default();
        let alerts = (0..30).filter(|_| refusals.count(A)).count();
        assert_eq!(alerts, 1);
    }

    #[test]
    fn a_home_folder_is_no_inbox() {
        let home = dirs::home_dir().unwrap().canonicalize().unwrap();
        assert!(check_inbox(&home).is_err());
        assert!(check_inbox(home.parent().unwrap()).is_err());
        assert!(check_inbox(&home.join("Inbox")).is_ok());
    }
}
