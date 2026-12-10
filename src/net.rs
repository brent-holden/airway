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

pub fn in_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_loopback() {
        let a = addresses();
        assert!(a.iter().any(|x| x.addr == IpAddr::V4(Ipv4Addr::LOCALHOST) && x.prefix == 8));
        assert_eq!(route_iface("127.0.0.1".parse().unwrap()).as_deref(), Some("lo"));
        let (v4, _) = networks("lo");
        assert_eq!(v4.as_deref(), Some("127.0.0.0/8"));
    }
}
