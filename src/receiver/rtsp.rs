//! RTSP control connection: discovery info, pairing, FairPlay, stream SETUP.

use super::crypto::key16;
use super::fairplay::FairPlay;
use super::pairing::PairVerify;
use super::{
    AUDIO_CTRL_PORT, AUDIO_DATA_PORT, MIRROR_PORT, ReceiverEvent, Shared, TIMING_PORT, audio,
    mirror, mdns, ntp,
};
use anyhow::{Context, Result, bail};
use plist::{Dictionary, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

pub struct Request {
    pub method: String,
    pub path: String,
    pub protocol: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

pub struct Response {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    close: bool,
}

impl Response {
    fn ok() -> Self {
        Self { status: 200, reason: "OK", headers: vec![], body: vec![], close: false }
    }
    fn status(status: u16, reason: &'static str) -> Self {
        Self { status, reason, ..Self::ok() }
    }
    fn body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.headers.push(("Content-Type".into(), content_type.into()));
        self.body = body;
        self
    }
    fn header(mut self, k: &str, v: impl Into<String>) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
    fn plist(self, v: Value) -> Self {
        let mut buf = Vec::new();
        v.to_writer_binary(&mut buf).expect("plist encode");
        self.body("application/x-apple-binary-plist", buf)
    }
}

pub async fn read_request<R: AsyncBufReadExt + Unpin>(r: &mut R) -> Result<Option<Request>> {
    let mut line = String::new();
    // Skip stray blank lines between requests.
    loop {
        line.clear();
        if r.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        if !line.trim().is_empty() {
            break;
        }
    }
    let mut parts = line.trim_end().splitn(3, ' ');
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let protocol = parts.next().unwrap_or("RTSP/1.0").to_string();
    let mut headers = HashMap::new();
    loop {
        line.clear();
        if r.read_line(&mut line).await? == 0 {
            bail!("connection closed inside headers");
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > 4 * 1024 * 1024 {
        bail!("request body too large ({len})");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(Some(Request { method, path, protocol, headers, body }))
}

/// Per-connection session state.
struct Session {
    shared: Arc<Shared>,
    id: u64,
    peer: SocketAddr,
    fairplay: FairPlay,
    pair: PairVerify,
    aes_key: Option<[u8; 16]>,
    aes_iv: [u8; 16],
    volume: watch::Sender<f64>,
    ntp: Option<JoinHandle<()>>,
    mirror: Option<JoinHandle<()>>,
    audio: Option<JoinHandle<()>>,
    streaming: bool,
    kill_rx: Option<oneshot::Receiver<()>>,
    /// Passed the receiver PIN check.
    authenticated: bool,
    /// In-progress "AirPlay code" pairing.
    pin_srp: Option<super::pin_pairing::PinPairing>,
    /// Playing a stream URL from `POST /play` (another Airway mirroring,
    /// or an app handing a video over): the player, to query and control.
    url_player: Option<gstreamer::Element>,
    /// The rate the sender last asked for (`POST /rate`): 1 playing, 0
    /// paused. Reported back rather than the player's state, which also
    /// pauses by itself while its buffer refills.
    url_rate: f64,
    /// What `url_player` plays, to open it again if it fails at the start.
    url_source: Option<UrlSource>,
    /// The user allowed this device ("Allow this device?").
    admitted: bool,
}

impl Session {
    fn stop_mirror(&mut self) {
        if let Some(t) = self.mirror.take() {
            t.abort();
            let _ = self.shared.ui.try_send(super::UiRequest::CloseVideo { owner: Some(self.id) });
        }
    }
    fn stop_audio(&mut self) {
        if let Some(t) = self.audio.take() {
            t.abort();
        }
    }
    fn set_video(&self, playing: bool) {
        let mut v = self.shared.videos.lock().unwrap();
        let ip = self.peer.ip().to_canonical();
        if playing {
            v.insert(ip);
        } else {
            v.remove(&ip);
        }
    }
    fn stop_url(&mut self) {
        self.url_source = None;
        if self.url_player.take().is_some() {
            self.set_video(false);
            let _ = self.shared.ui.try_send(super::UiRequest::CloseVideo { owner: Some(self.id) });
        }
    }
    fn stop_all(&mut self) {
        self.stop_mirror();
        self.stop_url();
        self.stop_audio();
        if let Some(t) = self.ntp.take() {
            t.abort();
        }
    }

    async fn handle(&mut self, req: &Request) -> Response {
        match self.dispatch(req).await {
            Ok(r) => r,
            Err(e) => {
                log::warn!("{} {} failed: {e:#}", req.method, req.path);
                let mut r = Response::status(400, "Bad Request");
                r.close = true;
                r
            }
        }
    }

    async fn dispatch(&mut self, req: &Request) -> Result<Response> {
        let path = req.path.split('?').next().unwrap_or("");
        let path = path.rsplit_once('/').map(|(_, p)| p).unwrap_or(path);
        log::debug!("[{}] {} {}", self.id, req.method, req.path);
        self.retry_failed_stream().await;
        if let Some(n) = req.header("x-apple-client-name") {
            self.remember_name(n);
        }
        Ok(match (req.method.as_str(), path) {
            ("GET", "info") => self.info(req)?,
            ("POST", "pair-setup") => {
                if req.body.len() != 32 {
                    bail!("pair-setup: expected 32 bytes");
                }
                Response::ok().body("application/octet-stream", self.shared.identity.public().to_vec())
            }
            ("POST", "pair-pin-start") => Response::ok(),
            ("POST", "pair-setup-pin") => self.pair_setup_pin(req)?,
            ("POST", "pair-verify") => match req.body.first() {
                Some(1) => {
                    // With a PIN set, only devices that entered it get in;
                    // others are sent to the code prompt (pair-setup-pin).
                    if let Some(pin) = &self.shared.settings.pin {
                        let _ = pin;
                        let client_pk = req.body.get(36..68).unwrap_or(&[]);
                        let known = self.shared.pin_clients.lock().unwrap().as_ref().is_some_and(|r| r.contains(client_pk));
                        if !known && !self.authenticated {
                            log::info!("device at {} needs the receiver PIN", self.peer.ip().to_canonical());
                            return Ok(Response::status(470, "Connection Authorization Required"));
                        }
                        self.authenticated = true;
                    }
                    let out = self.pair.step1(&self.shared.identity, &req.body)?;
                    Response::ok().body("application/octet-stream", out)
                }
                Some(0) => {
                    if let Err(e) = self.pair.step2(&req.body) {
                        log::warn!("pair-verify: {e}");
                        let mut r = Response::status(470, "Connection Authorization Required");
                        r.close = true;
                        return Ok(r);
                    }
                    Response::ok().header("Content-Type", "application/octet-stream")
                }
                _ => bail!("pair-verify: bad step"),
            },
            ("POST", "fp-setup") => {
                let out = self.fairplay.fp_setup(&req.body)?;
                Response::ok().body("application/octet-stream", out)
            }
            ("OPTIONS", _) => Response::ok().header(
                "Public",
                "SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER, POST, GET",
            ),
            ("SETUP", _) => self.setup(req).await?,
            ("GET_PARAMETER", _) => {
                let body = String::from_utf8_lossy(&req.body);
                if body.contains("volume") {
                    let db = linear_to_db(*self.volume.borrow());
                    Response::ok().body("text/parameters", format!("volume: {db:.6}\r\n").into_bytes())
                } else {
                    Response::ok()
                }
            }
            ("SET_PARAMETER", _) => {
                if req.header("content-type") == Some("text/parameters") {
                    let body = String::from_utf8_lossy(&req.body);
                    if let Some(v) = body.trim().strip_prefix("volume:")
                        && let Ok(db) = v.trim().parse::<f64>() {
                        let _ = self.volume.send(db_to_linear(db));
                    }
                }
                Response::ok()
            }
            ("RECORD", _) => {
                let samples = self.shared.settings.latency_ms * 44100 / 1000;
                Response::ok()
                    .header("Audio-Latency", samples.to_string())
                    .header("Audio-Jack-Status", "connected; type=analog")
            }
            ("FLUSH", _) | ("POST", "feedback") | ("POST", "audioMode") | ("POST", "command") => {
                Response::ok()
            }
            ("TEARDOWN", _) => self.teardown(req),
            // The original AirPlay video requests: another Airway sends its
            // screen as a stream URL to play.
            ("POST", "play") => self.play(req).await?,
            ("POST", "stop") => {
                self.stop_url();
                Response::ok()
            }
            ("GET", "playback-info") => self.playback_info(),
            // AirPlay video (an app such as Plex handing its video over).
            // An empty reply: describing ourselves here (the FairPlay video
            // feature bit in particular) makes iOS start a FairPlay v2
            // handshake (`/fp-setup2`) instead of sending `POST /play`.
            ("GET", "server-info") => Response::ok(),
            // The event channel back to the sender: accept the upgrade and
            // keep the connection open (Airway has no events to send).
            ("POST", "reverse") => Response::status(101, "Switching Protocols")
                .header("Upgrade", "PTTH/1.0")
                .header("Connection", "Upgrade"),
            ("POST", "rate") => {
                if let (Some(p), Some(rate)) = (&self.url_player, query(&req.path, "value").and_then(|v| v.parse::<f64>().ok())) {
                    use gstreamer::prelude::*;
                    self.url_rate = rate;
                    let _ = p.set_state(if rate > 0.0 { gstreamer::State::Playing } else { gstreamer::State::Paused });
                }
                Response::ok()
            }
            ("POST", "scrub") => {
                if let (Some(p), Some(pos)) = (&self.url_player, query(&req.path, "position").and_then(|v| v.parse::<f64>().ok())) {
                    seek(p, pos);
                }
                Response::ok()
            }
            ("GET", "scrub") => {
                let (duration, position) = self.url_player.as_ref().map(times).unwrap_or((None, 0.0));
                Response::ok().body("text/parameters", format!("duration: {:.6}\nposition: {position:.6}\n", duration.unwrap_or(0.0)).into_bytes())
            }
            ("PUT", "setProperty") => {
                let mut d = Dictionary::new();
                d.insert("errorCode".into(), Value::Integer(0.into()));
                Response::ok().plist(Value::Dictionary(d))
            }
            ("POST", "getProperty") => {
                let mut d = Dictionary::new();
                d.insert("errorCode".into(), Value::Integer(0.into()));
                d.insert("value".into(), Value::Array(vec![]));
                Response::ok().plist(Value::Dictionary(d))
            }
            ("POST", "action") => {
                let kind = Value::from_reader(std::io::Cursor::new(&req.body))
                    .ok()
                    .and_then(|v| v.as_dictionary()?.get("type")?.as_string().map(str::to_string));
                if kind.as_deref() == Some("playlistRemove") {
                    self.stop_url();
                }
                Response::ok()
            }
            (m, p) => {
                log::debug!("unhandled request {m} {p}");
                Response::ok()
            }
        })
    }

    /// `POST /play`: play the stream URL in the mirror window. With a
    /// receiver PIN set, the sender must answer a Digest challenge with it.
    async fn play(&mut self, req: &Request) -> Result<Response> {
        if let Some(pin) = self.shared.settings.pin.clone()
            && !self.authenticated {
            let nonce = self.shared.nonce.lock().unwrap().clone();
            let ok = match (req.header("authorization"), nonce) {
                (Some(auth), Some(n)) => digest_ok(&req.method, auth, &pin, &n),
                _ => false,
            };
            if !ok {
                if req.header("authorization").is_some() {
                    log::warn!("wrong receiver PIN from {}", self.peer.ip().to_canonical());
                }
                let mut b = [0u8; 16];
                openssl::rand::rand_bytes(&mut b)?;
                let n: String = b.iter().map(|x| format!("{x:02x}")).collect();
                *self.shared.nonce.lock().unwrap() = Some(n.clone());
                return Ok(Response::status(401, "Unauthorized").header("WWW-Authenticate", format!("Digest realm=\"airplay\", nonce=\"{n}\"")));
            }
            self.authenticated = true;
        }
        let Some(url) = play_url(req) else { bail!("play: no Content-Location") };
        let url = plex_passthrough(&url, hevc_decoder());
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            log::warn!("play: refusing non-HTTP URL from {}", self.peer.ip().to_canonical());
            return Ok(Response::status(400, "Bad Request"));
        }
        // Another Airway names itself with X-Apple-Device-Name. An iPhone
        // handing over a video (e.g. from Plex) sends a session id instead,
        // and named itself on its other connections.
        let handover = req.header("x-apple-device-name").is_none() && req.header("x-apple-session-id").is_some();
        let name = req.header("x-apple-device-name").map(str::to_string).unwrap_or_else(|| self.device_name());
        if !self.authenticated && !self.admitted {
            let key = match req.header("x-apple-device-id") {
                Some(id) => format!("airplay:{}", id.to_ascii_lowercase()),
                None => super::access::device_key(self.peer.ip()),
            };
            let detail = format!("a computer at {}", self.peer.ip().to_canonical());
            if !self.shared.access.admit(&key, &name, &detail).await {
                return Ok(Response::status(403, "Forbidden"));
            }
            self.admitted = true;
        }
        self.stop_mirror();
        self.stop_url();
        let source = UrlSource {
            url,
            title: window_title(&name),
            start: play_start(req).filter(|s| *s >= 1.0),
            failed: Default::default(),
            attempts: 0,
        };
        // Before the window changes hands: a mirror stream from this device
        // then knows its window was taken by the video and keeps going.
        self.set_video(true);
        let Some(player) = Self::open_player(self.shared.clone(), self.id, &source).await else {
            self.set_video(false);
            return Ok(Response::status(500, "Internal Server Error"));
        };
        self.url_player = Some(player);
        self.url_source = Some(source);
        self.url_rate = 1.0;
        if !self.streaming {
            let (kill_tx, kill_rx) = oneshot::channel();
            self.shared.claim(self.id, self.peer.ip(), kill_tx);
            self.kill_rx = Some(kill_rx);
            self.streaming = true;
            log::info!("playing {} of {name} ({})", if handover { "a video" } else { "the screen" }, self.peer.ip().to_canonical());
            let what = if handover { format!("Playing a video from {name}") } else { format!("Mirroring from {name}") };
            let _ = self.shared.events.send(ReceiverEvent::ClientConnected { what });
        }
        Ok(Response::ok())
    }

    /// The connecting device's name (from its SETUP or `X-Apple-Client-Name`,
    /// on this or another of its connections), else its address.
    fn device_name(&self) -> String {
        let ip = self.peer.ip().to_canonical();
        self.shared.names.lock().unwrap().get(&ip).cloned().unwrap_or_else(|| ip.to_string())
    }

    fn remember_name(&self, name: &str) {
        let name = name.trim();
        if !name.is_empty() {
            self.shared.names.lock().unwrap().insert(self.peer.ip().to_canonical(), name.to_string());
        }
    }

    /// `GET /playback-info`: where the player is, so the sender's controls
    /// and progress bar follow it. Another Airway only checks the status.
    fn playback_info(&self) -> Response {
        use gstreamer::prelude::*;
        let mut d = Dictionary::new();
        let real = |v: f64| Value::Real(v);
        let Some(p) = &self.url_player else {
            d.insert("readyToPlay".into(), Value::Boolean(false));
            d.insert("rate".into(), real(0.0));
            return Response::ok().plist(Value::Dictionary(d));
        };
        let (duration, position) = times(p);
        let (_, state, _) = p.state(gstreamer::ClockTime::ZERO);
        let playing = self.url_rate > 0.0;
        // Ready once it has prerolled (a duration for a video file, or
        // playing for a live stream).
        let ready = duration.is_some() || state == gstreamer::State::Playing;
        let range = |len: f64| {
            let mut r = Dictionary::new();
            r.insert("start".into(), real(0.0));
            r.insert("duration".into(), real(len));
            Value::Array(vec![Value::Dictionary(r)])
        };
        d.insert("duration".into(), real(duration.unwrap_or(0.0)));
        d.insert("position".into(), real(position));
        d.insert("rate".into(), real(if playing { 1.0 } else { 0.0 }));
        d.insert("readyToPlay".into(), Value::Boolean(ready));
        d.insert("playbackBufferEmpty".into(), Value::Boolean(!ready));
        d.insert("playbackBufferFull".into(), Value::Boolean(ready));
        d.insert("playbackLikelyToKeepUp".into(), Value::Boolean(ready));
        if let Some(len) = duration {
            d.insert("loadedTimeRanges".into(), range(len));
            d.insert("seekableTimeRanges".into(), range(len));
        }
        Response::ok().plist(Value::Dictionary(d))
    }

    /// Opens `source` in the receiver window; returns the player. (Takes
    /// what it needs rather than `&self`, which isn't Sync across `await`.)
    async fn open_player(shared: Arc<Shared>, owner: u64, source: &UrlSource) -> Option<gstreamer::Element> {
        let (tx, rx) = oneshot::channel();
        source.failed.store(false, std::sync::atomic::Ordering::Relaxed);
        let req = super::UiRequest::OpenUrl {
            owner,
            title: source.title.clone(),
            url: source.url.clone(),
            failed: source.failed.clone(),
            reply: tx,
        };
        shared.ui.send(req).await.ok()?;
        let player = rx.await.ok().flatten()?;
        if let Some(at) = source.start {
            seek_when_ready(player.clone(), at);
        }
        Some(player)
    }

    /// The stream failed before showing anything (a Plex server only
    /// starting it when the video is handed over): open it again in a new
    /// player, a few times. Checked on each request, which the sender makes
    /// every second while a video plays (`/playback-info`).
    async fn retry_failed_stream(&mut self) {
        let Some(source) = self.url_source.as_mut() else { return };
        if !source.failed.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if source.attempts >= URL_RETRIES {
            return;
        }
        source.attempts += 1;
        log::info!("opening the stream again ({}/{URL_RETRIES})", source.attempts);
        let source = self.url_source.take().unwrap();
        if let Some(p) = Self::open_player(self.shared.clone(), self.id, &source).await {
            if self.url_rate == 0.0 {
                use gstreamer::prelude::*;
                let _ = p.set_state(gstreamer::State::Paused);
            }
            self.url_player = Some(p);
        }
        self.url_source = Some(source);
    }

    /// "AirPlay code" pairing with the PIN from settings.
    fn pair_setup_pin(&mut self, req: &Request) -> Result<Response> {
        use super::pin_pairing::PinPairing;
        let Some(pin) = self.shared.settings.pin.clone() else {
            return Ok(Response::status(404, "Not Found"));
        };
        let root = Value::from_reader(std::io::Cursor::new(&req.body)).context("pair-setup-pin plist")?;
        let d = root.as_dictionary().context("pair-setup-pin: not a dict")?;
        let fail = |what: &str| {
            log::warn!("receiver PIN pairing failed ({what}) for {}", self.peer.ip().to_canonical());
            Ok(Response::status(470, "Connection Authorization Required"))
        };
        let mut out = Dictionary::new();
        if let (Some(_method), Some(user)) = (d.get("method").and_then(Value::as_string), d.get("user").and_then(Value::as_string)) {
            let (srp, salt, b) = PinPairing::start(user, &pin)?;
            self.pin_srp = Some(srp);
            out.insert("pk".into(), Value::Data(b));
            out.insert("salt".into(), Value::Data(salt));
        } else if let (Some(a), Some(m)) = (d.get("pk").and_then(Value::as_data), d.get("proof").and_then(Value::as_data)) {
            let Some(srp) = self.pin_srp.as_mut() else { return fail("out of order") };
            match srp.verify(a, m) {
                Ok(m2) => {
                    out.insert("proof".into(), Value::Data(m2));
                }
                Err(_) => {
                    self.pin_srp = None;
                    return fail("wrong code");
                }
            }
        } else if let (Some(epk), Some(tag)) = (d.get("epk").and_then(Value::as_data), d.get("authTag").and_then(Value::as_data)) {
            let Some(srp) = self.pin_srp.take() else { return fail("out of order") };
            let ours = self.shared.identity.public();
            match srp.confirm(epk, tag, &ours) {
                Ok((client, sepk, stag)) => {
                    if let Some(r) = self.shared.pin_clients.lock().unwrap().as_mut() {
                        r.add(&client);
                    }
                    self.authenticated = true;
                    log::info!("device at {} entered the receiver PIN", self.peer.ip().to_canonical());
                    out.insert("epk".into(), Value::Data(sepk));
                    out.insert("authTag".into(), Value::Data(stag.to_vec()));
                }
                Err(_) => return fail("key exchange"),
            }
        } else {
            return fail("unexpected request");
        }
        Ok(Response::ok().plist(Value::Dictionary(out)))
    }

    fn info(&self, req: &Request) -> Result<Response> {
        let mut d = Dictionary::new();
        let mut want_airplay = false;
        let mut want_raop = false;
        let is_plist = req
            .header("content-type")
            .is_some_and(|c| c.contains("application/x-apple-binary-plist"));
        if is_plist
            && let Ok(v) = Value::from_reader(std::io::Cursor::new(&req.body))
                && let Some(q) = v.as_dictionary().and_then(|d| d.get("qualifier")).and_then(Value::as_array) {
                for s in q.iter().filter_map(Value::as_string) {
                    want_airplay |= s == "txtAirPlay";
                    want_raop |= s == "txtRAOP";
                }
            }
        if req.header("cseq").is_none() {
            want_airplay = req.path.contains("txtAirPlay");
            want_raop = req.path.contains("txtRAOP");
        }
        if want_airplay {
            d.insert("txtAirPlay".into(), Value::Data(self.shared.txt_airplay.clone()));
        }
        if want_raop {
            d.insert("txtRAOP".into(), Value::Data(self.shared.txt_raop.clone()));
        }
        if req.header("content-type").is_some() {
            return Ok(Response::ok().plist(Value::Dictionary(d)));
        }

        let s = &self.shared.settings;
        let u = |n: u64| Value::Integer(n.into());
        let features = mdns::features();
        d.insert("deviceID".into(), Value::String(self.shared.device_id.clone()));
        d.insert("macAddress".into(), Value::String(self.shared.device_id.clone()));
        d.insert("pk".into(), Value::Data(self.shared.identity.public().to_vec()));
        d.insert("features".into(), u(features));
        d.insert("name".into(), Value::String(s.name.clone()));
        d.insert("pi".into(), Value::String(mdns::PI.into()));
        d.insert("vv".into(), u(2));
        d.insert("statusFlags".into(), u(68));
        d.insert("keepAliveLowPower".into(), Value::Boolean(true));
        d.insert("sourceVersion".into(), Value::String(mdns::SRCVERS.into()));
        d.insert("keepAliveSendStatsAsBody".into(), Value::Boolean(true));
        d.insert("model".into(), Value::String(mdns::MODEL.into()));
        // Lets another Airway tell this receiver from a real Apple TV.
        d.insert("airway".into(), Value::String(crate::VERSION.into()));
        if req.header("cseq").is_none() {
            return Ok(Response::ok().plist(Value::Dictionary(d)));
        }
        d.insert("initialVolume".into(), Value::Real(linear_to_db(*self.volume.borrow())));

        let latency = |t: u64| {
            let mut l = Dictionary::new();
            l.insert("type".into(), u(t));
            l.insert("audioType".into(), Value::String("default".into()));
            l.insert("inputLatencyMicros".into(), u(0));
            l.insert("outputLatencyMicros".into(), Value::Boolean(false));
            Value::Dictionary(l)
        };
        d.insert("audioLatencies".into(), Value::Array(vec![latency(100), latency(101)]));
        let format = |t: u64| {
            let mut f = Dictionary::new();
            f.insert("type".into(), u(t));
            f.insert("audioInputFormats".into(), u(0x3fffffc));
            f.insert("audioOutputFormats".into(), u(0x3fffffc));
            Value::Dictionary(f)
        };
        d.insert("audioFormats".into(), Value::Array(vec![format(100), format(101)]));

        let mut disp = Dictionary::new();
        disp.insert("uuid".into(), Value::String("e0ff8a27-6738-3d56-8a16-cc53aacee925".into()));
        disp.insert("widthPhysical".into(), u(0));
        disp.insert("heightPhysical".into(), u(0));
        disp.insert("width".into(), u(s.width as u64));
        disp.insert("height".into(), u(s.height as u64));
        disp.insert("widthPixels".into(), u(s.width as u64));
        disp.insert("heightPixels".into(), u(s.height as u64));
        disp.insert("rotation".into(), Value::Boolean(false));
        disp.insert("refreshRate".into(), Value::Real(1.0 / s.max_fps.max(1) as f64));
        disp.insert("maxFPS".into(), u(s.max_fps as u64));
        disp.insert("overscanned".into(), Value::Boolean(false));
        disp.insert("features".into(), u(14));
        d.insert("displays".into(), Value::Array(vec![Value::Dictionary(disp)]));
        Ok(Response::ok().plist(Value::Dictionary(d)))
    }

    async fn setup(&mut self, req: &Request) -> Result<Response> {
        let root = Value::from_reader(std::io::Cursor::new(&req.body)).context("SETUP plist")?;
        let root = root.as_dictionary().context("SETUP plist is not a dict")?;
        let mut res = Dictionary::new();

        if let (Some(ekey), Some(eiv)) = (
            root.get("ekey").and_then(Value::as_data),
            root.get("eiv").and_then(Value::as_data),
        ) {
            // Receiver PIN: RFC 2617 digest challenge on the first SETUP.
            if let Some(pin) = self.shared.settings.pin.clone()
                && !self.authenticated {
                let nonce = self.shared.nonce.lock().unwrap().clone();
                let ok = match (req.header("authorization"), nonce) {
                    (Some(auth), Some(n)) => digest_ok(&req.method, auth, &pin, &n),
                    _ => false,
                };
                if !ok {
                    if req.header("authorization").is_some() {
                        log::warn!("wrong receiver PIN from {}", self.peer.ip().to_canonical());
                    }
                    let mut b = [0u8; 16];
                    openssl::rand::rand_bytes(&mut b)?;
                    let n: String = b.iter().map(|x| format!("{x:02x}")).collect();
                    *self.shared.nonce.lock().unwrap() = Some(n.clone());
                    return Ok(Response::status(401, "Unauthorized")
                        .header("WWW-Authenticate", format!("Digest realm=\"raop\", nonce=\"{n}\"")));
                }
                self.authenticated = true;
                *self.shared.nonce.lock().unwrap() = None;
            }
            // SETUP 1: session keys + timing.
            let name = root.get("name").and_then(Value::as_string).unwrap_or("iPad").to_string();
            let model = root.get("model").and_then(Value::as_string).unwrap_or("?");
            log::info!("client \"{name}\" ({model}) at {}", self.peer.ip().to_canonical());
            if root.contains_key("name") {
                self.remember_name(&name);
            }
            // Devices that didn't enter the receiver PIN need the user's OK
            // the first time.
            if !self.authenticated && !self.admitted {
                let key = root
                    .get("deviceID")
                    .and_then(Value::as_string)
                    .map(|d| format!("airplay:{}", d.to_ascii_lowercase()))
                    .unwrap_or_else(|| super::access::device_key(self.peer.ip()));
                let detail = format!("{model} at {}", self.peer.ip().to_canonical());
                if !self.shared.access.admit(&key, &name, &detail).await {
                    return Ok(Response::status(403, "Forbidden"));
                }
                self.admitted = true;
            }
            if eiv.len() != 16 {
                bail!("eiv must be 16 bytes");
            }
            self.aes_iv.copy_from_slice(eiv);
            let mut key = self.fairplay.decrypt_key(ekey)?;
            if let Some(secret) = self.pair.secret() {
                key = key16(&[&key, &secret]);
            }
            self.aes_key = Some(key);

            let timing_rport = root.get("timingPort").and_then(Value::as_unsigned_integer).unwrap_or(0);
            if !self.streaming {
                let (kill_tx, kill_rx) = oneshot::channel();
                self.shared.claim(self.id, self.peer.ip(), kill_tx);
                self.kill_rx = Some(kill_rx);
                self.streaming = true;
                let _ = self.shared.events.send(ReceiverEvent::ClientConnected { what: format!("Mirroring from {name}") });
            }
            if let Some(t) = self.ntp.take() {
                t.abort();
            }
            if timing_rport != 0 {
                let dst = SocketAddr::new(self.peer.ip(), timing_rport as u16);
                self.ntp = Some(tokio::spawn(ntp::run(self.shared.timing.clone(), dst)));
            }
            res.insert("timingPort".into(), Value::Integer((TIMING_PORT as u64).into()));
            res.insert("eventPort".into(), Value::Integer(0u64.into()));
        }

        if let Some(streams) = root.get("streams").and_then(Value::as_array) {
            let key = self.aes_key.context("stream SETUP before key exchange")?;
            let mut out = Vec::new();
            for st in streams.iter().filter_map(Value::as_dictionary) {
                let ty = st.get("type").and_then(Value::as_unsigned_integer).unwrap_or(0);
                let mut r = Dictionary::new();
                match ty {
                    110 => {
                        let scid = st
                            .get("streamConnectionID")
                            .and_then(|v| v.as_unsigned_integer().or(v.as_signed_integer().map(|i| i as u64)))
                            .context("streamConnectionID")?;
                        self.stop_mirror();
                        // Named after the device mirroring, so it's obvious what's playing.
                        let title = window_title(&self.device_name());
                        self.mirror = Some(tokio::spawn(mirror::run(self.shared.clone(), self.id, key, scid, title)));
                        r.insert("type".into(), Value::Integer(110u64.into()));
                        r.insert("dataPort".into(), Value::Integer((MIRROR_PORT as u64).into()));
                    }
                    96 => {
                        let ct = st.get("ct").and_then(Value::as_unsigned_integer).unwrap_or(8) as u8;
                        let spf = st.get("spf").and_then(Value::as_unsigned_integer).unwrap_or(0);
                        log::info!("audio stream: ct={ct} spf={spf}");
                        self.stop_audio();
                        self.audio = Some(tokio::spawn(audio::run(
                            self.shared.clone(),
                            key,
                            self.aes_iv,
                            ct,
                            self.volume.subscribe(),
                        )));
                        r.insert("type".into(), Value::Integer(96u64.into()));
                        r.insert("dataPort".into(), Value::Integer((AUDIO_DATA_PORT as u64).into()));
                        r.insert("controlPort".into(), Value::Integer((AUDIO_CTRL_PORT as u64).into()));
                    }
                    other => {
                        log::warn!("SETUP for unsupported stream type {other}");
                        continue;
                    }
                }
                out.push(Value::Dictionary(r));
            }
            res.insert("streams".into(), Value::Array(out));
        }
        Ok(Response::ok().plist(Value::Dictionary(res)))
    }

    fn teardown(&mut self, req: &Request) -> Response {
        let mut types = vec![];
        if let Ok(v) = Value::from_reader(std::io::Cursor::new(&req.body))
            && let Some(streams) = v.as_dictionary().and_then(|d| d.get("streams")).and_then(Value::as_array) {
            types = streams
                .iter()
                .filter_map(|s| s.as_dictionary()?.get("type")?.as_unsigned_integer())
                .collect();
        }
        if types.is_empty() {
            self.stop_all();
        } else {
            if types.contains(&110) {
                self.stop_mirror();
            }
            if types.contains(&96) {
                self.stop_audio();
            }
        }
        Response::ok().header("Connection", "close")
    }
}

/// The stream URL of a `POST /play`: text parameters ("Content-Location:
/// URL") or a binary plist with a Content-Location key.
fn play_url(req: &Request) -> Option<String> {
    if let Ok(v) = Value::from_reader(std::io::Cursor::new(&req.body))
        && let Some(u) = v.as_dictionary().and_then(|d| d.get("Content-Location")).and_then(Value::as_string) {
        return Some(u.to_string());
    }
    String::from_utf8_lossy(&req.body)
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("Content-Location")).map(|(_, v)| v.trim().to_string()))
}

/// A stream URL being played (`POST /play`), kept to open it again.
struct UrlSource {
    url: String,
    title: String,
    /// Where to start, in seconds.
    start: Option<f64>,
    /// Set by the window when the stream fails before its first frame.
    failed: Arc<std::sync::atomic::AtomicBool>,
    attempts: u32,
}

/// How many times a stream that fails before its first frame is reopened.
const URL_RETRIES: u32 = 3;

/// The receiver window's title: the device playing there.
fn window_title(device: &str) -> String {
    format!("{device} (AirPlay)")
}

/// Whether this computer can decode HEVC (H.265) video.
fn hevc_decoder() -> bool {
    ["vah265dec", "vaapih265dec", "nvh265dec", "avdec_h265"].iter().any(|n| gstreamer::ElementFactory::find(n).is_some())
}

/// Lets a Plex server pass a video through instead of converting it.
///
/// The Plex app tells its server that an AirPlay receiver only takes H.264
/// and AAC, with direct streaming off, so a 4K HDR HEVC film is decoded and
/// re-encoded live; the server can fall behind (seen at a third of real
/// time), and the picture keeps stopping to buffer. Airway decodes HEVC, so
/// it adds HEVC to the request and allows direct streaming: the server then
/// copies the video and only converts the audio. The quality the user chose
/// in the app still applies (a lower one still needs converting).
fn plex_passthrough(url: &str, hevc: bool) -> String {
    let Some((base, query)) = url.split_once('?') else { return url.to_string() };
    if !base.ends_with("/video/:/transcode/universal/start.m3u8") {
        return url.to_string();
    }
    let parts: Vec<String> = query
        .split('&')
        .map(|kv| match kv.split_once('=') {
            Some(("directStream", _)) => "directStream=1".to_string(),
            Some(("directStreamAudio", _)) => "directStreamAudio=1".to_string(),
            Some(("X-Plex-Client-Profile-Extra", v)) if hevc && !v.contains("hevc") => {
                // add-transcode-target(...videoCodec=h264&...), URL-encoded.
                format!("X-Plex-Client-Profile-Extra={}", v.replacen("videoCodec%3Dh264%26", "videoCodec%3Dh264%2Chevc%26", 1))
            }
            _ => kv.to_string(),
        })
        .collect();
    let out = format!("{base}?{}", parts.join("&"));
    if out != url {
        log::info!("Plex: asking the server to pass the video through instead of converting it");
    }
    out
}

/// A query parameter (`/rate?value=1.000000`).
fn query(path: &str, key: &str) -> Option<String> {
    path.split_once('?')?.1.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| v.to_string())
    })
}

/// Where a `POST /play` asks to start, in seconds: `Start-Position-Seconds`,
/// or `Start-Position` (iOS sends seconds there; very old senders sent a
/// fraction, which then rounds down to the beginning).
fn play_start(req: &Request) -> Option<f64> {
    if let Ok(v) = Value::from_reader(std::io::Cursor::new(&req.body))
        && let Some(d) = v.as_dictionary() {
        return ["Start-Position-Seconds", "Start-Position"]
            .iter()
            .find_map(|k| d.get(k).and_then(|v| v.as_real().or(v.as_signed_integer().map(|i| i as f64))));
    }
    String::from_utf8_lossy(&req.body).lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        matches!(k.trim(), "Start-Position" | "Start-Position-Seconds").then(|| v.trim().parse().ok())?
    })
}

/// The player's duration (None until known, or for a live stream) and
/// position, in seconds.
fn times(p: &gstreamer::Element) -> (Option<f64>, f64) {
    use gstreamer::prelude::*;
    let secs = |t: gstreamer::ClockTime| t.nseconds() as f64 / 1e9;
    let duration = p.query_duration::<gstreamer::ClockTime>().map(secs).filter(|d| *d > 0.0);
    let position = p.query_position::<gstreamer::ClockTime>().map(secs).unwrap_or(0.0);
    (duration, position)
}

fn seek(p: &gstreamer::Element, secs: f64) {
    use gstreamer::prelude::*;
    let t = gstreamer::ClockTime::from_nseconds((secs.max(0.0) * 1e9) as u64);
    if let Err(e) = p.seek_simple(gstreamer::SeekFlags::FLUSH | gstreamer::SeekFlags::KEY_UNIT, t) {
        log::debug!("seek to {secs:.1}s failed: {e}");
    }
}

/// Seeks to `secs` once the player knows the duration (it can't seek
/// before it has prerolled).
fn seek_when_ready(p: gstreamer::Element, secs: f64) {
    tokio::spawn(async move {
        for _ in 0..150 {
            if times(&p).0.is_some() {
                seek(&p, secs);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
}

/// RFC 2617 digest check (with or without qop), as AirPlay senders do it.
pub fn digest_ok(method: &str, auth: &str, password: &str, nonce: &str) -> bool {
    use openssl::hash::{MessageDigest, hash};
    let md5 = |s: String| -> String {
        hash(MessageDigest::md5(), s.as_bytes()).map(|d| d.iter().map(|b| format!("{b:02x}")).collect()).unwrap_or_default()
    };
    let param = |k: &str| -> Option<String> {
        let i = auth.find(&format!("{k}="))? + k.len() + 1;
        let rest = &auth[i..];
        Some(if let Some(r) = rest.strip_prefix('"') {
            r.split('"').next()?.to_string()
        } else {
            rest.split(|c: char| c == ',' || c.is_whitespace()).next()?.to_string()
        })
    };
    let (Some(user), Some(realm), Some(n), Some(uri), Some(resp)) =
        (param("username"), param("realm"), param("nonce"), param("uri"), param("response"))
    else {
        return false;
    };
    if n != nonce {
        return false;
    }
    let ha1 = md5(format!("{user}:{realm}:{password}"));
    let ha2 = md5(format!("{method}:{uri}"));
    let expect = match (param("qop"), param("nc"), param("cnonce")) {
        (Some(qop), Some(nc), Some(cnonce)) => md5(format!("{ha1}:{n}:{nc}:{cnonce}:{qop}:{ha2}")),
        _ => md5(format!("{ha1}:{n}:{ha2}")),
    };
    expect.eq_ignore_ascii_case(&resp)
}

pub fn db_to_linear(db: f64) -> f64 {
    if db <= -144.0 { 0.0 } else { 10f64.powf(db.clamp(-144.0, 0.0) / 20.0) }
}

pub fn linear_to_db(v: f64) -> f64 {
    if v <= 0.0 { -144.0 } else { (20.0 * v.log10()).clamp(-144.0, 0.0) }
}

async fn write_response(w: &mut (impl AsyncWriteExt + Unpin), req: &Request, mut resp: Response) -> Result<bool> {
    let protocol = if req.protocol.starts_with("HTTP") { req.protocol.as_str() } else { "RTSP/1.0" };
    let mut head = format!("{protocol} {} {}\r\n", resp.status, resp.reason);
    if let Some(cseq) = req.header("cseq") {
        resp.headers.push(("CSeq".into(), cseq.into()));
        if req.method != "RECORD" {
            resp.headers.push(("Audio-Jack-Status".into(), "connected; type=digital".into()));
        }
    }
    resp.headers.push(("Server".into(), format!("AirTunes/{}", mdns::SRCVERS)));
    resp.headers.push(("Content-Length".into(), resp.body.len().to_string()));
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes()).await?;
    w.write_all(&resp.body).await?;
    w.flush().await?;
    Ok(resp.close)
}

pub async fn serve(shared: Arc<Shared>, sock: TcpStream, peer: SocketAddr, id: u64) {
    let (rd, mut wr) = sock.into_split();
    let mut rd = BufReader::new(rd);
    let mut shutdown = shared.shutdown.subscribe();
    let mut s = Session {
        shared: shared.clone(),
        id,
        peer,
        fairplay: FairPlay::new(),
        pair: PairVerify::default(),
        aes_key: None,
        aes_iv: [0; 16],
        volume: watch::channel(1.0).0,
        ntp: None,
        mirror: None,
        audio: None,
        streaming: false,
        kill_rx: None,
        authenticated: false,
        pin_srp: None,
        url_player: None,
        url_rate: 1.0,
        url_source: None,
        admitted: false,
    };
    loop {
        let kill = async {
            match s.kill_rx.as_mut() {
                Some(rx) => {
                    let _ = rx.await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let req = tokio::select! {
            r = read_request(&mut rd) => r,
            _ = kill => { log::info!("[{id}] session ended by receiver"); break; }
            _ = shutdown.changed() => break,
        };
        let req = match req {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(e) => {
                log::debug!("[{id}] read error: {e}");
                break;
            }
        };
        let resp = s.handle(&req).await;
        match write_response(&mut wr, &req, resp).await {
            Ok(false) => {}
            _ => break,
        }
    }
    s.stop_all();
    if s.streaming {
        log::info!("client disconnected");
        // Not when another client took over: the window shows that one now.
        if shared.release(id) || shared.floor.is_free() {
            let _ = shared.events.send(ReceiverEvent::ClientDisconnected);
        }
    }
}

#[cfg(test)]
mod tests {
    fn req(ct: &str, body: Vec<u8>) -> super::Request {
        let mut headers = std::collections::HashMap::new();
        headers.insert("content-type".to_string(), ct.to_string());
        super::Request { method: "POST".into(), path: "/play".into(), protocol: "HTTP/1.1".into(), headers, body }
    }

    #[test]
    fn plex_passthrough_rewrites_only_plex_transcodes() {
        let plex = "https://1-2-3-4.x.plex.direct:32400/video/:/transcode/universal/start.m3u8?X-Plex-Token=T&directPlay=0&directStream=0&directStreamAudio=0&protocol=hls&X-Plex-Client-Profile-Extra=add-transcode-target(type%3DvideoProfile%26context%3Dall%26protocol%3Dhls%26container%3Dmpegts%26videoCodec%3Dh264%26audioCodec%3Daac)&videoResolution=";
        let out = super::plex_passthrough(plex, true);
        assert!(out.contains("&directPlay=0&directStream=1&directStreamAudio=1&"));
        assert!(out.contains("videoCodec%3Dh264%2Chevc%26audioCodec"));
        assert!(out.contains("X-Plex-Token=T&") && out.ends_with("&videoResolution="));
        // Without an HEVC decoder only direct streaming is allowed.
        let out = super::plex_passthrough(plex, false);
        assert!(out.contains("directStream=1") && out.contains("videoCodec%3Dh264%26audioCodec"));
        // Already allowing HEVC: left alone apart from direct streaming.
        let has = plex.replace("videoCodec%3Dh264%26", "videoCodec%3Dh264%2Chevc%2Cav1%26");
        assert_eq!(super::plex_passthrough(&has, true).matches("hevc").count(), 1);
        // Anything else is untouched (another Airway's stream, a plain file).
        for u in ["http://192.168.0.5:8091/abc/live.m3u8", "https://example.test/video/:/transcode/universal/start.m3u8x?directStream=0", "https://example.test/v.mp4"] {
            assert_eq!(super::plex_passthrough(u, true), u);
        }
    }

    /// iOS sends seconds in Start-Position (Plex: where the phone was when
    /// it handed over); plist senders may use Start-Position-Seconds.
    #[test]
    fn play_start_position() {
        let r = req("text/parameters", b"Content-Location: https://x/v.m3u8\r\nStart-Position: 42.5\r\n".to_vec());
        assert_eq!(super::play_start(&r), Some(42.5));
        let mut d = plist::Dictionary::new();
        d.insert("Content-Location".into(), plist::Value::String("https://x/v.m3u8".into()));
        d.insert("Start-Position-Seconds".into(), plist::Value::Real(4703.1));
        let mut buf = Vec::new();
        plist::Value::Dictionary(d).to_writer_binary(&mut buf).unwrap();
        assert_eq!(super::play_start(&req("application/x-apple-binary-plist", buf)), Some(4703.1));
        let r = req("text/parameters", b"Content-Location: https://x/v.m3u8\r\n".to_vec());
        assert_eq!(super::play_start(&r), None);
    }

    #[test]
    fn query_params() {
        assert_eq!(super::query("/rate?value=1.000000", "value").as_deref(), Some("1.000000"));
        assert_eq!(super::query("/scrub?position=12.5&x=1", "position").as_deref(), Some("12.5"));
        assert_eq!(super::query("/rate", "value"), None);
    }

    #[test]
    fn play_url_text_and_plist() {
        let r = req("text/parameters", b"Content-Location: http://192.168.0.5:8091/abc/live.m3u8\r\nStart-Position: 0.000000\r\n".to_vec());
        assert_eq!(super::play_url(&r).as_deref(), Some("http://192.168.0.5:8091/abc/live.m3u8"));
        let mut d = plist::Dictionary::new();
        d.insert("Content-Location".into(), plist::Value::String("https://example.test/v.m3u8".into()));
        let mut body = vec![];
        plist::Value::Dictionary(d).to_writer_binary(&mut body).unwrap();
        assert_eq!(super::play_url(&req("application/x-apple-binary-plist", body)).as_deref(), Some("https://example.test/v.m3u8"));
        assert_eq!(super::play_url(&req("text/parameters", b"Start-Position: 0\r\n".to_vec())), None);
    }

    #[tokio::test]
    async fn reads_requests_with_bodies_and_keepalive() {
        let raw = b"\r\nGET /info RTSP/1.0\r\nCSeq: 1\r\nX-Apple-Device-Name: iPad\r\n\r\n\
                    POST /fp-setup RTSP/1.0\r\nCSeq: 2\r\nContent-Length: 4\r\n\r\nabcd";
        let mut r = tokio::io::BufReader::new(&raw[..]);
        let a = super::read_request(&mut r).await.unwrap().unwrap();
        assert_eq!((a.method.as_str(), a.path.as_str(), a.protocol.as_str()), ("GET", "/info", "RTSP/1.0"));
        // Header names are case-insensitive.
        assert_eq!(a.header("x-apple-device-name"), Some("iPad"));
        assert_eq!(a.header("CSEQ"), Some("1"));
        let b = super::read_request(&mut r).await.unwrap().unwrap();
        assert_eq!(b.body, b"abcd");
        assert!(super::read_request(&mut r).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn refuses_huge_bodies() {
        let raw = b"POST /x RTSP/1.0\r\nContent-Length: 999999999\r\n\r\n";
        assert!(super::read_request(&mut tokio::io::BufReader::new(&raw[..])).await.is_err());
    }

    #[test]
    fn volume_conversions() {
        assert_eq!(super::db_to_linear(-144.0), 0.0);
        assert_eq!(super::db_to_linear(0.0), 1.0);
        assert!((super::db_to_linear(super::linear_to_db(0.25)) - 0.25).abs() < 1e-9);
        assert_eq!(super::linear_to_db(0.0), -144.0);
    }

    #[test]
    fn digest_rfc2617_example() {
        // RFC 2617 section 3.5 example
        let auth = "Digest username=\"Mufasa\", realm=\"testrealm@host.com\", nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", \
                    uri=\"/dir/index.html\", qop=auth, nc=00000001, cnonce=\"0a4f113b\", \
                    response=\"6629fae49393a05397450978507c4ef1\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"";
        assert!(super::digest_ok("GET", auth, "Circle Of Life", "dcd98b7102dd2f0e8b11d0f600bfb0c093"));
        assert!(!super::digest_ok("GET", auth, "wrong", "dcd98b7102dd2f0e8b11d0f600bfb0c093"));
        assert!(!super::digest_ok("GET", auth, "Circle Of Life", "othernonce"));
    }
}
