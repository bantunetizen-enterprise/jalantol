use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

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
    let output = crate::child::command("tailscale")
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

pub fn show(json: bool) -> Result<()> {
    if json {
        let stored = crate::keystore::known();
        let all: Vec<_> = discover()?
            .iter()
            .filter_map(|d| {
                let ip = d.address()?;
                // Ports of shares on that device this computer has a key for.
                let ports: Vec<u16> = stored
                    .iter()
                    .filter(|a| *a.ip() == ip)
                    .map(|a| a.port())
                    .collect();
                Some(serde_json::json!({"name": d.name(), "address": ip, "online": d.online, "ports": ports}))
            })
            .collect();
        println!("{}", serde_json::to_string(&all)?);
        return Ok(());
    }
    println!("Tailscale peers (online status does not check whether Jalantol is running)");
    for peer in discover()? {
        println!(
            "{:8} {:16} {}",
            if peer.online { "online" } else { "offline" },
            peer.address().unwrap(),
            peer.name().escape_default()
        );
    }
    Ok(())
}

fn lookup(name: &str, devices: &[Device]) -> Result<Ipv4Addr> {
    let name = name.trim_end_matches('.');
    let mut matches = devices.iter().filter(|p| {
        [p.name(), &p.host, p.dns.trim_end_matches('.')]
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
    });
    let device = matches
        .next()
        .context("unknown device. Run jalantol devices")?;
    ensure!(
        matches.next().is_none(),
        "ambiguous device name. Use its Tailscale IPv4 address"
    );
    device
        .address()
        .context("device has no Tailscale IPv4 address")
}

pub fn resolve(host: &str) -> Result<SocketAddrV4> {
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
    }
}
