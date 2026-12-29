//! What a running share tells its owner, and what the owner may do with it:
//! answer offers, hand out keys and links, and see who used them.

use crate::{
    Log, Result, Shared, error, executable, record, reveal,
    words::{either, files},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::Write,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// A sender stops waiting after this long.
const OFFER_LIFE: Duration = Duration::from_secs(300);
/// Newest arrivals and warnings kept for the share page.
const KEPT: usize = 30;
/// The same file through the same link is told once in this time.
const LINK_QUIET: Duration = Duration::from_secs(60);
/// How long a copied key stays in the clipboard.
const COPIED: Duration = Duration::from_secs(60);

#[derive(Clone, Serialize, Deserialize)]
pub struct Offer {
    pub id: String,
    pub from: String,
    pub files: u64,
    pub bytes: u64,
    pub names: Vec<String>,
    #[serde(skip)]
    at: Option<Instant>,
}

/// Lines a share printed since it started.
#[derive(Default)]
pub struct Desk {
    offers: Vec<Offer>,
    received: VecDeque<Value>,
    alerts: VecDeque<String>,
    /// For the next notification: who sent, and how many files.
    unsaid: Vec<(String, usize)>,
    /// Said at once, because somebody waits or something is wrong.
    urgent: Vec<String>,
    /// Who used a link for which file, lately.
    used: Vec<((String, String), Instant)>,
}
impl Desk {
    /// Reads one line; false when it is not for the desk.
    pub fn read(&mut self, line: &str) -> bool {
        if let Some(offer) = line.strip_prefix("Offer: ") {
            if let Ok(mut offer) = serde_json::from_str::<Offer>(offer) {
                offer.at = Some(Instant::now());
                let (from, what) = (&offer.from, files(offer.files as usize));
                self.urgent.push(either(
                    format!("{from} wants to send {what}. Open Jalantol to accept."),
                    format!("{from} ingin mengirim {what}. Buka Jalantol untuk menerima."),
                ));
                self.offers.push(offer);
            }
        } else if let Some(note) = line.strip_prefix("Received: ") {
            if let Ok(note) = serde_json::from_str::<Value>(note) {
                let from = note["from"].as_str().unwrap_or("A device").to_owned();
                match self.unsaid.iter_mut().find(|(f, _)| *f == from) {
                    Some((_, n)) => *n += 1,
                    None => self.unsaid.push((from, 1)),
                }
                self.received.push_front(note);
                self.received.truncate(KEPT);
            }
        } else if let Some(note) = line.strip_prefix("Link used: ") {
            if let Ok(note) = serde_json::from_str::<Value>(note) {
                let from = note["from"].as_str().unwrap_or("A device").to_owned();
                let path = note["path"].as_str().unwrap_or_default().to_owned();
                // A browser may fetch one file through several requests.
                self.used.retain(|(_, at)| at.elapsed() < LINK_QUIET);
                let what = (from, path);
                if !self.used.iter().any(|(w, _)| *w == what) {
                    let (from, path) = &what;
                    let name = path.rsplit('/').next().unwrap_or(path);
                    self.urgent.push(either(
                        format!("{from} downloaded {name} with your link"),
                        format!("{from} mengunduh {name} lewat tautan Anda"),
                    ));
                    self.used.push((what, Instant::now()));
                }
            }
        } else if let Some(alert) = line.strip_prefix("Alert: ") {
            let id = alert.replace(
                "tried several wrong access keys",
                "beberapa kali mencoba kunci akses yang salah",
            );
            self.urgent.push(either(alert.to_owned(), id));
            self.alerts.push_front(alert.to_owned());
            self.alerts.truncate(KEPT);
        } else {
            return false;
        }
        true
    }
    fn open(&mut self) -> &[Offer] {
        self.offers
            .retain(|o| o.at.is_some_and(|t| t.elapsed() < OFFER_LIFE));
        &self.offers
    }
    /// What the share page shows of it.
    pub fn show(&mut self) -> Value {
        json!({"offers": self.open(), "received": self.received, "alerts": self.alerts})
    }
    /// Text for notifications, once. Arrivals are counted, not listed.
    pub fn news(&mut self) -> Vec<String> {
        let mut news = std::mem::take(&mut self.urgent);
        news.extend(
            std::mem::take(&mut self.unsaid)
                .into_iter()
                .map(|(from, n)| {
                    let what = files(n);
                    either(
                        format!("Received {what} from {from}"),
                        format!("Menerima {what} dari {from}"),
                    )
                }),
        );
        news
    }
}

/// Accepting needs an unlocked desktop; declining only keeps files out.
#[tauri::command]
pub fn answer_offer(state: tauri::State<Shared>, id: String, answer: String) -> Result<()> {
    reply(&mut state.lock().unwrap(), &id, &answer)
}
pub fn reply(s: &mut crate::Supervisor, id: &str, answer: &str) -> Result<()> {
    if !["accept", "always", "decline"].contains(&answer)
        || !id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("Invalid answer.".into());
    }
    if answer != "decline" && s.lock_now() {
        return Err("Jalantol is locked. Unlock it first.".into());
    }
    let share = s.share.as_mut().ok_or("No folder is shared.")?;
    let mut desk = share.desk.lock().unwrap();
    let before = desk.offers.len();
    desk.offers.retain(|o| o.id != id);
    if desk.offers.len() == before {
        return Err("This offer has ended. Ask the sender to try again.".into());
    }
    drop(desk);
    let pipe = share.stdin.as_mut().ok_or("The share is stopping.")?;
    writeln!(pipe, "{answer} {id}")
        .and_then(|()| pipe.flush())
        .map_err(error)
}

/// The shared folder, for an unlocked desktop.
fn shared_folder(state: &Shared) -> Result<PathBuf> {
    let mut s = state.lock().unwrap();
    if s.lock_now() {
        return Err("Jalantol is locked. Unlock it first.".into());
    }
    s.share
        .as_ref()
        .map(|r| r.options.folder.clone())
        .ok_or_else(|| "No folder is shared.".into())
}
async fn ask(
    state: &Shared,
    log: &'static str,
    build: impl FnOnce(&str) -> Vec<String> + Send + 'static,
) -> Result<String> {
    let folder = shared_folder(state)?;
    let notes: Log = state.lock().unwrap().log.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let folder = folder
            .to_str()
            .ok_or("This folder's name is not text.")?
            .to_owned();
        let out = executable()?
            .args(build(&folder))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(error)?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        let text = String::from_utf8_lossy(&out.stderr);
        record(&notes, &format!("{log}: {}", text.trim()));
        Err(crate::send::reason(&text))
    })
    .await
    .map_err(error)?
}
fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}
/// Keys, links and trusted devices of the shared folder, and its newest visits.
#[tauri::command]
pub async fn access_list(state: tauri::State<'_, Shared>) -> Result<Value> {
    let state = state.inner().clone();
    let keys = ask(&state, "access", |f| {
        words(&["access", "list", "--json", "--", f])
    })
    .await?;
    let log = ask(&state, "access", |f| {
        words(&["access", "log", "--json", "--last", "50", "--", f])
    })
    .await?;
    let mut all: Value = serde_json::from_str(&keys).map_err(error)?;
    all["log"] = serde_json::from_str(&log).map_err(error)?;
    Ok(all)
}
#[derive(Deserialize)]
pub struct NewKey {
    name: String,
    role: String,
    #[serde(default)]
    device: String,
    #[serde(default)]
    expires: String,
}
/// Makes a key for one device. It is shown once and kept nowhere.
#[tauri::command]
pub async fn access_add(state: tauri::State<'_, Shared>, key: NewKey) -> Result<String> {
    let out = ask(state.inner(), "access", move |f| {
        let mut all = words(&["access", "add", &format!("--role={}", key.role)]);
        if !key.device.trim().is_empty() {
            all.push(format!("--device={}", key.device.trim()));
        }
        if !key.expires.is_empty() {
            all.push(format!("--expires={}", key.expires));
        }
        all.extend(words(&["--", f, key.name.trim()]));
        all
    })
    .await?;
    let out = Zeroizing::new(out);
    out.split_whitespace()
        .find(|w| w.len() == 48 && w.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
        .ok_or_else(|| "The new key could not be read.".into())
}
#[tauri::command]
pub async fn access_revoke(state: tauri::State<'_, Shared>, name: String) -> Result<()> {
    ask(state.inner(), "access", move |f| {
        words(&["access", "revoke", "--", f, &name])
    })
    .await
    .map(drop)
}
/// A link to one file in the shared folder.
#[tauri::command]
pub async fn make_link(
    state: tauri::State<'_, Shared>,
    file: PathBuf,
    expires: String,
    downloads: Option<u32>,
) -> Result<String> {
    let file = file
        .to_str()
        .ok_or("A file name here is not text.")?
        .to_owned();
    let out = ask(state.inner(), "link", move |f| {
        let mut all = words(&["link", &format!("--expires={expires}")]);
        if let Some(n) = downloads {
            all.push(format!("--downloads={n}"));
        }
        all.extend(words(&["--", f, &file]));
        all
    })
    .await?;
    out.lines()
        .find(|l| l.starts_with("http://"))
        .map(|l| l.trim().to_owned())
        .ok_or_else(|| "The link could not be read.".into())
}
#[tauri::command]
pub async fn pick_file(app: tauri::AppHandle, state: tauri::State<'_, Shared>) -> Result<Value> {
    use tauri_plugin_dialog::DialogExt;
    let folder = shared_folder(state.inner())?;
    let picked = app
        .dialog()
        .file()
        .set_title("Choose a file in the shared folder")
        .set_directory(folder)
        .blocking_pick_file();
    Ok(json!(picked.and_then(|p| p.into_path().ok())))
}
#[tauri::command]
pub fn open_shared_folder(state: tauri::State<Shared>) -> Result<()> {
    reveal(&shared_folder(state.inner())?);
    Ok(())
}

/// The clipboard, kept open: on Linux its owner has to stay to serve a paste.
static CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
/// Counts copies, so only the newest one's timer clears.
static COPIES: Mutex<u64> = Mutex::new(0);

/// Copies a key or link, out of clipboard histories, and clears it after a minute.
#[tauri::command]
pub async fn copy_secret(text: String) -> Result<()> {
    let text = Arc::new(Zeroizing::new(text));
    let kept = text.clone();
    tauri::async_runtime::spawn_blocking(move || put(&kept))
        .await
        .map_err(error)??;
    let turn = {
        let mut n = COPIES.lock().unwrap();
        *n += 1;
        *n
    };
    thread::spawn(move || {
        thread::sleep(COPIED);
        if *COPIES.lock().unwrap() == turn {
            clear_if(&text);
        }
    });
    Ok(())
}
fn put(text: &str) -> Result<()> {
    let mut slot = CLIPBOARD.lock().unwrap();
    if slot.is_none() {
        *slot = Some(arboard::Clipboard::new().map_err(error)?);
    }
    let set = slot.as_mut().ok_or("No clipboard")?.set();
    #[cfg(target_os = "linux")]
    let set = arboard::SetExtLinux::exclude_from_history(set);
    #[cfg(target_os = "macos")]
    let set = arboard::SetExtApple::exclude_from_history(set);
    #[cfg(windows)]
    let set = arboard::SetExtWindows::exclude_from_cloud(
        arboard::SetExtWindows::exclude_from_history(set),
    );
    set.text(text).map_err(error)
}
/// Leaves anything the person copied since then alone.
fn clear_if(text: &str) {
    if let Some(board) = CLIPBOARD.lock().unwrap().as_mut()
        && board
            .get_text()
            .is_ok_and(|now| *Zeroizing::new(now) == *text)
    {
        let _ = board.clear();
    }
}

/// Memory of a crash can hold share keys. Only the size limit is set: also
/// marking the process undumpable would hide it from the desktop portals that
/// show the file dialogs.
pub fn no_crash_dumps() {
    #[cfg(unix)]
    {
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid pointer to a limit that outlives the call.
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const none) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desk_reads_offers_arrivals_and_alerts() {
        let mut desk = Desk::default();
        assert!(!desk.read("Jalantol  |  inbox"));
        assert!(desk.read(
            r#"Offer: {"id":"0a","from":"phone","address":"127.0.0.1","files":3,"bytes":9,"names":["a"]}"#
        ));
        for i in 0..KEPT + 5 {
            assert!(desk.read(&format!(
                r#"Received: {{"from":"phone","path":"{i}.txt","bytes":1}}"#
            )));
        }
        assert!(desk.read("Alert: laptop tried several wrong access keys"));
        for _ in 0..2 {
            assert!(desk.read(r#"Link used: {"from":"mac","path":"a/b.txt","left":0}"#));
        }
        assert!(desk.read("Offer: not json"), "a damaged line is dropped");
        let news = desk.news();
        assert_eq!(
            news,
            [
                "phone wants to send 3 files. Open Jalantol to accept.",
                "laptop tried several wrong access keys",
                "mac downloaded b.txt with your link",
                "Received 35 files from phone"
            ]
        );
        assert!(desk.news().is_empty());
        let shown = desk.show();
        assert_eq!(shown["offers"][0]["id"], "0a");
        assert_eq!(shown["received"].as_array().unwrap().len(), KEPT);
        desk.offers[0].at = Instant::now().checked_sub(OFFER_LIFE);
        assert_eq!(desk.show()["offers"].as_array().unwrap().len(), 0);
    }
}
