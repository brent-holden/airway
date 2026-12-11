//! Network facts without shelling out to `ip` (not available in a Flatpak
//! sandbox): default route from /proc, addresses via getifaddrs(3).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

#[derive(Debug, Clone)]
pub struct IfAddr {
    pub iface: String,
    pub addr: IpAddr,
    pub prefix: u8,
    /// Up, multicast-capable and not point-to-point (so not a VPN tunnel):
    /// somewhere LAN discovery (SSDP) can be announced.
    pub lan_multicast: bool,
}

/// All interface addresses.
pub fn addresses() -> Vec<IfAddr> {
    let mut out = vec![];
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            let f = ifa.ifa_flags as libc::c_int;
            let lan_multicast = f & libc::IFF_UP != 0 && f & libc::IFF_MULTICAST != 0 && f & (libc::IFF_POINTOPOINT | libc::IFF_LOOPBACK) == 0;
            match (*ifa.ifa_addr).sa_family as i32 {
                libc::AF_INET => {
                    let a = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let m = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
                    let addr = Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr));
                    let prefix = u32::from_be(m.sin_addr.s_addr).count_ones() as u8;
                    out.push(IfAddr { iface: name, addr: addr.into(), prefix, lan_multicast });
                }
                libc::AF_INET6 => {
                    let a = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    let m = &*(ifa.ifa_netmask as *const libc::sockaddr_in6);
                    let addr = Ipv6Addr::from(a.sin6_addr.s6_addr);
                    let prefix = u128::from_be_bytes(m.sin6_addr.s6_addr).count_ones() as u8;
                    out.push(IfAddr { iface: name, addr: addr.into(), prefix, lan_multicast });
                }
                _ => {}
            }
        }
        libc::freeifaddrs(head);
    }
    out
}

/// Default IPv4 route: (interface, gateway).
pub fn default_route() -> Option<(String, Option<IpAddr>)> {
    let table = std::fs::read_to_string("/proc/net/route").ok()?;
    let mut best: Option<(u32, String, Option<IpAddr>)> = None;
    for line in table.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 8 || f[1] != "00000000" || f[7] != "00000000" {
            continue;
        }
        let metric: u32 = f[6].parse().unwrap_or(u32::MAX);
        let gw = u32::from_str_radix(f[2], 16).ok().filter(|g| *g != 0).map(|g| IpAddr::V4(Ipv4Addr::from(u32::from_be(g))));
        if best.as_ref().is_none_or(|b| metric < b.0) {
            best = Some((metric, f[0].to_string(), gw));
        }
    }
    best.map(|(_, i, g)| (i, g))
}

/// Address of `iface` in the same family as `peer`, preferring global
/// (non-link-local) addresses.
pub fn iface_addr(iface: &str, peer: IpAddr) -> Option<IpAddr> {
    addresses()
        .into_iter()
        .filter(|a| a.iface == iface && a.addr.is_ipv4() == peer.is_ipv4())
        .filter(|a| !matches!(a.addr, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80))
        .map(|a| a.addr)
        .next()
}

/// Interface the kernel would use to reach `peer` (via a connected UDP
/// socket's source address; no packets are sent).
pub fn route_iface(peer: IpAddr) -> Option<String> {
    let bind = if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let s = UdpSocket::bind(bind).ok()?;
    s.connect((peer, 9)).ok()?;
    let src = s.local_addr().ok()?.ip();
    addresses().into_iter().find(|a| a.addr == src).map(|a| a.iface)
}

/// On-link networks of `iface` as CIDR strings (IPv4 first).
pub fn networks(iface: &str) -> (Option<String>, Vec<String>) {
    let mut v4 = None;
    let mut v6 = vec![];
    for a in addresses().into_iter().filter(|a| a.iface == iface) {
        let net = match a.addr {
            IpAddr::V4(x) => {
                let m = if a.prefix == 0 { 0 } else { u32::MAX << (32 - a.prefix) };
                format!("{}/{}", Ipv4Addr::from(u32::from(x) & m), a.prefix)
            }
            IpAddr::V6(x) => {
                let m = if a.prefix == 0 { 0 } else { u128::MAX << (128 - a.prefix) };
                format!("{}/{}", Ipv6Addr::from(u128::from(x) & m), a.prefix)
            }
        };
        match a.addr {
            IpAddr::V4(_) if v4.is_none() => v4 = Some(net),
            IpAddr::V6(_) if !v6.contains(&net) => v6.push(net),
            _ => {}
        }
    }
    v6.sort();
    (v4, v6)
}

// ---------------------------------------------------------------- chosen network

/// The interface the user picked for receiving and discovery (Settings →
/// Network); None = every interface, with the default route's as "the" LAN.
static CHOSEN: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

pub fn chosen_iface() -> Option<String> {
    CHOSEN.read().unwrap().clone()
}

pub fn set_chosen_iface(iface: Option<String>) {
    *CHOSEN.write().unwrap() = iface;
}

/// The kernel's index for an interface (for Avahi), if it exists.
pub fn if_index(name: &str) -> Option<i32> {
    let c = std::ffi::CString::new(name).ok()?;
    let i = unsafe { libc::if_nametoindex(c.as_ptr()) };
    (i != 0).then_some(i as i32)
}

/// The gateway of a default route through `iface`, if it has one.
pub fn gateway_of(iface: &str) -> Option<IpAddr> {
    let table = std::fs::read_to_string("/proc/net/route").ok()?;
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 8 || f[0] != iface || f[1] != "00000000" {
            return None;
        }
        u32::from_str_radix(f[2], 16).ok().filter(|g| *g != 0).map(|g| IpAddr::V4(Ipv4Addr::from(u32::from_be(g))))
    })
}

/// The local network Airway works on: the chosen interface, else the
/// default route's. (interface, gateway)
pub fn lan_iface() -> Option<(String, Option<IpAddr>)> {
    match chosen_iface() {
        Some(i) => Some((i.clone(), gateway_of(&i))),
        None => default_route(),
    }
}

/// Whether `ip` is on the chosen network (always true with none chosen):
/// on one of its subnets, or routed through it.
pub fn on_chosen(ip: IpAddr) -> bool {
    let Some(iface) = chosen_iface() else { return true };
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    };
    let (v4, v6) = networks(&iface);
    let in_net = v4.into_iter().chain(v6).any(|n| crate::diagnose::Net::parse(&n).is_some_and(|n| n.contains(ip)));
    in_net || route_iface(ip).as_deref() == Some(iface.as_str())
}

/// A network interface the user can pick.
#[derive(Debug, Clone, PartialEq)]
pub struct NetIface {
    pub name: String,
    /// "Wi-Fi", "Ethernet" or "VPN".
    pub kind: &'static str,
    pub addr: Option<Ipv4Addr>,
}

impl NetIface {
    /// "Wi-Fi (wlp0s20f3, 192.168.0.12)".
    pub fn describe(&self) -> String {
        match self.addr {
            Some(a) => format!("{} ({}, {a})", self.kind, self.name),
            None => format!("{} ({})", self.kind, self.name),
        }
    }
}

/// Interfaces that are up and have an address (no loopback or container
/// bridges), for Settings → Network.
pub fn interfaces() -> Vec<NetIface> {
    let mut out: Vec<NetIface> = vec![];
    for a in addresses() {
        if a.iface == "lo" || ["docker", "veth", "podman", "virbr", "br-"].iter().any(|p| a.iface.starts_with(p)) {
            continue;
        }
        let v4 = match a.addr {
            IpAddr::V4(v4) if !v4.is_link_local() => Some(v4),
            _ => None,
        };
        if let Some(e) = out.iter_mut().find(|e| e.name == a.iface) {
            if e.addr.is_none() {
                e.addr = v4;
            }
            continue;
        }
        let sys = std::path::Path::new("/sys/class/net").join(&a.iface);
        let kind = if sys.join("wireless").exists() || sys.join("phy80211").exists() {
            "Wi-Fi"
        } else if !a.lan_multicast || ["tun", "wg", "tailscale", "wt", "ppp", "vpn"].iter().any(|p| a.iface.starts_with(p)) {
            "VPN"
        } else {
            "Ethernet"
        };
        out.push(NetIface { name: a.iface.clone(), kind, addr: v4 });
    }
    out.retain(|i| i.addr.is_some());
    out
}

fn not_connected(e: std::io::Error, iface: &str) -> std::io::Error {
    if e.raw_os_error() == Some(libc::ENODEV) {
        std::io::Error::other(format!("the network chosen in Settings ({iface}) isn't connected"))
    } else {
        e
    }
}

/// A TCP listener on every address, limited to the chosen interface.
pub fn tcp_listener(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    let s = tokio::net::TcpSocket::new_v6()?;
    s.set_reuseaddr(true)?;
    if let Some(i) = chosen_iface() {
        s.bind_device(Some(i.as_bytes())).map_err(|e| not_connected(e, &i))?;
    }
    s.bind(std::net::SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)))?;
    s.listen(1024)
}

/// A UDP socket on every address (IPv6 and IPv4), limited to the chosen
/// interface. The interface is set before binding, so another socket on
/// the same port but a different interface doesn't get in the way.
pub async fn udp_socket(port: u16) -> std::io::Result<tokio::net::UdpSocket> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Owns (and closes) the fd from here on.
    let sock = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
    let set = |level: i32, name: i32, val: &[u8]| -> std::io::Result<()> {
        let r = unsafe { libc::setsockopt(fd, level, name, val.as_ptr() as *const libc::c_void, val.len() as libc::socklen_t) };
        if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    };
    let zero = 0i32.to_ne_bytes();
    set(libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, &zero)?;
    if let Some(i) = chosen_iface() {
        let mut name = i.clone().into_bytes();
        name.push(0);
        set(libc::SOL_SOCKET, libc::SO_BINDTODEVICE, &name).map_err(|e| not_connected(e, &i))?;
    }
    let addr = libc::sockaddr_in6 {
        sin6_family: libc::AF_INET6 as libc::sa_family_t,
        sin6_port: port.to_be(),
        sin6_flowinfo: 0,
        sin6_addr: libc::in6_addr { s6_addr: [0; 16] },
        sin6_scope_id: 0,
    };
    let r = unsafe { libc::bind(fd, &addr as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    tokio::net::UdpSocket::from_std(sock)
}

pub fn in_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listens_on_the_chosen_interface_only() {
        set_chosen_iface(Some("lo".into()));
        let l = tcp_listener(0).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok());
        assert!(udp_socket(0).await.is_ok());
        assert!(on_chosen("127.0.0.5".parse().unwrap()));
        set_chosen_iface(Some("nosuchif0".into()));
        let e = tcp_listener(0).unwrap_err().to_string();
        assert!(e.contains("isn't connected"), "{e}");
        set_chosen_iface(None);
        assert!(on_chosen("8.8.8.8".parse().unwrap()));
        assert!(interfaces().iter().all(|i| i.name != "lo"));
    }

    #[test]
    fn finds_loopback() {
        let a = addresses();
        assert!(a.iter().any(|x| x.addr == IpAddr::V4(Ipv4Addr::LOCALHOST) && x.prefix == 8));
        assert_eq!(route_iface("127.0.0.1".parse().unwrap()).as_deref(), Some("lo"));
        let (v4, _) = networks("lo");
        assert_eq!(v4.as_deref(), Some("127.0.0.0/8"));
    }
}
