pub(crate) mod web;

use crate::{
    access::{self, Access, Answer, Caller, Event, Offers, Proposal, Refusals, Role},
    devices,
    files::{self, CommitError, DeltaOp, Stamp},
    harden::Secret,
};
use anyhow::{Context, Result};
use axum::{
    Extension, Form, Json, Router,
    body::{Body, Bytes},
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use base64::Engine;
use http_body_util::BodyExt;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    sync::{OwnedMutexGuard, Semaphore},
    task::spawn_blocking,
};

/// A folder as people write it: Windows canonical paths carry a `\\?\`
/// prefix (`\\?\UNC\` for network shares) that only confuses.
pub fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        text.strip_prefix(r"\\?\")
            .map_or(text.clone(), str::to_owned)
    }
}

/// Advertised on every response so newer clients can use optional protocol
/// features while older peers keep working.
pub const FEATURES: &str = "tree,range,resume,delta,stream,batch,keep,offer";
const MAX_UPLOADS: usize = 4;
/// Downloads of files up to this size get a digest even when it is not cached.
const HASH_ON_DEMAND: u64 = 1 << 30;
const CHUNK_LISTS: usize = 8;

type LockMap = Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

/// Length of the hex SHA-256 that ends a streamed upload.
pub const TRAILER: u64 = 64;
/// Limits of one `/batch` request.
pub const BATCH_FILES: usize = 1000;
pub const BATCH_FILE: u64 = 1 << 20;
/// Files of a batch written at once: their disk flushes overlap.
const BATCH_WRITERS: usize = 32;
/// Space an inbox leaves free, so a sender cannot fill the disk.
const INBOX_RESERVE: u64 = 1 << 30;

/// Where the share's owner sees questions and notices.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Desk {
    /// Nobody is watching: a service.
    None,
    /// A person at this terminal.
    Terminal,
    /// The desktop app, through this process's pipes.
    App,
}

/// How a folder is shared.
pub struct Options {
    pub token: Secret,
    /// A key from JALANTOL_TOKEN is not printed: service logs keep the banner.
    pub fixed: bool,
    pub write: bool,
    /// The share's own key can only add files.
    pub inbox: bool,
    /// Ask the owner before taking files from a device for the first time.
    pub ask: bool,
    pub qr: bool,
    pub desk: Desk,
    pub access: Access,
    /// Answers typed in the desktop app: `accept ID`, `always ID`, `decline ID`.
    pub answers: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
}

struct Share {
    access: Access,
    log: access::Log,
    refusals: Refusals,
    offers: Offers,
    /// Offers waiting for an answer at this terminal, oldest first.
    asked: std::sync::Mutex<VecDeque<String>>,
    /// Who was logged as having opened the share, and when.
    opened: std::sync::Mutex<HashMap<(IpAddr, String), Instant>>,
    inbox: bool,
    ask: bool,
    desk: Desk,
    paused: Arc<AtomicBool>,
    root: PathBuf,
    // Opens below the share go through this capability, so a path component
    // swapped for a link after validation still cannot escape the folder.
    dir: cap_std::fs::Dir,
    token: Secret,
    write: bool,
    host: String,
    scans: Arc<Semaphore>,
    archives: Arc<Semaphore>,
    uploads: Arc<Semaphore>,
    locks: LockMap,
    cache: files::HashCache,
    chunks: std::sync::Mutex<VecDeque<(String, Stamp, files::Chunks)>>,
    idle: Duration,
}
type Shared = Arc<Share>;
type Failure = (StatusCode, &'static str);
const DENIED: Failure = (StatusCode::UNAUTHORIZED, "Invalid access key");
const INVALID: Failure = (StatusCode::BAD_REQUEST, "Invalid or inaccessible path");
const IO_ERROR: Failure = (StatusCode::INTERNAL_SERVER_ERROR, "File operation failed");
const CONFLICT: Failure = (
    StatusCode::CONFLICT,
    "Destination already exists or has changed",
);
const CHANGED: Failure = (
    StatusCode::UNPROCESSABLE_ENTITY,
    "Source changed during transfer",
);
const MISSING: Failure = (StatusCode::NOT_FOUND, "File unavailable");
const BUSY: Failure = (
    StatusCode::TOO_MANY_REQUESTS,
    "Too many uploads in progress; retry shortly",
);
const IN_USE: Failure = (
    StatusCode::LOCKED,
    "Destination is open in another program; retry shortly",
);
const STALLED: Failure = (StatusCode::REQUEST_TIMEOUT, "Upload stalled");
const INTERRUPTED: Failure = (StatusCode::BAD_REQUEST, "Upload interrupted");
const TOO_LARGE: Failure = (
    StatusCode::PAYLOAD_TOO_LARGE,
    "Upload is larger than declared",
);
const NO_SPACE: Failure = (
    StatusCode::INSUFFICIENT_STORAGE,
    "Not enough free space on the host",
);
const SEND_ONLY: Failure = (StatusCode::FORBIDDEN, "This key can only send files");
const READ_KEY: Failure = (StatusCode::FORBIDDEN, "This key can only read");
const ONE_FILE: Failure = (StatusCode::FORBIDDEN, "This link opens one file");
const ASK_FIRST: Failure = (
    StatusCode::PRECONDITION_REQUIRED,
    "The owner of this inbox has to accept these files first",
);
const READ_ONLY: Failure = (
    StatusCode::FORBIDDEN,
    "Read-only share. Restart with --write to upload",
);

pub async fn serve(
    root: PathBuf,
    listener: tokio::net::TcpListener,
    options: Options,
    paused: Arc<AtomicBool>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let Options {
        token,
        fixed,
        write,
        inbox,
        ask,
        qr,
        desk,
        access,
        answers,
    } = options;
    let local = listener.local_addr()?;
    let host = if local.port() == 80 {
        local.ip().to_string()
    } else {
        local.to_string()
    };
    let mode = match (inbox, write) {
        (true, false) => "inbox: receives files, shows none",
        (true, true) => "inbox, read + write for device keys that allow it",
        (false, true) => "read + write",
        (false, false) => "read only",
    };
    let dir = cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority())
        .context("open the shared folder")?;
    let idle = std::env::var("JALANTOL_UPLOAD_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let _running = access.running(&host);
    let state = Arc::new(Share {
        log: access::Log::open(access.log_path()),
        access,
        refusals: Refusals::default(),
        offers: Offers::default(),
        asked: Default::default(),
        opened: Default::default(),
        inbox,
        ask,
        desk,
        paused,
        cache: files::HashCache::for_share(&root),
        root,
        dir,
        token,
        write,
        host,
        scans: Arc::new(Semaphore::new(1)),
        archives: Arc::new(Semaphore::new(2)),
        uploads: Arc::new(Semaphore::new(MAX_UPLOADS)),
        locks: LockMap::default(),
        chunks: Default::default(),
        idle: Duration::from_secs(idle),
    });
    let key = if fixed {
        format!(
            "set by JALANTOL_TOKEN (fingerprint {})",
            crate::keystore::fingerprint(&state.token)
        )
    } else {
        state.token.to_string()
    };
    println!(
        "Jalantol  |  {mode}\nFolder: {}\nOpen: http://{}/\nAccess key: {key}\nPress Ctrl+C to stop.",
        shown(&state.root),
        state.host,
    );
    if qr {
        match qr_text(&format!("http://{}/#k={}", state.host, &*state.token)) {
            Ok(code) => println!("\nScan to connect; it holds the access key:\n{code}"),
            Err(e) => eprintln!("No QR code: {e:#}"),
        }
    }
    let answering = answers.map(|mut answers| {
        let s = state.clone();
        tokio::spawn(async move {
            while let Some(line) = answers.recv().await {
                if let Some((verdict, id)) = line.trim().split_once(' ') {
                    decide(&s, id, verdict);
                }
            }
        })
    });
    if ask && desk == Desk::Terminal {
        let s = Arc::downgrade(&state);
        // Blocks on the terminal, so it has its own thread; it ends with the process.
        std::thread::spawn(move || {
            for line in io::stdin().lock().lines().map_while(Result::ok) {
                let Some(s) = s.upgrade() else { return };
                let next = |s: &Share| {
                    let mut asked = s.asked.lock().unwrap_or_else(PoisonError::into_inner);
                    asked.pop_front()
                };
                let Some(id) = next(&s) else { continue };
                let verdict = match line.trim().to_ascii_lowercase().as_str() {
                    "y" | "yes" => "accept",
                    "a" | "always" => "always",
                    _ => "decline",
                };
                decide(&s, &id, verdict);
            }
        });
    }
    // Remove staging files abandoned by a crash or a killed process, and
    // resumable uploads nobody came back for, at start and then hourly.
    let sweep = state.clone();
    let sweeper = tokio::spawn(async move {
        loop {
            let s = sweep.clone();
            let removed = spawn_blocking(move || {
                files::sweep_temps(
                    &files::Source::Confined(&s.dir),
                    &s.root,
                    Duration::from_secs(3600),
                    Duration::from_secs(10),
                )
            })
            .await
            .unwrap_or_default();
            if removed > 0 {
                eprintln!("Removed {removed} abandoned temporary files");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
    let app = Router::new()
        .route(
            "/",
            get(async |h: HeaderMap| {
                web::asset(
                    &h,
                    "text/html; charset=utf-8",
                    include_str!("../web/index.html"),
                )
            }),
        )
        .route(
            "/app.js",
            get(async |h: HeaderMap| {
                web::asset(&h, "text/javascript", include_str!("../web/app.js"))
            }),
        )
        .route(
            "/hash-worker.js",
            get(async |h: HeaderMap| {
                web::asset(&h, "text/javascript", include_str!("../web/hash-worker.js"))
            }),
        )
        .route(
            "/lang.js",
            get(async |h: HeaderMap| {
                web::asset(&h, "text/javascript", include_str!("../web/drive/lang.js"))
            }),
        )
        .route(
            "/style.css",
            get(async |h: HeaderMap| web::asset(&h, "text/css", include_str!("../web/style.css"))),
        )
        .route(
            "/tokens.css",
            get(async |h: HeaderMap| {
                web::asset(&h, "text/css", include_str!("../web/drive/tokens.css"))
            }),
        )
        .route(
            "/components.css",
            get(async |h: HeaderMap| {
                web::asset(&h, "text/css", include_str!("../web/drive/components.css"))
            }),
        )
        .route(
            "/favicon.svg",
            get(async |h: HeaderMap| {
                web::asset(&h, "image/svg+xml", include_str!("../web/favicon.svg"))
            }),
        )
        .route("/features", get(features))
        .route("/whoami", get(whoami))
        .route("/offer", get(offer_state).post(offer))
        .route("/batch", post(batch))
        .route("/list", get(list))
        .route("/file", get(download).put(upload))
        .route("/resume", get(resume))
        .route("/chunks", get(chunk_list))
        .route("/delta", post(delta))
        .route("/download", post(browser_download))
        .route("/archive", post(web::archive))
        .layer(web::compression())
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state.clone());
    run(listener, app, shutdown).await;
    sweeper.abort();
    if let Some(answering) = answering {
        answering.abort();
    }
    let _ = spawn_blocking(move || state.cache.save()).await;
    Ok(())
}

/// Connections one share keeps open in total and per address. A sync uses up to
/// 32, a browser about 6; without a limit one device could use up the host's
/// memory and threads before it ever shows a key.
const MAX_CONNECTIONS: usize = 512;
const MAX_PER_ADDRESS: usize = 128;

#[derive(Default)]
struct Connections(std::sync::Mutex<HashMap<IpAddr, usize>>);

/// One open connection, counted until it is dropped.
struct Slot(Arc<Connections>, IpAddr);

impl Connections {
    fn admit(open: &Arc<Self>, from: IpAddr) -> Option<Slot> {
        let mut each = open.0.lock().unwrap_or_else(PoisonError::into_inner);
        if each.values().sum::<usize>() >= MAX_CONNECTIONS {
            return None;
        }
        let count = each.entry(from).or_default();
        if *count >= MAX_PER_ADDRESS {
            return None;
        }
        *count += 1;
        Some(Slot(open.clone(), from))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut each = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = each.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                each.remove(&self.1);
            }
        }
    }
}

// Our own accept loop: axum::serve has no header read timeout (slowloris), and
// graceful shutdown must be bounded so a stalled transfer cannot hold it forever.
async fn run(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) {
    use hyper_util::{
        rt::{TokioIo, TokioTimer},
        server::graceful::GracefulShutdown,
        service::TowerToHyperService,
    };
    let graceful = GracefulShutdown::new();
    let mut shutdown = std::pin::pin!(shutdown);
    let open = Arc::new(Connections::default());
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((tcp, from)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                // Over the limit: closed at once, before it costs any memory.
                let Some(slot) = Connections::admit(&open, from.ip()) else {
                    continue;
                };
                let _ = tcp.set_nodelay(true);
                let connection = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(30))
                    .serve_connection(TokioIo::new(tcp), {
                        let app = TowerToHyperService::new(app.clone());
                        let from = From(from.ip());
                        hyper::service::service_fn(move |mut req| {
                            req.extensions_mut().insert(from);
                            hyper::service::Service::call(&app, req)
                        })
                    });
                let connection = graceful.watch(connection);
                tokio::spawn(async move {
                    let _slot = slot;
                    let _ = connection.await;
                });
            }
            () = &mut shutdown => break,
        }
    }
    drop(listener);
    eprintln!("Stopping: finishing open transfers…");
    if tokio::time::timeout(Duration::from_secs(10), graceful.shutdown())
        .await
        .is_err()
    {
        eprintln!("Open transfers did not finish in time and were cancelled");
    }
}

/// The address a request came from.
#[derive(Clone, Copy)]
struct From(IpAddr);

/// Says something to the owner. The desktop app reads these lines; a closed
/// pipe is no reason to stop sharing.
fn tell(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Checks a key and says what it may do from `ip`.
fn authorize(s: &Share, key: &str, ip: IpAddr) -> Result<Caller, Failure> {
    let own = match (s.inbox, s.write) {
        (true, _) => Role::Drop,
        (false, true) => Role::Write,
        (false, false) => Role::Read,
    };
    let caller = if s.token.is(key) {
        Caller {
            name: String::new(),
            role: own,
            ip,
            path: None,
            once: false,
        }
    } else if let Some(grant) = s.access.find(key, ip) {
        Caller {
            // A share stays read-only until it is started to take files,
            // whatever keys exist.
            role: match grant.role {
                Role::Write if s.write => Role::Write,
                Role::Drop if s.write || s.inbox => Role::Drop,
                Role::Drop => return Err(READ_ONLY),
                _ => Role::Read,
            },
            name: grant.name,
            ip,
            path: grant.path,
            once: grant.once,
        }
    } else {
        if s.refusals.count(ip) {
            let desk = s.desk;
            s.note(ip, "", "refused", "", None);
            // Asking Tailscale for the name may take a moment.
            tokio::task::spawn_blocking(move || {
                let text = format!(
                    "{} ({ip}) tried several wrong access keys",
                    devices::name_of(ip)
                );
                if desk == Desk::App {
                    tell(&format!("Alert: {text}"));
                }
                eprintln!("Warning: {text}");
            });
        }
        return Err(DENIED);
    };
    let mut opened = s.opened.lock().unwrap_or_else(PoisonError::into_inner);
    opened.retain(|_, at| at.elapsed() < Duration::from_secs(600));
    if opened
        .insert((ip, caller.name.clone()), Instant::now())
        .is_none()
    {
        s.note(ip, &caller.name, "open", "", None);
    }
    Ok(caller)
}

impl Share {
    fn note(&self, ip: IpAddr, key: &str, what: &str, path: &str, bytes: Option<u64>) {
        self.log.write(
            ip,
            Event {
                at: access::now(),
                what: what.into(),
                key: key.into(),
                path: path.into(),
                bytes,
                ..Event::default()
            },
        );
    }

    fn arrived(&self, caller: &Caller, path: &str, bytes: u64) {
        self.note(caller.ip, &caller.name, "upload", path, Some(bytes));
        if caller.role == Role::Drop {
            files::mark_received(&self.root.join(path));
            if self.desk == Desk::App {
                let (ip, path) = (caller.ip, path.to_owned());
                spawn_blocking(move || {
                    let from = devices::name_of(ip);
                    let note = serde_json::json!({"from": from, "path": path, "bytes": bytes});
                    tell(&format!("Received: {note}"));
                });
            }
        }
    }
}

/// What each kind of key may ask for.
fn permitted(caller: &Caller, method: &Method, path: &str) -> Result<(), Failure> {
    if matches!(path, "/features" | "/whoami") {
        return Ok(());
    }
    if caller.path.is_some() {
        // The file itself is checked where it is opened.
        return match (method, path) {
            (&Method::GET, "/file") => Ok(()),
            _ => Err(ONE_FILE),
        };
    }
    let adds = matches!(path, "/offer" | "/batch" | "/resume")
        || (path == "/file" && method == Method::PUT);
    match caller.role {
        Role::Write => Ok(()),
        Role::Drop if adds => Ok(()),
        Role::Drop => Err(SEND_ONLY),
        Role::Read if adds || path == "/delta" => Err(if caller.name.is_empty() {
            READ_ONLY
        } else {
            READ_KEY
        }),
        Role::Read => Ok(()),
    }
}

async fn guard(State(s): State<Shared>, mut req: Request, next: Next) -> Result<Response, Failure> {
    if s.paused.load(Ordering::Acquire) {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Sharing paused on the host",
        ));
    }
    let headers = req.headers();
    if headers
        .get(header::HOST)
        .is_none_or(|v| v != s.host.as_str())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Use the address printed by Jalantol",
        ));
    }
    if !matches!(
        req.uri().path(),
        "/" | "/app.js"
            | "/hash-worker.js"
            | "/lang.js"
            | "/style.css"
            | "/tokens.css"
            | "/components.css"
            | "/favicon.svg"
            | "/download"
            | "/archive"
    ) {
        let From(ip) = *req.extensions().get().ok_or(DENIED)?;
        let key = bearer(headers).ok_or(DENIED)?;
        let caller = authorize(&s, key, ip)?;
        permitted(&caller, req.method(), req.uri().path())?;
        req.extensions_mut().insert(caller);
    }
    let mut response = next.run(req).await;
    let h = response.headers_mut();
    // Assets set their own revalidation policy; everything else is private.
    h.entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CONTENT_SECURITY_POLICY, "default-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'self'".parse().unwrap());
    h.insert("x-jalantol-features", HeaderValue::from_static(FEATURES));
    Ok(response)
}

/// What the key in use may do, so a page or program can show only that.
async fn whoami(
    State(s): State<Shared>,
    Extension(caller): Extension<Caller>,
) -> Json<serde_json::Value> {
    let folder = files::Source::Confined(&s.dir).folder_name(&s.root);
    let size = caller
        .path
        .as_ref()
        .and_then(|p| s.dir.symlink_metadata(p).ok())
        .map(|m| m.len());
    Json(serde_json::json!({
        "role": caller.role,
        "folder": folder,
        "ask": s.ask && caller.role == Role::Drop && !s.access.trusts(caller.ip),
        "path": caller.path,
        "size": size,
        "once": caller.once,
    }))
}

#[derive(Serialize)]
struct Offered {
    id: String,
    state: Answer,
}

/// A device says what it wants to send. An inbox that asks shows this to its
/// owner; everyone else is accepted at once.
async fn offer(
    State(s): State<Shared>,
    Extension(caller): Extension<Caller>,
    Json(mut want): Json<Proposal>,
) -> Result<Json<Offered>, Failure> {
    let ip = caller.ip;
    let device = blocking(move || Ok(devices::name_of(ip))).await?;
    let ask = s.ask && caller.role == Role::Drop && !s.access.trusts(ip);
    let id = s.offers.make(ip, &device, &want, !ask).map_err(|_| BUSY)?;
    if ask {
        // Shown to a person: short, and free of control characters.
        want.names.truncate(5);
        for name in &mut want.names {
            *name = name.chars().filter(|c| !c.is_control()).take(80).collect();
        }
        s.note(
            ip,
            &caller.name,
            "offer",
            &want.names.join(", "),
            Some(want.bytes),
        );
        match s.desk {
            Desk::App => tell(&format!(
                "Offer: {}",
                serde_json::json!({"id": id, "from": device, "address": ip,
                    "files": want.files, "bytes": want.bytes, "names": want.names})
            )),
            _ => {
                s.asked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_back(id.clone());
                tell(&format!(
                    "{device} wants to send {} file(s), {}: {}\nAccept? [y]es, [a]lways from this device, [N]o",
                    want.files,
                    crate::client::size(want.bytes),
                    want.names.join(", ")
                ));
            }
        }
    }
    let state = s.offers.state(&id, ip);
    Ok(Json(Offered { id, state }))
}

/// Waits up to 20 s for the owner's answer; the sender asks again after that.
async fn offer_state(
    State(s): State<Shared>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<Params>,
) -> Json<Offered> {
    let id = q.offer.unwrap_or_default();
    for _ in 0..80 {
        if s.offers.state(&id, caller.ip) != Answer::Waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let state = s.offers.state(&id, caller.ip);
    Json(Offered { id, state })
}

/// Applies the owner's answer to an offer.
fn decide(s: &Share, id: &str, verdict: &str) {
    let Some(device) = s.offers.asker(id) else {
        return;
    };
    let (ip, yes) = (device.address, matches!(verdict, "accept" | "always"));
    // Remembered before the sender hears yes, so its first file is not refused.
    if verdict == "always"
        && let Err(e) = s.access.trust(device)
    {
        eprintln!("Could not remember this device: {e:#}");
    }
    if s.offers.answer(id, yes) {
        s.note(ip, "", if yes { "accepted" } else { "declined" }, "", None);
    }
}

/// An accepted offer's allowance for one file, given back unless it arrives.
struct Paid<'a>(Option<(&'a Offers, String, u64)>);
impl Paid<'_> {
    fn arrived(mut self) {
        self.0.take();
    }
}
impl Drop for Paid<'_> {
    fn drop(&mut self) {
        if let Some((offers, id, bytes)) = self.0.take() {
            offers.refund(&id, bytes);
        }
    }
}

fn toll<'a>(
    s: &'a Share,
    caller: &Caller,
    offer: Option<&str>,
    bytes: u64,
) -> Result<Paid<'a>, Failure> {
    if !s.ask || caller.role != Role::Drop || s.access.trusts(caller.ip) {
        return Ok(Paid(None));
    }
    let id = offer.ok_or(ASK_FIRST)?;
    if !s.offers.spend(id, caller.ip, bytes) {
        return Err(ASK_FIRST);
    }
    Ok(Paid(Some((&s.offers, id.to_owned(), bytes))))
}

/// A QR code drawn with half blocks, dark on light whatever the terminal's
/// colours are.
pub fn qr_text(text: &str) -> Result<String> {
    let code = qrcode::QrCode::new(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let width = code.width() as i32;
    let dark = |x: i32, y: i32| {
        (0..width).contains(&x)
            && (0..width).contains(&y)
            && code[(x as usize, y as usize)] == qrcode::Color::Dark
    };
    let mut out = String::new();
    for y in (-2..width + 2).step_by(2) {
        out.push_str("\x1b[30;107m");
        for x in -2..width + 2 {
            out.push(match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str("\x1b[0m\n");
    }
    Ok(out)
}

fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Params {
    path: String,
    recursive: bool,
    tree: bool,
    hash: Option<String>,
    old: Option<String>,
    size: Option<u64>,
    offset: Option<u64>,
    /// Names an upload whose hash is only known once it was sent: the body ends
    /// with it, so neither side reads the file an extra time.
    stream: Option<String>,
    /// Keep both files when the name is taken.
    keep: bool,
    offer: Option<String>,
    /// Browser listings: page size, name filter, order and subfolder search.
    limit: Option<usize>,
    q: String,
    sort: String,
    deep: bool,
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    spawn_blocking(work).await.map_err(|_| IO_ERROR)?
}

#[derive(Serialize)]
struct Features {
    features: Vec<&'static str>,
}

async fn features() -> Json<Features> {
    Json(Features {
        features: FEATURES.split(',').collect(),
    })
}

async fn list(
    State(s): State<Shared>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<Params>,
) -> Result<Json<web::Page>, Failure> {
    let paged = q.limit.is_some() && !q.recursive && !q.tree;
    let heavy = q.recursive || q.tree || (paged && q.deep);
    let permit = if heavy {
        Some(
            s.scans
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| IO_ERROR)?,
        )
    } else {
        None
    };
    let write = caller.role == Role::Write;
    blocking(move || {
        let _permit = permit;
        if paged {
            return web::page(&s, &q, write);
        }
        let source = files::Source::Confined(&s.dir);
        let listing = if q.tree {
            files::tree(&source, &s.root, &q.path, write, Some(&s.cache))
        } else {
            files::list_from(
                &source,
                &s.root,
                &q.path,
                q.recursive,
                write,
                Some(&s.cache),
            )
        };
        if heavy && q.path.is_empty() {
            let _ = s.cache.save();
        }
        listing.map(web::Page::all).map_err(|_| INVALID)
    })
    .await
    .map(Json)
}

// A form lets the browser stream directly to disk without putting credentials in URLs.
#[derive(Deserialize)]
struct Download {
    key: String,
    path: String,
}

async fn browser_download(
    State(s): State<Shared>,
    Extension(From(ip)): Extension<From>,
    Form(body): Form<Download>,
) -> Result<Response, Failure> {
    let key = Secret::from(body.key);
    let caller = authorize(&s, &key, ip)?;
    if caller.role == Role::Drop {
        return Err(SEND_ONLY);
    }
    stream(s, caller, body.path, HeaderMap::new()).await
}

async fn download(
    State(s): State<Shared>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<Params>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    stream(s, caller, q.path, headers).await
}

/// Open a file below the share through the directory capability.
fn open(s: &Share, rel: &str) -> Result<(std::fs::File, Stamp), Failure> {
    files::resolve(&s.root, rel).map_err(|_| INVALID)?;
    let file = s.dir.open(rel).map_err(|_| MISSING)?.into_std();
    let m = file.metadata().map_err(|_| IO_ERROR)?;
    if !m.is_file() {
        return Err(INVALID);
    }
    Ok((file, Stamp::of(&m)))
}

/// Hash a file below the share through the capability, reusing the cache.
fn hashed(s: &Share, rel: &str) -> Result<(String, Stamp), Failure> {
    files::resolve(&s.root, rel).map_err(|_| INVALID)?;
    let source = files::Source::Confined(&s.dir);
    let stamp = Stamp::of(&s.dir.symlink_metadata(rel).map_err(|_| CONFLICT)?);
    if let Some(hash) = s.cache.get(rel, &stamp) {
        return Ok((hash, stamp));
    }
    let (hash, stamp) = source.hash_stable(&s.root, rel).map_err(|_| CONFLICT)?;
    s.cache.put(rel, stamp, hash.clone());
    Ok((hash, stamp))
}

fn digest(s: &Share, rel: &str, file: &mut std::fs::File, stamp: &Stamp) -> Option<String> {
    if let Some(hash) = s.cache.get(rel, stamp) {
        return Some(hash);
    }
    if stamp.size > HASH_ON_DEMAND {
        return None;
    }
    let hash = files::hash_file(file).ok()?;
    file.seek(SeekFrom::Start(0)).ok()?;
    let after = Stamp::of(&file.metadata().ok()?);
    (after == *stamp).then(|| {
        s.cache.put(rel, *stamp, hash.clone());
        hash
    })
}

#[derive(Debug, PartialEq)]
enum Want {
    Full,
    Part(u64, u64),
    Unsatisfiable,
}

fn wanted(headers: &HeaderMap, len: u64, etag: Option<&str>) -> Want {
    let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return Want::Full;
    };
    if let Some(validator) = headers.get(header::IF_RANGE)
        && etag.is_none_or(|e| validator != e)
    {
        return Want::Full;
    }
    let Some((a, b)) = range
        .strip_prefix("bytes=")
        .filter(|r| !r.contains(','))
        .and_then(|r| r.trim().split_once('-'))
    else {
        return Want::Full;
    };
    if len == 0 {
        return Want::Unsatisfiable;
    }
    match (a.trim().parse::<u64>(), b.trim()) {
        (Err(_), suffix) if a.trim().is_empty() => match suffix.parse::<u64>() {
            Ok(0) => Want::Unsatisfiable,
            Ok(n) => Want::Part(len.saturating_sub(n), len - 1),
            Err(_) => Want::Full,
        },
        (Ok(start), "") if start < len => Want::Part(start, len - 1),
        (Ok(start), end) => match end.parse::<u64>() {
            Ok(end) if start < len && start <= end => Want::Part(start, end.min(len - 1)),
            Ok(_) => Want::Unsatisfiable,
            Err(_) if end.is_empty() => Want::Unsatisfiable,
            Err(_) => Want::Full,
        },
        _ => Want::Full,
    }
}

fn matches(headers: &HeaderMap, etag: Option<&str>) -> bool {
    let Some(value) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    value.trim() == "*"
        || etag.is_some_and(|etag| value.split(',').any(|candidate| candidate.trim() == etag))
}

/// Feed `count` bytes from `start` to `send`. The final buffer is only released
/// after re-checking that the file did not change while it was read, so a torn
/// read ends in an error instead of a complete-looking body.
fn pump(
    mut file: std::fs::File,
    start: u64,
    count: u64,
    stamp: Stamp,
    mut send: impl FnMut(io::Result<Bytes>) -> bool,
) -> bool {
    if let Err(e) = file.seek(SeekFrom::Start(start)) {
        send(Err(e));
        return false;
    }
    let mut left = count;
    let mut held: Option<Bytes> = None;
    while left > 0 {
        let mut buf = vec![0; left.min(256 * 1024) as usize];
        let n = match file.read(&mut buf) {
            Ok(0) => {
                send(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file shrank during download",
                )));
                return false;
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                send(Err(e));
                return false;
            }
        };
        buf.truncate(n);
        left -= n as u64;
        if let Some(previous) = held.replace(Bytes::from(buf))
            && !send(Ok(previous))
        {
            return false;
        }
    }
    if !file.metadata().is_ok_and(|m| Stamp::of(&m) == stamp) {
        send(Err(io::Error::other("file changed during download")));
        return false;
    }
    held.is_none_or(|last| send(Ok(last)))
}

async fn stream(
    s: Shared,
    caller: Caller,
    path: String,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    if caller.path.as_ref().is_some_and(|only| *only != path) {
        return Err(ONE_FILE);
    }
    let share = s.clone();
    let (file, stamp, hash, path) = blocking(move || {
        let (mut file, stamp) = open(&s, &path)?;
        let hash = digest(&s, &path, &mut file, &stamp);
        Ok((file, stamp, hash, path))
    })
    .await?;
    let etag = hash.as_ref().map(|h| format!("\"sha256-{h}\""));
    if !matches(&headers, etag.as_deref()) {
        return Err((StatusCode::PRECONDITION_FAILED, "File changed"));
    }
    let len = stamp.size;
    let mut response = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, "application/octet-stream");
    if let (Some(hash), Some(etag)) = (&hash, &etag) {
        let raw = hex::decode(hash).unwrap_or_default();
        response = response
            .header(header::ETAG, etag)
            .header("x-jalantol-sha256", hash)
            .header(
                "repr-digest",
                format!(
                    "sha-256=:{}:",
                    base64::engine::general_purpose::STANDARD.encode(raw)
                ),
            );
    }
    let (start, count) = match wanted(&headers, len, etag.as_deref()) {
        Want::Full => (0, len),
        Want::Part(a, b) => {
            response = response
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"));
            (a, b - a + 1)
        }
        Want::Unsatisfiable => {
            return Ok(response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap());
        }
    };
    let name = utf8_percent_encode(path.rsplit('/').next().unwrap(), NON_ALPHANUMERIC).to_string();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    spawn_blocking(move || {
        let whole = pump(file, start, count, stamp, |item| {
            tx.blocking_send(item).is_ok()
        });
        // A delta download asks for many small ranges; only the one that
        // reaches the end counts as a download.
        if !whole || start + count != len {
            return;
        }
        share.note(caller.ip, &caller.name, "download", &path, Some(count));
        if caller.once
            && let Err(e) = share.access.revoke(&caller.name)
        {
            eprintln!("Could not end a one-time link: {e:#}");
        }
    });
    Ok(response
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename*=UTF-8''{name}"),
        )
        .header(header::CONTENT_LENGTH, count)
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .unwrap())
}

/// Request body reader with an idle timeout per frame.
struct Incoming {
    body: Body,
    idle: Duration,
    rest: Bytes,
}

impl Incoming {
    fn new(body: Body, idle: Duration) -> Self {
        Self {
            body,
            idle,
            rest: Bytes::new(),
        }
    }

    async fn next(&mut self) -> Result<Option<Bytes>, Failure> {
        if !self.rest.is_empty() {
            return Ok(Some(std::mem::take(&mut self.rest)));
        }
        loop {
            match tokio::time::timeout(self.idle, self.body.frame()).await {
                Err(_) => return Err(STALLED),
                Ok(None) => return Ok(None),
                Ok(Some(Err(_))) => return Err(INTERRUPTED),
                Ok(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }

    async fn take(&mut self, n: usize) -> Result<Vec<u8>, Failure> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let mut chunk = self.next().await?.ok_or(INTERRUPTED)?;
            if chunk.len() > n - out.len() {
                self.rest = chunk.split_off(n - out.len());
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Copy exactly `n` bytes into `w`, hashing them when `digest` is given.
    async fn copy(
        &mut self,
        mut n: u64,
        w: &mut (impl AsyncWrite + Unpin),
        mut digest: Option<&mut Sha256>,
    ) -> Result<(), Failure> {
        while n > 0 {
            let mut chunk = self.next().await?.ok_or(INTERRUPTED)?;
            if chunk.len() as u64 > n {
                self.rest = chunk.split_off(n as usize);
            }
            n -= chunk.len() as u64;
            if let Some(d) = digest.as_deref_mut() {
                d.update(&chunk);
            }
            w.write_all(&chunk).await.map_err(|_| IO_ERROR)?;
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<(), Failure> {
        match self.next().await? {
            None => Ok(()),
            Some(_) => Err(TOO_LARGE),
        }
    }
}

struct PathGuard {
    map: LockMap,
    key: String,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        self.guard.take();
        if map
            .get(&self.key)
            .is_some_and(|m| Arc::strong_count(m) == 1)
        {
            map.remove(&self.key);
        }
    }
}

/// Serialize commits per destination (case- and normalization-folded), instead
/// of one global lock for the whole share.
async fn lock_path(map: &LockMap, rel: &str) -> PathGuard {
    let (key, mutex) = lock_entry(map, rel);
    let guard = mutex.lock_owned().await;
    PathGuard {
        map: map.clone(),
        key,
        guard: Some(guard),
    }
}

/// Like [`lock_path`], but gives up at once if the lock is taken.
fn try_lock_path(map: &LockMap, rel: &str) -> Option<PathGuard> {
    let (key, mutex) = lock_entry(map, rel);
    let guard = mutex.try_lock_owned().ok()?;
    Some(PathGuard {
        map: map.clone(),
        key,
        guard: Some(guard),
    })
}

fn lock_entry(map: &LockMap, rel: &str) -> (String, Arc<tokio::sync::Mutex<()>>) {
    let key = files::fold(rel);
    let mut locks = map.lock().unwrap_or_else(PoisonError::into_inner);
    if locks.len() > 64 {
        // Entries abandoned by cancelled requests.
        locks.retain(|_, m| Arc::strong_count(m) > 1);
    }
    let mutex = locks.entry(key.clone()).or_default().clone();
    (key, mutex)
}

enum Precondition {
    New,
    /// Keep both when the name is taken; the hash spots a file sent twice.
    Beside(Option<String>),
    Hash(String),
    Verified(Stamp),
}

async fn publish(
    s: &Shared,
    rel: String,
    tmp: files::Staged,
    precondition: Precondition,
) -> Result<String, Failure> {
    // Hash the destination outside the lock; only its identity is re-checked
    // while holding it.
    let mut beside = None;
    let expected = match precondition {
        Precondition::New => None,
        Precondition::Beside(hash) => {
            beside = Some(hash);
            None
        }
        Precondition::Verified(stamp) => Some(stamp),
        Precondition::Hash(old) => {
            let (s, rel) = (s.clone(), rel.clone());
            Some(
                blocking(move || match hashed(&s, &rel)? {
                    (hash, stamp) if hash == old => Ok(stamp),
                    _ => Err(CONFLICT),
                })
                .await?,
            )
        }
    };
    let guard = lock_path(&s.locks, &rel).await;
    let s = s.clone();
    blocking(move || {
        let _guard = guard;
        files::resolve(&s.root, &rel).map_err(|_| INVALID)?;
        let at = files::Anchor::new(&s.dir, &rel, false).map_err(|_| INVALID)?;
        let refused = |e: anyhow::Error| match e.downcast_ref::<CommitError>() {
            Some(CommitError::Busy) => IN_USE,
            _ => CONFLICT,
        };
        if let Some(hash) = beside {
            let name = at.commit_beside(tmp, hash.as_deref()).map_err(refused)?;
            return Ok(match rel.rsplit_once('/') {
                Some((folder, _)) => format!("{folder}/{name}"),
                None => name,
            });
        }
        at.commit(tmp, expected.as_ref()).map_err(refused)?;
        Ok(rel)
    })
    .await
}

fn declared(headers: &HeaderMap) -> Result<u64, Failure> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok()?.parse().ok())
        .ok_or((StatusCode::LENGTH_REQUIRED, "Missing file size"))
}

fn space_for(dest: &Path) -> u64 {
    let mut dir = dest.parent();
    while let Some(d) = dir {
        if let Ok(space) = fs2::available_space(d) {
            return space;
        }
        dir = d.parent();
    }
    u64::MAX
}

/// Name of the resumable part file, beside the destination.
fn part_name(rel: &str, hash: &str) -> String {
    let key = hex::encode(Sha256::digest(format!("{}\0{hash}", files::fold(rel))));
    format!(".jalantol-up-{}.part", &key[..16])
}

/// Validate the destination and check free space before accepting a body.
/// Everything after this runs relative to the returned folder handle.
async fn prepare(
    s: &Shared,
    caller: &Caller,
    q: &Params,
    incoming: u64,
) -> Result<files::Anchor, Failure> {
    let (s, rel, replace, keep) = (s.clone(), q.path.clone(), q.old.is_some(), q.keep);
    let reserve = if caller.role == Role::Drop {
        INBOX_RESERVE
    } else {
        1 << 20
    };
    blocking(move || {
        let dest = files::resolve(&s.root, &rel).map_err(|_| INVALID)?;
        let at = files::Anchor::new(&s.dir, &rel, true).map_err(|_| INVALID)?;
        let exists = at.exists().map_err(|_| IO_ERROR)?;
        if exists != replace && !(exists && keep) {
            return Err(CONFLICT);
        }
        if space_for(&dest) < incoming.saturating_add(reserve) {
            return Err(NO_SPACE);
        }
        Ok(at)
    })
    .await
}

#[derive(Serialize)]
struct Offset {
    offset: u64,
}

async fn resume(State(s): State<Shared>, Query(q): Query<Params>) -> Result<Json<Offset>, Failure> {
    let hash = q.stream.or(q.hash).ok_or(INVALID)?;
    blocking(move || {
        files::resolve(&s.root, &q.path).map_err(|_| INVALID)?;
        let part = part_name(&q.path, &hash);
        let offset = files::Anchor::new(&s.dir, &q.path, false)
            .ok()
            .and_then(|at| at.metadata(&part).ok())
            .map_or(0, |m| m.len());
        Ok(Offset { offset })
    })
    .await
    .map(Json)
}

/// The answer to a finished upload. Someone who can only add files is not told
/// the name theirs got: that would say which names are taken.
fn saved(caller: &Caller, path: &str) -> Response {
    let mut response = Response::builder().status(StatusCode::CREATED);
    if caller.role == Role::Write {
        response = response.header(
            "x-jalantol-saved",
            utf8_percent_encode(path, NON_ALPHANUMERIC).to_string(),
        );
    }
    response.body(Body::empty()).unwrap()
}

async fn upload(
    State(s): State<Shared>,
    Extension(caller): Extension<Caller>,
    Query(mut q): Query<Params>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Failure> {
    if caller.role == Role::Drop {
        if q.old.is_some() {
            return Err(SEND_ONLY);
        }
        q.keep = true;
    }
    let _permit = s.uploads.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let mut size = declared(&headers)?;
    let streamed = q.stream.is_some();
    if streamed {
        size = size
            .checked_sub(TRAILER)
            .ok_or((StatusCode::BAD_REQUEST, "Missing checksum"))?;
    }
    let total = q.size.unwrap_or(size);
    let paid = toll(&s, &caller, q.offer.as_deref(), total)?;
    let mut incoming = Incoming::new(body, s.idle);
    let (tmp, hash) = if q.offset.is_some() {
        receive_part(&s, &caller, &q, &mut incoming, size).await?
    } else {
        receive_whole(&s, &caller, &q, &mut incoming, size).await?
    };
    let precondition = match q.old {
        Some(old) => Precondition::Hash(old),
        None if q.keep => Precondition::Beside(hash),
        None => Precondition::New,
    };
    let path = publish(&s, q.path, tmp, precondition).await?;
    paid.arrived();
    s.arrived(&caller, &path, total);
    Ok(saved(&caller, &path))
}

/// Reads the checksum that ends a streamed upload and compares it with what arrived.
async fn trailer(incoming: &mut Incoming, digest: Sha256) -> Result<String, Failure> {
    let sent = incoming.take(TRAILER as usize).await?;
    let hash = hex::encode(digest.finalize());
    // A sender whose file changed while it was read sends a checksum that
    // cannot match.
    if sent != hash.as_bytes() {
        return Err(CHANGED);
    }
    Ok(hash)
}

/// Continues a resumable upload in its part file and returns it once complete.
async fn receive_part(
    s: &Shared,
    caller: &Caller,
    q: &Params,
    incoming: &mut Incoming,
    size: u64,
) -> Result<(files::Staged, Option<String>), Failure> {
    let offset = q.offset.unwrap_or(0);
    let token = q.stream.clone().or(q.hash.clone()).ok_or(INVALID)?;
    if q.size != Some(offset.saturating_add(size)) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Resumable uploads need matching size and offset",
        ));
    }
    let at = Arc::new(prepare(s, caller, q, size).await?);
    let part = part_name(&q.path, &token);
    // Two writers appending to one part file would corrupt it.
    // The sender of a broken connection often returns before the host noticed
    // the break, so wait for it a moment, then ask to retry.
    let lock = format!("\0{}\0{part}", q.path);
    let since = Instant::now();
    let _writing = loop {
        if let Some(held) = try_lock_path(&s.locks, &lock) {
            break held;
        }
        if since.elapsed() > Duration::from_secs(3) {
            return Err((StatusCode::LOCKED, "This upload is already in progress"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // An open part file is never swept, however long the upload runs.
    let _live = files::Live::new(&part);
    let (target, name) = (at.clone(), part.clone());
    let streamed = q.stream.is_some();
    let (file, digest) = blocking(move || {
        let mut file = target.part(&name).map_err(|_| IO_ERROR)?;
        let have = file.metadata().map_err(|_| IO_ERROR)?.len();
        if have < offset {
            return Err((
                StatusCode::RANGE_NOT_SATISFIABLE,
                "Upload offset is ahead of the host",
            ));
        }
        file.set_len(offset).map_err(|_| IO_ERROR)?;
        // A streamed upload is hashed as it arrives, after what is here already.
        let digest = if streamed {
            Some(files::digest_of(&mut file).map_err(|_| IO_ERROR)?)
        } else {
            None
        };
        file.seek(SeekFrom::Start(offset)).map_err(|_| IO_ERROR)?;
        Ok((file, digest))
    })
    .await?;
    let mut digest = digest;
    let mut writer = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::from_std(file));
    let received = incoming.copy(size, &mut writer, digest.as_mut()).await;
    // Keep what arrived, so the client can continue from here.
    let flushed = writer.flush().await;
    let _ = writer.get_ref().sync_data().await;
    drop(writer);
    received?;
    flushed.map_err(|_| IO_ERROR)?;
    let hash = match digest {
        Some(digest) => match trailer(incoming, digest).await {
            Ok(hash) => Some(hash),
            Err(e) => {
                // These bytes can never become the file: start over next time.
                if e == CHANGED {
                    let _ = at.adopt(&part);
                }
                return Err(e);
            }
        },
        None => None,
    };
    incoming.finish().await?;
    blocking(move || {
        let tmp = at.adopt(&part).map_err(|_| IO_ERROR)?;
        match hash {
            Some(hash) => Ok((tmp, Some(hash))),
            None if tmp.hash().ok().as_deref() == Some(token.as_str()) => Ok((tmp, Some(token))),
            None => Err(CHANGED),
        }
    })
    .await
}

async fn receive_whole(
    s: &Shared,
    caller: &Caller,
    q: &Params,
    incoming: &mut Incoming,
    size: u64,
) -> Result<(files::Staged, Option<String>), Failure> {
    let at = prepare(s, caller, q, size).await?;
    let tmp = blocking(move || {
        let tmp = at.stage().map_err(|_| IO_ERROR)?;
        let _ = fs2::FileExt::allocate(tmp.as_file(), size);
        Ok(tmp)
    })
    .await?;
    let file = tokio::fs::File::from_std(tmp.reopen().map_err(|_| IO_ERROR)?);
    let mut writer = tokio::io::BufWriter::with_capacity(1 << 20, file);
    let mut digest = Sha256::new();
    let hashing = q.stream.is_some() || q.hash.is_some() || q.keep;
    incoming
        .copy(size, &mut writer, hashing.then_some(&mut digest))
        .await?;
    let hash = if q.stream.is_some() {
        Some(trailer(incoming, digest).await?)
    } else {
        let hash = hashing.then(|| hex::encode(digest.finalize()));
        if q.hash.is_some() && q.hash != hash {
            return Err(CHANGED);
        }
        hash
    };
    incoming.finish().await?;
    writer.flush().await.map_err(|_| IO_ERROR)?;
    Ok((tmp, hash))
}

/// One file of a [`batch`], ahead of its bytes.
#[derive(Serialize, Deserialize)]
pub struct Item {
    pub path: String,
    pub size: u64,
    pub hash: String,
}

/// What became of one file of a batch: empty when it arrived.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Outcome {
    pub status: u16,
    pub error: String,
}

/// Many small files in one request, so a folder of them does not wait for a
/// round trip and a disk flush each. Body, per file: 4-byte big-endian length,
/// JSON [`Item`], the bytes. Each file succeeds or fails on its own.
async fn batch(
    State(s): State<Shared>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<Params>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Vec<Outcome>>, Failure> {
    let bad = (StatusCode::BAD_REQUEST, "Invalid batch");
    let _permit = s.uploads.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let mut left = declared(&headers)?;
    let mut incoming = Incoming::new(body, s.idle);
    let keep = q.keep || caller.role == Role::Drop;
    let writers = Arc::new(Semaphore::new(BATCH_WRITERS));
    let mut tasks = vec![];
    while left > 0 {
        if tasks.len() >= BATCH_FILES {
            return Err(bad);
        }
        let head = incoming.take(4).await?;
        let n = u32::from_be_bytes(head.try_into().unwrap()) as usize;
        if n > 64 << 10 {
            return Err(bad);
        }
        let item: Item = serde_json::from_slice(&incoming.take(n).await?).map_err(|_| bad)?;
        if item.size > BATCH_FILE {
            return Err(bad);
        }
        left = left.checked_sub(4 + n as u64 + item.size).ok_or(bad)?;
        // Waits here while the disk is behind, so memory stays bounded.
        let writing = writers
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| IO_ERROR)?;
        let data = incoming.take(item.size as usize).await?;
        let (s, caller, offer) = (s.clone(), caller.clone(), q.offer.clone());
        tasks.push(tokio::spawn(async move {
            let _writing = writing;
            take_item(&s, &caller, offer.as_deref(), item, data, keep).await
        }));
    }
    incoming.finish().await?;
    let mut done = Vec::with_capacity(tasks.len());
    for task in tasks {
        done.push(match task.await.map_err(|_| IO_ERROR)? {
            Ok(()) => Outcome::default(),
            Err((status, error)) => Outcome {
                status: status.as_u16(),
                error: error.into(),
            },
        });
    }
    Ok(Json(done))
}

async fn take_item(
    s: &Shared,
    caller: &Caller,
    offer: Option<&str>,
    item: Item,
    data: Vec<u8>,
    keep: bool,
) -> Result<(), Failure> {
    if hex::encode(Sha256::digest(&data)) != item.hash {
        return Err(CHANGED);
    }
    let paid = toll(s, caller, offer, item.size)?;
    let q = Params {
        path: item.path,
        keep,
        ..Params::default()
    };
    let at = prepare(s, caller, &q, item.size).await?;
    let tmp = blocking(move || {
        let tmp = at.stage().map_err(|_| IO_ERROR)?;
        tmp.as_file().write_all(&data).map_err(|_| IO_ERROR)?;
        Ok(tmp)
    })
    .await?;
    let how = if keep {
        Precondition::Beside(Some(item.hash))
    } else {
        Precondition::New
    };
    let path = publish(s, q.path, tmp, how).await?;
    paid.arrived();
    s.arrived(caller, &path, item.size);
    Ok(())
}

async fn chunk_list(
    State(s): State<Shared>,
    Query(q): Query<Params>,
) -> Result<Json<files::Chunks>, Failure> {
    let permit = s
        .scans
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| IO_ERROR)?;
    blocking(move || {
        let _permit = permit;
        let (file, stamp) = open(&s, &q.path)?;
        let lists = || s.chunks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, _, c)) = lists()
            .iter()
            .find(|(p, st, _)| *p == q.path && *st == stamp)
        {
            return Ok(c.clone());
        }
        let mut reader = io::BufReader::with_capacity(1 << 20, file);
        let chunks = files::chunks_of(&mut reader).map_err(|_| IO_ERROR)?;
        let file = reader.into_inner();
        if !file.metadata().is_ok_and(|m| Stamp::of(&m) == stamp) || chunks.size != stamp.size {
            return Err(CHANGED);
        }
        s.cache.put(&q.path, stamp, chunks.hash.clone());
        let mut lists = lists();
        if lists.len() >= CHUNK_LISTS {
            lists.pop_front();
        }
        lists.push_back((q.path, stamp, chunks.clone()));
        Ok(chunks)
    })
    .await
    .map(Json)
}

/// Assemble a new version from ranges of the old one plus uploaded bytes.
/// Body: 4-byte big-endian length, JSON `{"ops":[...]}` of [`DeltaOp`], then the
/// bytes of every `data` op in order.
#[derive(Deserialize, Serialize)]
pub struct Recipe {
    pub ops: Vec<DeltaOp>,
}

async fn delta(
    State(s): State<Shared>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<Params>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, Failure> {
    let _permit = s.uploads.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let bad = (StatusCode::BAD_REQUEST, "Invalid delta");
    let (Some(hash), Some(old), Some(size)) = (q.hash.clone(), q.old.clone(), q.size) else {
        return Err(bad);
    };
    let length = declared(&headers)?;
    let mut incoming = Incoming::new(body, s.idle);
    let head = incoming.take(4).await?;
    let n = u32::from_be_bytes(head.try_into().unwrap()) as usize;
    if n > 16 << 20 {
        return Err(bad);
    }
    let recipe: Recipe = serde_json::from_slice(&incoming.take(n).await?).map_err(|_| bad)?;
    let (mut total, mut data) = (0u64, 0u64);
    for op in &recipe.ops {
        let len = match *op {
            DeltaOp::Copy(_, len) => len,
            DeltaOp::Data(len) => {
                data = data.saturating_add(len);
                len
            }
        };
        total = total.saturating_add(len);
    }
    if total != size || data.saturating_add(4 + n as u64) != length {
        return Err(bad);
    }
    let at = prepare(&s, &caller, &q, size).await?;
    let (s2, rel) = (s.clone(), q.path.clone());
    let (old_file, stamp, tmp) = blocking(move || {
        let (file, stamp) = open(&s2, &rel)?;
        match hashed(&s2, &rel) {
            Ok((h, st)) if h == old && st == stamp => {}
            _ => return Err(CONFLICT),
        }
        let tmp = at.stage().map_err(|_| IO_ERROR)?;
        let _ = fs2::FileExt::allocate(tmp.as_file(), size);
        Ok((file, stamp, tmp))
    })
    .await?;
    if recipe.ops.iter().any(|op| match *op {
        DeltaOp::Copy(offset, len) => offset.checked_add(len).is_none_or(|end| end > stamp.size),
        DeltaOp::Data(_) => false,
    }) {
        return Err(bad);
    }
    let mut source = tokio::fs::File::from_std(old_file);
    let file = tokio::fs::File::from_std(tmp.reopen().map_err(|_| IO_ERROR)?);
    let mut writer = tokio::io::BufWriter::with_capacity(1 << 20, file);
    for op in recipe.ops {
        match op {
            DeltaOp::Copy(offset, len) => {
                source
                    .seek(SeekFrom::Start(offset))
                    .await
                    .map_err(|_| IO_ERROR)?;
                let copied = tokio::io::copy(
                    &mut tokio::io::AsyncReadExt::take(&mut source, len),
                    &mut writer,
                )
                .await
                .map_err(|_| IO_ERROR)?;
                if copied != len {
                    return Err(CONFLICT);
                }
            }
            DeltaOp::Data(len) => incoming.copy(len, &mut writer, None).await?,
        }
    }
    incoming.finish().await?;
    writer.flush().await.map_err(|_| IO_ERROR)?;
    drop(writer);
    let source = source.into_std().await;
    let tmp = blocking(move || {
        if !source.metadata().is_ok_and(|m| Stamp::of(&m) == stamp) {
            return Err(CONFLICT);
        }
        if tmp.hash().ok().as_deref() != Some(hash.as_str()) {
            return Err(CHANGED);
        }
        Ok(tmp)
    })
    .await?;
    let path = publish(&s, q.path, tmp, Precondition::Verified(stamp)).await?;
    s.arrived(&caller, &path, size);
    Ok(StatusCode::CREATED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_shown_without_the_verbatim_prefix() {
        assert_eq!(shown(Path::new(r"\\?\D:\Berbagi")), r"D:\Berbagi");
        assert_eq!(shown(Path::new(r"\\?\UNC\nas\share")), r"\\nas\share");
        assert_eq!(
            shown(Path::new("/home/nama/hasil-training")),
            "/home/nama/hasil-training"
        );
    }

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(k.clone(), v.parse().unwrap());
        }
        h
    }

    #[test]
    fn ranges() {
        let r = |v: &str| wanted(&headers(&[(header::RANGE, v)]), 10, Some("\"e\""));
        assert_eq!(r("bytes=2-4"), Want::Part(2, 4));
        assert_eq!(r("bytes=2-"), Want::Part(2, 9));
        assert_eq!(r("bytes=-3"), Want::Part(7, 9));
        assert_eq!(r("bytes=5-100"), Want::Part(5, 9));
        assert_eq!(r("bytes=10-"), Want::Unsatisfiable);
        assert_eq!(r("bytes=4-2"), Want::Unsatisfiable);
        assert_eq!(r("bytes=0-1,4-5"), Want::Full);
        assert_eq!(r("items=1-2"), Want::Full);
        let stale = headers(&[(header::RANGE, "bytes=2-"), (header::IF_RANGE, "\"old\"")]);
        assert_eq!(wanted(&stale, 10, Some("\"e\"")), Want::Full);
        let fresh = headers(&[(header::RANGE, "bytes=2-"), (header::IF_RANGE, "\"e\"")]);
        assert_eq!(wanted(&fresh, 10, Some("\"e\"")), Want::Part(2, 9));
        assert!(matches(
            &headers(&[(header::IF_MATCH, "\"a\", \"e\"")]),
            Some("\"e\"")
        ));
        assert!(!matches(
            &headers(&[(header::IF_MATCH, "\"a\"")]),
            Some("\"e\"")
        ));
        assert!(!matches(&headers(&[(header::IF_MATCH, "\"a\"")]), None));
        assert!(matches(&HeaderMap::new(), None));
    }

    #[test]
    fn torn_reads_never_complete() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("f");
        std::fs::write(&path, vec![1; 600_000]).unwrap();
        let open = || {
            let file = std::fs::File::open(&path).unwrap();
            let stamp = Stamp::of(&file.metadata().unwrap());
            (file, stamp)
        };
        let (file, stamp) = open();
        let mut got = 0;
        let mut failed = false;
        pump(file, 0, 600_000, stamp, |item| {
            match item {
                Ok(b) => got += b.len(),
                Err(_) => failed = true,
            }
            true
        });
        assert_eq!((got, failed), (600_000, false));
        let (file, stamp) = open();
        let (mut got, mut failed, mut first) = (0, false, true);
        pump(file, 0, 600_000, stamp, |item| {
            if first {
                first = false;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(5))
                    .unwrap();
            }
            match item {
                Ok(b) => got += b.len(),
                Err(_) => failed = true,
            }
            true
        });
        assert!(failed && got < 600_000, "{got}");
    }

    /// HTTP framing keeps a body to its Content-Length, so this guard is only
    /// reachable through a body that yields more than was declared.
    #[tokio::test]
    async fn bodies_longer_than_declared_are_refused() {
        let mut incoming = Incoming::new(Body::from("abcdef"), Duration::from_secs(1));
        let mut out = Vec::new();
        incoming.copy(3, &mut out, None).await.unwrap();
        assert_eq!(out, b"abc");
        assert_eq!(incoming.finish().await, Err(TOO_LARGE));
    }

    /// Stopping refuses new connections, lets an open upload finish and publish,
    /// then returns.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_finishes_open_uploads_then_stops() {
        use tokio::io::AsyncReadExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            root.clone(),
            listener,
            Options {
                token: "k".into(),
                fixed: false,
                write: true,
                inbox: false,
                ask: false,
                qr: false,
                desk: Desk::None,
                access: Access::none(),
                answers: None,
            },
            Arc::new(AtomicBool::new(false)),
            async {
                let _ = stopped.await;
            },
        ));
        let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        socket
            .write_all(
                format!(
                    "PUT /file?path=a HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer k\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!server.is_finished(), "stopped before the upload finished");
        socket.write_all(b"world").await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 201"), "{response}");
        tokio::time::timeout(Duration::from_secs(12), server)
            .await
            .expect("server stops")
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("a")).unwrap(),
            "helloworld"
        );
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }

    #[test]
    fn connections_are_limited_per_address_and_in_total() {
        let open = Arc::new(Connections::default());
        let ip = |n: u8| IpAddr::from([100, 64, 0, n]);
        let mut held: Vec<Slot> = (0..MAX_PER_ADDRESS)
            .map(|_| Connections::admit(&open, ip(1)).unwrap())
            .collect();
        assert!(Connections::admit(&open, ip(1)).is_none());
        // Another device still gets in, until the share is full.
        for n in 2..=4 {
            held.extend((0..MAX_PER_ADDRESS).map(|_| Connections::admit(&open, ip(n)).unwrap()));
        }
        assert_eq!(held.len(), MAX_CONNECTIONS);
        assert!(Connections::admit(&open, ip(5)).is_none());
        held.pop();
        assert!(Connections::admit(&open, ip(5)).is_some());
        drop(held);
        assert!(open.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn path_locks_are_released() {
        let map = LockMap::default();
        let a = lock_path(&map, "Dir/File.txt").await;
        let pending = tokio::spawn({
            let map = map.clone();
            async move { lock_path(&map, "dir/file.TXT").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!pending.is_finished());
        let other = lock_path(&map, "elsewhere").await;
        assert!(try_lock_path(&map, "ELSEWHERE").is_none());
        drop(a);
        let b = pending.await.unwrap();
        drop((b, other));
        assert!(map.lock().unwrap().is_empty());
    }
}
