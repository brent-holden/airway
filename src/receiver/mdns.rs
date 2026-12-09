//! Bonjour advertisement through the system Avahi daemon. We run
//! `avahi-publish` children: when Airway exits (or is killed) the children
//! die with it and the services disappear from the network.

use anyhow::{Context, Result};
use tokio::process::{Child, Command};

pub const FEATURES: &str = "0x5A7FFEE6,0x0";
pub const MODEL: &str = "AppleTV3,2";
pub const SRCVERS: &str = "220.68";
pub const PI: &str = "2e388006-13ba-4041-9a67-25dd4a43d536";

pub struct Advertisement {
    children: Vec<Child>,
}

/// TXT records for `_airplay._tcp`; also returned verbatim from GET /info.
pub fn airplay_txt(device_id: &str, pk_hex: &str) -> Vec<(String, String)> {
    [
        ("deviceid", device_id),
        ("features", FEATURES),
        ("flags", "0x4"),
        ("model", MODEL),
        ("pk", pk_hex),
        ("pi", PI),
        ("pw", "false"),
        ("srcvers", SRCVERS),
        ("vv", "2"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

pub fn raop_txt(pk_hex: &str) -> Vec<(String, String)> {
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
        ("pw", "false"),
        ("sf", "0x4"),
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

fn publish(name: &str, kind: &str, port: u16, txt: &[(String, String)]) -> Result<Child> {
    let mut cmd = Command::new("avahi-publish");
    cmd.arg("-s").arg(name).arg(kind).arg(port.to_string());
    for (k, v) in txt {
        cmd.arg(format!("{k}={v}"));
    }
    // Die with us even if we crash.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    cmd.spawn().with_context(|| format!("starting avahi-publish for {kind}"))
}

impl Advertisement {
    pub fn start(name: &str, mac: &[u8; 6], pk_hex: &str, port: u16) -> Result<Self> {
        let device_id = mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":");
        let raop_name = format!("{}@{name}", mac.iter().map(|b| format!("{b:02X}")).collect::<String>());
        let a = publish(name, "_airplay._tcp", port, &airplay_txt(&device_id, pk_hex))?;
        let r = publish(&raop_name, "_raop._tcp", port, &raop_txt(pk_hex))?;
        log::info!("advertising \"{name}\" via Avahi on port {port}");
        Ok(Self { children: vec![a, r] })
    }

    /// Resolves when an avahi-publish child exits (name collision, avahi-daemon
    /// stopped, ...), with its error output.
    pub async fn failed(&mut self) -> String {
        let (a, b) = self.children.split_at_mut(1);
        let child = tokio::select! {
            _ = a[0].wait() => &mut a[0],
            _ = b[0].wait() => &mut b[0],
        };
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            use tokio::io::AsyncReadExt;
            let _ = e.read_to_string(&mut err).await;
        }
        if err.contains("Got SIGTERM") || err.contains("Got SIGINT") {
            // Session shutdown reached the helper before us; not a failure.
            std::future::pending::<()>().await;
        }
        let err = err.lines().last().unwrap_or("avahi-publish exited").trim().to_string();
        format!("Bonjour advertisement failed: {err}")
    }
}
