//! SSDP: how DLNA controllers find the renderer. Controllers multicast
//! `M-SEARCH` to 239.255.255.250:1900 and we answer with the address of our
//! description; we also announce ourselves (`NOTIFY ssdp:alive`) at start and
//! every two minutes, and say goodbye (`ssdp:byebye`) when stopped.
//!
//! Port 1900 is shared (SO_REUSEADDR/SO_REUSEPORT) with any other UPnP
//! software on the computer, such as GNOME's media sharing.

use super::xml::{AVT, CMS, DEVICE_TYPE, RCS};
use anyhow::{Context, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;

pub const SSDP_PORT: u16 = 1900;
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const MAX_AGE: u32 = 1800;
const ANNOUNCE_EVERY: Duration = Duration::from_secs(120);

pub struct Ssdp {
    sock: Arc<UdpSocket>,
    uuid: String,
    http_port: u16,
}

/// IPv4 addresses of the interfaces to announce on: multicast-capable, not
/// loopback or a VPN tunnel, not a container bridge.
fn lan_addrs() -> Vec<Ipv4Addr> {
    let mut v: Vec<Ipv4Addr> = crate::net::addresses()
        .into_iter()
        .filter(|a| a.lan_multicast)
        .filter(|a| crate::net::chosen_iface().is_none_or(|c| c == a.iface))
        .filter(|a| !["docker", "veth", "podman", "virbr", "br-"].iter().any(|p| a.iface.starts_with(p)))
        .filter_map(|a| match a.addr {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => Some(v4),
            _ => None,
        })
        .collect();
    v.dedup();
    v
}

fn setsockopt<T>(fd: i32, level: i32, name: i32, val: &T) -> std::io::Result<()> {
    let r = unsafe {
        libc::setsockopt(fd, level, name, val as *const T as *const libc::c_void, std::mem::size_of::<T>() as libc::socklen_t)
    };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// A UDP socket on 0.0.0.0:1900 that other SSDP software can share.
fn shared_socket() -> Result<std::net::UdpSocket> {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let sock = std::net::UdpSocket::from_raw_fd(fd);
        let one: libc::c_int = 1;
        setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &one)?;
        setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, &one)?;
        let addr = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: SSDP_PORT.to_be(),
            sin_addr: libc::in_addr { s_addr: 0 },
            sin_zero: [0; 8],
        };
        if libc::bind(fd, &addr as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in>() as u32) != 0 {
            return Err(std::io::Error::last_os_error()).context(format!("binding UDP {SSDP_PORT}"));
        }
        Ok(sock)
    }
}

/// The address of ours that `peer` reaches us on (no packet is sent).
pub fn local_addr_for(peer: IpAddr) -> Option<IpAddr> {
    let bind = if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let s = std::net::UdpSocket::bind(bind).ok()?;
    s.connect((peer, 9)).ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// Every (NT/ST, USN) pair the renderer answers to and announces.
fn targets(uuid: &str) -> Vec<(String, String)> {
    let u = format!("uuid:{uuid}");
    let mut v = vec![("upnp:rootdevice".to_string(), format!("{u}::upnp:rootdevice")), (u.clone(), u.clone())];
    for t in [DEVICE_TYPE, AVT, RCS, CMS] {
        v.push((t.to_string(), format!("{u}::{t}")));
    }
    v
}

/// Which of our targets an M-SEARCH's ST asks for.
fn matching(uuid: &str, st: &str) -> Vec<(String, String)> {
    let all = targets(uuid);
    if st == "ssdp:all" {
        return all;
    }
    // A search for version 1 of a type is answered by v1 devices; a search
    // for a later version isn't ours.
    all.into_iter().filter(|(nt, _)| nt.eq_ignore_ascii_case(st)).collect()
}

fn server_header() -> String {
    format!("Linux/1.0 UPnP/1.0 Airway/{}", env!("CARGO_PKG_VERSION"))
}

fn location(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}/description.xml"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}/description.xml"),
    }
}

/// Parses an SSDP request: (method, headers in lower case).
fn parse(msg: &str) -> Option<(String, Vec<(String, String)>)> {
    let mut lines = msg.split("\r\n").flat_map(|l| l.split('\n'));
    let method = lines.next()?.split_whitespace().next()?.to_string();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Some((method, headers))
}

impl Ssdp {
    pub fn start(uuid: &str, http_port: u16) -> Result<Self> {
        let std_sock = shared_socket()?;
        if let Some(i) = crate::net::chosen_iface() {
            let c = std::ffi::CString::new(i).unwrap_or_default();
            let b = c.as_bytes_with_nul();
            let r = unsafe {
                libc::setsockopt(std_sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_BINDTODEVICE, b.as_ptr() as *const libc::c_void, b.len() as libc::socklen_t)
            };
            if r != 0 {
                log::warn!("SSDP: can't limit to the chosen interface: {}", std::io::Error::last_os_error());
            }
        }
        std_sock.set_multicast_ttl_v4(2)?;
        let sock = Arc::new(UdpSocket::from_std(std_sock)?);
        let s = Self { sock, uuid: uuid.to_string(), http_port };
        s.join_groups();
        Ok(s)
    }

    /// Join the SSDP group on every LAN interface (again: new networks may
    /// have appeared; joining twice is harmless).
    fn join_groups(&self) {
        for ip in lan_addrs() {
            match self.sock.join_multicast_v4(GROUP, ip) {
                Ok(()) => log::debug!("SSDP: listening on {ip}"),
                Err(e) if e.raw_os_error() == Some(libc::EADDRINUSE) => {}
                Err(e) => log::debug!("SSDP: can't join the group on {ip}: {e}"),
            }
        }
    }

    /// Multicast `nts` (ssdp:alive or ssdp:byebye) for every target, on
    /// every LAN interface.
    fn announce(&self, nts: &str) {
        let fd = self.sock.as_raw_fd();
        for ip in lan_addrs() {
            let ifaddr = libc::in_addr { s_addr: u32::from(ip).to_be() };
            if let Err(e) = setsockopt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, &ifaddr) {
                log::debug!("SSDP: can't send on {ip}: {e}");
                continue;
            }
            for (nt, usn) in targets(&self.uuid) {
                let mut m = format!("NOTIFY * HTTP/1.1\r\nHOST: {GROUP}:{SSDP_PORT}\r\nNT: {nt}\r\nNTS: {nts}\r\nUSN: {usn}\r\n");
                if nts == "ssdp:alive" {
                    m.push_str(&format!(
                        "CACHE-CONTROL: max-age={MAX_AGE}\r\nLOCATION: {}\r\nSERVER: {}\r\n",
                        location(IpAddr::V4(ip), self.http_port),
                        server_header()
                    ));
                }
                m.push_str("\r\n");
                let _ = self.sock.try_send_to(m.as_bytes(), SocketAddr::V4(SocketAddrV4::new(GROUP, SSDP_PORT)));
            }
        }
    }

    /// Answers searches and re-announces until aborted.
    pub async fn run(&self) {
        // Announce a few times at first: UDP can be lost.
        self.announce("ssdp:alive");
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(2), Duration::from_secs(2));
        let mut early = 2;
        let mut buf = vec![0u8; 2048];
        // A new network: join and announce there straight away.
        let mut addrs = lan_addrs();
        let mut watch = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                _ = watch.tick() => {
                    let now = lan_addrs();
                    if now != addrs {
                        log::info!("SSDP: network addresses changed; announcing again");
                        addrs = now;
                        self.join_groups();
                        self.announce("ssdp:alive");
                    }
                }
                r = self.sock.recv_from(&mut buf) => {
                    let Ok((n, peer)) = r else { continue };
                    self.handle(&buf[..n], peer);
                }
                _ = tick.tick() => {
                    self.join_groups();
                    self.announce("ssdp:alive");
                    if early > 0 {
                        early -= 1;
                        if early == 0 {
                            tick = tokio::time::interval_at(tokio::time::Instant::now() + ANNOUNCE_EVERY, ANNOUNCE_EVERY);
                        }
                    }
                }
            }
        }
    }

    fn handle(&self, msg: &[u8], peer: SocketAddr) {
        let Ok(msg) = std::str::from_utf8(msg) else { return };
        let Some((method, headers)) = parse(msg) else { return };
        if method != "M-SEARCH" {
            return;
        }
        let get = |k: &str| headers.iter().find(|(h, _)| h == k).map(|(_, v)| v.as_str());
        if get("man").map(|m| m.trim_matches('"')) != Some("ssdp:discover") {
            return;
        }
        let Some(st) = get("st") else { return };
        let found = matching(&self.uuid, st);
        if found.is_empty() {
            return;
        }
        let Some(ip) = local_addr_for(peer.ip()) else { return };
        log::debug!("SSDP: {} searched for {st}", peer.ip());
        // Spread replies over part of the MX window, as the spec asks.
        let mx: u64 = get("mx").and_then(|m| m.parse().ok()).unwrap_or(1).clamp(1, 5);
        let mut b = [0u8; 2];
        let _ = openssl::rand::rand_bytes(&mut b);
        let delay = Duration::from_millis(u16::from_le_bytes(b) as u64 % (mx * 250).min(1000));
        let sock = self.sock.clone();
        let loc = location(ip, self.http_port);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            for (nt, usn) in found {
                let m = format!(
                    "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nEXT:\r\nLOCATION: {loc}\r\nSERVER: {}\r\nST: {nt}\r\nUSN: {usn}\r\n\r\n",
                    server_header()
                );
                let _ = sock.send_to(m.as_bytes(), peer).await;
            }
        });
    }
}

impl Drop for Ssdp {
    fn drop(&mut self) {
        self.announce("ssdp:byebye");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_the_right_searches() {
        let u = "abc";
        assert_eq!(matching(u, "ssdp:all").len(), 6);
        assert_eq!(matching(u, "urn:schemas-upnp-org:device:MediaRenderer:1")[0].1, "uuid:abc::urn:schemas-upnp-org:device:MediaRenderer:1");
        assert_eq!(matching(u, "uuid:abc")[0].1, "uuid:abc");
        assert!(matching(u, "urn:schemas-upnp-org:device:MediaServer:1").is_empty());
        let (m, h) = parse("M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: ssdp:all\r\n\r\n").unwrap();
        assert_eq!(m, "M-SEARCH");
        assert!(h.contains(&("st".into(), "ssdp:all".into())));
    }
}
