//! Bonjour advertisement through the system Avahi daemon (over D-Bus). The
//! services disappear when Airway exits, since Avahi frees a client's entry
//! groups when its bus connection closes.

use anyhow::Result;

/// AirPlay feature bits, as advertised in mDNS ("features"/"ft") and in
/// `/info` and `/server-info`. Bits 0 (video) and 4 (HTTP Live Streaming)
/// let apps such as Plex hand a video over (`POST /play` with its URL)
/// instead of only mirroring the screen, which they black out.
pub const FEATURES: &str = "0x5A7FFEF7,0x0";

/// [`FEATURES`] as a number.
pub fn features() -> u64 {
    let (lo, hi) = FEATURES.split_once(',').expect("two halves");
    let n = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).expect("hex");
    n(lo) | (n(hi) << 32)
}
pub const MODEL: &str = "AppleTV3,2";
pub const SRCVERS: &str = "220.68";
pub const PI: &str = "2e388006-13ba-4041-9a67-25dd4a43d536";

pub struct Advertisement {
    published: crate::avahi::Published,
}

/// TXT records for `_airplay._tcp`; also returned verbatim from GET /info.
pub fn airplay_txt(device_id: &str, pk_hex: &str, pin: bool) -> Vec<(String, String)> {
    let pw = if pin { "true" } else { "false" };
    [
        ("deviceid", device_id),
        ("features", FEATURES),
        ("flags", "0x4"),
        ("model", MODEL),
        ("pk", pk_hex),
        ("pi", PI),
        ("pw", pw),
        ("srcvers", SRCVERS),
        ("vv", "2"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

pub fn raop_txt(pk_hex: &str, pin: bool) -> Vec<(String, String)> {
    let pw = if pin { "true" } else { "false" };
    // sf bit 7 (0x80) = password required
    let sf = if pin { "0x84" } else { "0x4" };
    [
        ("ch", "2"),
        ("cn", "0,1,2,3"),
        ("da", "true"),
        ("et", "0,3,5"),
        ("vv", "2"),
        ("ft", FEATURES),
        ("am", MODEL),
        ("md", "0,1,2"),
        ("rhd", "5.6.0.0"),
        ("pw", pw),
        ("sf", sf),
        ("sr", "44100"),
        ("ss", "16"),
        ("sv", "false"),
        ("tp", "UDP"),
        ("txtvers", "1"),
        ("vs", SRCVERS),
        ("vn", "65537"),
        ("pk", pk_hex),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// Encodes TXT records in DNS wire format (length-prefixed `key=value`).
pub fn txt_wire(txt: &[(String, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in txt {
        let e = format!("{k}={v}");
        out.push(e.len() as u8);
        out.extend_from_slice(e.as_bytes());
    }
    out
}

impl Advertisement {
    pub async fn start(name: &str, mac: &[u8; 6], pk_hex: &str, port: u16, pin: bool) -> Result<Self> {
        let device_id = mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":");
        let raop_name = format!("{}@{name}", mac.iter().map(|b| format!("{b:02X}")).collect::<String>());
        let published = crate::avahi::publish(&[
            (name, "_airplay._tcp", port, airplay_txt(&device_id, pk_hex, pin)),
            (&raop_name, "_raop._tcp", port, raop_txt(pk_hex, pin)),
        ])
        .await?;
        log::info!("advertising \"{name}\" via Avahi on port {port}");
        Ok(Self { published })
    }

    /// Resolves when the advertisement fails (e.g. name collision).
    pub async fn failed(&mut self) -> String {
        self.published.failed().await
    }
}

#[cfg(test)]
mod tests {
    /// Bits 0 (video) and 4 (HLS) make iOS hand a video over (`POST /play`)
    /// instead of blacking it out when mirroring; bit 7 is screen mirroring.
    #[test]
    fn features_advertise_video_and_mirroring() {
        let f = super::features();
        assert_eq!(f, 0x5A7FFEF7);
        for bit in [0, 4, 7, 9, 27] {
            assert!(f & (1 << bit) != 0, "bit {bit}");
        }
        // No HEVC screen mirroring (bit 42): the mirror path is H.264 only.
        assert!(f & (1 << 42) == 0);
    }
}
