//! Self-diagnosis: figures out whether the firewall or the routing table will
//! stop a feature from working, and says what to change. Everything here is
//! read-only and works without root (firewalld allows unprivileged queries).
//! ufw's rules are root-only, so on ufw systems Airway can only say that ufw
//! *may* block it, until a device has actually streamed from this computer.

use anyhow::Result;
use std::net::IpAddr;
use tokio::process::Command;

const HELPER: &str = include_str!("../scripts/airway-firewall");

#[derive(Debug, Clone, PartialEq)]
pub enum Fix {
    /// The firewall blocks this; run `airway-firewall enable` (as root).
    Firewall,
    /// The firewall (ufw) may block this; Airway can't read its rules.
    /// Same fix, softer warning.
    FirewallMaybe,
    None,
}

impl Fix {
    /// Fixed by `airway-firewall enable`.
    pub fn is_firewall(&self) -> bool {
        matches!(self, Fix::Firewall | Fix::FirewallMaybe)
    }
}

/// The host's firewall, as far as Airway can tell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FirewallKind {
    Firewalld,
    /// `enabled` is None when it can't be read (from inside the Flatpak).
    Ufw { enabled: Option<bool> },
    Unknown,
}

/// ufw's on/off switch from /etc/ufw/ufw.conf (`ENABLED=yes`).
fn ufw_conf_enabled(conf: &str) -> Option<bool> {
    conf.lines().find_map(|l| l.trim().strip_prefix("ENABLED=")).map(|v| v.trim().trim_matches('"').eq_ignore_ascii_case("yes"))
}

/// Ubuntu, Debian and their derivatives (Mint, Pop!_OS…) use ufw.
fn os_release_uses_ufw(os_release: &str) -> bool {
    os_release.lines().filter_map(|l| l.strip_prefix("ID=").or_else(|| l.strip_prefix("ID_LIKE="))).any(|v| {
        v.trim_matches('"').split_whitespace().any(|id| id == "ubuntu" || id == "debian")
    })
}

/// ufw, when firewalld isn't there. Outside the Flatpak: installed, and on
/// or off per its config. Inside: the sandbox can't see host files, but the
/// host's os-release (/run/host/os-release) says whether it's a ufw distro.
fn detect_ufw() -> FirewallKind {
    if crate::net::in_flatpak() {
        let os = std::fs::read_to_string("/run/host/os-release").unwrap_or_default();
        return if os_release_uses_ufw(&os) { FirewallKind::Ufw { enabled: None } } else { FirewallKind::Unknown };
    }
    if ["/usr/sbin/ufw", "/sbin/ufw"].iter().any(|p| std::path::Path::new(p).exists()) {
        let enabled = std::fs::read_to_string("/etc/ufw/ufw.conf").ok().and_then(|c| ufw_conf_enabled(&c));
        return FirewallKind::Ufw { enabled };
    }
    FirewallKind::Unknown
}

#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    /// One line for the top of the window.
    pub title: String,
    /// Explanation + what to do, for the details window.
    pub detail: String,
    pub fix: Fix,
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
#[cfg(test)]
fn field<'a>(block: &'a str, key: &str) -> &'a str {
    block
        .lines()
        .find_map(|l| l.trim_start().strip_prefix(&format!("{key}:")))
        .map(str::trim)
        .unwrap_or("")
}

#[cfg(test)]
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

type Settings = std::collections::HashMap<String, zbus::zvariant::OwnedValue>;

fn get<T>(s: &Settings, key: &str) -> Option<T>
where
    T: TryFrom<zbus::zvariant::OwnedValue>,
{
    s.get(key)?.try_clone().ok().and_then(|v| T::try_from(v).ok())
}

impl Firewall {
    /// Reads, over D-Bus, the zone that `iface` belongs to plus active
    /// policies that apply to traffic from that zone to the host. None if
    /// firewalld isn't running (then nothing is blocked by it). Works
    /// unprivileged and from a Flatpak (system-talk-name FirewallD1).
    pub async fn load(iface: &str) -> Option<Firewall> {
        use zbus::Proxy;
        const DEST: &str = "org.fedoraproject.FirewallD1";
        const PATH: &str = "/org/fedoraproject/FirewallD1";
        let conn = zbus::Connection::system().await.ok()?;
        let main = Proxy::new(&conn, DEST, PATH, "org.fedoraproject.FirewallD1").await.ok()?;
        let zones = Proxy::new(&conn, DEST, PATH, "org.fedoraproject.FirewallD1.zone").await.ok()?;
        let policies = Proxy::new(&conn, DEST, PATH, "org.fedoraproject.FirewallD1.policy").await.ok()?;

        let zone: String = match zones.call("getZoneOfInterface", &(iface,)).await {
            Ok(z) if !String::is_empty(&z) => z,
            _ => main.call("getDefaultZone", &()).await.ok()?,
        };
        let mut blocks: Vec<Settings> = vec![zones.call("getZoneSettings2", &(zone.as_str(),)).await.ok()?];
        type Active = std::collections::HashMap<String, std::collections::HashMap<String, Vec<String>>>;
        if let Ok(active) = policies.call::<_, _, Active>("getActivePolicies", &()).await {
            for (name, z) in active {
                let ingress = z.get("ingress_zones").cloned().unwrap_or_default();
                let egress = z.get("egress_zones").cloned().unwrap_or_default();
                if ingress.iter().any(|i| *i == zone || i == "ANY") && egress.iter().any(|e| e == "HOST") {
                    if let Ok(p) = policies.call::<_, _, Settings>("getPolicySettings", &(name.as_str(),)).await {
                        blocks.push(p);
                    }
                }
            }
        }

        let mut fw = Firewall { zone, ..Default::default() };
        let mut cache: std::collections::HashMap<String, Vec<(Proto, u16, u16)>> = Default::default();
        for b in &blocks {
            if get::<String>(b, "target").is_some_and(|t| t.eq_ignore_ascii_case("ACCEPT")) {
                fw.accept_all = true;
            }
            let mut ports = ports_of(get::<Vec<(String, String)>>(b, "ports").unwrap_or_default());
            for svc in get::<Vec<String>>(b, "services").unwrap_or_default() {
                ports.extend(service_ports(&main, &svc, &mut cache).await);
            }
            for (proto, lo, hi) in ports {
                fw.allows.push(Allow { source: None, proto, lo, hi });
            }
            for r in get::<Vec<String>>(b, "rules_str").unwrap_or_default() {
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
                let ports = if let Some(svc) = attr(&r, "name") {
                    service_ports(&main, svc, &mut cache).await
                } else if let (Some(port), Some(proto)) = (attr(&r, "port"), attr(&r, "protocol")) {
                    parse_ports(&format!("{port}/{proto}"))
                } else {
                    continue;
                };
                for (proto, lo, hi) in ports {
                    fw.allows.push(Allow { source, proto, lo, hi });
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

fn ports_of(pairs: Vec<(String, String)>) -> Vec<(Proto, u16, u16)> {
    parse_ports(&pairs.iter().map(|(p, proto)| format!("{p}/{proto}")).collect::<Vec<_>>().join(" "))
}

async fn service_ports(
    main: &zbus::Proxy<'_>,
    svc: &str,
    cache: &mut std::collections::HashMap<String, Vec<(Proto, u16, u16)>>,
) -> Vec<(Proto, u16, u16)> {
    if let Some(p) = cache.get(svc) {
        return p.clone();
    }
    let ports = match main.call::<_, _, Settings>("getServiceSettings2", &(svc,)).await {
        Ok(s) => ports_of(get::<Vec<(String, String)>>(&s, "ports").unwrap_or_default()),
        Err(_) => vec![],
    };
    cache.insert(svc.to_string(), ports.clone());
    ports
}

// ---------------------------------------------------------------- checks

pub struct Inputs {
    pub receiver_on: bool,
    /// A TV or Chromecast has streamed from this computer on this network,
    /// so the firewall evidently lets them in (used where it can't be read).
    pub verified: bool,
    /// Apple TVs (screen mirroring fetches from us and sends timing).
    pub video: Vec<(String, IpAddr)>,
    pub airplay: Vec<(String, IpAddr)>,
    pub cast: Vec<(String, IpAddr)>,
}

/// The interface and gateway of the default route.
pub async fn lan() -> Option<(String, Option<IpAddr>)> {
    crate::net::lan_iface()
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
    let Some(fw) = Firewall::load(&dev).await else { return ufw_issues(inp) };
    let mut issues = vec![];
    let fix = fix_hint();
    let fix = fix.as_str();

    // Discovery: speakers and TVs answer mDNS (Bonjour) queries on UDP 5353.
    // Blocked, nothing ever shows up in the window.
    let sample = gw.unwrap_or(IpAddr::from([192, 168, 0, 1]));
    if !fw.allows(Proto::Udp, 5353, sample) {
        issues.push(Issue {
            title: "Firewall blocks finding speakers and TVs".into(),
            detail: format!(
                "Airway finds AirPlay speakers, Apple TVs and Chromecasts with Bonjour (mDNS): they answer on UDP port \
                 5353, which your firewall (zone \"{}\") rejects. That's why no devices show up in Airway.\n\n{fix}",
                fw.zone
            ),
            fix: Fix::Firewall,
        });
    }

    if inp.receiver_on {
        // Any LAN address will do as the sample source; use the gateway.
        let src = gw.unwrap_or(IpAddr::from([192, 168, 0, 1]));
        let need = [
            (Proto::Tcp, 7000),
            (Proto::Tcp, 7100),
            (Proto::Udp, 7011),
            (Proto::Udp, 7012),
            (Proto::Udp, 7013),
            (Proto::Tcp, crate::dlna::HTTP_PORT),
            (Proto::Udp, crate::dlna::ssdp::SSDP_PORT),
        ];
        let blocked: Vec<_> = need.iter().copied().filter(|(p, n)| !fw.allows(*p, *n, src)).collect();
        if !blocked.is_empty() {
            issues.push(Issue {
                title: "Firewall blocks the receiver".into(),
                detail: format!(
                    "Your firewall (zone \"{}\") rejects incoming {} from your local network. iPads and iPhones \
                     may list this computer under Screen Mirroring but get stuck on \"Connecting…\", and Android \
                     apps won't find it or can't play on it.\n\n{fix}",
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
    let mut tv_blocked: Vec<String> = vec![];
    for (proto, port) in [(Proto::Tcp, 8091), (Proto::Udp, 7014)] {
        for n in blocked_from(&inp.video, proto, port) {
            if !tv_blocked.contains(&n) {
                tv_blocked.push(n);
            }
        }
    }
    if !tv_blocked.is_empty() {
        issues.push(Issue {
            title: "Firewall blocks screen mirroring".into(),
            detail: format!(
                "Apple TVs fetch the mirrored screen from this computer on TCP port 8091 and send timing on UDP \
                 port 7014, which your firewall (zone \"{}\") rejects from: {}.\n\n{fix}",
                fw.zone,
                tv_blocked.join(", ")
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
        let Some(dev) = crate::net::route_iface(*ip) else { continue };
        if dev != lan_dev && dev != "lo" {
            by_dev.entry(dev).or_default().push(format!("{name} ({ip})"));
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

/// The shell command that fixes the firewall. In a Flatpak the helper is
/// written somewhere the host can see (~/.var/app/<id>/data), because the
/// sandbox can't change the host firewall itself.
pub fn fix_command() -> String {
    if crate::net::in_flatpak() {
        let path = crate::config::data_dir().join("airway-firewall");
        let _ = std::fs::create_dir_all(crate::config::data_dir());
        if std::fs::read_to_string(&path).ok().as_deref() != Some(HELPER) {
            let _ = std::fs::write(&path, HELPER);
        }
        format!("sudo bash '{}' enable{}", path.display(), iface_arg())
    } else {
        match firewall_helper() {
            Some(p) if p.starts_with("/usr/bin") => format!("airway-firewall enable{}", iface_arg()),
            Some(p) => format!("'{}' enable{}", p.display(), iface_arg()),
            None => format!("airway-firewall enable{}", iface_arg()),
        }
    }
}

/// " <iface>" when a network is chosen in Settings (the helper otherwise
/// uses the default route's).
fn iface_arg() -> String {
    crate::net::chosen_iface().map(|i| format!(" {i}")).unwrap_or_default()
}

/// The firewall Airway is dealing with on this network.
pub async fn firewall_kind() -> FirewallKind {
    match lan().await {
        Some((dev, _)) if Firewall::load(&dev).await.is_some() => FirewallKind::Firewalld,
        _ => detect_ufw(),
    }
}

/// ufw systems: one soft warning, since Airway can't read ufw's rules, until
/// a device has streamed from this computer (proof the ports are open).
fn ufw_issues(inp: &Inputs) -> Vec<Issue> {
    let FirewallKind::Ufw { enabled } = detect_ufw() else { return vec![] };
    // Always needed: finding devices at all depends on mDNS getting through.
    if enabled == Some(false) || inp.verified {
        return vec![];
    }
    let why = match enabled {
        Some(_) => "ufw, the firewall, is turned on, and Airway can't read its rules without root.",
        None => "Airway can't check ufw, the firewall on this system, from inside its Flatpak sandbox. ufw is off by default on Ubuntu; if you've turned it on, it blocks Airway.",
    };
    vec![Issue {
        title: "The firewall (ufw) may block Airway".into(),
        detail: format!(
            "{why} If it blocks Airway's ports, speakers and TVs don't show up at all (their Bonjour replies are \
             blocked), Apple TVs and Chromecasts can't fetch the stream from this computer, and iPads and \
             Android apps can't connect to the receiver.\n\n{}\n\n\
             This warning goes away once an Apple TV or Chromecast has streamed from this computer.",
            fix_hint()
        ),
        fix: Fix::FirewallMaybe,
    }]
}

/// Whether Avahi (Bonjour), which Airway uses to find devices, is running.
pub async fn avahi_running() -> bool {
    let Ok(conn) = zbus::Connection::system().await else { return false };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&conn).await else { return false };
    let Ok(name) = zbus::names::BusName::try_from("org.freedesktop.Avahi") else { return false };
    dbus.name_has_owner(name).await.unwrap_or(false)
}

/// Why no devices might show up, after a while with an empty device list.
pub fn nothing_found_issue(avahi: bool, firewall_suspect: bool) -> Issue {
    if !avahi {
        return Issue {
            title: "Bonjour (Avahi) isn't running".into(),
            detail: "Airway finds speakers and TVs through Avahi, which isn't running on this computer, so nothing \
                     can show up. Start it with:\n    sudo systemctl enable --now avahi-daemon"
                .into(),
            fix: Fix::None,
        };
    }
    let mut causes = vec![];
    if firewall_suspect {
        causes.push(format!("· The firewall may block the devices' Bonjour replies (UDP port 5353). {}", fix_hint()));
    }
    causes.push("· This computer may be on a different network from them, such as a guest Wi-Fi or a separate VLAN without mDNS forwarding.".into());
    causes.push("· The Wi-Fi may keep devices apart (\"client isolation\", common on guest and office networks).".into());
    causes.push("· A VPN may be routing local traffic away from your network.".into());
    Issue {
        title: "No speakers or TVs found".into(),
        detail: format!("Airway hasn't found any AirPlay or Chromecast devices. Possible causes:\n\n{}", causes.join("\n\n")),
        fix: if firewall_suspect { Fix::FirewallMaybe } else { Fix::None },
    }
}

/// Can we fix the firewall from here with a password prompt?
pub fn can_autofix() -> bool {
    !crate::net::in_flatpak() && firewall_helper().is_some() && std::path::Path::new("/usr/bin/pkexec").exists()
}

fn fix_hint() -> String {
    let cmd = fix_command();
    let how = if can_autofix() {
        format!("Click \"Fix firewall…\" (asks for your password), or run this in a terminal:\n    {cmd}")
    } else {
        format!("Run this in a terminal (Airway can't change the firewall from inside its sandbox):\n    {cmd}")
    };
    format!("{how}\nThat allows only these ports, only from your local network. Re-run it if you move to another network.")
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
    let mut cmd = Command::new("pkexec");
    cmd.arg(&helper).arg("enable");
    if let Some(i) = crate::net::chosen_iface() {
        cmd.arg(i);
    }
    let out = cmd.output().await?;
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

    #[test]
    fn detects_ufw_distros_and_state() {
        assert!(os_release_uses_ufw("NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\n"));
        assert!(os_release_uses_ufw("ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n"));
        assert!(os_release_uses_ufw("ID=debian\n"));
        assert!(!os_release_uses_ufw("NAME=\"Fedora Linux\"\nID=fedora\n"));
        assert!(!os_release_uses_ufw("ID=arch\n"));
        assert_eq!(ufw_conf_enabled("# comment\nENABLED=yes\nLOGLEVEL=low\n"), Some(true));
        assert_eq!(ufw_conf_enabled("ENABLED=no\n"), Some(false));
        assert_eq!(ufw_conf_enabled("LOGLEVEL=low\n"), None);
    }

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
