//! Finds Google Cast devices (`_googlecast._tcp`) through Avahi.

use anyhow::{Context, Result};
use std::net::IpAddr;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct CastDevice {
    pub id: String,
    pub name: String,
    pub model: String,
    pub addr: IpAddr,
    pub port: u16,
    /// Interface the device was discovered on (where it's reachable directly).
    pub iface: String,
    /// For speaker groups: member device ids (normalized, see `norm_id`).
    pub members: Vec<String>,
}

/// Cast ids appear with and without dashes, in either case.
pub fn norm_id(id: &str) -> String {
    id.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase()
}

impl CastDevice {
    pub fn is_group(&self) -> bool {
        self.model == "Google Cast Group"
    }
}

/// Undo avahi-browse's `\DDD` (decimal byte) and `\x` escaping.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            let v: u32 = s[i + 1..i + 4].parse().unwrap_or(63);
            out.push(v.min(255) as u8);
            i += 4;
        } else if b[i] == b'\\' && i + 1 < b.len() {
            out.push(b[i + 1]);
            i += 2;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits avahi's TXT field (`"k=v" "k2=v2"`) into key/value pairs.
fn parse_txt(field: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut in_q = false;
    let mut esc = false;
    for c in field.chars() {
        if in_q {
            if esc {
                cur.push('\\');
                cur.push(c);
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_q = false;
                let v = unescape(&cur);
                if let Some((k, val)) = v.split_once('=') {
                    out.push((k.to_string(), val.to_string()));
                }
                cur.clear();
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_q = true;
        }
    }
    out
}

pub fn parse(output: &str) -> Vec<CastDevice> {
    let mut found: Vec<CastDevice> = vec![];
    for line in output.lines() {
        // =;iface;proto;name;type;domain;host;addr;port;txt
        let f: Vec<&str> = line.splitn(10, ';').collect();
        if f.len() < 10 || f[0] != "=" {
            continue;
        }
        let Ok(addr) = f[7].parse::<IpAddr>() else { continue };
        if matches!(addr, IpAddr::V6(a) if a.segments()[0] & 0xffc0 == 0xfe80) {
            continue; // link-local needs a scope id; IPv4/ULA entries exist too
        }
        let Ok(port) = f[8].parse::<u16>() else { continue };
        let txt = parse_txt(f[9]);
        let get = |k: &str| txt.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
        let Some(id) = get("id") else { continue };
        let dev = CastDevice {
            name: get("fn").unwrap_or_else(|| unescape(f[3])),
            model: get("md").unwrap_or_default(),
            id,
            addr,
            port,
            iface: f[1].to_string(),
            members: vec![],
        };
        match found.iter_mut().find(|d| d.id == dev.id) {
            Some(existing) => {
                if existing.addr.is_ipv6() && dev.addr.is_ipv4() {
                    *existing = dev;
                }
            }
            None => found.push(dev),
        }
    }
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    found
}

pub async fn discover() -> Result<Vec<CastDevice>> {
    let out = tokio::time::timeout(
        Duration::from_secs(8),
        Command::new("avahi-browse").args(["-rptk", "_googlecast._tcp"]).output(),
    )
    .await
    .context("avahi-browse timed out")?
    .context("running avahi-browse (install avahi-tools)")?;
    let mut devs = parse(&String::from_utf8_lossy(&out.stdout));
    let lookups = devs.iter().enumerate().filter(|(_, d)| d.is_group()).map(|(i, d)| {
        let d = d.clone();
        async move { (i, group_members(&d).await) }
    });
    for (i, members) in futures_join(lookups).await {
        devs[i].members = members;
    }
    Ok(devs)
}

async fn futures_join<F: std::future::Future + Send + 'static>(fs: impl Iterator<Item = F>) -> Vec<F::Output>
where
    F::Output: Send + 'static,
{
    let handles: Vec<_> = fs.map(tokio::spawn).collect();
    let mut out = vec![];
    for h in handles {
        if let Ok(v) = h.await {
            out.push(v);
        }
    }
    out
}

/// Members of a speaker group, asked of the group leader over the Cast
/// multizone namespace (nothing is launched). Cached for 5 minutes.
async fn group_members(g: &CastDevice) -> Vec<String> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Instant;
    static CACHE: Mutex<Option<HashMap<String, (Instant, Vec<String>)>>> = Mutex::new(None);
    if let Some((t, m)) = CACHE.lock().unwrap().get_or_insert_with(HashMap::new).get(&g.id) {
        if t.elapsed() < Duration::from_secs(300) {
            return m.clone();
        }
    }
    let members = match tokio::time::timeout(Duration::from_secs(4), fetch_members(g)).await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => {
            log::debug!("group {}: {e:#}", g.name);
            return vec![];
        }
        Err(_) => return vec![],
    };
    log::debug!("group {} has {} members", g.name, members.len());
    CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(g.id.clone(), (Instant::now(), members.clone()));
    members
}

async fn fetch_members(g: &CastDevice) -> Result<Vec<String>> {
    use super::protocol::{NS_CONNECTION, NS_MULTIZONE, connect};
    use serde_json::json;
    let (mut w, mut rx) = connect(std::net::SocketAddr::new(g.addr, g.port), Some(&g.iface)).await?;
    w.send("sender-airway", "receiver-0", NS_CONNECTION, &json!({"type": "CONNECT"})).await?;
    w.send("sender-airway", "receiver-0", NS_MULTIZONE, &json!({"type": "GET_STATUS", "requestId": 1})).await?;
    while let Some(m) = rx.recv().await {
        if m.namespace == NS_MULTIZONE {
            let j = m.json();
            if let Some(devs) = j["status"]["devices"].as_array() {
                return Ok(devs.iter().filter_map(|d| d["deviceId"].as_str()).map(norm_id).collect());
            }
        }
    }
    anyhow::bail!("connection closed")
}

/// Turns the user's selection into Cast sessions. Speakers that together make
/// up a whole speaker group are cast to as that group, because only Google's
/// multi-room playback keeps several speakers in sync; independent sessions
/// each buffer on their own clock and drift apart. Returns the sessions (each
/// with the selected device ids it covers) and any speakers left playing
/// independently of each other.
pub fn plan(selected: &[CastDevice], all: &[CastDevice]) -> (Vec<(CastDevice, Vec<String>)>, Vec<String>) {
    let mut left: Vec<&CastDevice> = selected.iter().collect();
    let mut sessions: Vec<(CastDevice, Vec<String>)> = vec![];
    // Explicitly selected groups absorb any of their selected members.
    for g in selected.iter().filter(|d| d.is_group()) {
        let covered: Vec<String> = left
            .iter()
            .filter(|d| d.id == g.id || g.members.contains(&norm_id(&d.id)))
            .map(|d| d.id.clone())
            .collect();
        left.retain(|d| !covered.contains(&d.id));
        sessions.push((g.clone(), covered));
    }
    // Largest groups whose members are all selected replace those speakers.
    let mut groups: Vec<&CastDevice> = all.iter().filter(|g| g.is_group() && g.members.len() >= 2).collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.members.len()));
    for g in groups {
        let ids: Vec<String> = left.iter().map(|d| norm_id(&d.id)).collect();
        if g.members.iter().all(|m| ids.contains(m)) {
            let covered: Vec<String> =
                left.iter().filter(|d| g.members.contains(&norm_id(&d.id))).map(|d| d.id.clone()).collect();
            left.retain(|d| !covered.contains(&d.id));
            sessions.push((g.clone(), covered));
        }
    }
    let unsynced: Vec<String> = if sessions.len() + left.len() > 1 {
        left.iter().map(|d| d.name.clone()).collect()
    } else {
        vec![]
    };
    sessions.extend(left.into_iter().map(|d| (d.clone(), vec![d.id.clone()])));
    (sessions, unsynced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_avahi_output() {
        let s = r#"+;wlp0s20f3;IPv4;Google-Home-Mini-c13d;_googlecast._tcp;local
=;wlp0s20f3;IPv4;Google-Home-Mini-c13d;_googlecast._tcp;local;c13d.local;192.0.2.15;8009;"rs=" "fn=Alex\226\128\153s Office" "md=Google Home Mini" "id=c13de996"
=;wlp0s20f3;IPv6;Google-Home-Mini-c13d;_googlecast._tcp;local;c13d.local;2001:db8::5;8009;"fn=Alex\226\128\153s Office" "md=Google Home Mini" "id=c13de996"
=;wlp0s20f3;IPv4;Google-Cast-Group-03EC;_googlecast._tcp;local;77ec.local;192.0.2.51;32099;"fn=Whole Home" "md=Google Cast Group" "id=03EC-A4"
"#;
        let d = parse(s);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].name, "Alex’s Office");
        assert_eq!(d[0].addr.to_string(), "192.0.2.15");
        assert_eq!(d[1].name, "Whole Home");
        assert_eq!(d[1].port, 32099);
        assert!(d[1].is_group());
    }

    fn dev(id: &str, name: &str, members: &[&str]) -> CastDevice {
        CastDevice {
            id: id.into(),
            name: name.into(),
            model: if members.is_empty() { "Google Home".into() } else { "Google Cast Group".into() },
            addr: "192.0.2.1".parse().unwrap(),
            port: 8009,
            iface: "eth0".into(),
            members: members.iter().map(|m| norm_id(m)).collect(),
        }
    }

    #[test]
    fn plan_uses_groups_for_sync() {
        let a = dev("aaaa", "A", &[]);
        let b = dev("bbbb", "B", &[]);
        let c = dev("cccc", "C", &[]);
        let g = dev("GGGG-1", "AB group", &["AA-AA", "BB-BB"]);
        let all = vec![a.clone(), b.clone(), c.clone(), g.clone()];

        // A+B exactly a group: one synced session.
        let (s, warn) = plan(&[a.clone(), b.clone()], &all);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].0.name, "AB group");
        assert_eq!(s[0].1, vec!["aaaa".to_string(), "bbbb".to_string()]);
        assert!(warn.is_empty());

        // A+B+C: group + C, C can't be synced.
        let (s, warn) = plan(&[a.clone(), b.clone(), c.clone()], &all);
        assert_eq!(s.len(), 2);
        assert_eq!(warn, vec!["C".to_string()]);

        // A+C: no group covers them.
        let (s, warn) = plan(&[a.clone(), c.clone()], &all);
        assert_eq!(s.len(), 2);
        assert_eq!(warn.len(), 2);

        // Group selected together with a member: just the group.
        let (s, warn) = plan(&[g.clone(), a.clone()], &all);
        assert_eq!(s.len(), 1);
        assert!(warn.is_empty());

        // Single speaker: no warning.
        let (s, warn) = plan(&[c.clone()], &all);
        assert_eq!(s.len(), 1);
        assert!(warn.is_empty());
    }
}
