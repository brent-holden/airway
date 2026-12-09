//! Screen mirroring to Apple TVs (AirPlay 2 URL playback of a live HLS
//! stream, after HomeKit-style pairing).

pub mod audio;
pub mod capture;
pub mod hap;
pub mod session;

use hap::Credentials;
use std::collections::HashMap;

/// Saved Apple TV pairings, keyed by the device's MAC-based id (stable
/// across IP changes). The file is readable only by the user.
pub struct Pairings {
    path: std::path::PathBuf,
    map: HashMap<String, Credentials>,
}

impl Pairings {
    pub fn load() -> Self {
        let path = crate::config::config_dir().join("appletv-pairings.json");
        let map = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Self { path, map }
    }

    pub fn get(&self, id: &str) -> Option<&Credentials> {
        self.map.get(id)
    }

    pub fn set(&mut self, id: &str, cred: Option<Credentials>) {
        match cred {
            Some(c) => self.map.insert(id.to_string(), c),
            None => self.map.remove(id),
        };
        let _ = std::fs::create_dir_all(crate::config::config_dir());
        let json = serde_json::to_string_pretty(&self.map).unwrap_or_default();
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&self.path) {
            let _ = f.write_all(json.as_bytes());
        }
    }
}

/// Stable id for an AirPlay device: the MAC part of its RAOP name.
pub fn device_id(dev: &crate::audio_out::AirPlaySink) -> Option<String> {
    let name = crate::raop_password::raop_name(dev.args.as_ref()?)?;
    Some(name.split('@').next()?.to_string())
}

/// Devices that can play video (Apple TVs).
/// A modern Apple TV: paired (HomeKit-style) for audio and mirroring.
pub fn is_video_device(dev: &crate::audio_out::AirPlaySink) -> bool {
    dev.model.starts_with("AppleTV") && !is_url_receiver(dev)
}

/// Plays a stream URL sent with the original AirPlay video request
/// (`POST /play`): another computer running Airway (its receiver presents
/// itself as an Apple TV 3), or an old Apple TV 2 or 3. No pairing.
pub fn is_url_receiver(dev: &crate::audio_out::AirPlaySink) -> bool {
    dev.model.starts_with("AppleTV2,") || dev.model.starts_with("AppleTV3,")
}

/// An address for the device that answers. PipeWire may list a device by
/// its IPv6 address while the device's firewall only lets IPv4 in; if IPv6
/// doesn't answer quickly, look up its IPv4 address over mDNS instead.
pub async fn reachable(addr: std::net::SocketAddr, dev: &crate::audio_out::AirPlaySink) -> std::net::SocketAddr {
    if addr.is_ipv4() {
        return addr;
    }
    let quick = tokio::time::timeout(std::time::Duration::from_millis(1500), tokio::net::TcpStream::connect(addr)).await;
    if matches!(quick, Ok(Ok(_))) {
        return addr;
    }
    let host = dev.args.as_ref().and_then(|a| a.get("raop.hostname")).and_then(|v| v.as_str()).map(str::to_string);
    let found = crate::avahi::browse("_airplay._tcp", std::time::Duration::from_secs(3)).await.unwrap_or_default();
    let v4 = found
        .iter()
        .filter(|r| r.addr.is_ipv4())
        .find(|r| r.name == dev.label || host.as_deref().is_some_and(|h| r.host.eq_ignore_ascii_case(h)))
        .map(|r| r.addr);
    match v4 {
        Some(ip) => {
            log::info!("{} doesn't answer on {addr}; using {ip}", dev.label);
            std::net::SocketAddr::new(ip, addr.port())
        }
        None => addr,
    }
}

/// Shown under "Mirror screen to".
pub fn can_mirror_to(dev: &crate::audio_out::AirPlaySink) -> bool {
    is_video_device(dev) || is_url_receiver(dev)
}

/// True if the AirPlay device advertises "Require Password" (status flag
/// 0x80). Such Apple TVs show no PIN; the password is the pairing code.
/// Asks the device directly (fast); falls back to its mDNS advertisement.
pub async fn password_protected(addr: std::net::SocketAddr, iface: Option<&str>) -> bool {
    match session::status_flags(addr, iface).await {
        Ok(f) => return f & 0x80 != 0,
        Err(e) => log::debug!("GET /info from {addr}: {e:#}"),
    }
    let Ok(found) = crate::avahi::browse("_airplay._tcp", std::time::Duration::from_secs(2)).await else { return false };
    found
        .iter()
        .filter(|r| r.addr == addr.ip())
        .filter_map(|r| r.txt.iter().find(|(k, _)| k == "flags"))
        .filter_map(|(_, v)| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .any(|f| f & 0x80 != 0)
}
