pub(crate) mod web;

use crate::files::{self, CommitError, DeltaOp, Stamp};
use anyhow::{Context, Result};
use axum::response::IntoResponse;
use axum::{
    Form, Json, Router,
    body::{Body, Bytes},
    extract::{Path as AxumPath, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post},
};
use base64::Engine;
use http_body_util::BodyExt;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    sync::{OwnedMutexGuard, Semaphore, broadcast},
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
pub const FEATURES: &str = "tree,range,resume,delta,small,trash,ping,media,events,guest";
/// Scoped single-file media stream ticket limits.
const MEDIA_TICKET_TTL: Duration = Duration::from_secs(15 * 60);
const MEDIA_TICKET_MAX_LIFE: Duration = Duration::from_secs(4 * 3600);
const MEDIA_TICKET_CAP: usize = 256;
/// Scoped single-file guest link limits (read-only download/preview without master key).
const GUEST_TICKET_DEFAULT_SECS: u64 = 3600;
const GUEST_TICKET_MIN_SECS: u64 = 300;
const GUEST_TICKET_MAX_SECS: u64 = 24 * 3600;
const GUEST_TICKET_CAP: usize = 128;

struct MediaTicket {
    path: String,
    expires_at: Instant,
    max_expires_at: Instant,
    last_used: Instant,
}

/// Grace window allowing multi-range continuations (`Range: bytes=N-...`, `N > 0`)
/// to finish after a `max_downloads` guest link hits its limit (e.g. Safari/PDF viewers).
const GUEST_CONT_GRACE: Duration = Duration::from_secs(60);

struct GuestTicket {
    path: String,
    expires_at: Instant,
    max_downloads: Option<u32>,
    downloads: u32,
    last_download: Option<Instant>,
}

impl GuestTicket {
    fn is_exhausted(&self) -> bool {
        self.max_downloads.is_some_and(|m| self.downloads >= m)
    }

    fn is_alive(&self, now: Instant) -> bool {
        self.expires_at > now
            && (!self.is_exhausted()
                || self
                    .last_download
                    .is_some_and(|t| now.saturating_duration_since(t) < GUEST_CONT_GRACE))
    }
}

/// Simple token-bucket rate limiter shared across active transfers (bytes/sec).
pub struct RateLimiter {
    bytes_per_sec: f64,
    burst: f64,
    state: std::sync::Mutex<(f64, Instant)>,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec.max(16 * 1024) as f64;
        let burst = rate.clamp(64.0 * 1024.0, 2.0 * 1024.0 * 1024.0);
        Self {
            bytes_per_sec: rate,
            burst,
            state: std::sync::Mutex::new((burst, Instant::now())),
        }
    }

    fn reserve(&self, bytes: u64) -> Duration {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let elapsed = now.duration_since(guard.1).as_secs_f64();
        guard.0 = (guard.0 + elapsed * self.bytes_per_sec).min(self.burst);
        guard.1 = now;
        guard.0 = (guard.0 - bytes as f64).max(-self.bytes_per_sec * 5.0);
        if guard.0 < 0.0 {
            Duration::from_secs_f64((-guard.0 / self.bytes_per_sec).min(5.0))
        } else {
            Duration::ZERO
        }
    }

    pub fn throttle_blocking(&self, bytes: u64) {
        let wait = self.reserve(bytes);
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }

    pub async fn throttle(&self, bytes: u64) {
        let wait = self.reserve(bytes);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

/// Parses human bandwidth strings like `10M`, `500K`, `2.5MB`, `10` (MB/s) into bytes/sec.
pub fn parse_rate(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_uppercase();
    let s = s.strip_suffix("/S").unwrap_or(&s).trim();
    if s.is_empty() {
        return Err("Enter a rate like 10M, 500K, or 25 (MB/s).".into());
    }
    let (num, mult) = if let Some(n) = s.strip_suffix("GB").or_else(|| s.strip_suffix('G')) {
        (n, 1_000_000_000.0)
    } else if let Some(n) = s.strip_suffix("MB").or_else(|| s.strip_suffix('M')) {
        (n, 1_000_000.0)
    } else if let Some(n) = s.strip_suffix("KB").or_else(|| s.strip_suffix('K')) {
        (n, 1_000.0)
    } else if let Some(n) = s.strip_suffix('B') {
        (n, 1.0)
    } else {
        // Plain number defaults to MB/s for convenience (`--limit 10` = 10 MB/s).
        (s, 1_000_000.0)
    };
    let val: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("Invalid speed limit {raw:?}. Use e.g. 10M, 500K, or 25."))?;
    if !val.is_finite() || val <= 0.0 {
        return Err("Speed limit must be greater than zero.".into());
    }
    let bytes = (val * mult).round();
    if bytes < 16_384.0 {
        return Err("Speed limit must be at least 16K/s.".into());
    }
    Ok(bytes.min(u64::MAX as f64) as u64)
}
/// Upload slots. A small file takes one; anything else takes `LARGE_SLOTS`, so
/// four large uploads or 32 small ones can run at once.
const UPLOAD_SLOTS: u32 = 32;
const LARGE_SLOTS: u32 = 8;
/// Downloads of files up to this size get a digest even when it is not cached.
const HASH_ON_DEMAND: u64 = 1 << 30;
const CHUNK_LISTS: usize = 8;

type LockMap = Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

/// Behavior modifiers for [`serve`].
#[derive(Clone, Copy, Default)]
pub struct ServeOptions {
    pub write: bool,
    /// Quick-drop inbox: allow uploads only; forbid listing and downloads.
    pub drop_only: bool,
    /// Stop the share automatically after one completed download.
    pub once: bool,
    /// Stop the share automatically after N completed downloads (`--max-downloads`).
    pub max_downloads: Option<u64>,
    /// Print a terminal QR code for the share URL.
    pub qr: bool,
    /// Unix timestamp (seconds) when `--for` will automatically stop the share.
    pub expires_at: Option<u64>,
    /// Optional transfer speed cap in bytes per second (`--limit`).
    pub rate_limit: Option<u64>,
}

struct Share {
    paused: Arc<AtomicBool>,
    root: PathBuf,
    // Opens below the share go through this capability, so a path component
    // swapped for a link after validation still cannot escape the folder.
    dir: cap_std::fs::Dir,
    token: String,
    write: bool,
    drop_only: bool,
    max_downloads: Option<(u64, Arc<tokio::sync::Notify>)>,
    expires_at: Option<u64>,
    downloads: std::sync::atomic::AtomicU64,
    uploads_done: std::sync::atomic::AtomicU64,
    bytes_sent: std::sync::atomic::AtomicU64,
    bytes_received: std::sync::atomic::AtomicU64,
    host: String,
    scans: Arc<Semaphore>,
    archives: Arc<Semaphore>,
    uploads: Arc<Semaphore>,
    locks: LockMap,
    cache: files::HashCache,
    /// This share's identity on this computer, sent with every listing.
    uid: Option<String>,
    chunks: std::sync::Mutex<VecDeque<(String, Stamp, files::Chunks)>>,
    media_tickets: std::sync::Mutex<HashMap<String, MediaTicket>>,
    guest_tickets: std::sync::Mutex<HashMap<String, GuestTicket>>,
    events: broadcast::Sender<String>,
    sse_slots: Arc<Semaphore>,
    shutdown: Arc<tokio::sync::Notify>,
    limiter: Option<Arc<RateLimiter>>,
    idle: Duration,
}

fn notify_event(s: &Share, payload: serde_json::Value) {
    let _ = s.events.send(payload.to_string());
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
const READ_ONLY: Failure = (
    StatusCode::FORBIDDEN,
    "Read-only share. Restart with --write to upload",
);
const DROP_ONLY: Failure = (
    StatusCode::FORBIDDEN,
    "Drop-only inbox: uploads are allowed, browsing and downloads are disabled",
);

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    root: PathBuf,
    listener: tokio::net::TcpListener,
    token: String,
    // A fixed key (JALANTOL_TOKEN, a key file) is not printed, only where it
    // came from: service logs keep the banner.
    fixed: Option<String>,
    opts: ServeOptions,
    paused: Arc<AtomicBool>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let write = opts.write || opts.drop_only;
    let local = listener.local_addr()?;
    let host = if local.port() == 80 {
        local.ip().to_string()
    } else {
        local.to_string()
    };
    let mode = if opts.drop_only {
        "drop-only inbox"
    } else if write {
        "read + write"
    } else {
        "read only"
    };
    let max_dl = opts.max_downloads.or_else(|| opts.once.then_some(1));
    let max_dl_notify = max_dl.map(|n| (n, Arc::new(tokio::sync::Notify::new())));
    let dir = cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority())
        .context("open the shared folder")?;
    let idle = std::env::var("JALANTOL_UPLOAD_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let state = Arc::new(Share {
        paused,
        cache: files::HashCache::for_share(&root),
        uid: crate::state::share_uid(&root),
        root,
        dir,
        token,
        write,
        drop_only: opts.drop_only,
        max_downloads: max_dl_notify.clone(),
        expires_at: opts.expires_at,
        downloads: Default::default(),
        uploads_done: Default::default(),
        bytes_sent: Default::default(),
        bytes_received: Default::default(),
        host,
        scans: Arc::new(Semaphore::new(1)),
        archives: Arc::new(Semaphore::new(2)),
        uploads: Arc::new(Semaphore::new(UPLOAD_SLOTS as usize)),
        locks: LockMap::default(),
        chunks: Default::default(),
        media_tickets: Default::default(),
        guest_tickets: Default::default(),
        events: broadcast::channel(64).0,
        sse_slots: Arc::new(Semaphore::new(32)),
        shutdown: Arc::new(tokio::sync::Notify::new()),
        limiter: opts.rate_limit.map(|bps| Arc::new(RateLimiter::new(bps))),
        idle: Duration::from_secs(idle),
    });
    let key = match fixed {
        Some(source) => format!(
            "{source} (fingerprint {})",
            crate::keystore::fingerprint(&state.token)
        ),
        None => state.token.clone(),
    };
    let cli_host = state.host.strip_suffix(":7433").unwrap_or(&state.host);
    let local_hint = if local.ip().is_loopback() {
        "\nLocal preview only — add --tailscale to share with other devices."
    } else {
        ""
    };
    let client_hint = if opts.drop_only {
        format!("jalantol send {cli_host} <file>")
    } else {
        format!("jalantol ls {cli_host}  |  jalantol sync {cli_host} <folder>")
    };
    let mut extras = Vec::new();
    if let Some(n) = max_dl {
        if n == 1 {
            extras.push("stops after 1 download".to_owned());
        } else {
            extras.push(format!("stops after {n} downloads"));
        }
    }
    if let Some(exp) = opts.expires_at {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let rem = exp.saturating_sub(now);
        if rem > 0 {
            let label = if rem >= 3600 {
                let h = rem / 3600;
                let m = (rem % 3600).div_ceil(60);
                if m > 0 {
                    format!("{h}h {m}m")
                } else {
                    format!("{h}h")
                }
            } else if rem >= 60 {
                format!("{}m", rem.div_ceil(60))
            } else {
                format!("{rem}s")
            };
            extras.push(format!("stops in {label}"));
        }
    }
    if let Some(bps) = opts.rate_limit {
        extras.push(format!("limit {}/s", crate::client::size(bps)));
    }
    let mode_line = if extras.is_empty() {
        mode.to_owned()
    } else {
        format!("{mode} · {}", extras.join(" · "))
    };
    println!(
        "Jalantol  |  {mode_line}\nFolder: {}\nOpen: http://{}/\nAccess key: {key}\nClient: {client_hint}{local_hint}\nPress Ctrl+C to stop.",
        shown(&state.root),
        state.host,
    );
    if opts.qr {
        let share_url = format!("http://{}/", state.host);
        if let Some(code) = crate::qr::terminal(&share_url) {
            print!("\n{code}");
            if local.ip().is_loopback() {
                println!(
                    "Note: 127.0.0.1 is local-only — add --tailscale to scan from your phone."
                );
            }
        } else {
            println!("QR code skipped: address is too long for a compact terminal QR.");
        }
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
            crate::runlog::keep_log_small();
            // What `sync --two-way --delete` moved here a month ago.
            let s = sweep.clone();
            let _ = spawn_blocking(move || {
                let _ = files::empty_trash_confined(&s.dir, files::TRASH_DAYS);
                files::HashCache::sweep_stale_caches(Duration::from_secs(60 * 86_400));
                s.cache.prune_missing(&files::Source::Confined(&s.dir));
                let _ = s.cache.save();
            })
            .await;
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
            "/qr.js",
            get(async |h: HeaderMap| {
                web::asset(&h, "text/javascript", include_str!("../web/drive/qr.js"))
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
        .route("/stats", get(stats))
        .route("/events", get(share_events))
        .route("/ping", get(ping))
        .route("/list", get(list))
        .route("/file", get(download).put(upload).delete(trash))
        .route("/resume", get(resume))
        .route("/chunks", get(chunk_list))
        .route("/delta", post(delta))
        .route("/download", post(browser_download))
        .route("/archive", post(web::archive))
        .route("/media-ticket", post(issue_media_ticket))
        .route("/stream/{ticket}", get(stream_ticket))
        .route("/guest-link", post(issue_guest_link))
        .route("/guest-links", get(list_guest_links))
        .route("/guest-link/{ticket}", delete(revoke_guest_link))
        .route("/g/{ticket}", get(guest_download))
        .layer(web::compression())
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state.clone());
    let stop_events = state.shutdown.clone();
    let stop = async move {
        if let Some((limit, notify)) = max_dl_notify {
            tokio::select! {
                () = shutdown => {}
                () = notify.notified() => {
                    if limit == 1 {
                        eprintln!("One download completed (--once); stopping share.");
                    } else {
                        eprintln!("Reached download limit ({limit}); stopping share.");
                    }
                }
            }
        } else {
            shutdown.await;
        }
        stop_events.notify_waiters();
    };
    run(listener, app, stop).await;
    sweeper.abort();
    let dl = state.downloads.load(Ordering::Relaxed);
    let ul = state.uploads_done.load(Ordering::Relaxed);
    let sent = state.bytes_sent.load(Ordering::Relaxed);
    let recv = state.bytes_received.load(Ordering::Relaxed);
    if dl > 0 || ul > 0 {
        eprintln!(
            "Session summary: {} ({} sent), {} ({} received).",
            crate::client::count(dl as usize, "download", "downloads"),
            crate::client::size(sent),
            crate::client::count(ul as usize, "upload", "uploads"),
            crate::client::size(recv),
        );
    }
    let _ = spawn_blocking(move || state.cache.save()).await;
    Ok(())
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
    let slots = Arc::new(Semaphore::new(128));
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((tcp, _)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    drop(tcp);
                    continue;
                };
                let _ = tcp.set_nodelay(true);
                let connection = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(30))
                    .serve_connection(TokioIo::new(tcp), TowerToHyperService::new(app.clone()));
                let connection = graceful.watch(connection);
                tokio::spawn(async move {
                    let _permit = permit;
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

async fn guard(State(s): State<Shared>, req: Request, next: Next) -> Result<Response, Failure> {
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
    if !req.uri().path().starts_with("/stream/")
        && !req.uri().path().starts_with("/g/")
        && !matches!(
            req.uri().path(),
            "/" | "/app.js"
                | "/hash-worker.js"
                | "/qr.js"
                | "/style.css"
                | "/tokens.css"
                | "/components.css"
                | "/favicon.svg"
                | "/download"
                | "/archive"
        )
    {
        let key = bearer(headers).ok_or(DENIED)?;
        if !bool::from(s.token.as_bytes().ct_eq(key.as_bytes())) {
            return Err(DENIED);
        }
        // Someone with the key uses the share: on battery, the computer
        // stays awake a while. Loading the page alone does not count.
        crate::awake::touch();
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
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; img-src 'self' blob:; frame-src 'self' blob:; media-src 'self' blob:; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'self'"
            .parse()
            .unwrap(),
    );
    h.insert("x-jalantol-features", HeaderValue::from_static(FEATURES));
    Ok(response)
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
    /// Browser listings: page size, name filter, order and subfolder search.
    limit: Option<usize>,
    q: String,
    sort: String,
    deep: bool,
    /// Throughput probe payload size for `GET /ping?bytes=N` (capped at 4 MiB).
    bytes: Option<usize>,
    /// Inline preview flag for `GET /g/{ticket}?inline=1` (or `true`).
    inline: Option<String>,
    /// Bypass server HashCache to re-hash files from disk (used by `jalantol verify`).
    fresh: bool,
    /// When `false`, skip computing SHA-256 digests on recursive listings (`jalantol ls -r`).
    hashes: Option<bool>,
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

async fn stats(State(s): State<Shared>) -> Json<serde_json::Value> {
    let dl = s.downloads.load(Ordering::Relaxed);
    Json(serde_json::json!({
        "downloads": dl,
        "uploads": s.uploads_done.load(Ordering::Relaxed),
        "bytes_sent": s.bytes_sent.load(Ordering::Relaxed),
        "bytes_received": s.bytes_received.load(Ordering::Relaxed),
        "expires_at": s.expires_at,
        "once": s.max_downloads.as_ref().is_some_and(|(n, _)| *n == 1),
        "max_downloads": s.max_downloads.as_ref().map(|(n, _)| *n),
        "downloads_remaining": s.max_downloads.as_ref().map(|(n, _)| n.saturating_sub(dl)),
    }))
}

const PING_MAX_BYTES: usize = 4 * 1024 * 1024;
static ZERO_CHUNK: [u8; 65_536] = [0u8; 65_536];

/// Authenticated latency and throughput probe (zero disk I/O, zero heap alloc).
async fn ping(Query(q): Query<Params>) -> Response {
    let total = q.bytes.unwrap_or(0).min(PING_MAX_BYTES);
    if total == 0 {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, 0)
            .body(Body::empty())
            .unwrap();
    }
    let full = total / ZERO_CHUNK.len();
    let rem = total % ZERO_CHUNK.len();
    let stream = tokio_stream::iter(
        (0..full)
            .map(|_| Ok::<Bytes, io::Error>(Bytes::from_static(&ZERO_CHUNK)))
            .chain(
                (rem > 0).then(|| Ok::<Bytes, io::Error>(Bytes::from_static(&ZERO_CHUNK[..rem]))),
            ),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, total)
        .body(Body::from_stream(stream))
        .unwrap()
}

/// Authenticated Server-Sent Events stream for live folder & stats updates.
async fn share_events(State(s): State<Shared>) -> Result<Response, Failure> {
    let permit = s.sse_slots.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let mut rx = s.events.subscribe();
    let shutdown = s.shutdown.clone();
    let (tx, stream_rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(16);
    tokio::spawn(async move {
        let _permit = permit;
        if tx
            .try_send(Ok(Bytes::from_static(b": connected\n\n")))
            .is_err()
        {
            return;
        }
        let mut ping = tokio::time::interval(Duration::from_secs(25));
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await;
        loop {
            tokio::select! {
                () = tx.closed() => break,
                () = shutdown.notified() => break,
                _ = ping.tick() => {
                    if tx.try_send(Ok(Bytes::from_static(b": ping\n\n"))).is_err() {
                        break;
                    }
                }
                msg = rx.recv() => match msg {
                    Ok(payload) => {
                        let frame = format!("data: {payload}\n\n");
                        if tx.try_send(Ok(Bytes::from(frame))).is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if tx
                            .try_send(Ok(Bytes::from_static(b"data: {\"kind\":\"refresh\"}\n\n")))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(stream_rx),
        ))
        .unwrap())
}

async fn list(
    State(s): State<Shared>,
    Query(q): Query<Params>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    if s.drop_only {
        let folder = files::Source::Confined(&s.dir).folder_name(&s.root);
        return Ok(Json(web::Page::drop_only_inbox(
            folder,
            s.expires_at,
            s.max_downloads.as_ref().is_some_and(|(n, _)| *n == 1),
        ))
        .into_response());
    }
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
    let page = blocking(move || {
        let _permit = permit;
        if paged {
            return web::page(&s, &q);
        }
        let source = files::Source::Confined(&s.dir);
        let cache = (!q.fresh).then_some(&s.cache);
        let listing = if q.tree {
            files::tree(&source, &s.root, &q.path, s.write, cache)
        } else if q.hashes == Some(false) {
            files::list_from_unhashed(&source, &s.root, &q.path, q.recursive, s.write)
        } else {
            files::list_from(&source, &s.root, &q.path, q.recursive, s.write, cache)
        };
        if !q.fresh && heavy && q.path.is_empty() && q.hashes != Some(false) {
            let _ = s.cache.save();
        }
        listing
            .map(|mut listing| {
                listing.share_uid = s.uid.clone();
                web::Page::all(listing)
            })
            .map_err(|_| INVALID)
    })
    .await?;
    if paged {
        let tag = page.etag();
        let fresh = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|c| c.trim() == tag));
        if fresh {
            return Ok(Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, tag)
                .header(header::CACHE_CONTROL, "private, no-cache")
                .body(Body::empty())
                .unwrap());
        }
        let mut resp = Json(page).into_response();
        if let Ok(hv) = HeaderValue::from_str(&tag) {
            resp.headers_mut().insert(header::ETAG, hv);
        }
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-cache"),
        );
        return Ok(resp);
    }
    Ok(Json(page).into_response())
}

// A form lets the browser stream directly to disk without putting credentials in URLs.
#[derive(Deserialize)]
struct Download {
    key: String,
    path: String,
}

async fn browser_download(
    State(s): State<Shared>,
    Form(body): Form<Download>,
) -> Result<Response, Failure> {
    if !bool::from(s.token.as_bytes().ct_eq(body.key.as_bytes())) {
        return Err(DENIED);
    }
    crate::awake::touch();
    // Skip blocking up-to-1 GiB on-demand SHA-256 for browser form downloads
    // (still serves cached digest headers when already known) for instant TTFB.
    stream_inner(s, body.path, HeaderMap::new(), false, None, false, true).await
}

/// Safe inline media MIME type by extension (never returns HTML or JS).
fn media_mime(path: &str) -> &'static str {
    let ext = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[derive(Deserialize)]
struct MediaTicketRequest {
    path: String,
}

/// Issues a short-lived, single-file, path-bound stream ticket for native `<audio>`/`<video>`/`<img>` Range playback.
async fn issue_media_ticket(
    State(s): State<Shared>,
    Json(body): Json<MediaTicketRequest>,
) -> Result<Json<serde_json::Value>, Failure> {
    if s.drop_only {
        return Err(DROP_ONLY);
    }
    let share = s.clone();
    let path = body.path;
    let verified_path = blocking(move || {
        open(&share, &path)?;
        Ok(path)
    })
    .await?;
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|_| IO_ERROR)?;
    let ticket = hex::encode(raw);
    let mime = media_mime(&verified_path);
    let now = Instant::now();
    {
        let mut map = s
            .media_tickets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, v| v.expires_at > now);
        if map.len() >= MEDIA_TICKET_CAP
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            ticket.clone(),
            MediaTicket {
                path: verified_path,
                expires_at: now + MEDIA_TICKET_TTL,
                max_expires_at: now + MEDIA_TICKET_MAX_LIFE,
                last_used: now,
            },
        );
    }
    Ok(Json(serde_json::json!({
        "ticket": ticket,
        "mime": mime,
        "ttl_secs": MEDIA_TICKET_TTL.as_secs(),
    })))
}

async fn stream_ticket(
    State(s): State<Shared>,
    AxumPath(ticket): AxumPath<String>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    if s.drop_only {
        return Err(DROP_ONLY);
    }
    if ticket.len() != 48 || !ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DENIED);
    }
    let path = {
        let now = Instant::now();
        let mut map = s
            .media_tickets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match map.get_mut(&ticket) {
            Some(entry) if entry.expires_at > now && entry.max_expires_at > now => {
                entry.last_used = now;
                entry.expires_at = (now + MEDIA_TICKET_TTL).min(entry.max_expires_at);
                entry.path.clone()
            }
            Some(_) => {
                map.remove(&ticket);
                return Err(DENIED);
            }
            None => return Err(DENIED),
        }
    };
    crate::awake::touch();
    let mime = media_mime(&path);
    stream_inner(
        s,
        path,
        headers,
        method == axum::http::Method::HEAD,
        Some(mime),
        false,
        false,
    )
    .await
}

#[derive(Deserialize)]
struct GuestLinkRequest {
    path: String,
    ttl_secs: Option<u64>,
    max_downloads: Option<u32>,
}

/// Issues a short-lived, single-file, read-only guest link (`/g/{ticket}`) so a
/// recipient can download one file without receiving the folder's access key.
async fn issue_guest_link(
    State(s): State<Shared>,
    Json(body): Json<GuestLinkRequest>,
) -> Result<Json<serde_json::Value>, Failure> {
    if s.drop_only {
        return Err(DROP_ONLY);
    }
    let ttl_secs = body
        .ttl_secs
        .unwrap_or(GUEST_TICKET_DEFAULT_SECS)
        .clamp(GUEST_TICKET_MIN_SECS, GUEST_TICKET_MAX_SECS);
    let max_downloads = body.max_downloads.filter(|&n| n > 0);
    let share = s.clone();
    let path = body.path;
    let verified_path = blocking(move || {
        open(&share, &path)?;
        Ok(path)
    })
    .await?;
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|_| IO_ERROR)?;
    let ticket = hex::encode(raw);
    let now = Instant::now();
    {
        let mut map = s
            .guest_tickets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, v| v.is_alive(now));
        if map.len() >= GUEST_TICKET_CAP
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| (usize::from(!v.is_exhausted()), v.expires_at))
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            ticket.clone(),
            GuestTicket {
                path: verified_path.clone(),
                expires_at: now + Duration::from_secs(ttl_secs),
                max_downloads,
                downloads: 0,
                last_download: None,
            },
        );
    }
    Ok(Json(serde_json::json!({
        "ticket": ticket,
        "path": verified_path,
        "ttl_secs": ttl_secs,
        "max_downloads": max_downloads,
        "url": format!("/g/{ticket}"),
    })))
}

async fn list_guest_links(State(s): State<Shared>) -> Json<serde_json::Value> {
    let now = Instant::now();
    let mut map = s
        .guest_tickets
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    map.retain(|_, v| v.is_alive(now));
    let items: Vec<serde_json::Value> = map
        .iter()
        .filter(|(_, v)| !v.is_exhausted())
        .map(|(ticket, v)| {
            serde_json::json!({
                "ticket": ticket,
                "path": v.path,
                "expires_in_secs": v.expires_at.saturating_duration_since(now).as_secs(),
                "downloads": v.downloads,
                "max_downloads": v.max_downloads,
                "url": format!("/g/{ticket}"),
            })
        })
        .collect();
    Json(serde_json::json!({ "links": items }))
}

async fn revoke_guest_link(
    State(s): State<Shared>,
    AxumPath(ticket): AxumPath<String>,
) -> StatusCode {
    let removed = s
        .guest_tickets
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&ticket)
        .is_some();
    if removed {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

/// Classifies a `Range` header for guest download accounting:
/// `(is_tiny_probe, is_continuation)` where `bytes=0-0` / `bytes=0-1` are
/// Safari/PDF metadata probes and `bytes=N-...` (`N > 0`) are range resumes.
fn classify_guest_range(headers: &HeaderMap) -> (bool, bool) {
    let Some(raw) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return (false, false);
    };
    let Some(spec) = raw.trim().strip_prefix("bytes=") else {
        return (false, false);
    };
    if spec.contains(',') {
        return (false, false);
    }
    let Some((start_s, end_s)) = spec.trim().split_once('-') else {
        return (false, false);
    };
    let Ok(start) = start_s.trim().parse::<u64>() else {
        return (false, false);
    };
    if start > 0 {
        return (false, true);
    }
    let tiny = end_s.trim().parse::<u64>().is_ok_and(|end| end <= 1);
    (tiny, false)
}

async fn guest_download(
    State(s): State<Shared>,
    AxumPath(ticket): AxumPath<String>,
    Query(q): Query<Params>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    if s.drop_only {
        return Err(DROP_ONLY);
    }
    if ticket.len() != 48 || !ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DENIED);
    }
    let is_head = method == axum::http::Method::HEAD;
    let (is_tiny_probe, is_continuation) = classify_guest_range(&headers);
    let (path, counted) = {
        let now = Instant::now();
        let mut map = s
            .guest_tickets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match map.get_mut(&ticket) {
            Some(entry) if entry.expires_at > now => {
                let within_grace = entry.downloads > 0
                    && entry
                        .last_download
                        .is_some_and(|t| now.saturating_duration_since(t) < GUEST_CONT_GRACE);
                // Only treat `Range: bytes=N-` (N > 0) as a non-counting continuation
                // after an initial download has already been counted within the grace window.
                let continuation = is_continuation && within_grace;
                let counts = !is_head && !is_tiny_probe && !continuation;
                let exhausted = entry
                    .max_downloads
                    .is_some_and(|max| entry.downloads >= max);
                if exhausted {
                    if !continuation {
                        if entry
                            .last_download
                            .is_none_or(|t| now.saturating_duration_since(t) >= GUEST_CONT_GRACE)
                        {
                            map.remove(&ticket);
                        }
                        return Err(DENIED);
                    }
                } else if counts {
                    entry.downloads = entry.downloads.saturating_add(1);
                    entry.last_download = Some(now);
                }
                (entry.path.clone(), counts)
            }
            Some(_) => {
                map.remove(&ticket);
                return Err(DENIED);
            }
            None => return Err(DENIED),
        }
    };
    crate::awake::touch();
    let inline = q
        .inline
        .as_deref()
        .is_some_and(|v| matches!(v, "1" | "true" | "yes"))
        .then(|| media_mime(&path))
        .filter(|&m| m != "application/octet-stream");
    // Guest link access always counts as a real download (never bypasses --once),
    // except HEAD / tiny probe / active continuation chunks of the same transfer.
    let result = stream_inner(s.clone(), path, headers, is_head, inline, false, counted).await;
    if result.is_err() && counted {
        let mut map = s
            .guest_tickets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&ticket) {
            entry.downloads = entry.downloads.saturating_sub(1);
            if entry.downloads == 0 {
                entry.last_download = None;
            }
        }
    }
    result
}

async fn download(
    State(s): State<Shared>,
    method: axum::http::Method,
    Query(q): Query<Params>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    stream(s, q.path, headers, method == axum::http::Method::HEAD).await
}

/// Open a file below the share through the directory capability.
fn open(s: &Share, rel: &str) -> Result<(std::fs::File, Stamp), Failure> {
    files::resolve(&s.root, rel).map_err(|_| INVALID)?;
    let file = s.dir.open(rel).map_err(|_| MISSING)?.into_std();
    let m = file.metadata().map_err(|_| IO_ERROR)?;
    if m.is_dir() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Path is a folder; use `jalantol sync` to download folders",
        ));
    }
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
/// read ends in an error instead of a complete-looking body. Returns `(completed, sent_bytes)`.
#[cfg(test)]
fn pump(
    file: std::fs::File,
    start: u64,
    count: u64,
    stamp: Stamp,
    send: impl FnMut(io::Result<Bytes>) -> bool,
) -> (bool, u64) {
    pump_limited(file, start, count, stamp, None, send)
}

fn pump_limited(
    mut file: std::fs::File,
    start: u64,
    count: u64,
    stamp: Stamp,
    limiter: Option<&RateLimiter>,
    mut send: impl FnMut(io::Result<Bytes>) -> bool,
) -> (bool, u64) {
    if let Err(e) = file.seek(SeekFrom::Start(start)) {
        send(Err(e));
        return (false, 0);
    }
    let mut left = count;
    let mut sent = 0u64;
    let mut held: Option<Bytes> = None;
    // Read directly into an owned Vec per chunk and transfer ownership into Bytes
    // without zero-filling or an intermediate 512 KiB copy_from_slice memcpy.
    let chunk_cap = if count >= 4 * 1024 * 1024 {
        512 * 1024
    } else {
        256 * 1024
    };
    while left > 0 {
        let want = left.min(chunk_cap) as usize;
        // +32 spare capacity avoids `default_read_to_end` reserving & doubling the
        // 512 KiB Vec right before observing EOF on `Take`.
        let mut chunk = Vec::with_capacity(want + 32);
        match file.by_ref().take(want as u64).read_to_end(&mut chunk) {
            Ok(0) => {
                send(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file shrank during download",
                )));
                return (false, sent);
            }
            Ok(n) => {
                left -= n as u64;
                if let Some(previous) = held.replace(Bytes::from(chunk)) {
                    let chunk_len = previous.len() as u64;
                    if let Some(lim) = limiter {
                        lim.throttle_blocking(chunk_len);
                    }
                    if !send(Ok(previous)) {
                        return (false, sent);
                    }
                    sent += chunk_len;
                }
            }
            Err(e) => {
                send(Err(e));
                return (false, sent);
            }
        }
    }
    if !file.metadata().is_ok_and(|m| Stamp::of(&m) == stamp) {
        send(Err(io::Error::other("file changed during download")));
        return (false, sent);
    }
    if let Some(last) = held {
        let chunk_len = last.len() as u64;
        if let Some(lim) = limiter {
            lim.throttle_blocking(chunk_len);
        }
        if !send(Ok(last)) {
            return (false, sent);
        }
        sent += chunk_len;
    }
    (true, sent)
}

async fn stream(
    s: Shared,
    path: String,
    headers: HeaderMap,
    head_only: bool,
) -> Result<Response, Failure> {
    // Skip blocking full-file SHA-256 on uncached plain Range reads that have
    // no hash preconditions, so media/range clients get instant TTFB.
    let hash_on_demand = !(headers.contains_key(header::RANGE)
        && !headers.contains_key(header::IF_MATCH)
        && !headers.contains_key(header::IF_RANGE));
    stream_inner(s, path, headers, head_only, None, hash_on_demand, true).await
}

async fn stream_inner(
    s: Shared,
    path: String,
    headers: HeaderMap,
    head_only: bool,
    inline_mime: Option<&'static str>,
    hash_on_demand: bool,
    count_download: bool,
) -> Result<Response, Failure> {
    if s.drop_only {
        return Err(DROP_ONLY);
    }
    let stats_share = s.clone();
    let (file, stamp, hash, path) = blocking(move || {
        let (mut file, stamp) = open(&s, &path)?;
        let hash = if hash_on_demand {
            digest(&s, &path, &mut file, &stamp)
        } else {
            s.cache.get(&path, &stamp)
        };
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
        .header(
            header::CONTENT_TYPE,
            inline_mime.unwrap_or("application/octet-stream"),
        );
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
    let name = utf8_percent_encode(path.rsplit('/').next().unwrap(), NON_ALPHANUMERIC);
    let disposition = if inline_mime.is_some() {
        format!("inline; filename*=UTF-8''{name}")
    } else {
        format!("attachment; filename*=UTF-8''{name}")
    };
    let response = response
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CONTENT_LENGTH, count);
    if head_only {
        return Ok(response.body(Body::empty()).unwrap());
    }
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let reached_eof = start.saturating_add(count) == len;
    let idle = stats_share.idle;
    let handle = tokio::runtime::Handle::current();
    let is_download = count_download;
    spawn_blocking(move || {
        let (completed, delivered) = pump_limited(
            file,
            start,
            count,
            stamp,
            stats_share.limiter.as_deref(),
            |item| {
                handle
                    .block_on(tokio::time::timeout(idle, tx.send(item)))
                    .is_ok_and(|r| r.is_ok())
            },
        );
        let bytes_sent = stats_share
            .bytes_sent
            .fetch_add(delivered, Ordering::Relaxed)
            + delivered;
        if completed && reached_eof && is_download {
            let downloads = stats_share.downloads.fetch_add(1, Ordering::Relaxed) + 1;
            notify_event(
                &stats_share,
                serde_json::json!({
                    "kind": "download",
                    "downloads": downloads,
                    "bytes_sent": bytes_sent,
                }),
            );
            if let Some((limit, notify)) = &stats_share.max_downloads
                && downloads >= *limit
            {
                notify.notify_one();
            }
        }
    });
    Ok(response
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .unwrap())
}

/// Request body reader with an idle timeout per frame and optional speed cap.
struct Incoming {
    body: Body,
    idle: Duration,
    limiter: Option<Arc<RateLimiter>>,
    rest: Bytes,
}

impl Incoming {
    fn new(body: Body, idle: Duration, limiter: Option<Arc<RateLimiter>>) -> Self {
        Self {
            body,
            idle,
            limiter,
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
                        if let Some(lim) = &self.limiter {
                            lim.throttle(data.len() as u64).await;
                        }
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
    Hash(String),
    Verified(Stamp),
}

async fn publish(
    s: &Shared,
    rel: String,
    tmp: files::Staged,
    precondition: Precondition,
) -> Result<(), Failure> {
    // Hash the destination outside the lock; only its identity is re-checked
    // while holding it.
    let expected = match precondition {
        Precondition::New => None,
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
        at.commit(tmp, expected.as_ref())
            .map_err(|e| match e.downcast_ref::<CommitError>() {
                Some(CommitError::Busy) => IN_USE,
                _ => CONFLICT,
            })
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

fn writable(s: &Share) -> Result<(), Failure> {
    if s.write { Ok(()) } else { Err(READ_ONLY) }
}

/// Validate the destination and check free space before accepting a body.
/// Everything after this runs relative to the returned folder handle.
async fn prepare(s: &Shared, q: &Params, incoming: u64) -> Result<files::Anchor, Failure> {
    let (s, rel, replace) = (s.clone(), q.path.clone(), q.old.is_some());
    blocking(move || {
        let dest = files::resolve(&s.root, &rel).map_err(|_| INVALID)?;
        if space_for(&dest) < incoming.saturating_add(1 << 20) {
            return Err(NO_SPACE);
        }
        // For replacements, do not create missing parent directories only to return CONFLICT.
        if replace {
            let at = files::Anchor::new(&s.dir, &rel, false).map_err(|_| CONFLICT)?;
            if !at.exists().map_err(|_| IO_ERROR)? {
                return Err(CONFLICT);
            }
            return Ok(at);
        }
        let at = files::Anchor::new(&s.dir, &rel, true).map_err(|_| INVALID)?;
        if at.exists().map_err(|_| IO_ERROR)? {
            return Err(CONFLICT);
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
    writable(&s)?;
    let hash = q.hash.ok_or(INVALID)?;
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

async fn upload(
    State(s): State<Shared>,
    Query(q): Query<Params>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, Failure> {
    writable(&s)?;
    if s.drop_only && q.old.is_some() {
        return Err(DROP_ONLY);
    }
    let size = declared(&headers)?;
    // A resumable part is one piece of a large file, however short it is.
    let slots = if q.offset.is_none() && size < crate::files::SMALL {
        1
    } else {
        LARGE_SLOTS
    };
    let _permit = s
        .uploads
        .clone()
        .try_acquire_many_owned(slots)
        .map_err(|_| BUSY)?;
    let mut incoming = Incoming::new(body, s.idle, s.limiter.clone());
    if let Some(offset) = q.offset {
        let hash = q.hash.clone().ok_or(INVALID)?;
        if q.size != Some(offset.saturating_add(size)) {
            return Err((
                StatusCode::BAD_REQUEST,
                "Resumable uploads need matching size and offset",
            ));
        }
        let at = Arc::new(prepare(&s, &q, size).await?);
        let part = part_name(&q.path, &hash);
        // Two writers appending to one part file would corrupt it.
        let _writing = try_lock_path(&s.locks, &format!("\0{}\0{part}", q.path))
            .ok_or((StatusCode::CONFLICT, "This upload is already in progress"))?;
        // An open part file is never swept, however long the upload runs.
        let _live = files::Live::new(&part);
        let (target, name) = (at.clone(), part.clone());
        let file = blocking(move || {
            // Do not create a 0-byte `.part` file when `offset > 0` and no part exists.
            if offset > 0 {
                let have = target.metadata(&name).map(|m| m.len()).unwrap_or(0);
                if have < offset {
                    return Err((
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        "Upload offset is ahead of the host",
                    ));
                }
            }
            let file = target.part(&name).map_err(|_| IO_ERROR)?;
            let have = file.metadata().map_err(|_| IO_ERROR)?.len();
            if have < offset {
                return Err((
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "Upload offset is ahead of the host",
                ));
            }
            file.set_len(offset).map_err(|_| IO_ERROR)?;
            Ok(file)
        })
        .await?;
        let mut file = tokio::fs::File::from_std(file);
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|_| IO_ERROR)?;
        let cap = (size.min(1 << 20) as usize).max(4096);
        let mut writer = tokio::io::BufWriter::with_capacity(cap, file);
        // Hash inline on fresh (`offset == 0`) uploads to skip a full post-write re-read.
        let mut inline_hash = (offset == 0).then(Sha256::new);
        let received = incoming.copy(size, &mut writer, inline_hash.as_mut()).await;
        // Keep what arrived, so the client can continue from here; unlink empty fresh parts.
        let flushed = writer.flush().await;
        let _ = writer.get_ref().sync_data().await;
        drop(writer);
        if received.is_err() && offset == 0 {
            let (target, name) = (at.clone(), part.clone());
            let _ = blocking(move || {
                if target.metadata(&name).is_ok_and(|m| m.len() == 0) {
                    let _ = target.remove(&name);
                }
                Ok(())
            })
            .await;
        }
        received?;
        flushed.map_err(|_| IO_ERROR)?;
        incoming.finish().await?;
        let computed = inline_hash.map(|d| hex::encode(d.finalize()));
        let tmp = blocking(move || {
            let tmp = at.adopt(&part).map_err(|_| IO_ERROR)?;
            let matches = match computed.as_deref() {
                Some(h) => h == hash.as_str(),
                None => tmp.hash().ok().as_deref() == Some(hash.as_str()),
            };
            if !matches {
                return Err(CHANGED);
            }
            Ok(tmp)
        })
        .await?;
        let precondition = q.old.map_or(Precondition::New, Precondition::Hash);
        let ev_path = q.path.clone();
        publish(&s, q.path, tmp, precondition).await?;
        let uploads = s.uploads_done.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes_received = s.bytes_received.fetch_add(size, Ordering::Relaxed) + size;
        notify_event(
            &s,
            serde_json::json!({
                "kind": "upload",
                "path": if s.drop_only { "" } else { &ev_path },
                "size": size,
                "uploads": uploads,
                "bytes_received": bytes_received,
            }),
        );
        return Ok(StatusCode::CREATED);
    }
    let at = prepare(&s, &q, size).await?;
    let tmp = blocking(move || {
        let tmp = at.stage().map_err(|_| IO_ERROR)?;
        if size >= crate::files::SMALL {
            let _ = fs2::FileExt::allocate(tmp.as_file(), size);
        }
        Ok(tmp)
    })
    .await?;
    let file = tokio::fs::File::from_std(tmp.as_file().try_clone().map_err(|_| IO_ERROR)?);
    let cap = (size.min(1 << 20) as usize).max(4096);
    let mut writer = tokio::io::BufWriter::with_capacity(cap, file);
    let mut digest = Sha256::new();
    let mut count = 0;
    while let Some(chunk) = incoming.next().await? {
        count += chunk.len() as u64;
        if count > size {
            return Err(TOO_LARGE);
        }
        if q.hash.is_some() {
            digest.update(&chunk)
        }
        writer.write_all(&chunk).await.map_err(|_| IO_ERROR)?;
    }
    if count != size || q.hash.is_some_and(|h| h != hex::encode(digest.finalize())) {
        return Err(CHANGED);
    }
    writer.flush().await.map_err(|_| IO_ERROR)?;
    drop(writer);
    let precondition = q.old.map_or(Precondition::New, Precondition::Hash);
    let ev_path = q.path.clone();
    publish(&s, q.path, tmp, precondition).await?;
    let uploads = s.uploads_done.fetch_add(1, Ordering::Relaxed) + 1;
    let bytes_received = s.bytes_received.fetch_add(size, Ordering::Relaxed) + size;
    notify_event(
        &s,
        serde_json::json!({
            "kind": "upload",
            "path": if s.drop_only { "" } else { &ev_path },
            "size": size,
            "uploads": uploads,
            "bytes_received": bytes_received,
        }),
    );
    Ok(StatusCode::CREATED)
}

/// Moves a file into the share's trash folder, for `sync --two-way --delete`,
/// if it still has the content the client last agreed on (`old`): a file
/// edited on the host since then is kept.
async fn trash(State(s): State<Shared>, Query(q): Query<Params>) -> Result<StatusCode, Failure> {
    writable(&s)?;
    if s.drop_only {
        return Err(DROP_ONLY);
    }
    let old = q.old.ok_or(INVALID)?;
    let rel = q.path;
    let (share, path) = (s.clone(), rel.clone());
    let stamp = blocking(move || match hashed(&share, &path)? {
        (hash, stamp) if hash == old => Ok(stamp),
        _ => Err(CONFLICT),
    })
    .await?;
    let guard = lock_path(&s.locks, &rel).await;
    blocking(move || {
        let _guard = guard;
        files::resolve(&s.root, &rel).map_err(|_| INVALID)?;
        let at = files::Anchor::new(&s.dir, &rel, false).map_err(|_| INVALID)?;
        at.trash(&s.dir, &rel, &stamp)
            .map_err(|e| match e.downcast_ref::<CommitError>() {
                Some(CommitError::Busy) => IN_USE,
                Some(_) => CONFLICT,
                None => IO_ERROR,
            })?;
        notify_event(&s, serde_json::json!({"kind": "trash", "path": rel}));
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn chunk_list(
    State(s): State<Shared>,
    Query(q): Query<Params>,
) -> Result<Json<files::Chunks>, Failure> {
    if s.drop_only {
        return Err(DROP_ONLY);
    }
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
    Query(q): Query<Params>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, Failure> {
    writable(&s)?;
    if s.drop_only {
        return Err(DROP_ONLY);
    }
    let _permit = s
        .uploads
        .clone()
        .try_acquire_many_owned(LARGE_SLOTS)
        .map_err(|_| BUSY)?;
    let bad = (StatusCode::BAD_REQUEST, "Invalid delta");
    let (Some(hash), Some(old), Some(size)) = (q.hash.clone(), q.old.clone(), q.size) else {
        return Err(bad);
    };
    let length = declared(&headers)?;
    let mut incoming = Incoming::new(body, s.idle, s.limiter.clone());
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
    let at = prepare(&s, &q, size).await?;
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
    let file = tokio::fs::File::from_std(tmp.as_file().try_clone().map_err(|_| IO_ERROR)?);
    let cap = (size.min(1 << 20) as usize).max(4096);
    let mut writer = tokio::io::BufWriter::with_capacity(cap, file);
    let mut digest = Sha256::new();
    let mut copy_buf = vec![0u8; 256 * 1024];
    for op in recipe.ops {
        match op {
            DeltaOp::Copy(offset, mut len) => {
                source
                    .seek(SeekFrom::Start(offset))
                    .await
                    .map_err(|_| IO_ERROR)?;
                while len > 0 {
                    let want = (len as usize).min(copy_buf.len());
                    let n = tokio::io::AsyncReadExt::read(&mut source, &mut copy_buf[..want])
                        .await
                        .map_err(|_| IO_ERROR)?;
                    if n == 0 {
                        return Err(CONFLICT);
                    }
                    digest.update(&copy_buf[..n]);
                    writer
                        .write_all(&copy_buf[..n])
                        .await
                        .map_err(|_| IO_ERROR)?;
                    len -= n as u64;
                }
            }
            DeltaOp::Data(len) => incoming.copy(len, &mut writer, Some(&mut digest)).await?,
        }
    }
    incoming.finish().await?;
    writer.flush().await.map_err(|_| IO_ERROR)?;
    drop(writer);
    let computed = hex::encode(digest.finalize());
    let source = source.into_std().await;
    let tmp = blocking(move || {
        if !source.metadata().is_ok_and(|m| Stamp::of(&m) == stamp) {
            return Err(CONFLICT);
        }
        if computed != hash {
            return Err(CHANGED);
        }
        Ok(tmp)
    })
    .await?;
    let ev_path = q.path.clone();
    publish(&s, q.path, tmp, Precondition::Verified(stamp)).await?;
    let uploads = s.uploads_done.fetch_add(1, Ordering::Relaxed) + 1;
    let bytes_received = s.bytes_received.fetch_add(size, Ordering::Relaxed) + size;
    notify_event(
        &s,
        serde_json::json!({
            "kind": "upload",
            "path": if s.drop_only { "" } else { &ev_path },
            "size": size,
            "uploads": uploads,
            "bytes_received": bytes_received,
        }),
    );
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

    #[test]
    fn rate_limit_parser_handles_units() {
        assert_eq!(parse_rate("10M").unwrap(), 10_000_000);
        assert_eq!(parse_rate("10MB/s").unwrap(), 10_000_000);
        assert_eq!(parse_rate("2.5m").unwrap(), 2_500_000);
        assert_eq!(parse_rate("500K").unwrap(), 500_000);
        assert_eq!(parse_rate("15").unwrap(), 15_000_000);
        assert!(parse_rate("0").is_err());
        assert!(parse_rate("-5M").is_err());
        assert!(parse_rate("1K").is_err());
        assert!(parse_rate("fast").is_err());
    }

    /// HTTP framing keeps a body to its Content-Length, so this guard is only
    /// reachable through a body that yields more than was declared.
    #[tokio::test]
    async fn bodies_longer_than_declared_are_refused() {
        let mut incoming = Incoming::new(Body::from("abcdef"), Duration::from_secs(1), None);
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
            "k".into(),
            None,
            ServeOptions {
                write: true,
                ..ServeOptions::default()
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
