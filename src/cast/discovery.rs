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
    Ok(parse(&String::from_utf8_lossy(&out.stdout)))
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
}
