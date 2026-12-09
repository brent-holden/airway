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
pub fn is_video_device(dev: &crate::audio_out::AirPlaySink) -> bool {
    dev.model.starts_with("AppleTV")
}
