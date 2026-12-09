//! Self-diagnosis: figures out whether the firewall or the routing table will
//! stop a feature from working, and says what to change. Everything here is
//! read-only and works without root (firewalld allows unprivileged queries).

use anyhow::Result;
use std::net::IpAddr;
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub enum Fix {
    /// Run `airway-firewall enable` (as root).
    Firewall,
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    /// One line for the tray menu.
    pub title: String,
    /// Explanation + what to do, for the details window.
    pub detail: String,
    pub fix: Fix,
}

async fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().await.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

// ---------------------------------------------------------------- networks

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Net {
    pub fn parse(s: &str) -> Option<Net> {
        let (a, p) = match s.split_once('/') {
            Some((a, p)) => (a, p.parse().ok()?),
            None => (s, if s.contains(':') { 128 } else { 32 }),
        };
        Some(Net { addr: a.parse().ok()?, prefix: p })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            v4 => v4,
        };
        match (self.addr, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) => {
                let m = if self.prefix == 0 { 0 } else { u32::MAX << (32 - self.prefix.min(32)) };
                u32::from(n) & m == u32::from(i) & m
            }
            (IpAddr::V6(n), IpAddr::V6(i)) => {
                let m = if self.prefix == 0 { 0 } else { u128::MAX << (128 - self.prefix.min(128)) };
                u128::from(n) & m == u128::from(i) & m
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------- firewalld

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Proto {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, PartialEq)]
struct Allow {
    source: Option<Net>,
    proto: Proto,
    lo: u16,
    hi: u16,
}

#[derive(Debug, Default)]
pub struct Firewall {
    pub zone: String,
    accept_all: bool,
    allows: Vec<Allow>,
}

fn parse_ports(spec: &str) -> Vec<(Proto, u16, u16)> {
    spec.split_whitespace()
        .filter_map(|p| {
            let (range, proto) = p.split_once('/')?;
            let proto = match proto {
                "tcp" => Proto::Tcp,
                "udp" => Proto::Udp,
                _ => return None,
            };
            let (lo, hi) = match range.split_once('-') {
                Some((a, b)) => (a.parse().ok()?, b.parse().ok()?),
                None => {
                    let v = range.parse().ok()?;
                    (v, v)
                }
            };
            Some((proto, lo, hi))
        })
        .collect()
}

fn attr<'a>(rule: &'a str, key: &str) -> Option<&'a str> {
    let i = rule.find(&format!("{key}=\""))? + key.len() + 2;
    let rest = &rule[i..];
    Some(&rest[..rest.find('"')?])
}

/// The `key: value` lines of a `firewall-cmd --list-all` style block.
fn field<'a>(block: &'a str, key: &str) -> &'a str {
    block
        .lines()
        .find_map(|l| l.trim_start().strip_prefix(&format!("{key}:")))
        .map(str::trim)
        .unwrap_or("")
}

fn rich_rules(block: &str) -> Vec<String> {
    let mut out = vec![];
    let mut in_rules = false;
    for l in block.lines() {
        let t = l.trim();
        if let Some(rest) = t.strip_prefix("rich rules:") {
            in_rules = true;
            if !rest.trim().is_empty() {
                out.push(rest.trim().to_string());
            }
        } else if in_rules && t.starts_with("rule ") {
            out.push(t.to_string());
        } else if in_rules && !t.is_empty() {
            in_rules = false;
        }
    }
    out
}

impl Firewall {
    /// Reads the zone that `iface` belongs to, plus active policies that
    /// apply to traffic from that zone to the host. None if firewalld isn't
    /// running (then nothing is blocked by it).
    pub async fn load(iface: &str) -> Option<Firewall> {
        run("firewall-cmd", &["--state"]).await?;
        let zone = match run("firewall-cmd", &[&format!("--get-zone-of-interface={iface}")]).await {
            Some(z) => z.trim().to_string(),
            None => run("firewall-cmd", &["--get-default-zone"]).await?.trim().to_string(),
        };
        let mut blocks = vec![run("firewall-cmd", &[&format!("--zone={zone}"), "--list-all"]).await?];
        if let Some(all) = run("firewall-cmd", &["--list-all-policies"]).await {
            for block in split_blocks(&all) {
                let active = block.lines().next().is_some_and(|l| l.contains("(active)"));
                let ingress = field(&block, "ingress-zones");
                let egress = field(&block, "egress-zones");
                let from_us = ingress.split_whitespace().any(|z| z == zone || z == "ANY");
                if active && from_us && egress.split_whitespace().any(|z| z == "HOST") {
                    blocks.push(block);
                }
            }
        }
        let mut fw = Firewall { zone, ..Default::default() };
        let mut service_cache = std::collections::HashMap::new();
        for b in &blocks {
            if field(b, "target").eq_ignore_ascii_case("ACCEPT") {
                fw.accept_all = true;
            }
            let mut add = |source: Option<Net>, ports: Vec<(Proto, u16, u16)>| {
                for (proto, lo, hi) in ports {
                    fw.allows.push(Allow { source, proto, lo, hi });
                }
            };
            add(None, parse_ports(field(b, "ports")));
            for svc in field(b, "services").split_whitespace() {
                let ports = service_ports(svc, &mut service_cache).await;
                add(None, ports);
            }
            for r in rich_rules(b) {
                if !r.trim_end().ends_with("accept") || r.contains(" NOT") || r.contains("source-port") {
                    continue;
                }
                let source = match attr(&r, "address") {
                    Some(a) => match Net::parse(a) {
                        Some(n) => Some(n),
                        None => continue,
                    },
                    None => None,
                };
                if let Some(svc) = attr(&r, "name") {
                    let ports = service_ports(svc, &mut service_cache).await;
                    add(source, ports);
                } else if let (Some(port), Some(proto)) = (attr(&r, "port"), attr(&r, "protocol")) {
                    add(source, parse_ports(&format!("{port}/{proto}")));
                }
            }
        }
        Some(fw)
    }

    /// Would an incoming connection from `src` to `port` be accepted?
    pub fn allows(&self, proto: Proto, port: u16, src: IpAddr) -> bool {
        self.accept_all
            || self.allows.iter().any(|a| {
                a.proto == proto && a.lo <= port && port <= a.hi && a.source.is_none_or(|n| n.contains(src))
            })
    }
}

fn split_blocks(all: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for l in all.lines() {
        if !l.starts_with(char::is_whitespace) && !l.trim().is_empty() {
            out.push(String::new());
        }
        if let Some(b) = out.last_mut() {
            b.push_str(l);
            b.push('\n');
        }
    }
    out
}

async fn service_ports(svc: &str, cache: &mut std::collections::HashMap<String, Vec<(Proto, u16, u16)>>) -> Vec<(Proto, u16, u16)> {
    if let Some(p) = cache.get(svc) {
        return p.clone();
    }
    let ports = match run("firewall-cmd", &[&format!("--info-service={svc}")]).await {
        Some(info) => parse_ports(field(&info, "ports")),
        None => vec![],
    };
    cache.insert(svc.to_string(), ports.clone());
    ports
}

// ---------------------------------------------------------------- checks

pub struct Inputs {
    pub receiver_on: bool,
    pub airplay: Vec<(String, IpAddr)>,
    pub cast: Vec<(String, IpAddr)>,
}

/// The interface and gateway of the default route.
pub async fn lan() -> Option<(String, Option<IpAddr>)> {
    let r = run("ip", &["-4", "route", "show", "default"]).await?;
    let f: Vec<&str> = r.lines().next()?.split_whitespace().collect();
    let dev = f.iter().position(|w| *w == "dev").and_then(|i| f.get(i + 1))?.to_string();
    let gw = f.iter().position(|w| *w == "via").and_then(|i| f.get(i + 1)).and_then(|g| g.parse().ok());
    Some((dev, gw))
}

fn list_ports(ports: &[(Proto, u16)]) -> String {
    let fmt = |p: Proto| {
        let v: Vec<String> = ports.iter().filter(|x| x.0 == p).map(|x| x.1.to_string()).collect();
        v.join(", ")
    };
    let (t, u) = (fmt(Proto::Tcp), fmt(Proto::Udp));
    match (t.is_empty(), u.is_empty()) {
        (false, false) => format!("TCP {t}; UDP {u}"),
        (false, true) => format!("TCP {t}"),
        _ => format!("UDP {u}"),
    }
}

pub async fn firewall_issues(inp: &Inputs) -> Vec<Issue> {
    let Some((dev, gw)) = lan().await else { return vec![] };
    let Some(fw) = Firewall::load(&dev).await else { return vec![] };
    let mut issues = vec![];
    let fix = "Click \"Fix firewall…\" (asks for your password), or run:\n    airway-firewall enable\n\
               That allows only these ports, only from your local network. Re-run it if you move to another network.";

    if inp.receiver_on {
        // Any LAN address will do as the sample source; use the gateway.
        let src = gw.unwrap_or(IpAddr::from([192, 168, 0, 1]));
        let need = [(Proto::Tcp, 7000), (Proto::Tcp, 7100), (Proto::Udp, 7011), (Proto::Udp, 7012), (Proto::Udp, 7013)];
        let blocked: Vec<_> = need.iter().copied().filter(|(p, n)| !fw.allows(*p, *n, src)).collect();
        if !blocked.is_empty() {
            issues.push(Issue {
                title: "Firewall blocks the AirPlay receiver".into(),
                detail: format!(
                    "Your firewall (zone \"{}\") rejects incoming {} from your local network. iPads and iPhones \
                     will list this computer under Screen Mirroring but get stuck on \"Connecting…\".\n\n{fix}",
                    fw.zone,
                    list_ports(&blocked)
                ),
                fix: Fix::Firewall,
            });
        }
    }

    let blocked_from = |devs: &[(String, IpAddr)], proto: Proto, port: u16| -> Vec<String> {
        devs.iter().filter(|(_, ip)| !fw.allows(proto, port, *ip)).map(|(n, _)| n.clone()).collect()
    };
    let cast_blocked = blocked_from(&inp.cast, Proto::Tcp, 8090);
    if !cast_blocked.is_empty() {
        issues.push(Issue {
            title: "Firewall blocks Chromecast streaming".into(),
            detail: format!(
                "Chromecasts fetch the audio from this computer on TCP port 8090, which your firewall (zone \"{}\") \
                 rejects from: {}. They'd show \"Desktop audio\" but stay silent.\n\n{fix}",
                fw.zone,
                cast_blocked.join(", ")
            ),
            fix: Fix::Firewall,
        });
    }
    // One AirPlay speaker uses a control+timing pair starting at 6001; check
    // enough of the range for a few speakers at once.
    let mut ap_blocked: Vec<String> = vec![];
    for port in 6001..=6006 {
        for n in blocked_from(&inp.airplay, Proto::Udp, port) {
            if !ap_blocked.contains(&n) {
                ap_blocked.push(n);
            }
        }
    }
    if !ap_blocked.is_empty() {
        issues.push(Issue {
            title: "Firewall blocks AirPlay speaker timing".into(),
            detail: format!(
                "AirPlay speakers send timing and resend requests back to this computer on UDP ports 6001–6020, \
                 which your firewall (zone \"{}\") rejects from: {}. Audio would stutter, drift or stop.\n\n{fix}",
                fw.zone,
                ap_blocked.join(", ")
            ),
            fix: Fix::Firewall,
        });
    }
    issues
}

/// Speakers whose traffic the kernel would send through a VPN tunnel instead
/// of the LAN (e.g. a Tailscale subnet route covering their VLAN).
pub async fn route_issues(lan_dev: &str, airplay: &[(String, IpAddr)]) -> Vec<Issue> {
    let mut by_dev: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for (name, ip) in airplay {
        let Some(r) = run("ip", &["route", "get", &ip.to_string()]).await else { continue };
        let f: Vec<&str> = r.split_whitespace().collect();
        let Some(dev) = f.iter().position(|w| *w == "dev").and_then(|i| f.get(i + 1)) else { continue };
        if *dev != lan_dev {
            by_dev.entry(dev.to_string()).or_default().push(format!("{name} ({ip})"));
        }
    }
    by_dev
        .into_iter()
        .map(|(dev, names)| {
            let how = if dev.starts_with("tailscale") {
                "This usually means Tailscale is accepting a subnet route that covers part of your home network. \
                 If you don't need it while at home, run:\n    tailscale set --accept-routes=false"
                    .to_string()
            } else {
                format!("Check the VPN or route that sends this traffic to {dev} (see `ip route get <address>`).")
            };
            Issue {
                title: format!("AirPlay speakers routed through {dev}"),
                detail: format!(
                    "Traffic to {} goes through {dev} instead of your local network, so AirPlay audio to them \
                     will fail (PipeWire's AirPlay sender can't be steered around the route; Chromecast is \
                     unaffected).\n\n{how}",
                    names.join(", ")
                ),
                fix: Fix::None,
            }
        })
        .collect()
}

/// Path of the airway-firewall helper, if installed.
pub fn firewall_helper() -> Option<std::path::PathBuf> {
    let mut cands = vec![];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("airway-firewall"));
            cands.push(dir.join("../../scripts/airway-firewall")); // cargo run from a checkout
        }
    }
    cands.push("/usr/bin/airway-firewall".into());
    cands.into_iter().find(|p| p.is_file()).and_then(|p| p.canonicalize().ok())
}

/// Runs the firewall helper with a graphical password prompt (pkexec).
pub async fn fix_firewall() -> Result<String> {
    let helper = firewall_helper().ok_or_else(|| anyhow::anyhow!("airway-firewall helper not found"))?;
    let out = Command::new("pkexec").arg(&helper).arg("enable").output().await?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    match out.status.code() {
        Some(0) => Ok(text),
        Some(126) | Some(127) => anyhow::bail!("authorization was cancelled"),
        _ => anyhow::bail!("airway-firewall failed: {}", text.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZONE: &str = "FedoraWorkstation (default, active)
  target: default
  ingress-priority: 0
  interfaces: wlp0s20f3
  services: ssh
  ports: 5353/udp 1025-2000/tcp
  protocols:
  rich rules:
\trule family=\"ipv4\" source address=\"192.168.0.0/23\" service name=\"airway\" accept
\trule family=\"ipv4\" source address=\"10.0.0.0/8\" port port=\"8090\" protocol=\"tcp\" accept
";

    #[test]
    fn parses_zone_blocks() {
        assert_eq!(field(ZONE, "ports"), "5353/udp 1025-2000/tcp");
        assert_eq!(parse_ports(field(ZONE, "ports")), vec![(Proto::Udp, 5353, 5353), (Proto::Tcp, 1025, 2000)]);
        let rules = rich_rules(ZONE);
        assert_eq!(rules.len(), 2);
        assert_eq!(attr(&rules[0], "address"), Some("192.168.0.0/23"));
        assert_eq!(attr(&rules[0], "name"), Some("airway"));
        assert_eq!(attr(&rules[1], "port"), Some("8090"));
    }

    #[test]
    fn net_contains() {
        let n = Net::parse("192.168.0.0/23").unwrap();
        assert!(n.contains("192.168.1.200".parse().unwrap()));
        assert!(!n.contains("192.168.2.1".parse().unwrap()));
        assert!(n.contains("::ffff:192.168.0.9".parse().unwrap()));
        let v6 = Net::parse("fd15:dc78::/32").unwrap();
        assert!(v6.contains("fd15:dc78:1::5".parse().unwrap()));
        assert!(!v6.contains("fd16::1".parse().unwrap()));
    }

    #[test]
    fn coverage() {
        let fw = Firewall {
            zone: "z".into(),
            accept_all: false,
            allows: vec![
                Allow { source: Net::parse("192.168.0.0/23"), proto: Proto::Tcp, lo: 7000, hi: 7000 },
                Allow { source: None, proto: Proto::Udp, lo: 6000, hi: 6010 },
            ],
        };
        assert!(fw.allows(Proto::Tcp, 7000, "192.168.1.4".parse().unwrap()));
        assert!(!fw.allows(Proto::Tcp, 7000, "192.168.20.4".parse().unwrap()));
        assert!(!fw.allows(Proto::Tcp, 7100, "192.168.1.4".parse().unwrap()));
        assert!(fw.allows(Proto::Udp, 6005, "10.1.2.3".parse().unwrap()));
    }
}
