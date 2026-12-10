//! "Allow this device?": the first time a device tries to play on the
//! receiver, the user is asked on this computer. Devices can be allowed
//! once (until Airway quits) or always (saved). Used by AirPlay senders
//! that didn't enter the receiver PIN, other Airways, and DLNA controllers.

use crate::config::data_dir;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// How long the user has to answer (senders give up after about this).
pub const ASK_TIMEOUT: Duration = Duration::from_secs(30);
/// After a Deny, the same device isn't asked about again for this long.
const DENY_QUIET: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Deny,
    /// Until Airway quits.
    AllowOnce,
    /// Saved.
    AlwaysAllow,
}

/// A question for the user.
pub struct Prompt {
    /// "Pixel 9", "Brent's iPad".
    pub name: String,
    /// "Android app BubbleUPnP at 192.168.1.40", "iPad (iPad13,1)".
    pub detail: String,
    pub reply: oneshot::Sender<Decision>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Allowed {
    pub key: String,
    pub name: String,
}

pub struct Access {
    ask: bool,
    saved: Mutex<Vec<Allowed>>,
    session: Mutex<HashSet<String>>,
    denied: Mutex<HashMap<String, Instant>>,
    /// One question at a time (a phone often sends several requests).
    asking: tokio::sync::Mutex<()>,
    prompts: Option<mpsc::UnboundedSender<Prompt>>,
}

fn path() -> std::path::PathBuf {
    data_dir().join("receiver-allowed.json")
}

/// The devices allowed always.
pub fn load_saved() -> Vec<Allowed> {
    std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// Forgets every always-allowed device.
pub fn forget_saved() {
    let _ = std::fs::remove_file(path());
}

impl Access {
    /// `ask`: whether new devices need the user's OK at all. Without a
    /// prompt channel every unknown device is refused.
    pub fn new(ask: bool, prompts: Option<mpsc::UnboundedSender<Prompt>>) -> Self {
        Self {
            ask,
            saved: Mutex::new(load_saved()),
            session: Default::default(),
            denied: Default::default(),
            asking: Default::default(),
            prompts,
        }
    }

    /// Lets everyone in (tests, and "ask" turned off).
    pub fn open() -> Self {
        Self::new(false, None)
    }

    fn known(&self, key: &str) -> Option<bool> {
        if self.session.lock().unwrap().contains(key) || self.saved.lock().unwrap().iter().any(|a| a.key == key) {
            return Some(true);
        }
        let mut d = self.denied.lock().unwrap();
        d.retain(|_, t| t.elapsed() < DENY_QUIET);
        d.contains_key(key).then_some(false)
    }

    /// Whether the device `key` may play; asks the user the first time.
    pub async fn admit(&self, key: &str, name: &str, detail: &str) -> bool {
        if !self.ask {
            return true;
        }
        if let Some(k) = self.known(key) {
            return k;
        }
        let _one = self.asking.lock().await;
        if let Some(k) = self.known(key) {
            return k;
        }
        let Some(prompts) = &self.prompts else { return false };
        let (tx, rx) = oneshot::channel();
        log::info!("asking whether {name} ({detail}) may play here");
        if prompts.send(Prompt { name: name.to_string(), detail: detail.to_string(), reply: tx }).is_err() {
            return false;
        }
        let d = tokio::time::timeout(ASK_TIMEOUT, rx).await.ok().and_then(Result::ok).unwrap_or(Decision::Deny);
        log::info!("{name}: {d:?}");
        match d {
            Decision::AllowOnce => {
                self.session.lock().unwrap().insert(key.to_string());
            }
            Decision::AlwaysAllow => {
                let mut s = self.saved.lock().unwrap();
                s.retain(|a| a.key != key);
                s.push(Allowed { key: key.to_string(), name: name.to_string() });
                let _ = std::fs::create_dir_all(data_dir());
                let _ = std::fs::write(path(), serde_json::to_string_pretty(&*s).unwrap_or_default());
            }
            Decision::Deny => {
                self.denied.lock().unwrap().insert(key.to_string(), Instant::now());
            }
        }
        d != Decision::Deny
    }
}

/// A stable key for a LAN device: its MAC address from the ARP table
/// (survives DHCP changing its IP), else its IP address.
pub fn device_key(ip: IpAddr) -> String {
    let ip = ip.to_canonical();
    if let IpAddr::V4(v4) = ip {
        if let Ok(arp) = std::fs::read_to_string("/proc/net/arp") {
            // IP address  HW type  Flags  HW address  Mask  Device
            for l in arp.lines().skip(1) {
                let f: Vec<&str> = l.split_whitespace().collect();
                if f.len() >= 4 && f[0] == v4.to_string() && f[3] != "00:00:00:00:00:00" {
                    return format!("mac:{}", f[3].to_ascii_lowercase());
                }
            }
        }
    }
    format!("ip:{ip}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn asks_once_and_remembers() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Prompt>();
        let a = Access::new(true, Some(tx));
        let answer = tokio::spawn(async move {
            let mut n = 0;
            while let Some(p) = rx.recv().await {
                n += 1;
                let d = if p.name == "bad" { Decision::Deny } else { Decision::AllowOnce };
                let _ = p.reply.send(d);
            }
            n
        });
        assert!(a.admit("k1", "phone", "x").await);
        assert!(a.admit("k1", "phone", "x").await); // remembered: no new prompt
        assert!(!a.admit("k2", "bad", "x").await);
        assert!(!a.admit("k2", "bad", "x").await); // denied recently: no new prompt
        drop(a);
        assert_eq!(answer.await.unwrap(), 2);
        assert!(Access::open().ask == false);
        assert!(device_key("127.0.0.1".parse().unwrap()).starts_with("ip:"));
    }
}
