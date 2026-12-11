//! AirPlay 2 control session with an Apple TV: Pair-Verify, encrypted
//! RTSP/HTTP, SETUP with timing + event channels, feedback heartbeat, and
//! URL playback (`POST /play`). Mirrors pyatv's working sequence.

use super::hap::{Credentials, Framer, PairSetup, PairVerify};
use anyhow::{Context, Result, bail};
use plist::{Dictionary, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::task::JoinHandle;

const HKP_HEADERS: &str = "User-Agent: AirPlay/320.20\r\nConnection: keep-alive\r\nX-Apple-HKP: 3\r\n";
/// Transient pairing (HomePods, Macs, AirPlay 2 speakers).
const HKP_TRANSIENT: &str = "User-Agent: AirPlay/320.20\r\nConnection: keep-alive\r\nX-Apple-HKP: 4\r\n";
// OS 27 receivers check the sender's User-Agent (OwnTone, pyatv #2846).
const UA: &str = "AirPlay/870.14.1";

pub struct Response {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn plist(&self) -> Option<Dictionary> {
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
    /// AirPlay password (Apple TV "Require Password"), if known.
    pub password: Option<String>,
    /// The TV's WWW-Authenticate challenge, once seen.
    challenge: Option<String>,
}

/// The Apple TV wants its AirPlay password (none saved, or it was wrong).
#[derive(Debug)]
pub struct PasswordRequired {
    pub wrong: bool,
}

impl std::fmt::Display for PasswordRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.wrong { "the Apple TV rejected the password" } else { "the Apple TV requires its AirPlay password" })
    }
}

impl std::error::Error for PasswordRequired {}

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
            password: None,
            challenge: None,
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
        let r = self.request_once(method, uri, protocol, extra_headers, content_type, body).await?;
        if r.status != 401 {
            return Ok(r);
        }
        // Password-protected: answer the challenge (and sign everything after).
        let fresh = r.headers.get("www-authenticate").cloned();
        log::debug!("{method} {uri}: 401, challenge {:?}", fresh);
        let retry = match (&self.password, &fresh) {
            (Some(_), Some(ch)) if self.challenge.as_ref() != Some(ch) => {
                self.challenge = Some(ch.clone());
                true
            }
            _ => false,
        };
        if !retry {
            return Ok(r);
        }
        self.request_once(method, uri, protocol, extra_headers, content_type, body).await
    }

    async fn request_once(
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
        if protocol.starts_with("RTSP") || extra_headers.contains("X-Apple-StreamID") {
            h.push_str(&format!("DACP-ID: {0}\r\nActive-Remote: 1986535575\r\nClient-Instance: {0}\r\n", self.dacp_id));
        }
        if !extra_headers.contains("User-Agent:") {
            h.push_str(&format!("User-Agent: {UA}\r\n"));
        }
        if let (Some(ch), Some(pw)) = (&self.challenge, &self.password)
            && let Some(a) = crate::raop_probe::authorization(ch, method, uri, pw) {
            h.push_str(&format!("Authorization: {a}\r\n"));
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

    /// Transient pairing (fixed code 3939, nothing saved), then switch to
    /// encryption with keys from its SRP secret.
    pub async fn transient(&mut self) -> Result<PairVerify> {
        let r = self.transient_step(&PairSetup::m1_transient()).await?;
        if r.status == 403 || r.status == 470 {
            bail!("it refused this computer: set its AirPlay access (\"Allow Speakers & TV Access\" in the Home app, or AirPlay Receiver in a Mac's settings) to \"Anyone on the Same Network\"");
        }
        if r.status != 200 {
            bail!("it doesn't support AirPlay 2 pairing ({})", r.status);
        }
        let ps = PairSetup::new(&r.body)?;
        let (m3, srp) = ps.m3("3939")?;
        let r = self.transient_step(&m3).await?;
        let secret = ps.transient_secret(&r.body, &srp)?;
        let pv = PairVerify::transient(secret)?;
        let (w, rd) = pv.keys("Control-Salt", "Control-Write-Encryption-Key", "Control-Read-Encryption-Key").unwrap();
        self.framer = Some(Framer::new(w, rd));
        Ok(pv)
    }

    async fn transient_step(&mut self, body: &[u8]) -> Result<Response> {
        self.request("POST", "/pair-setup", "HTTP/1.1", HKP_TRANSIENT, Some("application/octet-stream"), body).await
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
    log::info!("pair-pin-start to {addr}: {}", r.status);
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

/// One timing server on the fixed TIMING_PORT, shared by every session (so
/// mirroring to one TV while streaming audio to another still uses the port
/// the firewall allows). Replies are stateless, so sharing is safe. None if
/// the port can't be bound.
async fn shared_timing_port() -> Option<u16> {
    static PORT: tokio::sync::OnceCell<Option<u16>> = tokio::sync::OnceCell::const_new();
    *PORT
        .get_or_init(|| async {
            // [::] is dual-stack on Linux, so IPv4 TVs reach it too.
            match UdpSocket::bind(SocketAddr::new(std::net::Ipv6Addr::UNSPECIFIED.into(), TIMING_PORT)).await {
                Ok(sock) => {
                    tokio::spawn(timing_server(sock));
                    Some(TIMING_PORT)
                }
                Err(e) => {
                    log::warn!("timing port {TIMING_PORT} unavailable: {e}");
                    None
                }
            }
        })
        .await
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
/// Extracts a `playbackState` from an event body (plist, possibly with a
/// nested plist in params.data).
fn playback_state(body: &[u8]) -> Option<String> {
    let mut d = Value::from_reader(std::io::Cursor::new(body)).ok()?.into_dictionary()?;
    if let Some(inner) = d.get("params").and_then(Value::as_dictionary).and_then(|p| p.get("data")).and_then(Value::as_data) {
        d = Value::from_reader(std::io::Cursor::new(inner)).ok()?.into_dictionary()?;
    }
    if d.get("type").and_then(Value::as_string) != Some("playbackState") {
        return None;
    }
    let st = d
        .get("params")
        .and_then(Value::as_dictionary)
        .and_then(|p| p.get("playbackState"))
        .and_then(Value::as_string)
        .or_else(|| d.get("name").and_then(Value::as_string))?;
    Some(st.to_lowercase())
}

/// Compact text of an event body (nested params.data plist decoded) for logs.
fn describe_event(body: &[u8]) -> String {
    let Ok(mut v) = Value::from_reader(std::io::Cursor::new(body)) else { return format!("({} bytes)", body.len()) };
    if let Some(inner) = v.as_dictionary().and_then(|d| d.get("params")).and_then(Value::as_dictionary).and_then(|p| p.get("data")).and_then(Value::as_data)
        && let Ok(i) = Value::from_reader(std::io::Cursor::new(inner)) {
        v = i;
    }
    let t = format!("{v:?}");
    t.chars().take(600).collect()
}

async fn event_channel(mut sock: TcpStream, mut framer: Framer, state: tokio::sync::watch::Sender<Option<String>>, played: Arc<AtomicBool>) {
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
            let body = plain[end + 4..end + 4 + len].to_vec();
            plain.drain(..end + 4 + len);
            log::debug!("apple tv event: {} {}", head.lines().next().unwrap_or(""), describe_event(&body));
            if let Some(st) = playback_state(&body) {
                log::info!("apple tv playback state: {st}");
                if st == "playing" {
                    played.store(true, Ordering::Relaxed);
                }
                let _ = state.send(Some(st));
            }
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
    pub session_id: String,
    pub sender_id: String,
    /// Playback state reported on the event channel.
    pub state: tokio::sync::watch::Receiver<Option<String>>,
    /// Set as soon as the TV reports "playing" (even if it pauses again
    /// before anyone looks at `state`).
    pub played: Arc<AtomicBool>,
}

impl Base {
    /// `cred`: a saved pairing (Apple TVs), or None for transient pairing
    /// (HomePods, Macs, AirPlay 2 speakers).
    pub async fn open(addr: SocketAddr, iface: Option<&str>, cred: Option<&Credentials>, name: &str, password: Option<&str>) -> Result<Self> {
        let mut c = Conn::open(addr, iface).await?;
        c.password = password.map(str::to_string);
        let pv = match cred {
            Some(cred) => c.verify(cred).await?,
            None => c.transient().await?,
        };
        let mut sid = [0u8; 4];
        openssl::rand::rand_bytes(&mut sid)?;
        let uri = format!("rtsp://{}/{}", c.local, u32::from_be_bytes(sid));

        let mut tasks = vec![];
        let timing_port = match shared_timing_port().await {
            Some(p) => p,
            None => {
                // 7014 is taken by something else: use any port (may be
                // firewalled, in which case the TV refuses the stream).
                let timing = UdpSocket::bind(SocketAddr::new(c.local, 0)).await?;
                let p = timing.local_addr()?.port();
                tasks.push(tokio::spawn(timing_server(timing)));
                p
            }
        };

        let s = |v: &str| Value::String(v.into());
        let session_id = uuid();
        let mut idb = [0u8; 6];
        openssl::rand::rand_bytes(&mut idb)?;
        idb[0] = (idb[0] & 0xfc) | 0x02;
        let sender_id = idb.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":");
        let mut setup = Dictionary::new();
        setup.insert("deviceID".into(), s(&sender_id));
        setup.insert("sessionUUID".into(), s(&session_id));
        setup.insert("sessionCorrelationUUID".into(), s(&uuid()));
        setup.insert("timingPort".into(), Value::Integer((timing_port as u64).into()));
        setup.insert("timingProtocol".into(), s("NTP"));
        setup.insert("isMultiSelectAirPlay".into(), Value::Boolean(true));
        setup.insert("groupContainsGroupLeader".into(), Value::Boolean(false));
        setup.insert("macAddress".into(), s(&sender_id));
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
        if r.status == 401 {
            return Err(PasswordRequired { wrong: password.is_some() }.into());
        }
        if r.status != 200 {
            bail!("the Apple TV rejected SETUP ({})", r.status);
        }
        let event_port = r.plist().and_then(|d| d.get("eventPort").and_then(Value::as_unsigned_integer)).unwrap_or(0) as u16;
        let (state_tx, state) = tokio::sync::watch::channel(None);
        let played = Arc::new(AtomicBool::new(false));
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
            tasks.push(tokio::spawn(event_channel(ev, Framer::new(w, rd), state_tx, played.clone())));
        }
        Ok(Self { conn: c, pv, uri, tasks, addr, session_id, sender_id, state, played })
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
    played: bool,
    /// Headers for `/command` requests on the remote-control stream.
    headers: String,
    last_resume: Option<std::time::Instant>,
}

impl PlaySession {
    /// Connects, verifies, sets up and starts playing `url` on the Apple TV.
    /// Uses the play-queue flow modern tvOS (26/27) requires: a
    /// remote-control stream and `/command` requests (pyatv PR #2846).
    pub async fn start(
        addr: SocketAddr,
        iface: Option<&str>,
        cred: &Credentials,
        url: &str,
        name: &str,
        password: Option<&str>,
    ) -> Result<Self> {
        let mut b = Base::open(addr, iface, Some(cred), name, password).await?;
        b.feedback().await?;
        let r = b.conn.request("GET", "/info", "RTSP/1.0", "", None, &[]).await?;
        log::debug!("GET /info -> {}", r.status);
        b.record().await?;

        // Remote-control stream for play-queue commands.
        let s = |v: &str| Value::String(v.into());
        let mut st = Dictionary::new();
        st.insert("clientUUID".into(), s(&uuid()));
        st.insert("clientTypeUUID".into(), s("A6B27562-B43A-4F2D-B75F-82391E250194"));
        st.insert("channelID".into(), s(&format!("{}-RCS-1", b.sender_id)));
        st.insert("controlType".into(), Value::Integer(1u64.into()));
        st.insert("type".into(), Value::Integer(130u64.into()));
        let mut body = Dictionary::new();
        body.insert("streams".into(), Value::Array(vec![Value::Dictionary(st)]));
        let uri = b.uri.clone();
        let r = b.conn.plist_request("SETUP", &uri, "RTSP/1.0", "", &body).await?;
        log::debug!("SETUP remote-control stream -> {} {:?}", r.status, r.plist());
        let stream_id = r
            .plist()
            .and_then(|d| d.get("streams").and_then(Value::as_array).and_then(|a| a.first()).cloned())
            .and_then(|v| v.as_dictionary().and_then(|d| d.get("streamID")).and_then(Value::as_unsigned_integer))
            .context("the Apple TV didn't open a remote-control stream")?;

        let item_id = uuid();
        let mut item = Dictionary::new();
        item.insert("uuid".into(), s(&item_id));
        item.insert("mediaType".into(), s("file"));
        item.insert("Content-Location".into(), s(url));
        item.insert("Start-Position-Seconds".into(), Value::Real(0.0));
        let mut commands = vec![];
        let mut c1 = Dictionary::new();
        c1.insert("type".into(), s("insertPlayQueueItem"));
        c1.insert("item".into(), Value::Dictionary(item));
        commands.push(c1);
        let mut c2 = Dictionary::new();
        c2.insert("type".into(), s("setProperty"));
        c2.insert("value".into(), Value::Boolean(true));
        c2.insert("property".into(), s("isInterestedInDateRange"));
        let mut it = Dictionary::new();
        it.insert("uuid".into(), s(&item_id));
        c2.insert("item".into(), Value::Dictionary(it));
        commands.push(c2);
        let mut c3 = Dictionary::new();
        c3.insert("type".into(), s("setProperty"));
        c3.insert("value".into(), Value::Integer(1u64.into()));
        c3.insert("property".into(), s("actionAtItemEnd"));
        commands.push(c3);
        let mut c4 = Dictionary::new();
        c4.insert("type".into(), s("setRate"));
        c4.insert("rate".into(), Value::Real(1.0));
        commands.push(c4);

        let headers = format!(
            "User-Agent: {UA}\r\nX-Apple-ProtocolVersion: 1\r\nX-Apple-Session-ID: {}\r\nX-Apple-StreamID: {stream_id}\r\n",
            b.session_id
        );
        for cmd in commands {
            send_command(&mut b, &headers, cmd).await?;
        }
        Ok(Self { base: Some(b), played: false, headers, last_resume: None })
    }

    /// Heartbeat; call every ~2 s. Errors once playback has ended
    /// (state from the event channel).
    pub async fn tick(&mut self) -> Result<()> {
        let b = self.base.as_mut().context("session closed")?;
        b.feedback().await?;
        let st = b.state.borrow().clone();
        match st.as_deref() {
            Some("playing") | Some("loading") | Some("paused") | None => {}
            Some(other) if self.played => bail!("the Apple TV stopped playing ({other})"),
            Some(_) => {}
        }
        if st.as_deref() == Some("playing") || b.played.load(Ordering::Relaxed) {
            self.played = true;
        }
        // Airway never pauses the TV, so any pause is a stall (AVPlayer ran
        // out of buffer, often right after starting) that it may not recover
        // from on its own: ask it to play again.
        if st.as_deref() == Some("paused") && self.last_resume.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            log::info!("the Apple TV paused (stalled); asking it to resume");
            self.last_resume = Some(std::time::Instant::now());
            let mut c = Dictionary::new();
            c.insert("type".into(), Value::String("setRate".into()));
            c.insert("rate".into(), Value::Real(1.0));
            send_command(b, &self.headers, c).await?;
        }
        Ok(())
    }

    /// Whether the TV has reported "playing" at any point.
    pub fn has_played(&self) -> bool {
        self.played || self.base.as_ref().is_some_and(|b| b.played.load(Ordering::Relaxed))
    }

    /// Latest playback state reported by the TV.
    pub fn state(&self) -> Option<String> {
        self.base.as_ref().and_then(|b| b.state.borrow().clone())
    }

    pub async fn stop(mut self) {
        if let Some(b) = self.base.take() {
            b.teardown().await;
        }
    }
}

/// Mirroring to a device that plays a stream URL (`POST /play`, the
/// original AirPlay video request): another Airway receiver or an old
/// Apple TV. No pairing; a receiver PIN is answered as a Digest password.
pub struct UrlSession {
    conn: Option<Conn>,
}

impl UrlSession {
    pub async fn start(addr: SocketAddr, iface: Option<&str>, url: &str, sender_name: &str, password: Option<&str>) -> Result<Self> {
        let mut c = Conn::open(addr, iface).await?;
        c.password = password.map(str::to_string);
        let body = format!("Content-Location: {url}\r\nStart-Position: 0.000000\r\n");
        let headers = format!("X-Apple-Device-Name: {sender_name}\r\n");
        let r = c.request("POST", "/play", "HTTP/1.1", &headers, Some("text/parameters"), body.as_bytes()).await?;
        log::debug!("POST /play -> {}", r.status);
        match r.status {
            200..=299 => Ok(Self { conn: Some(c) }),
            401 => Err(PasswordRequired { wrong: password.is_some() }.into()),
            s => bail!("the receiver refused to play the stream ({s})"),
        }
    }

    /// Heartbeat: the receiver is still there.
    pub async fn tick(&mut self) -> Result<()> {
        let c = self.conn.as_mut().context("session closed")?;
        let r = c.request("GET", "/playback-info", "HTTP/1.1", "", None, &[]).await?;
        if !(200..300).contains(&r.status) {
            bail!("the receiver stopped ({})", r.status);
        }
        Ok(())
    }

    pub async fn stop(mut self) {
        if let Some(mut c) = self.conn.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), c.request("POST", "/stop", "HTTP/1.1", "", None, &[])).await;
        }
    }
}

/// A screen-mirroring session, to either kind of receiver. (A handful
/// exist at a time, so the size difference between them doesn't matter.)
#[allow(clippy::large_enum_variant)]
pub enum Mirroring {
    /// Modern Apple TV: paired, play-queue flow.
    Tv(PlaySession),
    /// Airway receiver or old Apple TV: `POST /play`.
    Url(UrlSession),
}

impl Mirroring {
    pub async fn tick(&mut self) -> Result<()> {
        match self {
            Mirroring::Tv(s) => s.tick().await,
            Mirroring::Url(s) => s.tick().await,
        }
    }
    /// The receiver has started playing (URL receivers accept /play only
    /// once they're playing; segment fetches confirm it).
    pub fn has_played(&self) -> bool {
        match self {
            Mirroring::Tv(s) => s.has_played(),
            Mirroring::Url(_) => true,
        }
    }
    pub async fn stop(self) {
        match self {
            Mirroring::Tv(s) => s.stop().await,
            Mirroring::Url(s) => s.stop().await,
        }
    }
}

/// Sends one play-queue command (`POST /command` with a binary plist).
async fn send_command(b: &mut Base, headers: &str, cmd: Dictionary) -> Result<()> {
    let ty = cmd.get("type").and_then(Value::as_string).unwrap_or("").to_string();
    let mut inner = vec![];
    Value::Dictionary(cmd).to_writer_binary(&mut inner)?;
    let mut params = Dictionary::new();
    params.insert("data".into(), Value::Data(inner));
    let mut body = Dictionary::new();
    body.insert("params".into(), Value::Dictionary(params));
    let r = b.conn.plist_request("POST", "/command", "HTTP/1.1", headers, &body).await?;
    log::debug!("command {ty} -> {} {:?}", r.status, r.plist());
    if !(200..300).contains(&r.status) {
        bail!("the Apple TV rejected {ty} ({})", r.status);
    }
    Ok(())
}

fn uuid() -> String {
    let mut b = [0u8; 16];
    let _ = openssl::rand::rand_bytes(&mut b);
    let h: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// AirPlay status flags from the device's unauthenticated `GET /info`
/// (same value as the mDNS `flags`; 0x80 = "Require Password").
pub async fn status_flags(addr: SocketAddr, iface: Option<&str>) -> Result<u64> {
    let mut c = Conn::open(addr, iface).await?;
    let r = tokio::time::timeout(std::time::Duration::from_secs(3), c.request("GET", "/info", "RTSP/1.0", "", None, &[])).await??;
    let v = plist::Value::from_reader(std::io::Cursor::new(&r.body))?;
    v.as_dictionary()
        .and_then(|d| d.get("statusFlags"))
        .and_then(plist::Value::as_unsigned_integer)
        .ok_or_else(|| anyhow::anyhow!("no statusFlags in /info ({})", r.status))
}

#[cfg(test)]
mod timing_tests {
    #[tokio::test]
    async fn shared_timing_server_answers_ipv4() {
        let Some(port) = super::shared_timing_port().await else {
            eprintln!("skipped: UDP {} is in use (is Airway running?)", super::TIMING_PORT);
            return;
        };
        assert_eq!(super::shared_timing_port().await, Some(port), "one server, shared");
        let c = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut req = [0u8; 32];
        req[0] = 0x80;
        req[1] = 0xd2;
        c.send_to(&req, ("127.0.0.1", port)).await.unwrap();
        let mut buf = [0u8; 64];
        let (n, _) = tokio::time::timeout(std::time::Duration::from_secs(2), c.recv_from(&mut buf)).await.expect("reply").unwrap();
        assert_eq!(n, 32);
        assert_eq!(buf[1], 0xd3, "timing reply");
    }
}
