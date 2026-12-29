use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

/// Where the Mac app and Homebrew put the Tailscale CLI. launchd starts
/// scheduled syncs and login items with only /usr/bin:/bin:/usr/sbin:/sbin on
/// PATH, and the Mac app does not always link the CLI into a PATH folder.
#[cfg(target_os = "macos")]
const MAC_TAILSCALE: &[&str] = &[
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];

/// The Tailscale CLI: the first `tailscale` on PATH, then, on a Mac, the
/// places Tailscale installs it.
pub fn tailscale() -> std::process::Command {
    #[cfg(target_os = "macos")]
    let program = find_tailscale(std::env::var_os("PATH"), MAC_TAILSCALE, |p| p.is_file());
    #[cfg(not(target_os = "macos"))]
    let program = std::path::PathBuf::from("tailscale");
    crate::child::command(program)
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn find_tailscale(
    path: Option<std::ffi::OsString>,
    known: &[&str],
    exists: impl Fn(&std::path::Path) -> bool,
) -> std::path::PathBuf {
    let on_path = path
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("tailscale"));
    on_path
        .chain(known.iter().map(std::path::PathBuf::from))
        .find(|p| exists(p))
        .unwrap_or_else(|| "tailscale".into())
}

#[derive(Deserialize)]
struct Status {
    #[serde(rename = "Peer")]
    peers: Option<BTreeMap<String, Device>>,
    #[serde(rename = "Self")]
    this: Option<Device>,
}

#[derive(Deserialize)]
struct Device {
    #[serde(rename = "HostName")]
    host: String,
    #[serde(rename = "DNSName", default)]
    dns: String,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<IpAddr>>,
    #[serde(rename = "Online", default)]
    online: bool,
}

impl Device {
    fn address(&self) -> Option<Ipv4Addr> {
        self.ips.as_ref()?.iter().find_map(|ip| match ip {
            IpAddr::V4(v) if !v.is_loopback() && crate::check_ip(*v).is_ok() => Some(*v),
            _ => None,
        })
    }
    fn name(&self) -> &str {
        self.dns
            .split('.')
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.host)
    }
}

/// The device behind a caller's address, for logs and questions: its Tailscale
/// name, or the address itself. Asks Tailscale at most every five minutes.
pub fn name_of(ip: IpAddr) -> String {
    type Names = Option<(Instant, HashMap<IpAddr, String>)>;
    static NAMES: Mutex<Names> = Mutex::new(None);
    if ip.is_loopback() {
        return "this computer".into();
    }
    let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    if names
        .as_ref()
        .is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(300))
    {
        let all = status().map(|s| s.peers.unwrap_or_default().into_values().chain(s.this));
        let map = all
            .into_iter()
            .flatten()
            .flat_map(|d| {
                let name = d.name().to_owned();
                let ips = d.ips.unwrap_or_default();
                ips.into_iter().map(move |ip| (ip, name.clone()))
            })
            .collect();
        *names = Some((Instant::now(), map));
    }
    names
        .as_ref()
        .and_then(|(_, map)| map.get(&ip).cloned())
        .unwrap_or_else(|| ip.to_string())
}

fn status() -> Result<Status> {
    let output = tailscale()
        .args(["status", "--json"])
        .output()
        .context("install the tailscale CLI for device names, or use an IPv4 address")?;
    ensure!(
        output.status.success(),
        "could not read Tailscale devices. Check the Tailscale connection"
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn discover() -> Result<Vec<Device>> {
    let status = status()?;
    let mut devices: Vec<_> = status
        .peers
        .unwrap_or_default()
        .into_values()
        .filter(|d| d.address().is_some())
        .collect();
    devices.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.name().cmp(b.name())));
    Ok(devices)
}

/// Probes port 7433 on online peers with bounded concurrency (300 ms timeout)
/// to detect active Jalantol shares on the tailnet.
fn probe_shares(devices: &[Device]) -> Vec<bool> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let targets: Vec<(usize, std::net::Ipv4Addr)> = devices
        .iter()
        .enumerate()
        .filter_map(|(idx, d)| d.online.then(|| d.address().map(|ip| (idx, ip))).flatten())
        .collect();
    if targets.is_empty() {
        return vec![false; devices.len()];
    }
    let flags: Vec<AtomicBool> = (0..devices.len()).map(|_| AtomicBool::new(false)).collect();
    let cursor = AtomicUsize::new(0);
    let workers = targets.len().min(32);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = cursor.fetch_add(1, Ordering::Relaxed);
                    let Some(&(idx, ip)) = targets.get(i) else {
                        break;
                    };
                    if std::net::TcpStream::connect_timeout(
                        &std::net::SocketAddr::V4(SocketAddrV4::new(ip, 7433)),
                        std::time::Duration::from_millis(300),
                    )
                    .is_ok()
                    {
                        flags[idx].store(true, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    flags.into_iter().map(AtomicBool::into_inner).collect()
}

fn format_devices_json(
    devices: &[Device],
    sharing: Option<&[bool]>,
    stored: &[SocketAddrV4],
) -> Result<String> {
    let items: Vec<serde_json::Value> = devices
        .iter()
        .enumerate()
        .filter_map(|(i, peer)| {
            let ip = peer.address()?.to_string();
            let mut obj = serde_json::json!({
                "name": peer.name(),
                "ip": ip,
                "online": peer.online,
                // Ports of shares there that this computer has a key for.
                "ports": stored.iter().filter(|a| a.ip().to_string() == ip).map(|a| a.port()).collect::<Vec<_>>(),
            });
            if let Some(flags) = sharing {
                obj["sharing"] = serde_json::json!(flags.get(i).copied().unwrap_or(false));
            }
            Some(obj)
        })
        .collect();
    Ok(serde_json::to_string(&items)?)
}

/// Number of currently online Tailscale peers, or `None` if Tailscale CLI is unavailable.
pub fn online_count() -> Option<usize> {
    let devices = discover().ok()?;
    Some(devices.iter().filter(|d| d.online).count())
}

pub fn show(json: bool, scan: bool) -> Result<()> {
    let devices = discover()?;
    let sharing = scan.then(|| probe_shares(&devices));
    if json {
        println!(
            "{}",
            format_devices_json(&devices, sharing.as_deref(), &crate::keystore::known())?
        );
        return Ok(());
    }
    if devices.is_empty() {
        println!(
            "No other Tailscale peers found yet. Install Tailscale on your other device and sign in with the same account."
        );
        return Ok(());
    }
    if scan {
        println!("Tailscale peers (scanned port 7433 for active Jalantol shares)");
    } else {
        println!("Tailscale peers (add --scan to check which peers have an active Jalantol share)");
    }
    for (i, peer) in devices.iter().enumerate() {
        let active = sharing
            .as_deref()
            .and_then(|s| s.get(i).copied())
            .unwrap_or(false);
        let badge = if active {
            "  [Jalantol share active]"
        } else {
            ""
        };
        println!(
            "{:8} {:16} {}{badge}",
            if peer.online { "online" } else { "offline" },
            peer.address().unwrap(),
            peer.name().escape_default()
        );
    }
    Ok(())
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn suggest_peer<'a>(name: &str, devices: &'a [Device]) -> Option<&'a str> {
    let q = name.to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    devices
        .iter()
        .filter_map(|p| {
            let cand = p.name();
            let cl = cand.to_ascii_lowercase();
            let score = if cl.starts_with(&q) || q.starts_with(&cl) {
                1
            } else {
                let d = edit_distance(&q, &cl);
                if d <= 2 { d + 1 } else { return None }
            };
            Some((score, cand))
        })
        .min_by_key(|(s, _)| *s)
        .map(|(_, cand)| cand)
}

fn lookup(name: &str, devices: &[Device]) -> Result<Ipv4Addr> {
    let name = name.trim_end_matches('.');
    let mut matches = devices.iter().filter(|p| {
        [p.name(), &p.host, p.dns.trim_end_matches('.')]
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
    });
    let Some(device) = matches.next() else {
        if let Some(hint) = suggest_peer(name, devices) {
            anyhow::bail!("unknown device {name:?}. Did you mean {hint:?}? (Run jalantol devices)");
        }
        anyhow::bail!("unknown device. Run jalantol devices");
    };
    ensure!(
        matches.next().is_none(),
        "ambiguous device name. Use its Tailscale IPv4 address"
    );
    device
        .address()
        .context("device has no Tailscale IPv4 address")
}

pub fn resolve(host: &str) -> Result<SocketAddrV4> {
    let host = host.trim();
    let host = host
        .strip_prefix("http://")
        .or_else(|| host.strip_prefix("https://"))
        .unwrap_or(host)
        .trim_end_matches('/');
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, port.parse::<u16>().context("invalid port")?),
        None => (host, 7433),
    };
    ensure!(
        port > 0 && !name.trim_matches('.').is_empty(),
        "invalid device or port"
    );
    let ip = match name.parse::<Ipv4Addr>() {
        Ok(ip) => ip,
        // Tailscale down on this machine: as unreachable as a sleeping host.
        Err(_) => lookup(
            name,
            &discover().map_err(|e| crate::client::unreachable_because(format!("{e:#}")))?,
        )?,
    };
    crate::check_ip(ip)?;
    Ok(SocketAddrV4::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unique_tailnet_names_only() {
        let peer = || {
            serde_json::from_str::<Device>(r#"{"HostName":"Lab","DNSName":"spark.example.ts.net.","TailscaleIPs":["::1","100.64.1.2"]}"#).unwrap()
        };
        for name in ["lab", "Spark", "spark.example.ts.net"] {
            assert_eq!(
                lookup(name, &[peer()]).unwrap(),
                Ipv4Addr::new(100, 64, 1, 2)
            );
        }
        assert!(lookup("lab", &[peer(), peer()]).is_err());
        assert!(resolve("192.168.1.1").is_err());
        assert_eq!(
            resolve("http://100.64.1.2:7433/").unwrap(),
            SocketAddrV4::new(Ipv4Addr::new(100, 64, 1, 2), 7433)
        );
        assert_eq!(
            resolve("http://100.64.1.2/").unwrap(),
            SocketAddrV4::new(Ipv4Addr::new(100, 64, 1, 2), 7433)
        );
        let json: serde_json::Value = serde_json::from_str(
            &format_devices_json(
                &[peer()],
                Some(&[true]),
                &["100.64.1.2:7434".parse().unwrap()],
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(json[0]["name"], "spark");
        assert_eq!(json[0]["ip"], "100.64.1.2");
        assert_eq!(json[0]["sharing"], true);
        assert_eq!(json[0]["ports"], serde_json::json!([7434]));
    }

    /// PATH wins; without one (launchd), the known places are tried in order.
    #[test]
    fn finds_the_tailscale_cli() {
        use std::path::{Path, PathBuf};
        let known = [
            "/usr/local/bin/tailscale",
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ];
        let path = std::env::join_paths(["/usr/bin", "/opt/tools"]).ok();
        let only = |p: &'static str| move |c: &Path| c == Path::new(p);
        assert_eq!(
            find_tailscale(path.clone(), &known, |c| c
                == Path::new("/opt/tools/tailscale")
                || c == Path::new(known[0])),
            PathBuf::from("/opt/tools/tailscale")
        );
        assert_eq!(
            find_tailscale(None, &known, only(known[1])),
            PathBuf::from(known[1])
        );
        assert_eq!(
            find_tailscale(path, &known, |_| false),
            PathBuf::from("tailscale")
        );
    }
}
