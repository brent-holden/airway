//! A fake iPhone/iPad for end-to-end tests of Airway's receiver: pairing
//! (with the receiver PIN if asked), FairPlay, SETUP, screen mirroring (H.264
//! video and AAC audio, encrypted like iOS does), and handing a video over
//! the way the Plex app does (`POST /play` and the requests around it).
//! Shared by `fake_ipad` and `ios_scenarios` (`#[path] mod`).
//!
//! The FairPlay *sender* side isn't available outside Apple, so the client
//! computes the expected session key with the same FairPlay code (from the
//! same handshake messages). Everything else is independent client code.
#![allow(dead_code)]

use airway::receiver::crypto::{AesCtr, key16};
use airway::receiver::fairplay::FairPlay;
use airway::receiver::mirror::stream_cipher;
use anyhow::{Context, Result, bail, ensure};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use openssl::derive::Deriver;
use openssl::pkey::{Id, PKey};
use openssl::sign::{Signer, Verifier};
use openssl::symm::{Cipher, Crypter, Mode};
use plist::{Dictionary, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// An RTSP/HTTP connection to the receiver.
pub struct Rtsp {
    r: BufReader<TcpStream>,
    w: TcpStream,
    cseq: u32,
    /// Extra header lines sent with every request.
    pub extra: Option<String>,
    last_auth: Option<String>,
    /// Print each request.
    pub verbose: bool,
}

impl Rtsp {
    pub fn connect(host: &str) -> Result<Self> {
        let sock = TcpStream::connect((host, 7000)).with_context(|| format!("connect to receiver {host}:7000"))?;
        sock.set_read_timeout(Some(Duration::from_secs(20)))?;
        Ok(Self { r: BufReader::new(sock.try_clone()?), w: sock, cseq: 0, extra: None, last_auth: None, verbose: true })
    }

    pub fn req(&mut self, method: &str, path: &str, ctype: Option<&str>, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        self.cseq += 1;
        let mut h = format!(
            "{method} {path} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: AirPlay/1015.8.1\r\nContent-Length: {}\r\n",
            self.cseq,
            body.len()
        );
        if let Some(c) = ctype {
            h.push_str(&format!("Content-Type: {c}\r\n"));
        }
        if let Some(x) = &self.extra {
            h.push_str(x);
        }
        h.push_str("\r\n");
        self.w.write_all(h.as_bytes())?;
        self.w.write_all(body)?;
        let mut line = String::new();
        if self.r.read_line(&mut line)? == 0 {
            bail!("the receiver closed the connection ({method} {path})");
        }
        let status: u16 = line.split_whitespace().nth(1).context("status")?.parse()?;
        let mut len = 0usize;
        loop {
            line.clear();
            self.r.read_line(&mut line)?;
            if line.trim().is_empty() {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse()?;
            }
            if line.to_ascii_lowercase().starts_with("www-authenticate:") {
                self.last_auth = Some(line["www-authenticate:".len()..].trim().to_string());
            }
        }
        let mut b = vec![0u8; len];
        self.r.read_exact(&mut b)?;
        if self.verbose {
            println!("  {method} {path} -> {status} ({len} bytes)");
        }
        Ok((status, b))
    }

    pub fn plist_req(&mut self, method: &str, path: &str, d: Dictionary) -> Result<(u16, Vec<u8>)> {
        self.req(method, path, Some("application/x-apple-binary-plist"), &bplist(d))
    }
}

pub fn bplist(d: Dictionary) -> Vec<u8> {
    let mut v = Vec::new();
    Value::Dictionary(d).to_writer_binary(&mut v).unwrap();
    v
}

pub fn plist_dict(b: &[u8]) -> Result<Dictionary> {
    Value::from_reader(std::io::Cursor::new(b))?.into_dictionary().context("not a plist dictionary")
}

/// The 128-byte header of a mirror stream packet.
pub fn header(ty: u8, size: usize, ts: u64) -> [u8; 128] {
    let mut h = [0u8; 128];
    h[0..4].copy_from_slice(&(size as u32).to_le_bytes());
    h[4] = ty;
    h[8..16].copy_from_slice(&ts.to_le_bytes());
    h
}

/// Who the fake device is.
#[derive(Clone)]
pub struct Spec {
    pub name: String,
    pub model: String,
    pub device_id: String,
    /// Screen mirroring (`isScreenMirroringSession`), or an AirPlay session
    /// for an app's video (Plex's AirPlay button).
    pub mirroring: bool,
    pub pin: Option<String>,
    /// Address of the receiver (127.0.0.1, or ::1 to act as another device).
    pub host: String,
}

impl Spec {
    pub fn ipad() -> Self {
        Self {
            name: "Fake iPad".into(),
            model: "iPad13,2".into(),
            device_id: "AA:BB:CC:DD:EE:FF".into(),
            mirroring: true,
            pin: std::env::var("AIRWAY_SCENARIOS_PIN").ok(),
            host: "127.0.0.1".into(),
        }
    }
    pub fn iphone() -> Self {
        Self {
            name: "Fake iPhone".into(),
            model: "iPhone18,1".into(),
            device_id: "AA:BB:CC:DD:EE:01".into(),
            mirroring: false,
            pin: std::env::var("AIRWAY_SCENARIOS_PIN").ok(),
            host: "127.0.0.1".into(),
        }
    }
}

/// A paired, set-up session (its RTSP connection stays open).
pub struct Device {
    pub c: Rtsp,
    pub key: [u8; 16],
    pub eiv: [u8; 16],
    pub timing: UdpSocket,
    pub spec: Spec,
    ed: PKey<openssl::pkey::Private>,
    server_pk: Vec<u8>,
}

impl Device {
    /// Discovery, pairing (PIN pairing if the receiver asks), FairPlay and
    /// the first SETUP; for a non-mirroring session also RECORD, like iOS.
    pub fn connect(spec: &Spec) -> Result<Self> {
        let mut c = Rtsp::connect(&spec.host)?;
        let (s, info) = c.req("GET", "/info", None, &[])?;
        ensure!(s == 200, "GET /info: {s}");
        let info = plist_dict(&info)?;
        let server_pk = info.get("pk").and_then(Value::as_data).context("pk")?.to_vec();

        // A stable identity per device name, so the receiver can remember it.
        let id_path = std::env::temp_dir().join(format!("airway-fake-{}.pem", spec.device_id.replace(':', "")));
        let ed = match std::fs::read(&id_path).ok().and_then(|p| PKey::private_key_from_pem(&p).ok()) {
            Some(k) if std::env::var("FAKE_IPAD_NEW_ID").is_err() => k,
            _ => {
                let k = PKey::generate_ed25519()?;
                std::fs::write(&id_path, k.private_key_to_pem_pkcs8()?)?;
                k
            }
        };
        let (s, spk) = c.req("POST", "/pair-setup", Some("application/octet-stream"), &ed.raw_public_key()?)?;
        ensure!(s == 200 && spk == server_pk, "pair-setup ({s}) or its key didn't match /info");
        let secret = pair_verify(&mut c, &ed, &server_pk, spec.pin.as_deref())?;

        // FairPlay, and the session key the receiver will derive.
        let mut fp1 = [0u8; 16];
        fp1[..4].copy_from_slice(b"FPLY");
        fp1[4] = 3;
        fp1[5] = 1;
        fp1[6] = 1;
        fp1[14] = 2;
        let (s, r1) = c.req("POST", "/fp-setup", Some("application/octet-stream"), &fp1)?;
        ensure!((s, r1.len()) == (200, 142), "fp-setup 1");
        let mut fp2 = [0u8; 164];
        openssl::rand::rand_bytes(&mut fp2)?;
        fp2[..4].copy_from_slice(b"FPLY");
        fp2[4] = 3;
        fp2[12] = 2;
        let (s, r2) = c.req("POST", "/fp-setup", Some("application/octet-stream"), &fp2)?;
        ensure!((s, r2.len()) == (200, 32), "fp-setup 2");
        let mut ekey = [0u8; 72];
        openssl::rand::rand_bytes(&mut ekey)?;
        let mut eiv = [0u8; 16];
        openssl::rand::rand_bytes(&mut eiv)?;
        let mut local_fp = FairPlay::new();
        local_fp.fp_setup(&fp1)?;
        local_fp.fp_setup(&fp2)?;
        let key = key16(&[&local_fp.decrypt_key(&ekey)?, &secret]);

        // SETUP 1, as iOS 27 sends it.
        let timing = UdpSocket::bind(if spec.host.contains(':') { "[::]:0" } else { "0.0.0.0:0" })?;
        timing.set_nonblocking(true)?;
        let mut d = Dictionary::new();
        d.insert("ekey".into(), Value::Data(ekey.to_vec()));
        d.insert("eiv".into(), Value::Data(eiv.to_vec()));
        d.insert("timingProtocol".into(), Value::String("NTP".into()));
        d.insert("timingPort".into(), Value::Integer((timing.local_addr()?.port() as u64).into()));
        d.insert("name".into(), Value::String(spec.name.clone()));
        d.insert("model".into(), Value::String(spec.model.clone()));
        d.insert("deviceID".into(), Value::String(spec.device_id.clone()));
        d.insert("osVersion".into(), Value::String("27.3".into()));
        d.insert("sourceVersion".into(), Value::String("1015.8.1".into()));
        d.insert("isScreenMirroringSession".into(), Value::Boolean(spec.mirroring));
        let body = bplist(d);
        let (mut s, _) = c.req("SETUP", "rtsp://x/1", Some("application/x-apple-binary-plist"), &body)?;
        if s == 401 {
            let Some(pin) = &spec.pin else { bail!("the receiver requires a PIN") };
            let ch = c.last_auth.clone().context("401 without WWW-Authenticate")?;
            let auth = airway::raop_probe::authorization(&ch, "SETUP", "rtsp://x/1", pin).context("bad challenge")?;
            c.extra = Some(format!("Authorization: {auth}\r\n"));
            s = c.req("SETUP", "rtsp://x/1", Some("application/x-apple-binary-plist"), &body)?.0;
            c.extra = None;
        }
        ensure!(s == 200, "SETUP: {s}");
        let (s, _) = c.req("GET", "/info", None, &[])?;
        ensure!(s == 200, "GET /info after SETUP: {s}");
        if !spec.mirroring {
            c.req("RECORD", "rtsp://x/1", None, &[])?;
        }
        Ok(Self { c, key, eiv, timing, spec: spec.clone(), ed, server_pk })
    }

    /// Another connection from this device, pair-verified like iOS does
    /// for each one (with a receiver PIN, that's what lets it in).
    pub fn connection(&self) -> Result<Rtsp> {
        let mut c = Rtsp::connect(&self.spec.host)?;
        c.verbose = self.c.verbose;
        pair_verify(&mut c, &self.ed, &self.server_pk, self.spec.pin.as_deref())?;
        Ok(c)
    }

    /// Answers the receiver's timing requests; returns how many.
    pub fn answer_timing(&self) -> u32 {
        let (mut n, mut tb) = (0, [0u8; 64]);
        while let Ok((len, from)) = self.timing.recv_from(&mut tb) {
            if len == 32 && tb[1] == 0xd2 {
                n += 1;
                let mut reply = tb;
                reply[1] = 0xd3;
                let _ = self.timing.send_to(&reply[..32], from);
            }
        }
        n
    }

    /// SETUP of the screen (110) and audio (96) streams, RECORD, and the
    /// mirror stream's TCP connection.
    pub fn start_mirroring(&mut self) -> Result<Mirror> {
        let scid: u64 = 0xDEADBEEF12345678;
        let mut v = Dictionary::new();
        v.insert("type".into(), Value::Integer(110u64.into()));
        v.insert("streamConnectionID".into(), Value::Integer(scid.into()));
        let mut a = Dictionary::new();
        a.insert("type".into(), Value::Integer(96u64.into()));
        a.insert("ct".into(), Value::Integer(4u64.into()));
        a.insert("spf".into(), Value::Integer(1024u64.into()));
        a.insert("controlPort".into(), Value::Integer(0u64.into()));
        let mut d = Dictionary::new();
        d.insert("streams".into(), Value::Array(vec![Value::Dictionary(v), Value::Dictionary(a)]));
        let (s, r) = self.c.plist_req("SETUP", "rtsp://x/1", d)?;
        ensure!(s == 200, "stream SETUP: {s}");
        let r = plist_dict(&r)?;
        let streams = r.get("streams").and_then(Value::as_array).context("streams")?;
        let port_of = |ty: u64| -> Result<u16> {
            streams
                .iter()
                .filter_map(Value::as_dictionary)
                .find(|s| s.get("type").and_then(Value::as_unsigned_integer) == Some(ty))
                .and_then(|s| s.get("dataPort"))
                .and_then(Value::as_unsigned_integer)
                .map(|p| p as u16)
                .with_context(|| format!("no port for stream type {ty}"))
        };
        let (vport, aport) = (port_of(110)?, port_of(96)?);
        self.c.req("RECORD", "rtsp://x/1", None, &[])?;
        let host = self.spec.host.as_str();
        let vs = TcpStream::connect((host, vport))?;
        vs.set_nodelay(true)?;
        let audio = UdpSocket::bind(if host.contains(':') { "[::]:0" } else { "0.0.0.0:0" })?;
        audio.connect((host, aport))?;
        Ok(Mirror { vs, cipher: stream_cipher(&self.key, scid)?, start: Instant::now(), audio, key: self.key, eiv: self.eiv, seq: 0, rtp: 0 })
    }

    /// The session still answers (it wasn't kicked or closed).
    pub fn alive(&mut self) -> bool {
        matches!(self.c.req("POST", "/feedback", None, &[]), Ok((200, _)))
    }

    pub fn teardown(&mut self) -> Result<()> {
        self.c.req("TEARDOWN", "rtsp://x/1", None, &[])?;
        Ok(())
    }
}

/// Pair-verify on `c` (PIN pairing first if the receiver asks); returns the
/// shared secret.
fn pair_verify(c: &mut Rtsp, ed: &PKey<openssl::pkey::Private>, server_pk: &[u8], pin: Option<&str>) -> Result<Vec<u8>> {
    let x = PKey::generate_x25519()?;
    let mut body = vec![1, 0, 0, 0];
    body.extend(x.raw_public_key()?);
    body.extend(ed.raw_public_key()?);
    let (mut st, mut r) = c.req("POST", "/pair-verify", Some("application/octet-stream"), &body)?;
    if st == 470 {
        let Some(pin) = pin else { bail!("the receiver requires a PIN") };
        pin_pairing(c, pin, ed, server_pk)?;
        (st, r) = c.req("POST", "/pair-verify", Some("application/octet-stream"), &body)?;
    }
    ensure!(st == 200, "pair-verify: {st}");
    let sx = PKey::public_key_from_raw_bytes(&r[..32], Id::X25519)?;
    let mut d = Deriver::new(&x)?;
    d.set_peer(&sx)?;
    let secret = d.derive_to_vec()?;
    let mut ctr = AesCtr::new(&key16(&[b"Pair-Verify-AES-Key", &secret]), &key16(&[b"Pair-Verify-AES-IV", &secret]))?;
    let mut sig = r[32..].to_vec();
    ctr.apply(&mut sig);
    let mut msg = r[..32].to_vec();
    msg.extend(x.raw_public_key()?);
    let sk = PKey::public_key_from_raw_bytes(server_pk, Id::ED25519)?;
    ensure!(Verifier::new_without_digest(&sk)?.verify_oneshot(&sig, &msg)?, "receiver's pair-verify signature is invalid");
    let mut m2 = x.raw_public_key()?;
    m2.extend_from_slice(&r[..32]);
    let mut s2 = Signer::new_without_digest(ed)?.sign_oneshot_to_vec(&m2)?;
    ctr.apply(&mut s2);
    let mut body = vec![0, 0, 0, 0];
    body.extend(s2);
    let (s, _) = c.req("POST", "/pair-verify", Some("application/octet-stream"), &body)?;
    ensure!(s == 200, "pair-verify step 2: {s}");
    Ok(secret)
}

fn pin_pairing(c: &mut Rtsp, pin: &str, ed: &PKey<openssl::pkey::Private>, server_pk: &[u8]) -> Result<()> {
    use airway::receiver::pin_pairing::client::Client;
    c.req("POST", "/pair-pin-start", None, &[])?;
    let user = "AA:BB:CC:DD:EE:FF";
    let mut d = Dictionary::new();
    d.insert("method".into(), Value::String("pin".into()));
    d.insert("user".into(), Value::String(user.into()));
    let (_, resp) = c.plist_req("POST", "/pair-setup-pin", d)?;
    let rd = plist_dict(&resp)?;
    let (salt, bpk) = (rd["salt"].as_data().unwrap().to_vec(), rd["pk"].as_data().unwrap().to_vec());
    let mut cl = Client::new();
    let m = cl.prove(user, pin, &salt, &bpk);
    let mut d = Dictionary::new();
    d.insert("pk".into(), Value::Data(cl.big_a.clone()));
    d.insert("proof".into(), Value::Data(m));
    let (s2, resp) = c.plist_req("POST", "/pair-setup-pin", d)?;
    ensure!(s2 == 200, "the receiver rejected the PIN");
    ensure!(cl.server_proof_ok(plist_dict(&resp)?["proof"].as_data().unwrap()), "receiver's proof didn't verify");
    let my_pk: [u8; 32] = ed.raw_public_key()?.try_into().unwrap();
    let (epk, tag) = cl.seal_pk(&my_pk);
    let mut d = Dictionary::new();
    d.insert("epk".into(), Value::Data(epk));
    d.insert("authTag".into(), Value::Data(tag.to_vec()));
    let (s3, resp) = c.plist_req("POST", "/pair-setup-pin", d)?;
    ensure!(s3 == 200, "PIN pairing step 3: {s3}");
    let rd = plist_dict(&resp)?;
    let spk = cl.open_server_pk(rd["epk"].as_data().unwrap(), rd["authTag"].as_data().unwrap())?;
    ensure!(spk == server_pk, "receiver's key from PIN pairing doesn't match /info");
    Ok(())
}

/// The mirror stream: video over TCP, audio over UDP.
pub struct Mirror {
    vs: TcpStream,
    cipher: AesCtr,
    start: Instant,
    audio: UdpSocket,
    key: [u8; 16],
    eiv: [u8; 16],
    seq: u16,
    rtp: u32,
}

impl Mirror {
    fn ts(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    /// The codec packet (SPS/PPS and the screen size), as iOS sends at the
    /// start and whenever the format changes (rotation, a video going full
    /// screen).
    pub fn send_config(&mut self, avcc: &[u8], w: f32, h: f32) -> Result<()> {
        let mut hdr = header(1, avcc.len(), self.ts());
        hdr[6] = 0x16;
        hdr[7] = 0x01;
        for off in [16, 40, 56] {
            hdr[off..off + 4].copy_from_slice(&w.to_le_bytes());
            hdr[off + 4..off + 8].copy_from_slice(&h.to_le_bytes());
        }
        self.vs.write_all(&hdr).context("mirror stream closed by the receiver")?;
        self.vs.write_all(avcc).context("mirror stream closed by the receiver")?;
        Ok(())
    }

    /// One encrypted video frame (AVC, length-prefixed NALs).
    pub fn send_frame(&mut self, mut data: Vec<u8>) -> Result<()> {
        self.cipher.apply(&mut data);
        self.vs.write_all(&header(0, data.len(), self.ts())).context("mirror stream closed by the receiver")?;
        self.vs.write_all(&data).context("mirror stream closed by the receiver")?;
        Ok(())
    }

    /// One AAC frame as encrypted RTP.
    pub fn send_audio(&mut self, mut payload: Vec<u8>) -> Result<()> {
        let enc_len = payload.len() / 16 * 16;
        let mut cr = Crypter::new(Cipher::aes_128_cbc(), Mode::Encrypt, &self.key, Some(&self.eiv))?;
        cr.pad(false);
        let mut out = vec![0u8; enc_len + 16];
        let n = cr.update(&payload[..enc_len], &mut out)?;
        payload[..enc_len].copy_from_slice(&out[..n]);
        let mut pkt = vec![0x80, 0x60];
        pkt.extend(self.seq.to_be_bytes());
        pkt.extend(self.rtp.to_be_bytes());
        pkt.extend(0x1234u32.to_be_bytes());
        pkt.extend(&payload);
        let _ = self.audio.send(&pkt);
        self.seq = self.seq.wrapping_add(1);
        self.rtp = self.rtp.wrapping_add(1024);
        Ok(())
    }

    /// Closes the video connection without a TEARDOWN (the phone going away).
    pub fn drop_connection(self) {
        let _ = self.vs.shutdown(std::net::Shutdown::Both);
    }
}

/// An H.264 encoder for the fake screen: frames in AVC form, like iOS.
pub fn h264_encoder() -> &'static str {
    // Real iPads send High profile; use a High-profile encoder when available.
    if gst::ElementFactory::find("vah264enc").is_some() {
        "vah264enc ! video/x-h264,profile=high"
    } else if gst::ElementFactory::find("x264enc").is_some() {
        "x264enc tune=zerolatency speed-preset=ultrafast key-int-max=30"
    } else {
        "openh264enc"
    }
}

/// A live test picture of `w`×`h`, encoded.
pub struct Screen {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    pub w: f32,
    pub h: f32,
}

impl Screen {
    pub fn new(w: u32, h: u32, pattern: &str) -> Result<Self> {
        let p = gst::parse::launch(&format!(
            "videotestsrc is-live=true pattern={pattern} ! video/x-raw,width={w},height={h},framerate=30/1 ! \
             videoconvert ! {} ! h264parse ! video/x-h264,stream-format=avc,alignment=au ! appsink name=out sync=false",
            h264_encoder()
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = p.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
        p.set_state(gst::State::Playing)?;
        Ok(Self { pipeline: p, sink, w: w as f32, h: h as f32 })
    }

    /// The next frame, and the stream's avcC record (for `send_config`).
    pub fn next(&self, wait: Duration) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let Some(s) = self.sink.try_pull_sample(gst::ClockTime::from_nseconds(wait.as_nanos() as u64)) else { return Ok(None) };
        let caps = s.caps().context("caps")?;
        let avcc = caps.structure(0).unwrap().get::<gst::Buffer>("codec_data")?.map_readable()?.to_vec();
        let frame = s.buffer().context("buffer")?.map_readable()?.to_vec();
        Ok(Some((strip_parameter_sets(&frame), avcc)))
    }
}

/// Drops SPS/PPS NAL units from an AVC (length-prefixed) frame. iOS only
/// sends them in the codec packet; some encoders repeat them in the frames,
/// which would hide a receiver that loses the codec packet (on rotation).
pub fn strip_parameter_sets(frame: &[u8]) -> Vec<u8> {
    let (mut out, mut i) = (Vec::with_capacity(frame.len()), 0usize);
    while i + 4 <= frame.len() {
        let n = u32::from_be_bytes(frame[i..i + 4].try_into().unwrap()) as usize;
        if n == 0 || i + 4 + n > frame.len() {
            return frame.to_vec();
        }
        if !matches!(frame[i + 4] & 0x1f, 7 | 8) {
            out.extend_from_slice(&frame[i..i + 4 + n]);
        }
        i += 4 + n;
    }
    out
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// A test tone, encoded as raw AAC.
pub struct Tone {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
}

impl Tone {
    pub fn new() -> Result<Self> {
        let p = gst::parse::launch(
            "audiotestsrc is-live=true freq=440 volume=0.02 ! audio/x-raw,rate=44100,channels=2 ! \
             avenc_aac ! audio/mpeg,stream-format=raw ! appsink name=out sync=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = p.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
        p.set_state(gst::State::Playing)?;
        Ok(Self { pipeline: p, sink })
    }

    pub fn pending(&self) -> Vec<Vec<u8>> {
        let mut out = vec![];
        while let Some(s) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            if let Some(b) = s.buffer().and_then(|b| b.map_readable().ok()) {
                out.push(b.to_vec());
            }
        }
        out
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Mirrors `screen` (with audio) for `dur`, sending the codec packet first
/// when `config`; answers timing requests. Returns the frames sent.
pub fn mirror_for(dev: &Device, m: &mut Mirror, screen: &Screen, tone: &Tone, dur: Duration, mut config: bool) -> Result<u32> {
    let until = Instant::now() + dur;
    let mut n = 0;
    while Instant::now() < until {
        if let Some((frame, avcc)) = screen.next(Duration::from_millis(10))? {
            if config {
                m.send_config(&avcc, screen.w, screen.h)?;
                config = false;
            }
            m.send_frame(frame)?;
            n += 1;
        }
        for a in tone.pending() {
            m.send_audio(a)?;
        }
        dev.answer_timing();
    }
    Ok(n)
}

/// Encodes a `secs`-second test video with `make` (a GStreamer launch line
/// ending in a muxer/sink, given `{enc}` and `{out}`); waits for the end.
fn encode(line: &str) -> Result<()> {
    let p = gst::parse::launch(line)?;
    p.set_state(gst::State::Playing)?;
    let bus = p.bus().unwrap();
    let m = bus.timed_pop_filtered(gst::ClockTime::from_seconds(120), &[gst::MessageType::Eos, gst::MessageType::Error]);
    p.set_state(gst::State::Null)?;
    match m {
        Some(m) if matches!(m.view(), gst::MessageView::Eos(_)) => Ok(()),
        m => bail!("encoding the test video failed: {m:?}"),
    }
}

/// A `secs`-second 640×360 MP4 (index first, playable while fetched).
pub fn test_mp4(secs: u32) -> Result<Vec<u8>> {
    let file = std::env::temp_dir().join(format!("airway-test-{}-{secs}.mp4", std::process::id()));
    encode(&format!(
        "videotestsrc num-buffers={} pattern=smpte ! video/x-raw,width=640,height=360,framerate=30/1 ! \
         videoconvert ! {} ! h264parse ! mp4mux faststart=true ! filesink location={}",
        secs * 30,
        h264_encoder(),
        file.display()
    ))?;
    let data = std::fs::read(&file)?;
    let _ = std::fs::remove_file(&file);
    Ok(data)
}

/// A `secs`-second HLS stream (2 s segments, MPEG-TS), as files: name → data.
/// Plex serves its streams this way.
pub fn test_hls(secs: u32) -> Result<Vec<(String, Vec<u8>)>> {
    let dir = std::env::temp_dir().join(format!("airway-test-hls-{}-{secs}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    encode(&format!(
        "videotestsrc num-buffers={} pattern=smpte ! video/x-raw,width=640,height=360,framerate=30/1 ! \
         videoconvert ! {} ! h264parse ! hlssink2 target-duration=2 max-files=0 playlist-length=0 \
         playlist-location={}/index.m3u8 location={}/seg%05d.ts",
        secs * 30,
        h264_encoder().replace("key-int-max=30", "key-int-max=60"),
        dir.display(),
        dir.display()
    ))?;
    let mut files = vec![];
    for e in std::fs::read_dir(&dir)? {
        let e = e?;
        files.push((e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path())?));
    }
    let _ = std::fs::remove_dir_all(&dir);
    // A finished (VOD) playlist, like Plex's.
    if let Some((_, pl)) = files.iter_mut().find(|(n, _)| n == "index.m3u8") {
        let mut s = String::from_utf8_lossy(pl).into_owned();
        if !s.contains("#EXT-X-ENDLIST") {
            s.push_str("#EXT-X-ENDLIST\n");
        }
        if !s.contains("#EXT-X-PLAYLIST-TYPE") {
            s = s.replacen("#EXTM3U\n", "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n", 1);
        }
        *pl = s.into_bytes();
    }
    Ok(files)
}

/// A small HTTP server for test media.
pub struct MediaServer {
    pub base: String,
    /// Every request line it got ("GET /path?query").
    pub requests: Arc<Mutex<Vec<String>>>,
}

/// How the server answers.
#[derive(Clone, Default)]
pub struct ServeOpts {
    /// The first `junk` requests get something that isn't video, as a Plex
    /// server answers while it's still starting the stream.
    pub junk: usize,
    /// Throttle to this many bytes per second (0: as fast as possible).
    pub rate: usize,
    /// Serve this file for any path ending in this name (e.g. Plex's
    /// `start.m3u8` → `index.m3u8`).
    pub alias: Option<(String, String)>,
}

impl MediaServer {
    pub fn start(files: Vec<(String, Vec<u8>)>, opts: ServeOpts) -> Result<Self> {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://127.0.0.1:{}", l.local_addr()?.port());
        let files = Arc::new(files);
        let requests: Arc<Mutex<Vec<String>>> = Default::default();
        let served = Arc::new(AtomicUsize::new(0));
        let reqs = requests.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let (files, reqs, served, opts) = (files.clone(), reqs.clone(), served.clone(), opts.clone());
                std::thread::spawn(move || {
                    let _ = serve_one(s, &files, &reqs, &served, &opts);
                });
            }
        });
        Ok(Self { base, requests })
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
}

fn serve_one(s: TcpStream, files: &[(String, Vec<u8>)], reqs: &Mutex<Vec<String>>, served: &AtomicUsize, opts: &ServeOpts) -> Result<()> {
    let mut r = BufReader::new(s.try_clone()?);
    let mut w = s;
    let mut line = String::new();
    r.read_line(&mut line)?;
    let target = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    reqs.lock().unwrap().push(format!("GET {target}"));
    let mut start = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
            start = v.split('-').next().and_then(|n| n.trim().parse().ok()).unwrap_or(0);
        }
    }
    if served.fetch_add(1, Ordering::Relaxed) < opts.junk {
        let body = "<html><body>starting</body></html>".repeat(100);
        write!(w, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
        return Ok(());
    }
    let path = target.split('?').next().unwrap_or("");
    let mut name = path.rsplit('/').next().unwrap_or("").to_string();
    if let Some((from, to)) = &opts.alias
        && name == *from {
        name = to.clone();
    }
    let Some((_, data)) = files.iter().find(|(n, _)| *n == name) else {
        write!(w, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    };
    let ctype = if name.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else if name.ends_with(".ts") {
        "video/mp2t"
    } else {
        "video/mp4"
    };
    let start = start.min(data.len());
    if start > 0 {
        write!(
            w,
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {ctype}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len() - 1,
            data.len(),
            data.len() - start
        )?;
    } else {
        write!(w, "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len())?;
    }
    let body = &data[start..];
    if opts.rate == 0 {
        w.write_all(body)?;
    } else {
        // In 1/10 s slices.
        let chunk = (opts.rate / 10).max(1);
        for c in body.chunks(chunk) {
            w.write_all(c)?;
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

/// An app handing a video over (as Plex does), on new connections: the
/// requests iOS 27 makes, in its order.
pub struct Handover {
    pub v: Rtsp,
    /// The event channel (`/reverse`), kept open like iOS does.
    _ev: Rtsp,
}

impl Handover {
    pub fn open(dev: &Device) -> Result<Self> {
        let id = format!("0x{}", dev.spec.device_id.replace(':', "").to_ascii_lowercase());
        let extra = Some(format!("X-Apple-Session-ID: 5a8a3d1f-ac3c-4419-9d5b-49026a14f61c\r\nX-Apple-Device-ID: {id}\r\n"));
        let mut v = dev.connection()?;
        v.extra = extra.clone();
        let (s, body) = v.req("GET", "/server-info", None, &[])?;
        // Regression: describing the receiver here (its FairPlay video bit)
        // sent iOS into a FairPlay v2 handshake instead of /play.
        ensure!(s == 200 && body.is_empty(), "/server-info must be an empty 200 (got {s}, {} bytes)", body.len());
        let mut ev = dev.connection()?;
        ev.extra = extra;
        let (s, _) = ev.req("POST", "/reverse", None, &[])?;
        ensure!(s == 101, "/reverse must upgrade to the event channel (got {s})");
        Ok(Self { v, _ev: ev })
    }

    /// `POST /play` and what follows it, as iOS sends them.
    pub fn play(&mut self, url: &str, start: f64) -> Result<()> {
        let body = format!("Content-Location: {url}\r\nStart-Position: {start:.6}\r\n");
        let (s, _) = self.v.req("POST", "/play", Some("text/parameters"), body.as_bytes())?;
        ensure!(s == 200, "POST /play: {s}");
        for prop in ["mediaCharacteristicsForPreferredCustomMediaSelectionSchemes", "prefersAudioVideoVariants", "actionAtItemEnd"] {
            let mut d = Dictionary::new();
            d.insert("value".into(), Value::Integer(0.into()));
            let (s, r) = self.v.plist_req("PUT", &format!("/setProperty?{prop}"), d)?;
            ensure!(s == 200 && plist_dict(&r)?.get("errorCode").and_then(Value::as_signed_integer) == Some(0), "setProperty {prop}");
        }
        let (s, r) = self.v.req("POST", "/getProperty?selectedMediaArray", None, &[])?;
        ensure!(s == 200 && plist_dict(&r)?.get("errorCode").and_then(Value::as_signed_integer) == Some(0), "getProperty");
        self.rate(1.0)?;
        Ok(())
    }

    pub fn info(&mut self) -> Result<Dictionary> {
        let (s, b) = self.v.req("GET", "/playback-info", None, &[])?;
        ensure!(s == 200, "playback-info: {s}");
        plist_dict(&b)
    }

    pub fn rate(&mut self, r: f64) -> Result<()> {
        let (s, _) = self.v.req("POST", &format!("/rate?value={r:.6}"), None, &[])?;
        ensure!(s == 200, "rate: {s}");
        Ok(())
    }

    pub fn scrub(&mut self, pos: f64) -> Result<()> {
        let (s, _) = self.v.req("POST", &format!("/scrub?position={pos:.6}"), None, &[])?;
        ensure!(s == 200, "scrub: {s}");
        Ok(())
    }

    /// The app removing the item (Plex does this to stop).
    pub fn remove(&mut self) -> Result<()> {
        let mut item = Dictionary::new();
        item.insert("uuid".into(), Value::String("177BDC5C-7D8B-4B8F-8BC6-69D6BB9A6D01".into()));
        let mut params = Dictionary::new();
        params.insert("item".into(), Value::Dictionary(item));
        let mut action = Dictionary::new();
        action.insert("type".into(), Value::String("playlistRemove".into()));
        action.insert("params".into(), Value::Dictionary(params));
        let (s, _) = self.v.plist_req("POST", "/action", action)?;
        ensure!(s == 200, "action: {s}");
        Ok(())
    }

    /// Polls playback-info (every 250 ms, as often as iOS or more) until
    /// `ok`, for up to `secs`.
    pub fn wait_for(&mut self, secs: u64, what: &str, ok: impl Fn(&Dictionary) -> bool) -> Result<Dictionary> {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            let d = self.info()?;
            if ok(&d) {
                return Ok(d);
            }
            if Instant::now() > until {
                bail!("timed out waiting for {what}: {d:?}");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

pub fn real(d: &Dictionary, k: &str) -> f64 {
    d.get(k).and_then(Value::as_real).unwrap_or(-1.0)
}

pub fn ready(d: &Dictionary) -> bool {
    d.get("readyToPlay").and_then(Value::as_boolean) == Some(true)
}
