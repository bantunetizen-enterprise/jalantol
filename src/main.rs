mod access;
mod child;
mod client;
mod devices;
#[cfg(feature = "drive")]
mod drive;
mod files;
mod harden;
mod keystore;
mod menu;
mod photo;
mod prompt;
mod runlog;
mod schedule;
mod send;
mod sensitive;
mod server;
mod service;
#[cfg(feature = "tray")]
mod tray;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use harden::Secret;
use std::{
    io::{self, IsTerminal},
    net::Ipv4Addr,
    path::PathBuf,
    process::ExitCode,
};

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "HOST is a Tailscale device name, Tailscale IPv4 or 127.0.0.1, optionally followed by :PORT (default 7433). Clients read JALANTOL_TOKEN, then a key stored with `jalantol key save HOST`, or prompt for the access key."
)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Connect Google Drive or run the owner-only backup dashboard.
    #[cfg(feature = "drive")]
    #[command(subcommand)]
    Drive(drive::Action),
    /// Discover peers by name using the Tailscale CLI.
    Devices {
        /// For the desktop app: also says which devices have a stored key.
        #[arg(long, hide = true)]
        json: bool,
    },
    /// Add "Send to Jalantol" to the right-click menu of files and folders.
    #[command(subcommand)]
    Menu(MenuAction),
    /// Print the SHA-256 of files.
    Hash { files: Vec<PathBuf> },
    /// Store, check or forget the access key for a share on this computer.
    #[command(subcommand)]
    Key(KeyAction),
    /// List the syncs scheduled on this computer with `sync --schedule`.
    Schedules,
    /// Run a share as a systemd user service on Linux, with a fixed key.
    #[command(subcommand)]
    Service(ServiceAction),
    /// Share one folder until Ctrl+C. Local preview by default.
    Serve {
        folder: PathBuf,
        /// Listen on this machine's Tailscale IPv4 address.
        #[arg(long, conflicts_with = "bind")]
        tailscale: bool,
        /// Use a specific Tailscale or loopback IPv4 address.
        #[arg(long)]
        bind: Option<Ipv4Addr>,
        #[arg(long, default_value_t = 7433)]
        port: u16,
        /// Allow authenticated uploads and explicit replacements.
        #[arg(long)]
        write: bool,
        /// Receive files only: the share's key can add files, but not list,
        /// read or replace any. A taken name keeps both files.
        #[arg(long)]
        inbox: bool,
        /// Ask before taking files from a device, here or in the desktop app.
        #[arg(long, requires = "inbox")]
        ask: bool,
        /// Show a QR code that opens the share with its key.
        #[arg(long)]
        qr: bool,
        /// Add a desktop tray menu for this share.
        #[cfg(feature = "tray")]
        #[arg(long, conflicts_with = "desktop_child")]
        tray: bool,
        /// The desktop app owns a pipe for the lifetime of this share: closing
        /// it stops the share as Ctrl+C would.
        #[arg(long, hide = true)]
        desktop_child: bool,
    },
    /// Give each device its own key for a shared folder, and see who used it.
    #[command(subcommand)]
    Access(AccessAction),
    /// Make a link to one file in a running share, for devices on your tailnet.
    Link {
        /// The shared folder.
        folder: PathBuf,
        /// The file, inside that folder.
        file: PathBuf,
        /// The link stops working after this long.
        #[arg(long, value_name = "TIME", value_parser = runlog::duration, default_value = "1d")]
        expires: std::time::Duration,
        /// The link stops working after one complete download.
        #[arg(long)]
        once: bool,
        /// Only this Tailscale device can use the link.
        #[arg(long)]
        device: Option<String>,
        /// Show the link as a QR code too.
        #[arg(long)]
        qr: bool,
    },
    /// List a remote folder.
    Ls {
        host: String,
        #[arg(default_value = "")]
        path: String,
    },
    /// Download a file to a new local file.
    Get {
        host: String,
        path: String,
        output: Option<PathBuf>,
    },
    /// Send a file or folder without replacing anything.
    Send {
        host: String,
        /// A file, or a folder with everything in it.
        #[arg(required_unless_present = "paths_from")]
        file: Option<PathBuf>,
        /// Another name or folder for it in the share.
        #[arg(conflicts_with = "paths_from")]
        remote: Option<String>,
        /// Send this too. Repeat for more.
        #[arg(long, value_name = "PATH")]
        add: Vec<PathBuf>,
        #[command(flatten)]
        how: SendHow,
        /// If the device cannot be reached now, keep the files in the outbox
        /// and send them when it is back.
        #[arg(long)]
        later: bool,
    },
    /// Files waiting for a device that was offline or a transfer that stopped.
    #[command(subcommand)]
    Outbox(OutboxAction),
    /// Copy new files from the share into a local folder, recursively.
    Sync {
        host: String,
        folder: PathBuf,
        /// Reverse direction and send local files to the share.
        #[arg(long)]
        push: bool,
        /// Exchange files and sync edits since the last successful comparison.
        #[arg(long,conflicts_with_all=["push","replace"])]
        two_way: bool,
        /// Update changed destination files. Never delete extras.
        #[arg(long)]
        replace: bool,
        /// Print the plan without writing files.
        #[arg(long)]
        dry_run: bool,
        /// Stop before writing anything if a run would overwrite more than
        /// this percent of the files on one side, e.g. 30: what ransomware on
        /// the source would cause. With --replace, --push or --two-way.
        #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(1..=100))]
        max_change: Option<u8>,
        /// Repeat after this many seconds, until Ctrl+C.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..), conflicts_with="dry_run")]
        every: Option<u64>,
        /// One line per run instead of one per file; skips, conflicts and errors still show.
        #[arg(long)]
        quiet: bool,
        /// Append the output to this file (kept under 1 MiB), with timestamps.
        #[arg(long, value_name = "FILE")]
        log: Option<PathBuf>,
        /// Stop a run that takes longer, e.g. 12h; the next run continues it.
        #[arg(long, value_name = "TIME", value_parser = runlog::duration, conflicts_with = "every")]
        max_time: Option<std::time::Duration>,
        /// Run this sync every TIME (e.g. 1h, 30m), hidden and logged: from Task
        /// Scheduler on Windows, a systemd user timer on Linux, launchd on macOS.
        #[arg(long, value_name = "TIME", value_parser = runlog::duration,
              conflicts_with_all = ["every", "dry_run", "log", "max_time", "unschedule"])]
        schedule: Option<std::time::Duration>,
        /// Remove the scheduled sync for this HOST and FOLDER.
        #[arg(long, conflicts_with_all = ["every", "dry_run", "schedule_status"])]
        unschedule: bool,
        /// Show the scheduled sync's next run and last result.
        #[arg(long, conflicts_with_all = ["every", "dry_run", "schedule"])]
        schedule_status: bool,
    },
}

#[derive(Subcommand)]
enum KeyAction {
    /// Store a share's access key (typed hidden, or piped) after checking it.
    Save {
        host: String,
        /// Store it even if the share cannot be reached to check it now.
        #[arg(long)]
        offline: bool,
    },
    /// Say whether a key is stored for a share, with its fingerprint.
    Status { host: String },
    /// Remove the stored key for a share.
    Forget { host: String },
    /// List the shares with a stored key, where each is kept, and fingerprints.
    List,
}

#[derive(Subcommand)]
enum MenuAction {
    /// Add the entry for this account. It opens the desktop app.
    Install,
    /// Take the entry out again.
    Remove,
    /// Say whether the entry is installed and opens this copy of Jalantol.
    Status,
}

#[derive(clap::Args, Clone)]
struct SendHow {
    /// Read the paths from this file, or from standard input with `-`,
    /// separated by NUL characters.
    #[arg(long, value_name = "FILE", conflicts_with = "file")]
    paths_from: Option<PathBuf>,
    /// When a name is taken, keep both files: `report (2).pdf`.
    #[arg(long)]
    keep_both: bool,
    /// Remove location and camera data from JPEG, PNG and WebP photos. The
    /// originals stay as they are.
    #[arg(long)]
    strip_location: bool,
    /// Send files that look like private keys or passwords without asking.
    #[arg(long)]
    allow_secrets: bool,
}

#[derive(Subcommand)]
enum OutboxAction {
    /// Show what waits, for which device.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Try to send what waits: everything, or one job.
    Run {
        id: Option<String>,
        /// One JSON object per line, for the desktop app.
        #[arg(long, hide = true)]
        json: bool,
    },
    /// Forget a job. Files that arrived stay there; yours are not touched.
    Remove { id: String },
    /// Make a job without sending it.
    #[command(hide = true)]
    Add {
        host: String,
        file: Option<PathBuf>,
        #[command(flatten)]
        how: SendHow,
    },
    /// Say what a selection holds: its size, likely secrets and photos.
    #[command(hide = true)]
    Survey {
        file: Option<PathBuf>,
        #[command(flatten)]
        how: SendHow,
    },
}

#[derive(Subcommand)]
enum AccessAction {
    /// Make a key for one device. It is shown once.
    Add {
        folder: PathBuf,
        /// A name for the key, such as the device it is for.
        name: String,
        /// What it may do: send files only, read, or read and write.
        #[arg(long, value_enum, default_value = "read")]
        role: access::Role,
        /// Only this Tailscale device can use the key.
        #[arg(long)]
        device: Option<String>,
        /// The key stops working after this long, e.g. 30d.
        #[arg(long, value_name = "TIME", value_parser = runlog::duration)]
        expires: Option<std::time::Duration>,
    },
    /// List the keys, links and trusted devices of a folder.
    List {
        folder: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Turn off a key, a link or a trusted device at once.
    Revoke { folder: PathBuf, name: String },
    /// Show who opened, downloaded or sent what.
    Log {
        folder: PathBuf,
        /// How many of the newest entries to show.
        #[arg(long, default_value_t = 50)]
        last: usize,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Share FOLDER from boot on this machine's Tailscale address.
    Install {
        folder: PathBuf,
        /// Several shares need different names, e.g. datasets.
        #[arg(long, default_value = "share")]
        name: String,
        #[arg(long, default_value_t = 7433)]
        port: u16,
        /// Listen on this Tailscale or loopback address instead of this
        /// machine's Tailscale address.
        #[arg(long)]
        bind: Option<Ipv4Addr>,
        /// Allow authenticated uploads and explicit replacements.
        #[arg(long)]
        write: bool,
        /// Receive files only: the key can add files, but not read any.
        #[arg(long)]
        inbox: bool,
        /// Replace the access key; clients need the new one.
        #[arg(long)]
        new_key: bool,
    },
    /// Show whether the service runs, what it shares and its key fingerprint.
    Status {
        #[arg(long, default_value = "share")]
        name: String,
        /// Print the access key itself.
        #[arg(long)]
        show_key: bool,
    },
    /// Stop the service and remove it (and its key unless --keep-key).
    Uninstall {
        #[arg(long, default_value = "share")]
        name: String,
        #[arg(long)]
        keep_key: bool,
    },
}

fn check_ip(ip: Ipv4Addr) -> Result<()> {
    let [a, b, ..] = ip.octets();
    ensure!(
        ip.is_loopback() || (a == 100 && (64..128).contains(&b)),
        "use a Tailscale address (100.64.0.0/10) or loopback"
    );
    Ok(())
}

/// How long a share started without a terminal (a service at boot) waits
/// for Tailscale to connect before giving up.
const TAILSCALE_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

fn tailscale_ip() -> Result<Ipv4Addr> {
    let ask = || -> Result<Option<Ipv4Addr>> {
        let out = child::command("tailscale")
            .args(["ip", "-4"])
            .output()
            .context("install the tailscale CLI or specify --bind YOUR_TAILSCALE_IP")?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8(out.stdout)?.trim().parse()?))
    };
    let failed = || {
        anyhow::anyhow!("tailscale ip -4 failed. Check that Tailscale is connected or use --bind")
    };
    if let Some(ip) = ask()? {
        return Ok(ip);
    }
    // In a terminal, say so at once; a service waits for Tailscale instead.
    if io::stderr().is_terminal() {
        return Err(failed());
    }
    eprintln!(
        "Waiting up to {} s for Tailscale to connect…",
        TAILSCALE_WAIT.as_secs()
    );
    let deadline = std::time::Instant::now() + TAILSCALE_WAIT;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_secs(2));
        if let Some(ip) = ask()? {
            return Ok(ip);
        }
    }
    Err(failed())
}

fn valid_key(key: &str) -> Result<()> {
    ensure!(
        (32..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric()),
        "use an access key of 32–128 ASCII letters and digits"
    );
    Ok(())
}

/// The key a share was started with, and whether it came from JALANTOL_TOKEN.
fn server_key() -> Result<(Secret, bool)> {
    let (key, fixed) = match std::env::var("JALANTOL_TOKEN") {
        Ok(key) => (Secret::from(key), true),
        Err(std::env::VarError::NotPresent) => {
            let mut bytes = [0; 24];
            getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
            (Secret::from(hex::encode(bytes)), false)
        }
        Err(e) => return Err(e.into()),
    };
    valid_key(&key)?;
    Ok((key, fixed))
}

fn prompt_key() -> Result<Secret> {
    eprint!("Access key (input hidden): ");
    let typed = Secret::from(prompt::hidden()?);
    Ok(typed.trim().into())
}

/// A client's key for `host`: JALANTOL_TOKEN, then the stored key, then a prompt.
fn key(host: &std::net::SocketAddrV4) -> Result<Secret> {
    let key = match std::env::var("JALANTOL_TOKEN") {
        Ok(key) => key.into(),
        Err(std::env::VarError::NotPresent) => match keystore::lookup(host) {
            Some(key) => key,
            None => {
                let key = prompt_key()?;
                // A scheduled run has nobody to type a key: say what fixes it.
                ensure!(
                    !key.is_empty() || std::io::IsTerminal::is_terminal(&std::io::stdin()),
                    "no key is stored for {host} and none was typed or piped: run `jalantol key save {host}`, or set JALANTOL_TOKEN"
                );
                key
            }
        },
        Err(e) => return Err(e.into()),
    };
    valid_key(&key)?;
    Ok(key)
}

/// Waits for Ctrl+C, or on Unix for SIGTERM (`systemctl stop`, shutdown).
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn main() -> ExitCode {
    harden::no_crash_dumps();
    let Err(e) = run(Cli::parse().action) else {
        if runlog::logging() {
            eprintln!("{}", runlog::finished(0, None));
        }
        return ExitCode::SUCCESS;
    };
    let code = if e.is::<runlog::TimedOut>() {
        runlog::exit::TIMED_OUT
    } else if e.is::<client::TooManyChanges>() {
        runlog::exit::TOO_MANY_CHANGES
    } else if e.is::<runlog::NeedsAttention>() {
        runlog::exit::NEEDS_ATTENTION
    } else if client::unauthorized(&e) {
        runlog::exit::UNAUTHORIZED
    } else if client::unreachable_error(&e) {
        runlog::exit::UNREACHABLE
    } else {
        1
    };
    if code == runlog::exit::UNAUTHORIZED {
        // A restarted share has a new key; say what fixes it for good.
        eprintln!(
            "Error: {e:#}. A share makes a new key each time it starts, unless the host gives it a fixed one (`jalantol service install`, or JALANTOL_TOKEN): copy the current key from the host, and store it with `jalantol key save HOST`"
        );
    } else {
        eprintln!("Error: {e:?}");
    }
    if runlog::logging() {
        eprintln!("{}", runlog::finished(code, Some(&format!("{e:#}"))));
    }
    ExitCode::from(code)
}

fn run(action: Action) -> Result<()> {
    use client::Peer;
    match action {
        #[cfg(feature = "drive")]
        Action::Drive(action) => drive::run(action),
        Action::Devices { json } => devices::show(json),
        Action::Menu(MenuAction::Install) => menu::install(),
        Action::Menu(MenuAction::Remove) => menu::remove(),
        Action::Menu(MenuAction::Status) => {
            println!("{}", menu::status()?);
            Ok(())
        }
        Action::Hash { files } => {
            for file in files {
                let (hash, _) = files::hash_stable(&file)
                    .with_context(|| format!("read {}", file.display()))?;
                println!("{hash}  {}", file.display());
            }
            Ok(())
        }
        Action::Key(action) => key_command(action),
        Action::Schedules => list_schedules(),
        Action::Service(action) => match action {
            ServiceAction::Install {
                folder,
                name,
                port,
                bind,
                write,
                inbox,
                new_key,
            } => service::install(
                &folder,
                &name,
                service::Mode { write, inbox },
                port,
                bind,
                new_key,
            ),
            ServiceAction::Status { name, show_key } => service::status(&name, show_key),
            ServiceAction::Uninstall { name, keep_key } => service::uninstall(&name, keep_key),
        },
        Action::Serve {
            folder,
            tailscale,
            bind,
            port,
            write,
            inbox,
            ask,
            qr,
            #[cfg(feature = "tray")]
            tray,
            desktop_child,
        } => {
            let ip = if tailscale {
                tailscale_ip()?
            } else {
                bind.unwrap_or(Ipv4Addr::LOCALHOST)
            };
            check_ip(ip)?;
            let root = folder.canonicalize().context("select an existing folder")?;
            ensure!(root.is_dir(), "select a folder");
            let runtime = tokio::runtime::Runtime::new()?;
            let listener = runtime.block_on(tokio::net::TcpListener::bind((ip, port)))?;
            let paused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (token, fixed) = server_key()?;
            if inbox {
                access::check_inbox(&root)?;
            }
            let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
            let desk = match (desktop_child, terminal) {
                (true, _) => server::Desk::App,
                (false, true) => server::Desk::Terminal,
                (false, false) => server::Desk::None,
            };
            ensure!(
                !ask || desk != server::Desk::None,
                "--ask needs someone to answer: run it in a terminal or use the desktop app"
            );
            // It would put the key into a service's log.
            ensure!(
                !qr || terminal,
                "--qr shows the access key: run it in a terminal"
            );
            let (answer, answers) = tokio::sync::mpsc::unbounded_channel();
            let options = server::Options {
                token,
                fixed,
                write,
                inbox,
                ask,
                qr,
                desk,
                access: access::Access::of(&root).unwrap_or_else(|e| {
                    eprintln!("Device keys and the access log are off: {e:#}");
                    access::Access::none()
                }),
                answers: desktop_child.then_some(answers),
            };
            #[cfg(feature = "tray")]
            if tray {
                use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
                let url = format!("http://{}/", listener.local_addr()?);
                let stop = Arc::new(tokio::sync::Notify::new());
                let quitting = Arc::new(AtomicBool::new(false));
                runtime.spawn({
                    let stop = stop.clone();
                    async move {
                        stop_signal().await;
                        stop.notify_one();
                    }
                });
                let signal = {
                    let stop = stop.clone();
                    async move { stop.notified().await }
                };
                let server = server::serve(root, listener, options, paused.clone(), signal);
                let task = runtime.spawn({
                    let quitting = quitting.clone();
                    async move {
                        let result = server.await;
                        if !quitting.load(Ordering::Acquire) {
                            // Stopped by Ctrl+C or failed: leave the tray too.
                            if let Err(e) = &result {
                                eprintln!("{e:#}");
                            }
                            std::process::exit(i32::from(result.is_err()));
                        }
                        result
                    }
                });
                // Quitting from the tray stops the server gracefully, so open
                // uploads remove their temporary files before the process exits.
                return tray::run(folder, url, paused, move || {
                    quitting.store(true, Ordering::Release);
                    stop.notify_one();
                    if let Ok(Err(e)) = runtime.block_on(task) {
                        eprintln!("{e:#}");
                    }
                    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
                });
            }
            let stop = async move {
                if desktop_child {
                    // Windows cannot send Ctrl+C to a windowless child, so the
                    // desktop app asks for a stop by closing our stdin. Until
                    // then, it writes its owner's answers there.
                    let eof = tokio::task::spawn_blocking(move || {
                        for line in io::stdin().lines().map_while(Result::ok) {
                            let _ = answer.send(line);
                        }
                    });
                    tokio::select! {
                        _ = stop_signal() => {}
                        _ = eof => {}
                    }
                } else {
                    stop_signal().await;
                }
            };
            let result = runtime.block_on(server::serve(root, listener, options, paused, stop));
            runtime.shutdown_timeout(std::time::Duration::from_secs(5));
            result
        }
        Action::Access(action) => access_command(action),
        Action::Link {
            folder,
            file,
            expires,
            once,
            device,
            qr,
        } => make_link(&folder, &file, expires, once, device, qr),
        Action::Ls { host, path } => Peer::new(host)?.ls(&path),
        Action::Get { host, path, output } => Peer::new(host)?.get(&path, output),
        Action::Send {
            host,
            file,
            remote,
            add,
            how,
            later,
        } => send_command(host, file, remote, add, how, later),
        Action::Outbox(action) => outbox_command(action),
        Action::Sync {
            host,
            folder,
            push,
            two_way,
            replace,
            dry_run,
            max_change,
            every,
            quiet,
            log,
            max_time,
            schedule,
            unschedule,
            schedule_status,
        } => {
            if schedule_status {
                let folder = schedule::without_trailing_slash(&PathBuf::from(server::shown(
                    &std::path::absolute(&folder)?,
                )));
                let name = schedule::existing(&host, &folder);
                println!(
                    "{}\n{}",
                    schedule::shown_name(&name),
                    schedule::describe(&name)?
                );
                let log = schedule::log_path(&name)?;
                match runlog::last_outcome(&log) {
                    Some(last) => println!("Last sync: {last}"),
                    None => println!("Last sync: none yet"),
                }
                println!("Log: {}", log.display());
                return Ok(());
            }
            if schedule.is_some() || unschedule {
                let mut flags: Vec<String> = [
                    ("--push", push),
                    ("--two-way", two_way),
                    ("--replace", replace),
                ]
                .into_iter()
                .filter(|(_, on)| *on)
                .map(|(f, _)| f.to_owned())
                .collect();
                if let Some(limit) = max_change {
                    flags.push(format!("--max-change={limit}"));
                }
                let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
                return schedule_sync(&host, &folder, &flags, schedule);
            }
            if let Some(log) = &log {
                runlog::redirect(log)?;
            }
            runlog::set_quiet(quiet);
            runlog::set_stamped(every.is_some() || log.is_some());
            if let Some(limit) = max_time {
                runlog::limit(limit);
            }
            // One sync at a time per folder, for as long as this process runs.
            let _lock = if dry_run {
                None
            } else {
                Some(client::SyncLock::acquire(&folder, push)?)
            };
            let peer = Peer::new(host)?;
            let mut failures = 0u32;
            loop {
                if runlog::stamped() {
                    eprintln!("[{}] Sync started", runlog::now());
                }
                let result = peer.sync(&folder, push, replace, dry_run, two_way, max_change);
                if runlog::stopping() {
                    return Err(runlog::TimedOut.into());
                }
                match result {
                    Ok(()) => failures = 0,
                    Err(e) if every.is_none() => return Err(e),
                    // Retrying with a key the host refuses cannot succeed.
                    Err(e) if client::unauthorized(&e) => return Err(e),
                    Err(e) => {
                        failures = failures.saturating_add(1);
                        eprintln!("[{}] Sync failed: {e:#}", runlog::now());
                    }
                }
                let Some(seconds) = every else { return Ok(()) };
                let wait = backoff(seconds, failures);
                let next = chrono::Local::now() + chrono::Duration::seconds(wait as i64);
                if failures > 0 {
                    eprintln!("Next attempt in {wait} s, at {}", next.format("%H:%M:%S"));
                } else {
                    eprintln!("Next sync at {}", next.format("%H:%M:%S"));
                }
                std::thread::sleep(std::time::Duration::from_secs(wait));
            }
        }
    }
}

/// `jalantol schedules`: every scheduled sync, with its next and last run.
fn list_schedules() -> Result<()> {
    let all = schedule::list();
    if all.is_empty() {
        println!(
            "No syncs are scheduled on this computer. Add one with: jalantol sync HOST FOLDER --schedule 1h"
        );
        return Ok(());
    }
    for (i, job) in all.iter().enumerate() {
        if i > 0 {
            println!();
        }
        println!("{}", schedule::shown_name(&job.name));
        println!(
            "  {} -> {}, every {} min",
            job.host,
            job.folder.display(),
            job.every / 60
        );
        match schedule::describe(&job.name) {
            Ok(state) => {
                for line in state.lines() {
                    println!("  {line}");
                }
            }
            Err(_) => println!("  Missing from the scheduler: set it up again with --schedule"),
        }
        match runlog::last_outcome(&job.log) {
            Some(last) => println!("  Last sync: {last}"),
            None => println!("  Last sync: none yet"),
        }
        println!("  Log: {}", job.log.display());
    }
    Ok(())
}

/// The state of a shared folder, named as the share names it.
fn access_of(folder: &std::path::Path) -> Result<access::Access> {
    let root = folder.canonicalize().context("select an existing folder")?;
    ensure!(root.is_dir(), "select a folder");
    access::Access::of(&root)
}

fn device_address(name: Option<&str>) -> Result<Option<Ipv4Addr>> {
    name.map(|n| devices::resolve(n).map(|a| *a.ip()))
        .transpose()
}

fn when(at: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(at, 0)
        .single()
        .map_or_else(String::new, |t| t.format("%Y-%m-%d %H:%M").to_string())
}

fn access_command(action: AccessAction) -> Result<()> {
    match action {
        AccessAction::Add {
            folder,
            name,
            role,
            device,
            expires,
        } => {
            let address = device_address(device.as_deref())?;
            let key = access_of(&folder)?.add(access::NewGrant {
                name: name.clone(),
                role,
                address,
                lasts: expires,
                path: None,
                once: false,
            })?;
            println!("Key for {name} ({}): {}", role.says(), &*key);
            println!(
                "It is not shown again. Turn it off with: jalantol access revoke {} {}",
                schedule::quote(&folder.to_string_lossy()),
                schedule::quote(&name)
            );
            match role {
                access::Role::Write => {
                    println!("It can write only while the folder is shared with --write.");
                }
                access::Role::Drop => {
                    println!("It works only while the folder is shared with --inbox or --write.");
                }
                access::Role::Read => {}
            }
        }
        AccessAction::List { folder, json } => {
            let access = access_of(&folder)?;
            let book = access.book();
            if json {
                // The hash of a key stays in the file.
                let grants: Vec<_> = book
                    .grants
                    .iter()
                    .map(|g| {
                        serde_json::json!({"name": g.name, "role": g.role, "address": g.address,
                            "expires": g.expires, "expired": g.expired(), "path": g.path, "once": g.once})
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::json!({"keys": grants, "trusted": book.trusted})
                );
                return Ok(());
            }
            if book.grants.is_empty() && book.trusted.is_empty() {
                println!("No device keys. The key the share prints is the only one.");
            }
            for g in &book.grants {
                let mut line = format!("{}  {}", g.name.escape_debug(), g.role.says());
                if let Some(path) = &g.path {
                    line = format!("{}  link to {}", g.name.escape_debug(), path.escape_debug());
                }
                if let Some(a) = g.address {
                    line += &format!(", only from {a}");
                }
                if g.once {
                    line += ", once";
                }
                match g.expires {
                    Some(_) if g.expired() => line += ", expired",
                    Some(t) => line += &format!(", until {}", when(t)),
                    None => {}
                }
                println!("{line}");
            }
            for t in &book.trusted {
                println!(
                    "{} ({})  files accepted without asking",
                    t.name.escape_debug(),
                    t.address
                );
            }
        }
        AccessAction::Revoke { folder, name } => {
            let access = access_of(&folder)?;
            // Both kinds, so one command is enough to shut a name out.
            let (key, trust) = (access.revoke(&name)?, access.distrust(&name)?);
            ensure!(
                key || trust,
                "nothing is named {name:?}; see `jalantol access list`"
            );
            println!("{name} no longer has access.");
        }
        AccessAction::Log { folder, last, json } => {
            let events = access_of(&folder)?
                .log_path()
                .map(|p| access::read_log(&p, last))
                .unwrap_or_default();
            if json {
                println!("{}", serde_json::to_string(&events)?);
                return Ok(());
            }
            if events.is_empty() {
                println!("Nobody has used this share yet.");
            }
            for e in events {
                let key = match e.key.as_str() {
                    "" => String::new(),
                    key => format!(" [{}]", key.escape_debug()),
                };
                let bytes = e
                    .bytes
                    .map_or_else(String::new, |b| format!("  ({})", client::size(b)));
                println!(
                    "{}  {}{key}  {}  {}{bytes}",
                    when(e.at),
                    e.device.escape_debug(),
                    e.what,
                    e.path.escape_debug()
                );
            }
        }
    }
    Ok(())
}

fn make_link(
    folder: &std::path::Path,
    file: &std::path::Path,
    expires: std::time::Duration,
    once: bool,
    device: Option<String>,
    qr: bool,
) -> Result<()> {
    let root = folder.canonicalize().context("select an existing folder")?;
    let full = if file.is_absolute() {
        file.to_path_buf()
    } else {
        root.join(file)
    };
    let full = full.canonicalize().context("select an existing file")?;
    ensure!(full.is_file(), "select a file");
    let rel = full
        .strip_prefix(&root)
        .context("the file is outside the shared folder")?
        .to_str()
        .context("unsupported file name")?
        .replace('\\', "/");
    files::validate(&rel)?;
    let access = access::Access::of(&root)?;
    let host = access
        .host()
        .context("this folder is not shared right now; start it with `jalantol serve`")?;
    let mut tag = [0; 3];
    getrandom::fill(&mut tag).map_err(|e| anyhow::anyhow!("{e}"))?;
    let name = format!("link-{}", hex::encode(tag));
    let key = access.add(access::NewGrant {
        name: name.clone(),
        role: access::Role::Read,
        address: device_address(device.as_deref())?,
        lasts: Some(expires),
        path: Some(rel),
        once,
    })?;
    // After the #, a browser keeps the key to itself: it is in no request line.
    let url = Secret::from(format!("http://{host}/#k={}", &*key));
    println!("{}", &*url);
    if qr {
        println!("{}", server::qr_text(&url)?);
    }
    eprintln!(
        "Works on your tailnet while the folder is shared, until {}{}. Turn it off with: jalantol access revoke {} {name}",
        when(access::now() + expires.as_secs() as i64),
        if once { " or after one download" } else { "" },
        schedule::quote(&folder.to_string_lossy()),
    );
    Ok(())
}

impl SendHow {
    fn paths(&self, first: Option<PathBuf>) -> Result<Vec<PathBuf>> {
        let Some(list) = &self.paths_from else {
            return Ok(first.into_iter().collect());
        };
        let mut raw = vec![];
        if list.as_os_str() == "-" {
            io::Read::read_to_end(&mut io::stdin().lock(), &mut raw)?;
        } else {
            raw = std::fs::read(list).with_context(|| format!("read {}", list.display()))?;
        }
        raw.split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| {
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt;
                    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(p)))
                }
                #[cfg(not(unix))]
                Ok(PathBuf::from(std::str::from_utf8(p)?))
            })
            .collect()
    }

    fn job(&self, host: String, pieces: Vec<send::Piece>) -> send::Job {
        send::Job {
            host,
            created: access::now(),
            keep: self.keep_both,
            clean: self.strip_location,
            pieces,
        }
    }
}

/// Transfers reported as lines for a person.
struct Lines;
impl send::Report for Lines {
    fn waiting(&self) {
        eprintln!("Waiting for someone on the other device to accept…");
    }
    fn arrived(&self, _: usize, piece: &send::Piece) {
        runlog::item!("Sent {}", piece.path);
    }
    fn failed(&self, piece: &send::Piece, why: &str) {
        eprintln!("FAILED  {}  ({why})", piece.path);
    }
}

/// One JSON object per line, for the desktop app. A closed pipe means nobody
/// listens any more: the transfer ends and continues on the next run.
struct Json;
impl Json {
    fn say(&self, value: serde_json::Value) {
        use io::Write;
        let mut out = io::stdout().lock();
        if writeln!(out, "{value}").and_then(|()| out.flush()).is_err() {
            std::process::exit(1);
        }
    }
}
impl send::Report for Json {
    fn waiting(&self) {
        self.say(serde_json::json!({"event": "waiting"}));
    }
    fn arrived(&self, _: usize, piece: &send::Piece) {
        self.say(serde_json::json!({"event": "arrived", "path": piece.path}));
    }
    fn failed(&self, piece: &send::Piece, why: &str) {
        self.say(serde_json::json!({"event": "failed", "path": piece.path, "error": why}));
    }
    fn progress(&self, done: u64, moved: u64) {
        self.say(serde_json::json!({"event": "progress", "done": done, "moved": moved}));
    }
}

fn send_command(
    host: String,
    file: Option<PathBuf>,
    remote: Option<String>,
    add: Vec<PathBuf>,
    how: SendHow,
    later: bool,
) -> Result<()> {
    let mut paths = how.paths(file)?;
    paths.extend(add);
    let (pieces, survey) = send::gather(&paths, remote.as_deref())?;
    ensure!(!pieces.is_empty(), "there are no files to send");
    if survey.skipped > 0 {
        eprintln!(
            "Not sent: {} hidden or unsupported file(s) and links",
            survey.skipped
        );
    }
    for path in &survey.unreadable {
        eprintln!("Not sent, unreadable: {path}");
    }
    if !survey.secrets.is_empty() && !how.allow_secrets {
        eprintln!("These look like secrets:");
        for (path, why) in survey.secrets.iter().take(10) {
            eprintln!("  {path}  ({why})");
        }
        if survey.secrets.len() > 10 {
            eprintln!("  and {} more", survey.secrets.len() - 10);
        }
        ensure!(
            io::stdin().is_terminal(),
            "nothing was sent. Leave these files out, or add --allow-secrets"
        );
        eprint!("Send them anyway? [y/N] ");
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        ensure!(
            matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            "nothing was sent"
        );
    }
    if how.strip_location && !survey.uncleanable.is_empty() {
        let shown: Vec<_> = survey.uncleanable.iter().take(5).cloned().collect();
        anyhow::bail!(
            "Jalantol cannot remove location data from {} of these files, such as {}. Nothing was sent. Convert them to JPEG, leave them out, or send without --strip-location",
            survey.uncleanable.len(),
            shown.join(", ")
        );
    }
    let job = how.job(host.clone(), pieces);
    let count = job.pieces.len();
    let failed = if later {
        // A job from the start, so it knows what arrived if the device goes away.
        let outbox = send::Outbox::open()?;
        let id = outbox.add(&job)?;
        match outbox.run(&id, &Lines) {
            Err(e) if client::unreachable_error(&e) => {
                println!(
                    "{host} cannot be reached. Kept in the outbox as {id}: the desktop app sends it when {host} is back, or run `jalantol outbox run`."
                );
                return Ok(());
            }
            Err(e) => {
                outbox.remove(&id)?;
                return Err(e);
            }
            Ok(0) => 0,
            Ok(failed) => {
                outbox.remove(&id)?;
                failed
            }
        }
    } else {
        send::deliver(&client::Peer::new(host)?, &job, &Default::default(), &Lines)?
    };
    ensure!(failed == 0, "{failed} of {count} files were not sent");
    Ok(())
}

fn outbox_command(action: OutboxAction) -> Result<()> {
    let outbox = send::Outbox::open()?;
    match action {
        OutboxAction::List { json } => {
            let all = outbox.list()?;
            if json {
                println!("{}", serde_json::to_string(&all)?);
                return Ok(());
            }
            if all.is_empty() {
                println!("The outbox is empty.");
            }
            for job in all {
                println!(
                    "{}  {}  to {}  {} of {} files sent, {}  {}",
                    job.id,
                    when(job.created),
                    job.host,
                    job.done,
                    job.files,
                    client::size(job.bytes),
                    job.names.join(", ")
                );
            }
            Ok(())
        }
        OutboxAction::Remove { id } => {
            outbox.remove(&id)?;
            println!("Removed {id}.");
            Ok(())
        }
        OutboxAction::Add { host, file, how } => {
            let (pieces, survey) = send::gather(&how.paths(file)?, None)?;
            ensure!(!pieces.is_empty(), "there are no files to send");
            ensure!(
                survey.secrets.is_empty() || how.allow_secrets,
                "some of these files look like secrets; confirm that they should be sent"
            );
            ensure!(
                !how.strip_location || survey.uncleanable.is_empty(),
                "location data cannot be removed from some of these files; leave them out or send them unchanged"
            );
            println!("{}", outbox.add(&how.job(host, pieces))?);
            Ok(())
        }
        OutboxAction::Survey { file, how } => {
            let (_, survey) = send::gather(&how.paths(file)?, None)?;
            println!("{}", serde_json::to_string(&survey)?);
            Ok(())
        }
        OutboxAction::Run { id: Some(id), json } => {
            let failed = if json {
                // The desktop app decides from this whether to try again later.
                match outbox.run(&id, &Json) {
                    Ok(failed) => {
                        Json.say(serde_json::json!({"event": "end", "failed": failed}));
                        failed
                    }
                    Err(e) => {
                        let kind = if client::unreachable_error(&e) {
                            "unreachable"
                        } else if e.is::<send::Declined>() {
                            "declined"
                        } else {
                            "error"
                        };
                        Json.say(serde_json::json!({"event": "error", "kind": kind, "error": format!("{e:#}")}));
                        return Err(e);
                    }
                }
            } else {
                outbox.run(&id, &Lines)?
            };
            ensure!(failed == 0, "{failed} files were not sent");
            Ok(())
        }
        OutboxAction::Run { id: None, .. } => {
            let mut trouble = 0;
            for job in outbox.list()? {
                match outbox.run(&job.id, &Lines) {
                    Ok(0) => println!("{} is complete.", job.id),
                    Ok(failed) => {
                        trouble += 1;
                        eprintln!("{}: {failed} files were not sent", job.id);
                    }
                    Err(e) => {
                        trouble += 1;
                        eprintln!("{} still waits for {}: {e:#}", job.id, job.host);
                    }
                }
            }
            ensure!(trouble == 0, "{trouble} job(s) are still in the outbox");
            Ok(())
        }
    }
}

fn key_command(action: KeyAction) -> Result<()> {
    let (host, addr) = match &action {
        KeyAction::List => {
            let all = keystore::list();
            if all.is_empty() {
                println!(
                    "No keys are stored on this computer. Add one with: jalantol key save HOST"
                );
            }
            for (addr, stored) in all {
                println!(
                    "{addr}  fingerprint {}  in {}",
                    keystore::fingerprint(&stored.key),
                    stored.place
                );
            }
            return Ok(());
        }
        KeyAction::Save { host, .. } | KeyAction::Status { host } | KeyAction::Forget { host } => {
            (host.clone(), devices::resolve(host)?)
        }
    };
    match action {
        KeyAction::Save { offline, .. } => {
            let key = prompt_key()?;
            valid_key(&key)?;
            if !offline {
                match client::Peer::with_key(&host, key.clone())?.check() {
                    Ok(()) => {}
                    Err(e) if client::unauthorized(&e) => {
                        return Err(e.context(format!(
                            "{addr} refused this key; copy the current one from the host"
                        )));
                    }
                    Err(e) => anyhow::bail!(
                        "could not check the key ({e:#}). Add --offline to store it without checking"
                    ),
                }
            }
            let place = keystore::save(&addr, &key)?;
            println!(
                "Stored the key for {addr} in {place} (fingerprint {}).",
                keystore::fingerprint(&key)
            );
            println!("ls, get, send and sync use it when JALANTOL_TOKEN is not set.");
        }
        KeyAction::Status { .. } => match keystore::find(&addr) {
            Some(stored) => println!(
                "A key for {addr} is stored in {} (fingerprint {}).",
                stored.place,
                keystore::fingerprint(&stored.key)
            ),
            None => println!("No key is stored for {addr}."),
        },
        KeyAction::List => unreachable!("handled above"),
        KeyAction::Forget { .. } => {
            if keystore::forget(&addr)? {
                println!("Removed the stored key for {addr}.");
            } else {
                println!("No key was stored for {addr}.");
            }
        }
    }
    Ok(())
}

/// Registers or removes the scheduled job that runs this sync.
fn schedule_sync(
    host: &str,
    folder: &std::path::Path,
    flags: &[&str],
    every: Option<std::time::Duration>,
) -> Result<()> {
    let folder = std::path::absolute(folder)?;
    let shown = schedule::without_trailing_slash(&PathBuf::from(server::shown(&folder)));
    let name = schedule::name(host, &shown);
    let Some(every) = every else {
        let name = schedule::existing(host, &shown);
        schedule::unregister(&name)?;
        println!(
            "Removed the scheduled sync {}. Synced files were not touched.",
            schedule::shown_name(&name)
        );
        return Ok(());
    };
    ensure!(
        every.as_secs() >= 60,
        "schedule a sync at most once a minute, e.g. --schedule 30m"
    );
    let addr = devices::resolve(host)?;
    let Some(key) = keystore::lookup(&addr) else {
        anyhow::bail!(
            "store the key for {addr} first, so the scheduled sync can use it: jalantol key save {host}"
        );
    };
    // A desktop keyring is locked while you are logged out; the timer is not.
    #[cfg(target_os = "linux")]
    if let Some(place) = keystore::save_file(&addr, &key)? {
        println!(
            "Also stored the key in {place}, so the timer can read it while you are logged out."
        );
    }
    #[cfg(not(target_os = "linux"))]
    let _ = key;
    let exe = PathBuf::from(server::shown(&std::env::current_exe()?.canonicalize()?));
    let log = schedule::log_path(&name)?;
    let start = (chrono::Local::now() + chrono::Duration::minutes(1))
        .format("%Y-%m-%dT%H:%M:00")
        .to_string();
    let task = schedule::Task {
        exe: &exe,
        host,
        folder: &shown,
        flags,
        every,
        log: &log,
        start: &start,
    };
    let first = schedule::register(&name, &task)?;
    // A task from a 0.8.3 build of main has the name without the path's hash.
    let legacy = schedule::legacy_name(host, &shown);
    if cfg!(windows)
        && schedule::existing(host, &shown) == name
        && schedule::describe(&legacy).is_ok()
    {
        schedule::unregister(&legacy)?;
        println!("Replaced the older task for this sync: {legacy}");
    }
    println!(
        "Scheduled {}: every {} min, {first}.",
        schedule::shown_name(&name),
        every.as_secs() / 60,
    );
    println!("{}", schedule::how_it_runs());
    if !cfg!(windows) && service::fragile_exe(&exe) {
        eprintln!("{}", service::fragile_warning(&exe, "the scheduled sync"));
    }
    println!("Log: {}", log.display());
    println!(
        "Check it: jalantol sync {host} {} --schedule-status",
        schedule::quote(&shown.to_string_lossy())
    );
    Ok(())
}

/// The normal interval after success. After a failure, try again after 30 s,
/// doubling with each consecutive failure up to 15 minutes, or up to the
/// interval itself if that is longer: an hourly sync notices a host that
/// rebooted within minutes, not an hour later.
fn backoff(every: u64, failures: u32) -> u64 {
    if failures == 0 {
        return every;
    }
    30u64
        .saturating_mul(1 << (failures - 1).min(20))
        .min(every.max(900))
}

#[cfg(test)]
mod tests {
    #[test]
    fn backoff_is_capped() {
        assert_eq!(super::backoff(30, 0), 30);
        assert_eq!(super::backoff(30, 1), 30);
        assert_eq!(super::backoff(30, 3), 120);
        assert_eq!(super::backoff(30, 40), 900);
        assert_eq!(super::backoff(3600, 0), 3600);
        // An hourly sync retries a rebooting host within minutes.
        assert_eq!(super::backoff(3600, 1), 30);
        assert_eq!(super::backoff(3600, 4), 240);
        assert_eq!(super::backoff(3600, 40), 3600);
    }
}
