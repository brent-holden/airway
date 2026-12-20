//! End-to-end protocol test: behaves like an iPad starting Screen Mirroring.
//! Runs the full RTSP/pairing/FairPlay/SETUP exchange against a running
//! Airway, then streams encrypted H.264 test video and AAC test audio.
//!
//!   cargo run --example fake_ipad -- [host] [seconds] [receiver PIN]
//!
//! With FAKE_IPAD_VIDEO=1 it then also hands a video over the way the Plex
//! app does (a second connection with `POST /play`, while still mirroring)
//! and drives it: position, pause, seek, stop.
//!
//! The FairPlay *sender* side isn't available outside Apple, so the client
//! computes the expected session key with the same FairPlay code (from the
//! same handshake messages). Everything else is independent client code.

use airway::receiver::crypto::{AesCtr, audio_cbc_decrypt, key16};
use airway::receiver::fairplay::FairPlay;
use airway::receiver::mirror::stream_cipher;
use anyhow::{Context, Result, bail};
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
use std::time::{Duration, Instant};

struct Rtsp {
    r: BufReader<TcpStream>,
    w: TcpStream,
    cseq: u32,
    extra: Option<String>,
    last_auth: Option<String>,
}

impl Rtsp {
    fn req(&mut self, method: &str, path: &str, ctype: Option<&str>, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        self.cseq += 1;
        let mut h = format!(
            "{method} {path} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: AirPlay/900.7.1\r\nContent-Length: {}\r\n",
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
        self.r.read_line(&mut line)?;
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
        println!("  {method} {path} -> {status} ({len} bytes)");
        Ok((status, b))
    }
}

fn bplist(d: Dictionary) -> Vec<u8> {
    let mut v = Vec::new();
    Value::Dictionary(d).to_writer_binary(&mut v).unwrap();
    v
}

fn header(ty: u8, size: usize, ts: u64) -> [u8; 128] {
    let mut h = [0u8; 128];
    h[0..4].copy_from_slice(&(size as u32).to_le_bytes());
    h[4] = ty;
    h[8..16].copy_from_slice(&ts.to_le_bytes());
    h
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let host = args.get(1).cloned().unwrap_or("127.0.0.1".into());
    let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10);
    let pin: Option<String> = args.get(3).cloned();
    gst::init()?;

    let sock = TcpStream::connect((host.as_str(), 7000)).context("connect to receiver :7000")?;
    let mut c = Rtsp { r: BufReader::new(sock.try_clone()?), w: sock, cseq: 0, extra: None, last_auth: None };

    println!("discovery");
    let (s, info) = c.req("GET", "/info", None, &[])?;
    assert_eq!(s, 200);
    let info = Value::from_reader(std::io::Cursor::new(info))?;
    let info = info.as_dictionary().context("info dict")?;
    println!("  receiver name: {:?}", info.get("name").and_then(Value::as_string));
    let server_pk = info.get("pk").and_then(Value::as_data).context("pk")?.to_vec();

    println!("pairing");
    // A stable identity (like a real iPad) so the receiver can remember it.
    let id_path = std::env::temp_dir().join("airway-fake-ipad-identity.pem");
    let ed = match std::fs::read(&id_path).ok().and_then(|p| PKey::private_key_from_pem(&p).ok()) {
        Some(k) if std::env::var("FAKE_IPAD_NEW_ID").is_err() => k,
        _ => {
            let k = PKey::generate_ed25519()?;
            std::fs::write(&id_path, k.private_key_to_pem_pkcs8()?)?;
            k
        }
    };
    let (s, spk) = c.req("POST", "/pair-setup", Some("application/octet-stream"), &ed.raw_public_key()?)?;
    assert_eq!(s, 200);
    assert_eq!(spk, server_pk, "pair-setup key matches /info pk");
    let x = PKey::generate_x25519()?;
    let mut body = vec![1, 0, 0, 0];
    body.extend(x.raw_public_key()?);
    body.extend(ed.raw_public_key()?);
    let (mut st, mut r) = c.req("POST", "/pair-verify", Some("application/octet-stream"), &body)?;
    if st == 470 {
        // The receiver wants its "AirPlay code": do PIN pairing like iOS.
        let Some(pin) = &pin else { bail!("the receiver requires a PIN (pass it as the 3rd argument)") };
        println!("  receiver asks for its code; pairing with PIN");
        use airway::receiver::pin_pairing::client::Client;
        c.req("POST", "/pair-pin-start", None, &[])?;
        let user = "AA:BB:CC:DD:EE:FF";
        let mut d = Dictionary::new();
        d.insert("method".into(), Value::String("pin".into()));
        d.insert("user".into(), Value::String(user.into()));
        let (_, resp) = c.req("POST", "/pair-setup-pin", Some("application/x-apple-binary-plist"), &bplist(d))?;
        let resp = Value::from_reader(std::io::Cursor::new(resp))?;
        let rd = resp.as_dictionary().context("pin step 1")?;
        let (salt, bpk) = (rd["salt"].as_data().unwrap().to_vec(), rd["pk"].as_data().unwrap().to_vec());
        let mut cl = Client::new();
        let m = cl.prove(user, pin, &salt, &bpk);
        let mut d = Dictionary::new();
        d.insert("pk".into(), Value::Data(cl.big_a.clone()));
        d.insert("proof".into(), Value::Data(m));
        let (s2, resp) = c.req("POST", "/pair-setup-pin", Some("application/x-apple-binary-plist"), &bplist(d))?;
        if s2 != 200 {
            bail!("the receiver rejected the PIN");
        }
        let resp = Value::from_reader(std::io::Cursor::new(resp))?;
        if !cl.server_proof_ok(resp.as_dictionary().unwrap()["proof"].as_data().unwrap()) {
            bail!("receiver's proof didn't verify");
        }
        let my_pk: [u8; 32] = ed.raw_public_key()?.try_into().unwrap();
        let (epk, tag) = cl.seal_pk(&my_pk);
        let mut d = Dictionary::new();
        d.insert("epk".into(), Value::Data(epk));
        d.insert("authTag".into(), Value::Data(tag.to_vec()));
        let (s3, resp) = c.req("POST", "/pair-setup-pin", Some("application/x-apple-binary-plist"), &bplist(d))?;
        assert_eq!(s3, 200);
        let resp = Value::from_reader(std::io::Cursor::new(resp))?;
        let rd = resp.as_dictionary().unwrap();
        let spk = cl.open_server_pk(rd["epk"].as_data().unwrap(), rd["authTag"].as_data().unwrap())?;
        assert_eq!(spk, server_pk, "receiver's key from PIN pairing matches /info pk");
        println!("  PIN pairing complete");
        (st, r) = c.req("POST", "/pair-verify", Some("application/octet-stream"), &body)?;
    }
    assert_eq!(st, 200, "pair-verify");
    let sx = PKey::public_key_from_raw_bytes(&r[..32], Id::X25519)?;
    let mut d = Deriver::new(&x)?;
    d.set_peer(&sx)?;
    let secret = d.derive_to_vec()?;
    let mut ctr = AesCtr::new(&key16(&[b"Pair-Verify-AES-Key", &secret]), &key16(&[b"Pair-Verify-AES-IV", &secret]))?;
    let mut sig = r[32..].to_vec();
    ctr.apply(&mut sig);
    let mut msg = r[..32].to_vec();
    msg.extend(x.raw_public_key()?);
    let sk = PKey::public_key_from_raw_bytes(&server_pk, Id::ED25519)?;
    if !Verifier::new_without_digest(&sk)?.verify_oneshot(&sig, &msg)? {
        bail!("receiver's pair-verify signature is invalid");
    }
    let mut m2 = x.raw_public_key()?;
    m2.extend_from_slice(&r[..32]);
    let mut s2 = Signer::new_without_digest(&ed)?.sign_oneshot_to_vec(&m2)?;
    ctr.apply(&mut s2);
    let mut body = vec![0, 0, 0, 0];
    body.extend(s2);
    let (s, _) = c.req("POST", "/pair-verify", Some("application/octet-stream"), &body)?;
    assert_eq!(s, 200, "pair-verify accepted");

    println!("fairplay");
    let mut fp1 = [0u8; 16];
    fp1[..4].copy_from_slice(b"FPLY");
    fp1[4] = 3;
    fp1[5] = 1;
    fp1[6] = 1;
    fp1[14] = 2;
    let (s, r1) = c.req("POST", "/fp-setup", Some("application/octet-stream"), &fp1)?;
    assert_eq!((s, r1.len()), (200, 142));
    let mut fp2 = [0u8; 164];
    openssl::rand::rand_bytes(&mut fp2)?;
    fp2[..4].copy_from_slice(b"FPLY");
    fp2[4] = 3;
    fp2[12] = 2;
    let (s, r2) = c.req("POST", "/fp-setup", Some("application/octet-stream"), &fp2)?;
    assert_eq!((s, r2.len()), (200, 32));
    // Compute the key the receiver will derive.
    let mut ekey = [0u8; 72];
    openssl::rand::rand_bytes(&mut ekey)?;
    let mut eiv = [0u8; 16];
    openssl::rand::rand_bytes(&mut eiv)?;
    let mut local_fp = FairPlay::new();
    local_fp.fp_setup(&fp1)?;
    local_fp.fp_setup(&fp2)?;
    let key = key16(&[&local_fp.decrypt_key(&ekey)?, &secret]);

    println!("setup");
    let timing = UdpSocket::bind("0.0.0.0:0")?;
    timing.set_nonblocking(true)?;
    let mut d = Dictionary::new();
    d.insert("ekey".into(), Value::Data(ekey.to_vec()));
    d.insert("eiv".into(), Value::Data(eiv.to_vec()));
    d.insert("timingProtocol".into(), Value::String("NTP".into()));
    d.insert("timingPort".into(), Value::Integer((timing.local_addr()?.port() as u64).into()));
    d.insert("name".into(), Value::String("Fake iPad".into()));
    d.insert("model".into(), Value::String("iPad16,3".into()));
    d.insert("deviceID".into(), Value::String("AA:BB:CC:DD:EE:FF".into()));
    let body = bplist(d);
    let (mut s, _) = c.req("SETUP", "rtsp://x/1", Some("application/x-apple-binary-plist"), &body)?;
    if s == 401 {
        let Some(pin) = &pin else { bail!("the receiver requires a PIN (pass it as the 3rd argument)") };
        let ch = c.last_auth.clone().context("401 without WWW-Authenticate")?;
        let auth = airway::raop_probe::authorization(&ch, "SETUP", "rtsp://x/1", pin).context("bad challenge")?;
        c.extra = Some(format!("Authorization: {auth}\r\n"));
        s = c.req("SETUP", "rtsp://x/1", Some("application/x-apple-binary-plist"), &body)?.0;
        c.extra = None;
        if s == 401 {
            bail!("the receiver rejected the PIN");
        }
        println!("  PIN accepted");
    }
    assert_eq!(s, 200);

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
    let (s, r) = c.req("SETUP", "rtsp://x/1", Some("application/x-apple-binary-plist"), &bplist(d))?;
    assert_eq!(s, 200);
    let r = Value::from_reader(std::io::Cursor::new(r))?;
    let streams = r.as_dictionary().and_then(|d| d.get("streams")).and_then(Value::as_array).context("streams")?;
    let port_of = |ty: u64| {
        streams.iter().filter_map(Value::as_dictionary).find(|s| s.get("type").and_then(Value::as_unsigned_integer) == Some(ty))
            .and_then(|s| s.get("dataPort")).and_then(Value::as_unsigned_integer).unwrap() as u16
    };
    let (vport, aport) = (port_of(110), port_of(96));
    c.req("RECORD", "rtsp://x/1", None, &[])?;

    // Encoders: H.264 in AVC (length-prefixed) form, AAC-LC raw.
    // Real iPads send High profile; use a High-profile encoder when available.
    let enc = if gst::ElementFactory::find("vah264enc").is_some() {
        "vah264enc ! video/x-h264,profile=high"
    } else if gst::ElementFactory::find("openh264enc").is_some() {
        "openh264enc"
    } else {
        // (CI containers: x264 from gst-plugins-ugly.)
        "x264enc tune=zerolatency speed-preset=ultrafast key-int-max=30"
    };
    println!("encoder: {enc}");
    // A clock on the test picture, when the pango plugin is installed.
    let overlay = if gst::ElementFactory::find("timeoverlay").is_some() { "timeoverlay font-desc=\"Sans 48\" ! " } else { "" };
    let venc = gst::parse::launch(&format!(
        "videotestsrc is-live=true pattern=ball ! video/x-raw,width=1280,height=960,framerate=30/1 ! \
         {overlay}videoconvert ! {enc} ! h264parse ! \
         video/x-h264,stream-format=avc,alignment=au ! appsink name=out sync=false"
    ))?
    .downcast::<gst::Pipeline>()
    .unwrap();
    let aenc = gst::parse::launch(
        "audiotestsrc is-live=true freq=440 volume=0.02 ! audio/x-raw,rate=44100,channels=2 ! \
         avenc_aac ! audio/mpeg,stream-format=raw ! appsink name=out sync=false",
    )?
    .downcast::<gst::Pipeline>()
    .unwrap();
    let vsink = venc.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
    let asink = aenc.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
    venc.set_state(gst::State::Playing)?;
    aenc.set_state(gst::State::Playing)?;

    let mut vs = TcpStream::connect((host.as_str(), vport))?;
    vs.set_nodelay(true)?;
    let audio = UdpSocket::bind("0.0.0.0:0")?;
    audio.connect((host.as_str(), aport))?;
    let mut vcipher = stream_cipher(&key, scid)?;

    println!("streaming for {secs}s (video → :{vport}, audio → :{aport})");
    let start = Instant::now();
    let (mut frames, mut apkts, mut seq, mut rtp_ts) = (0u32, 0u32, 0u16, 0u32);
    let mut sent_config = false;
    let mut timing_reqs = 0;
    let mut tb = [0u8; 64];
    while start.elapsed() < Duration::from_secs(secs) {
        if let Some(sample) = vsink.try_pull_sample(gst::ClockTime::from_mseconds(5)) {
            let ts = start.elapsed().as_nanos() as u64;
            if !sent_config {
                let caps = sample.caps().context("caps")?;
                let s = caps.structure(0).unwrap();
                let avcc = s.get::<gst::Buffer>("codec_data")?.map_readable()?.to_vec();
                let mut h = header(1, avcc.len(), ts);
                h[6] = 0x16;
                h[7] = 0x01;
                for off in [16, 40, 56] {
                    h[off..off + 4].copy_from_slice(&1280f32.to_le_bytes());
                    h[off + 4..off + 8].copy_from_slice(&960f32.to_le_bytes());
                }
                vs.write_all(&h)?;
                vs.write_all(&avcc)?;
                sent_config = true;
            }
            let mut data = sample.buffer().context("buf")?.map_readable()?.to_vec();
            vcipher.apply(&mut data);
            vs.write_all(&header(0, data.len(), ts))?;
            vs.write_all(&data)?;
            frames += 1;
        }
        while let Some(sample) = asink.try_pull_sample(gst::ClockTime::ZERO) {
            let mut payload = sample.buffer().context("abuf")?.map_readable()?.to_vec();
            let enc_len = payload.len() / 16 * 16;
            let mut cr = Crypter::new(Cipher::aes_128_cbc(), Mode::Encrypt, &key, Some(&eiv))?;
            cr.pad(false);
            let mut out = vec![0u8; enc_len + 16];
            let n = cr.update(&payload[..enc_len], &mut out)?;
            payload[..enc_len].copy_from_slice(&out[..n]);
            // sanity: our own decrypt helper inverts it
            let mut check = payload.clone();
            audio_cbc_decrypt(&key, &eiv, &mut check);
            let mut pkt = vec![0x80, 0x60];
            pkt.extend(seq.to_be_bytes());
            pkt.extend(rtp_ts.to_be_bytes());
            pkt.extend(0x1234u32.to_be_bytes());
            pkt.extend(&payload);
            audio.send(&pkt)?;
            seq = seq.wrapping_add(1);
            rtp_ts = rtp_ts.wrapping_add(1024);
            apkts += 1;
        }
        while let Ok((n, from)) = timing.recv_from(&mut tb) {
            if n == 32 && tb[1] == 0xd2 {
                timing_reqs += 1;
                let mut reply = tb;
                reply[1] = 0xd3;
                let _ = timing.send_to(&reply[..32], from);
            }
        }
        if frames > 0 && frames % 60 == 0 {
            c.req("POST", "/feedback", None, &[])?;
            frames += 1; // avoid repeating on the same count
        }
    }
    println!("sent {frames} video frames, {apkts} audio packets; got {timing_reqs} timing requests");
    if std::env::var_os("FAKE_IPAD_VIDEO").is_some() {
        // A real iPad keeps sending its mirrored screen while a video it
        // handed over plays, and after. Regression: the receiver ended the
        // mirror stream when the video's window replaced the mirror window,
        // and the iPad then gave up on the video too.
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (handover, mirrored) = std::thread::scope(|sc| {
            let pump = sc.spawn(|| -> Result<u32> {
                let mut n = 0u32;
                let mut stopped_at: Option<Instant> = None;
                loop {
                    if stopped_at.is_none() && stop.load(std::sync::atomic::Ordering::Relaxed) {
                        stopped_at = Some(Instant::now());
                    }
                    // Keep mirroring 3 s past the handover's end.
                    if stopped_at.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
                        return Ok(n);
                    }
                    if let Some(sample) = vsink.try_pull_sample(gst::ClockTime::from_mseconds(20)) {
                        let mut data = sample.buffer().context("buf")?.map_readable()?.to_vec();
                        vcipher.apply(&mut data);
                        let ts = start.elapsed().as_nanos() as u64;
                        vs.write_all(&header(0, data.len(), ts)).context("mirror stream closed by the receiver")?;
                        vs.write_all(&data).context("mirror stream closed by the receiver")?;
                        n += 1;
                    }
                }
            });
            let r = video_handover(&host, enc);
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            (r, pump.join().unwrap())
        });
        handover?;
        let mirrored = mirrored?;
        println!("kept mirroring through the handover ({mirrored} frames)");
        // Regression: the handover used to kick this (mirroring) session.
        let (s, _) = c.req("POST", "/feedback", None, &[])?;
        assert_eq!(s, 200, "the mirroring session survived the video handover");
        println!("mirroring session still up after the handover");
    }
    c.req("TEARDOWN", "rtsp://x/1", None, &[])?;
    venc.set_state(gst::State::Null)?;
    aenc.set_state(gst::State::Null)?;
    if timing_reqs == 0 {
        bail!("receiver never sent timing requests");
    }
    println!("OK");
    Ok(())
}

/// Serves `data` over HTTP (with Range requests, for seeking) on a local
/// port; returns its URL. The first `junk` requests get something that isn't
/// video, as a Plex server answers while it's still starting the stream.
fn serve_file(data: Vec<u8>, junk: usize) -> Result<String> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://127.0.0.1:{}/video.mp4", l.local_addr()?.port());
    let data = std::sync::Arc::new(data);
    let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let data = data.clone();
            let n = served.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                let (mut line, mut start) = (String::new(), 0usize);
                loop {
                    line.clear();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        start = v.split('-').next().and_then(|n| n.trim().parse().ok()).unwrap_or(0);
                    }
                }
                if n < junk {
                    let body = "<html><body>starting</body></html>".repeat(100);
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = w.write_all(head.as_bytes());
                    let _ = w.write_all(body.as_bytes());
                    return;
                }
                let start = start.min(data.len());
                let head = if start > 0 {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len() - 1, data.len(), data.len() - start
                    )
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len())
                };
                let _ = w.write_all(head.as_bytes());
                let _ = w.write_all(&data[start..]);
            });
        }
    });
    Ok(url)
}

fn playback_info(v: &mut Rtsp) -> Result<Dictionary> {
    let (s, b) = v.req("GET", "/playback-info", None, &[])?;
    assert_eq!(s, 200);
    Value::from_reader(std::io::Cursor::new(b))?.into_dictionary().context("playback-info dict")
}

fn real(d: &Dictionary, k: &str) -> f64 {
    d.get(k).and_then(Value::as_real).unwrap_or(-1.0)
}

/// Waits (up to `secs`) for playback-info to satisfy `ok`.
fn wait_for(v: &mut Rtsp, secs: u64, what: &str, ok: impl Fn(&Dictionary) -> bool) -> Result<Dictionary> {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        let d = playback_info(v)?;
        if ok(&d) {
            return Ok(d);
        }
        if Instant::now() > until {
            bail!("timed out waiting for {what}: {d:?}");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// An app handing a video over (as Plex does), on new connections while
/// the mirroring session stays open.
fn video_handover(host: &str, enc: &str) -> Result<()> {
    println!("video handover");
    // A 20 s test video, MP4 with the index first (playable while fetched).
    let file = std::env::temp_dir().join(format!("airway-fake-video-{}.mp4", std::process::id()));
    let p = gst::parse::launch(&format!(
        "videotestsrc num-buffers=600 pattern=smpte ! video/x-raw,width=640,height=360,framerate=30/1 ! \
         videoconvert ! {enc} ! h264parse ! mp4mux faststart=true ! filesink location={}",
        file.display()
    ))?;
    p.set_state(gst::State::Playing)?;
    let bus = p.bus().unwrap();
    match bus.timed_pop_filtered(gst::ClockTime::from_seconds(60), &[gst::MessageType::Eos, gst::MessageType::Error]) {
        Some(m) if matches!(m.view(), gst::MessageView::Eos(_)) => {}
        m => bail!("making the test video failed: {m:?}"),
    }
    p.set_state(gst::State::Null)?;
    // Regression: the first handover failed while the Plex server was
    // starting the stream, and the window stayed black. The first request
    // gets junk; the receiver must open the stream again by itself.
    let url = serve_file(std::fs::read(&file)?, 1)?;
    let _ = std::fs::remove_file(&file);

    let open = || -> Result<Rtsp> {
        let s = TcpStream::connect((host, 7000))?;
        Ok(Rtsp {
            r: BufReader::new(s.try_clone()?),
            w: s,
            cseq: 0,
            extra: Some("X-Apple-Session-ID: 5a8a3d1f-ac3c-4419-9d5b-49026a14f61c\r\nX-Apple-Device-ID: 0xaabbccddeeff\r\n".into()),
            last_auth: None,
        })
    };
    let mut v = open()?;
    let (s, _) = v.req("GET", "/server-info", None, &[])?;
    assert_eq!(s, 200, "server-info");
    let mut ev = open()?;
    let (s, _) = ev.req("POST", "/reverse", None, &[])?;
    assert_eq!(s, 101, "reverse upgrades to the event channel");

    let body = format!("Content-Location: {url}\r\nStart-Position: 3.0\r\n");
    let (s, _) = v.req("POST", "/play", Some("text/parameters"), body.as_bytes())?;
    assert_eq!(s, 200, "play");
    let mut prop = Dictionary::new();
    prop.insert("value".into(), Value::Integer(0.into()));
    let (s, r) = v.req("PUT", "/setProperty?actionAtItemEnd", Some("application/x-apple-binary-plist"), &bplist(prop))?;
    let r = Value::from_reader(std::io::Cursor::new(r))?;
    assert_eq!((s, r.as_dictionary().and_then(|d| d.get("errorCode")).and_then(Value::as_signed_integer)), (200, Some(0)));
    let (s, r) = v.req("POST", "/getProperty?selectedMediaArray", None, &[])?;
    let r = Value::from_reader(std::io::Cursor::new(r))?;
    assert_eq!((s, r.as_dictionary().and_then(|d| d.get("errorCode")).and_then(Value::as_signed_integer)), (200, Some(0)));
    v.req("POST", "/rate?value=1.000000", None, &[])?;

    // Ready, with the real duration (a zero duration made iOS give up), and
    // started where the phone was (Start-Position).
    let d = wait_for(&mut v, 20, "ready with a duration (after reopening the stream)", |d| {
        d.get("readyToPlay").and_then(Value::as_boolean) == Some(true) && (real(d, "duration") - 20.0).abs() < 1.0
    })?;
    println!("  playing: duration {:.1}s, position {:.1}s", real(&d, "duration"), real(&d, "position"));
    wait_for(&mut v, 10, "the start position", |d| real(d, "position") >= 3.0)?;
    let at = real(&playback_info(&mut v)?, "position");
    std::thread::sleep(Duration::from_millis(1500));
    let later = real(&playback_info(&mut v)?, "position");
    assert!(later > at + 0.5, "position advances while playing ({at} -> {later})");

    // Pause and play.
    v.req("POST", "/rate?value=0.000000", None, &[])?;
    let d = playback_info(&mut v)?;
    assert_eq!(real(&d, "rate"), 0.0, "paused");
    std::thread::sleep(Duration::from_millis(500));
    let a = real(&playback_info(&mut v)?, "position");
    std::thread::sleep(Duration::from_millis(1000));
    let b = real(&playback_info(&mut v)?, "position");
    assert!((b - a).abs() < 0.3, "position holds while paused ({a} -> {b})");
    v.req("POST", "/rate?value=1.000000", None, &[])?;
    assert_eq!(real(&playback_info(&mut v)?, "rate"), 1.0, "playing again");

    // Seek.
    v.req("POST", "/scrub?position=14.000000", None, &[])?;
    wait_for(&mut v, 10, "the seek", |d| real(d, "position") >= 13.5)?;
    let (s, r) = v.req("GET", "/scrub", None, &[])?;
    assert!(s == 200 && String::from_utf8_lossy(&r).contains("duration: 20."), "GET /scrub: {}", String::from_utf8_lossy(&r));
    println!("  pause, play and seek work");

    // The app removing the item stops playback.
    let mut item = Dictionary::new();
    item.insert("uuid".into(), Value::String("177BDC5C-7D8B-4B8F-8BC6-69D6BB9A6D01".into()));
    let mut params = Dictionary::new();
    params.insert("item".into(), Value::Dictionary(item));
    let mut action = Dictionary::new();
    action.insert("type".into(), Value::String("playlistRemove".into()));
    action.insert("params".into(), Value::Dictionary(params));
    let (s, _) = v.req("POST", "/action", Some("application/x-apple-binary-plist"), &bplist(action))?;
    assert_eq!(s, 200);
    let d = playback_info(&mut v)?;
    assert_eq!(d.get("readyToPlay").and_then(Value::as_boolean), Some(false), "stopped after playlistRemove");
    println!("  stopped by playlistRemove");
    Ok(())
}
