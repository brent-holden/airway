use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Name shown in the iPad's Screen Mirroring list.
    pub receiver_name: String,
    /// Start the receiver when the daemon starts (off by default: nothing
    /// listens on the network until the user turns it on).
    pub receiver_enabled: bool,
    /// Display size advertised to the sender (it scales to fit, keeping aspect).
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    /// Open the mirror window fullscreen.
    pub fullscreen: bool,
    /// Jitter buffer for the mirrored video and audio, in ms.
    pub latency_ms: u64,
    /// AirPlay sinks (PipeWire node names) audio was last shared to.
    pub audio_targets: Vec<String>,
    /// Restore audio sharing to `audio_targets` on startup.
    pub restore_audio: bool,
    /// Local sink to fall back to when sharing stops.
    pub local_sink: Option<String>,
    /// PIN iPads/iPhones must enter to use the receiver (None = no PIN).
    pub receiver_pin: Option<String>,
    /// Ask on this computer before a new device plays on the receiver.
    pub receiver_ask: bool,
    /// Closing the window leaves Airway running in the background (else
    /// it quits).
    pub keep_running: bool,
    /// The "still running in the background" notice was shown once.
    pub told_background: bool,
    /// Start in the tray, without opening the window (every start,
    /// including at login).
    pub start_in_tray: bool,
    /// Apple TVs (device ids) whose audio plays through their video player
    /// (the Chromecast MP3 stream): for TVs whose sound goes to a Bluetooth
    /// speaker, which drops AirPlay 2 realtime audio.
    pub tv_player_audio: Vec<String>,
    /// Interface to receive and find devices on (None = all, with the
    /// default route's as the LAN).
    pub network: Option<String>,
    /// Stream to every AirPlay speaker with AirPlay 2 (lower delay;
    /// experimental), not just those that refuse the older AirPlay.
    pub airplay2_speakers: bool,
    /// Network (interface/gateway) where a TV or Chromecast has streamed
    /// from this computer: the firewall evidently lets them in there.
    pub firewall_verified: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        let host = hostname()
            .map(|h| h.split('.').next().unwrap_or("").to_string())
            .filter(|h| !h.is_empty() && h != "localhost")
            .unwrap_or_else(|| "Linux".into());
        Self {
            receiver_name: format!("Airway ({host})"),
            receiver_enabled: false,
            width: 1920,
            height: 1080,
            max_fps: 60,
            fullscreen: false,
            latency_ms: 120,
            audio_targets: vec![],
            restore_audio: false,
            local_sink: None,
            receiver_pin: None,
            receiver_ask: true,
            keep_running: true,
            told_background: false,
            start_in_tray: false,
            network: None,
            tv_player_audio: vec![],
            airplay2_speakers: false,
            firewall_verified: None,
        }
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("airway")
}

pub fn data_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("airway")
}

impl Config {
    fn path() -> PathBuf {
        config_dir().join("config.json")
    }

    pub fn load() -> Self {
        match std::fs::read_to_string(Self::path()) {
            Ok(s) => {
                let mut c: Self = serde_json::from_str(&s).unwrap_or_else(|e| {
                    log::warn!("config parse error ({e}); using defaults");
                    Self::default()
                });
                // Early Flatpak builds couldn't read the hostname and saved
                // this placeholder; replace it with the real default.
                if c.receiver_name == "Airway (Linux)" {
                    c.receiver_name = Self::default().receiver_name;
                }
                c
            }
            Err(_) => {
                let c = Self::default();
                c.save();
                c
            }
        }
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(config_dir());
        if let Err(e) = std::fs::write(Self::path(), serde_json::to_string_pretty(self).unwrap()) {
            log::warn!("could not save config: {e}");
        }
        // It can hold the receiver PIN: readable only by the user.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(Self::path(), std::fs::Permissions::from_mode(0o600));
    }
}

/// The kernel hostname (works in a Flatpak, where /etc/hostname isn't shared).
fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).trim().to_string())
}

/// Bonjour service names are limited to 63 bytes, and the AirPlay audio
/// name adds a 13-byte "MACADDRESS@" prefix.
pub fn clean_receiver_name(name: &str) -> Option<String> {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).collect();
    if name.is_empty() {
        return None;
    }
    let mut out = String::new();
    for c in name.chars() {
        if out.len() + c.len_utf8() > 50 {
            break;
        }
        out.push(c);
    }
    Some(out)
}
