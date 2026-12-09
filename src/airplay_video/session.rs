//! AirPlay 2 control session with an Apple TV: Pair-Verify, encrypted
//! RTSP/HTTP, SETUP with timing + event channels, feedback heartbeat, and
//! URL playback (`POST /play`). Mirrors pyatv's working sequence.

use super::hap::{Credentials, Framer, PairSetup, PairVerify};
use anyhow::{Context, Result, bail};
use plist::{Dictionary, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::task::JoinHandle;

const HKP_HEADERS: &str = "User-Agent: AirPlay/320.20\r\nConnection: keep-alive\r\nX-Apple-HKP: 3\r\n";
const UA: &str = "AirPlay/550.10";

pub struct Response {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Response {
    fn plist(&self) -> Option<Dictionary> {
        Value::from_reader(std::io::Cursor::new(&self.body)).ok()?.into_dictionary()
    }
}

/// One TCP connection speaking HTTP/RTSP, optionally HAP-encrypted.
pub struct Conn {
    sock: TcpStream,
    framer: Option<Framer>,
    rbuf: Vec<u8>,
    cseq: u32,
    pub local: IpAddr,
    pub remote: SocketAddr,
    dacp_id: String,
}

pub async fn connect_tcp(addr: SocketAddr, iface: Option<&str>) -> Result<TcpStream> {
    let sock = if addr.is_ipv4() { tokio::net::TcpSocket::new_v4()? } else { tokio::net::TcpSocket::new_v6()? };
    if let Some(i) = iface {
        let _ = sock.bind_device(Some(i.as_bytes()));
    }
    let s = tokio::time::timeout(Duration::from_secs(5), sock.connect(addr)).await.context("connection timed out")??;
    let _ = s.set_nodelay(true);
    Ok(s)
}

impl Conn {
    pub async fn open(addr: SocketAddr, iface: Option<&str>) -> Result<Self> {
        let sock = connect_tcp(addr, iface).await.with_context(|| format!("connecting to {addr}"))?;
        let local = sock.local_addr()?.ip();
        let mut id = [0u8; 8];
        openssl::rand::rand_bytes(&mut id)?;
        Ok(Self {
            sock,
            framer: None,
            rbuf: vec![],
            cseq: 0,
            local,
            remote: addr,
            dacp_id: id.iter().map(|b| format!("{b:02X}")).collect(),
        })
    }

    async fn write(&mut self, data: &[u8]) -> Result<()> {
        let wire = match &mut self.framer {
            Some(f) => f.encrypt(data),
            None => data.to_vec(),
        };
        self.sock.write_all(&wire).await?;
        Ok(())
    }

    async fn fill(&mut self) -> Result<()> {
        let mut buf = [0u8; 8192];
        let n = tokio::time::timeout(Duration::from_secs(10), self.sock.read(&mut buf)).await.context("no reply from the Apple TV")??;
        if n == 0 {
            bail!("the Apple TV closed the connection");
        }
        match &mut self.framer {
            Some(f) => {
                let plain = f.decrypt(&buf[..n])?;
                self.rbuf.extend(plain);
            }
            None => self.rbuf.extend_from_slice(&buf[..n]),
        }
        Ok(())
    }

    async fn read_response(&mut self) -> Result<Response> {
        loop {
            if let Some(end) = self.rbuf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.rbuf[..end]).to_string();
                let mut lines = head.lines();
                let status: u16 = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).unwrap_or(0);
                let headers: HashMap<String, String> = lines
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                    .collect();
                let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                while self.rbuf.len() < end + 4 + len {
                    self.fill().await?;
                }
                let body = self.rbuf[end + 4..end + 4 + len].to_vec();
                self.rbuf.drain(..end + 4 + len);
                return Ok(Response { status, headers, body });
            }
            self.fill().await?;
        }
    }

    /// Sends a request. `protocol` is "RTSP/1.0" or "HTTP/1.1".
    pub async fn request(
        &mut self,
        method: &str,
        uri: &str,
        protocol: &str,
        extra_headers: &str,
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<Response> {
        self.cseq += 1;
        let mut h = format!("{method} {uri} {protocol}\r\nCSeq: {}\r\n", self.cseq);
        if protocol.starts_with("RTSP") {
            h.push_str(&format!(
                "DACP-ID: {0}\r\nActive-Remote: 1986535575\r\nClient-Instance: {0}\r\nUser-Agent: {UA}\r\n",
                self.dacp_id
            ));
        }
        h.push_str(extra_headers);
        if let Some(ct) = content_type {
            h.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        h.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        let mut msg = h.into_bytes();
        msg.extend_from_slice(body);
        self.write(&msg).await?;
        self.read_response().await
    }

    pub async fn plist_request(&mut self, method: &str, uri: &str, protocol: &str, extra: &str, body: &Dictionary) -> Result<Response> {
        let mut buf = vec![];
        Value::Dictionary(body.clone()).to_writer_binary(&mut buf)?;
        self.request(method, uri, protocol, extra, Some("application/x-apple-binary-plist"), &buf).await
    }

    async fn hkp(&mut self, path: &str, body: &[u8]) -> Result<Response> {
        let r = self.request("POST", path, "HTTP/1.1", HKP_HEADERS, Some("application/octet-stream"), body).await?;
        if r.status == 403 || r.status == 470 {
            bail!("the Apple TV refused pairing (its AirPlay access setting must be \"Anyone on the Same Network\")");
        }
        Ok(r)
    }

    /// Pair-Verify with saved credentials, then switch to encryption.
    pub async fn verify(&mut self, cred: &Credentials) -> Result<PairVerify> {
        let mut pv = PairVerify::new()?;
        let r = self.hkp("/pair-verify", &pv.m1()).await?;
        let m3 = pv.m3(&r.body, cred)?;
        let r = self.hkp("/pair-verify", &m3).await?;
        if r.status != 200 {
            bail!("the Apple TV rejected the saved pairing ({}); pair again", r.status);
        }
        let (w, rd) = pv.keys("Control-Salt", "Control-Write-Encryption-Key", "Control-Read-Encryption-Key").unwrap();
        self.framer = Some(Framer::new(w, rd));
        Ok(pv)
    }
}

/// First half of pairing: makes the Apple TV show a PIN.
pub async fn pair_start(addr: SocketAddr, iface: Option<&str>) -> Result<(Conn, PairSetup)> {
    let mut c = Conn::open(addr, iface).await?;
    let r = c.request("POST", "/pair-pin-start", "HTTP/1.1", HKP_HEADERS, Some("application/octet-stream"), &[]).await?;
    if r.status == 403 || r.status == 470 {
        bail!("the Apple TV refused pairing: set its AirPlay access to \"Anyone on the Same Network\"");
    }
    let r = c.hkp("/pair-setup", &PairSetup::m1()).await?;
    let ps = PairSetup::new(&r.body)?;
    Ok((c, ps))
}

/// Second half: the PIN the user read off the TV.
pub async fn pair_finish(mut c: Conn, ps: PairSetup, pin: &str) -> Result<Credentials> {
    let (m3, srp) = ps.m3(pin)?;
    let r = c.hkp("/pair-setup", &m3).await?;
    let (m5, key) = ps.m5(&r.body, &srp)?;
    let r = c.hkp("/pair-setup", &m5).await?;
    ps.finish(&r.body, &key)
}

const NTP_EPOCH: u64 = 2_208_988_800;
pub const TIMING_PORT: u16 = 7014;

fn ntp_now() -> (u32, u32) {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    ((d.as_secs() + NTP_EPOCH) as u32, (((d.subsec_nanos() as u64) << 32) / 1_000_000_000) as u32)
}

/// Answers the Apple TV's NTP-style timing requests.
async fn timing_server(sock: UdpSocket) {
    let mut buf = [0u8; 128];
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf).await else { return };
        if n < 32 {
            continue;
        }
        let (sec, frac) = ntp_now();
        let mut r = [0u8; 32];
        r[0] = buf[0];
        r[1] = 0xd3;
        r[2..4].copy_from_slice(&7u16.to_be_bytes());
        r[8..16].copy_from_slice(&buf[24..32]); // their send time = our reference
        r[16..20].copy_from_slice(&sec.to_be_bytes());
        r[20..24].copy_from_slice(&frac.to_be_bytes());
        r[24..28].copy_from_slice(&sec.to_be_bytes());
        r[28..32].copy_from_slice(&frac.to_be_bytes());
        let _ = sock.send_to(&r, from).await;
    }
}

/// The Apple TV opens requests on the event channel; acknowledge them.
async fn event_channel(mut sock: TcpStream, mut framer: Framer) {
    let mut buf = [0u8; 4096];
    let mut plain = vec![];
    loop {
        let Ok(n) = sock.read(&mut buf).await else { return };
        if n == 0 {
            return;
        }
        let Ok(p) = framer.decrypt(&buf[..n]) else { return };
        plain.extend(p);
        while let Some(end) = plain.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&plain[..end]).to_string();
            let len: usize = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if plain.len() < end + 4 + len {
                break;
            }
            let cseq = head.lines().find_map(|l| l.strip_prefix("CSeq:").map(|v| v.trim().to_string())).unwrap_or_default();
            plain.drain(..end + 4 + len);
            log::debug!("apple tv event: {}", head.lines().next().unwrap_or(""));
            let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 0\r\nAudio-Latency: 0\r\n\r\n");
            if sock.write_all(&framer.encrypt(resp.as_bytes())).await.is_err() {
                return;
            }
        }
    }
}

/// Connected, verified and SETUP-ed control session (shared by URL
/// playback and paired audio streaming).
pub struct Base {
    pub conn: Conn,
    pub pv: PairVerify,
    pub uri: String,
    pub tasks: Vec<JoinHandle<()>>,
    pub addr: SocketAddr,
}

impl Base {
    pub async fn open(addr: SocketAddr, iface: Option<&str>, cred: &Credentials, name: &str) -> Result<Self> {
        let mut c = Conn::open(addr, iface).await?;
        let pv = c.verify(cred).await?;
        let mut sid = [0u8; 4];
        openssl::rand::rand_bytes(&mut sid)?;
        let uri = format!("rtsp://{}/{}", c.local, u32::from_be_bytes(sid));

        // Fixed port so the firewall can allow it (see airway-speakers).
        let timing = match UdpSocket::bind(SocketAddr::new(c.local, TIMING_PORT)).await {
            Ok(s) => s,
            Err(_) => UdpSocket::bind(SocketAddr::new(c.local, 0)).await?,
        };
        let timing_port = timing.local_addr()?.port();
        let mut tasks = vec![tokio::spawn(timing_server(timing))];

        let s = |v: &str| Value::String(v.into());
        let mut setup = Dictionary::new();
        setup.insert("deviceID".into(), s("AA:BB:CC:DD:EE:FF"));
        setup.insert("sessionUUID".into(), s(&uuid()));
        setup.insert("timingPort".into(), Value::Integer((timing_port as u64).into()));
        setup.insert("timingProtocol".into(), s("NTP"));
        setup.insert("isMultiSelectAirPlay".into(), Value::Boolean(true));
        setup.insert("groupContainsGroupLeader".into(), Value::Boolean(false));
        setup.insert("macAddress".into(), s("AA:BB:CC:DD:EE:FF"));
        setup.insert("model".into(), s("iPhone14,3"));
        setup.insert("name".into(), s(name));
        setup.insert("osBuildVersion".into(), s("20F66"));
        setup.insert("osName".into(), s("iPhone OS"));
        setup.insert("osVersion".into(), s("16.5"));
        setup.insert("senderSupportsRelay".into(), Value::Boolean(false));
        setup.insert("sourceVersion".into(), s("690.7.1"));
        setup.insert("statsCollectionEnabled".into(), Value::Boolean(false));
        let r = c.plist_request("SETUP", &uri, "RTSP/1.0", "", &setup).await?;
        log::debug!("SETUP -> {} {:?}", r.status, r.plist());
        if r.status != 200 {
            bail!("the Apple TV rejected SETUP ({})", r.status);
        }
        let event_port = r.plist().and_then(|d| d.get("eventPort").and_then(Value::as_unsigned_integer)).unwrap_or(0) as u16;
        if event_port != 0 {
            // Keys are reversed: the receiver initiates on this channel.
            let (w, rd) = pv.keys("Events-Salt", "Events-Read-Encryption-Key", "Events-Write-Encryption-Key").unwrap();
            let mut ev = None;
            for _ in 0..5 {
                match connect_tcp(SocketAddr::new(addr.ip(), event_port), iface).await {
                    Ok(s) => {
                        ev = Some(s);
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(300)).await,
                }
            }
            let ev = ev.context("couldn't open the Apple TV's event channel")?;
            tasks.push(tokio::spawn(event_channel(ev, Framer::new(w, rd))));
        }
        Ok(Self { conn: c, pv, uri, tasks, addr })
    }

    pub async fn record(&mut self) -> Result<()> {
        let uri = self.uri.clone();
        let r = self.conn.request("RECORD", &uri, "RTSP/1.0", "", None, &[]).await?;
        log::debug!("RECORD -> {}", r.status);
        if r.status != 200 {
            bail!("the Apple TV rejected RECORD ({})", r.status);
        }
        Ok(())
    }

    pub async fn feedback(&mut self) -> Result<()> {
        self.conn.request("POST", "/feedback", "RTSP/1.0", "", None, &[]).await?;
        Ok(())
    }

    pub async fn teardown(mut self) {
        let uri = self.uri.clone();
        let _ = self.conn.request("TEARDOWN", &uri, "RTSP/1.0", "", None, &[]).await;
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

/// A playing URL session; dropping it stops playback.
pub struct PlaySession {
    base: Option<Base>,
}

impl PlaySession {
    /// Connects, verifies, sets up and starts playing `url` on the Apple TV.
    pub async fn start(addr: SocketAddr, iface: Option<&str>, cred: &Credentials, url: &str, name: &str) -> Result<Self> {
        let mut b = Base::open(addr, iface, cred, name).await?;
        b.feedback().await?;
        b.record().await?;
        let c = &mut b.conn;
        let s = |v: &str| Value::String(v.into());
        let mut play = Dictionary::new();
        play.insert("Content-Location".into(), s(url));
        play.insert("Start-Position-Seconds".into(), Value::Real(0.0));
        play.insert("uuid".into(), s(&uuid()));
        play.insert("streamType".into(), Value::Integer(1u64.into()));
        play.insert("mediaType".into(), s("file"));
        play.insert("mightSupportStorePastisKeyRequests".into(), Value::Boolean(true));
        play.insert("playbackRestrictions".into(), Value::Integer(0u64.into()));
        play.insert("volume".into(), Value::Real(1.0));
        play.insert("rate".into(), Value::Real(1.0));
        // The full set pyatv sends (some tvOS versions are picky).
        let i = |v: i64| Value::Integer(v.into());
        play.insert("secureConnectionMs".into(), i(22));
        play.insert("infoMs".into(), i(122));
        play.insert("connectMs".into(), i(18));
        play.insert("authMs".into(), i(0));
        play.insert("bonjourMs".into(), i(0));
        play.insert("postAuthMs".into(), i(0));
        play.insert("referenceRestrictions".into(), i(3));
        play.insert("osBuildVersion".into(), s("20G1116"));
        play.insert("clientBundleID".into(), s("io.github.airway.Airway"));
        play.insert("clientProcName".into(), s("Airway"));
        play.insert("model".into(), s("iPhone14,3"));
        play.insert("SenderMACAddress".into(), s("AA:BB:CC:DD:EE:FF"));
        let play_headers = "User-Agent: AirPlay/550.10\r\nX-Apple-ProtocolVersion: 1\r\nX-Apple-Stream-ID: 1\r\n";
        let mut last = 0;
        for attempt in 0..3 {
            let r = c.plist_request("POST", "/play", "HTTP/1.1", play_headers, &play).await?;
            log::debug!("POST /play -> {}", r.status);
            last = r.status;
            if r.status == 200 {
                break;
            }
            log::debug!("POST /play returned {} (attempt {})", r.status, attempt + 1);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if last != 200 {
            bail!("the Apple TV wouldn't start playback ({last})");
        }
        // As pyatv: properties, then rate=1 (otherwise it starts paused).
        let mut d = Dictionary::new();
        d.insert("value".into(), Value::Boolean(true));
        let r = c.plist_request("PUT", "/setProperty?isInterestedInDateRange", "RTSP/1.0", "", &d).await;
        log::debug!("setProperty isInterestedInDateRange -> {:?}", r.map(|r| r.status));
        let mut d = Dictionary::new();
        d.insert("value".into(), Value::Integer(0i64.into()));
        let r = c.plist_request("PUT", "/setProperty?actionAtItemEnd", "RTSP/1.0", "", &d).await;
        log::debug!("setProperty actionAtItemEnd -> {:?}", r.map(|r| r.status));
        let r = c.request("POST", "/rate?value=1.000000", "RTSP/1.0", "", None, &[]).await;
        log::debug!("rate -> {:?}", r.map(|r| r.status));
        Ok(Self { base: Some(b) })
    }

    /// Heartbeat + status; call every ~2 s. Errors if the Apple TV
    /// reports a playback error.
    pub async fn tick(&mut self) -> Result<()> {
        let b = self.base.as_mut().context("session closed")?;
        b.feedback().await?;
        let r = b.conn.request("GET", "/playback-info", "HTTP/1.1", "", None, &[]).await?;
        if let Some(d) = r.plist() {
            let brief: Vec<String> = ["duration", "position", "rate", "readyToPlay", "playbackBufferEmpty", "playbackLikelyToKeepUp", "error"]
                .iter()
                .filter_map(|k| d.get(*k).map(|v| format!("{k}={v:?}")))
                .collect();
            log::debug!("apple tv playback-info ({}): {}", r.status, brief.join(" "));
        } else {
            log::debug!("apple tv playback-info ({}): no body", r.status);
        }
        if let Some(err) = r.plist().and_then(|d| d.get("error").cloned()) {
            let code = err.as_dictionary().and_then(|e| e.get("code")).and_then(Value::as_signed_integer).unwrap_or(0);
            bail!("the Apple TV couldn't play the stream (error {code})");
        }
        Ok(())
    }

    pub async fn stop(mut self) {
        if let Some(mut b) = self.base.take() {
            let _ = b.conn.request("POST", "/stop", "HTTP/1.1", "", None, &[]).await;
            b.teardown().await;
        }
    }
}

fn uuid() -> String {
    let mut b = [0u8; 16];
    let _ = openssl::rand::rand_bytes(&mut b);
    let h: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}
