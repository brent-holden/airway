//! Paired AirPlay 2 audio to Apple TVs. Bypasses the "people sharing this
//! Home" restriction that blocks unpaired (RAOP) senders: after HAP pairing
//! the Apple TV accepts a realtime audio stream whose RTP packets are
//! encrypted with ChaCha20-Poly1305 under a per-session key (pyatv's
//! method).
//!
//! Each streamed Apple TV gets its own PipeWire null sink, so it plugs into
//! Airway's normal routing (and multi-room combine sinks) like any speaker.

use super::hap::{Credentials, seal};
use super::session::Base;
use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use plist::{Dictionary, Value};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub const SINK_PREFIX: &str = "airway_ap2.";
const RATE: u64 = 44_100;
const FRAMES: usize = 352; // per packet
const PACKET_BYTES: usize = FRAMES * 4; // S16BE stereo
const LATENCY: u32 = 22_050 + 44_100; // samples (~1.5 s), as pyatv

fn ntp_now() -> u64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() + 2_208_988_800;
    (secs << 32) | (((d.subsec_nanos() as u64) << 32) / 1_000_000_000)
}

/// Samples → NTP 32.32 fixed point.
fn ts_to_ntp(ts: u64) -> u64 {
    ((ts << 16) / RATE) << 16
}

/// The wall clock in samples since the NTP epoch: the timeline every
/// Apple TV's stream is placed on, so several play in step.
fn wall_samples() -> u64 {
    ((ntp_now() >> 16) * RATE) >> 16
}

/// How far a stream's sample counter may drift from the wall clock before
/// it's pulled back (10 ms).
const MAX_DRIFT: i64 = RATE as i64 / 100;

/// AirPlay volume in dB for a 0.0-1.0 level: -30 dB (quietest) to 0 dB,
/// -144 for mute.
pub fn volume_db(level: f64) -> f64 {
    if level < 0.005 { -144.0 } else { -30.0 + 30.0 * level.clamp(0.0, 1.0) }
}

pub struct Ap2Sink {
    pub sink: String,
    module_id: Option<String>,
    pipeline: gst::Pipeline,
    base: Arc<tokio::sync::Mutex<Option<Base>>>,
    tasks: Vec<JoinHandle<()>>,
    pub label: String,
    uri: String,
    /// The device's own volume (0.0-1.0), as last set.
    volume: Mutex<f64>,
}

fn sink_name(id: &str) -> String {
    format!("{SINK_PREFIX}{}", id.to_ascii_lowercase())
}

impl Ap2Sink {
    pub async fn start(
        addr: SocketAddr,
        iface: Option<&str>,
        cred: Option<&Credentials>,
        id: &str,
        label: &str,
        sender_name: &str,
        password: Option<&str>,
    ) -> Result<Self> {
        gst::init()?;
        let mut base = Base::open(addr, iface, cred, sender_name, password).await?;

        let mut shk = [0u8; 32];
        openssl::rand::rand_bytes(&mut shk)?;
        let mut ssrc_b = [0u8; 4];
        openssl::rand::rand_bytes(&mut ssrc_b)?;
        let ssrc = u32::from_be_bytes(ssrc_b);
        let control = UdpSocket::bind(SocketAddr::new(base.conn.local, 0)).await?;
        let control_port = control.local_addr()?.port();

        let mut st = Dictionary::new();
        let int = |v: u64| Value::Integer(v.into());
        st.insert("audioFormat".into(), int(0x800)); // PCM 44100/16/2
        st.insert("audioMode".into(), Value::String("default".into()));
        st.insert("controlPort".into(), int(control_port as u64));
        st.insert("ct".into(), int(1)); // raw PCM
        st.insert("isMedia".into(), Value::Boolean(true));
        st.insert("latencyMax".into(), int(88_200));
        st.insert("latencyMin".into(), int(11_025));
        st.insert("shk".into(), Value::Data(shk.to_vec()));
        st.insert("spf".into(), int(FRAMES as u64));
        st.insert("sr".into(), int(RATE));
        st.insert("type".into(), int(0x60));
        st.insert("supportsDynamicStreamID".into(), Value::Boolean(false));
        st.insert("streamConnectionID".into(), int(ssrc as u64));
        let mut body = Dictionary::new();
        body.insert("streams".into(), Value::Array(vec![Value::Dictionary(st)]));
        let uri = base.uri.clone();
        let r = base.conn.plist_request("SETUP", &uri, "RTSP/1.0", "", &body).await?;
        if r.status == 400 {
            // Seen when the TV can't reach our timing port (it syncs clocks
            // before accepting the stream), e.g. blocked by the firewall.
            bail!("refused the audio stream; it usually means the TV can't reach this computer (UDP port {}), e.g. because of the firewall", super::session::TIMING_PORT);
        }
        if r.status != 200 {
            bail!("the Apple TV rejected the audio stream ({})", r.status);
        }
        let resp = Value::from_reader(std::io::Cursor::new(&r.body)).ok().and_then(|v| v.into_dictionary()).context("bad SETUP reply")?;
        let stream = resp.get("streams").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_dictionary).context("no stream in SETUP reply")?;
        let data_port = stream.get("dataPort").and_then(Value::as_unsigned_integer).context("no dataPort")? as u16;
        let remote_control = stream.get("controlPort").and_then(Value::as_unsigned_integer).unwrap_or(0) as u16;
        base.record().await?;
        // Volume: full to start; the window's slider then sets the
        // device's own volume (set_volume).
        let _ = base
            .conn
            .request("SET_PARAMETER", &uri, "RTSP/1.0", "", Some("text/parameters"), b"volume: 0.000000\r\n")
            .await;

        // Our PipeWire sink for this Apple TV.
        let sink = sink_name(id);
        let module_id = crate::audio_out::pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={sink}"),
            &format!("sink_properties=device.description={}", label.replace(' ', "\\ ")),
            "rate=44100",
            "channels=2",
        ])
        .await
        .ok()
        .map(|s| s.trim().to_string());

        let pipeline = gst::parse::launch(&format!(
            "pulsesrc device={sink}.monitor client-name=Airway buffer-time=40000 latency-time=8000 ! \
             audioconvert ! audioresample ! audio/x-raw,format=S16BE,rate=44100,channels=2,layout=interleaved ! \
             appsink name=out sync=false max-buffers=50 drop=false"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let appsink = pipeline.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);
        std::thread::Builder::new().name("ap2-audio".into()).spawn(move || {
            while let Ok(sample) = appsink.pull_sample() {
                if let Some(b) = sample.buffer() {
                    if let Ok(m) = b.map_readable() {
                        if tx.blocking_send(m.to_vec()).is_err() {
                            return;
                        }
                    }
                }
            }
        })?;
        pipeline.set_state(gst::State::Playing).context("starting audio capture")?;

        let data_sock = Arc::new(UdpSocket::bind(SocketAddr::new(base.conn.local, 0)).await?);
        data_sock.connect(SocketAddr::new(addr.ip(), data_port)).await?;
        let control = Arc::new(control);
        // Diagnostics, logged once a minute: is audio flowing, and is the
        // TV hearing it (it asks for lost packets again on the control port)?
        let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let resends = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let corrections = Arc::new(std::sync::atomic::AtomicU64::new(0));

        // Stream clock: samples on the wall-clock timeline (see wall_samples).
        // `head` is re-anchored when the first audio arrives, then kept
        // within MAX_DRIFT of the wall clock, so every Apple TV fed the same
        // audio (a multi-room combine sink) is told to play it at the same
        // moment.
        let start_ts = wall_samples();
        let head = Arc::new(Mutex::new(start_ts));
        let mut tasks = vec![];

        // Audio packets.
        let (h, ds) = (head.clone(), data_sock.clone());
        let (sent_c, corr_c) = (sent.clone(), corrections.clone());
        tasks.push(tokio::spawn(async move {
            let mut pending: Vec<u8> = vec![];
            let mut seq: u16 = 0;
            let mut counter: u64 = 0;
            let mut first = true;
            // Smoothed (head - wall clock), in samples.
            let mut drift: f64 = 0.0;
            while let Some(chunk) = rx.recv().await {
                if first {
                    // Audio is arriving now: this is where it belongs.
                    *h.lock().unwrap() = wall_samples().max(start_ts);
                }
                pending.extend(chunk);
                while pending.len() >= PACKET_BYTES {
                    let audio: Vec<u8> = pending.drain(..PACKET_BYTES).collect();
                    let head_ts = *h.lock().unwrap();
                    let rtptime = (head_ts - start_ts) as u32 + LATENCY;
                    let mut hdr = [0u8; 12];
                    hdr[0] = 0x80;
                    hdr[1] = if first { 0xe0 } else { 0x60 };
                    hdr[2..4].copy_from_slice(&seq.to_be_bytes());
                    hdr[4..8].copy_from_slice(&rtptime.to_be_bytes());
                    hdr[8..12].copy_from_slice(&ssrc.to_be_bytes());
                    let nonce = counter.to_le_bytes();
                    let enc = seal(&shk, &nonce, &hdr[4..12], &audio);
                    let mut pkt = hdr.to_vec();
                    pkt.extend(enc);
                    pkt.extend_from_slice(&nonce);
                    if ds.send(&pkt).await.is_err() {
                        return;
                    }
                    sent_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    first = false;
                    seq = seq.wrapping_add(1);
                    counter += 1;
                    let mut head = h.lock().unwrap();
                    *head += FRAMES as u64;
                    // The capture clock drifts from the wall clock (and
                    // packets come in bursts): follow the wall clock
                    // smoothly, and step back onto it past MAX_DRIFT.
                    let err = *head as i64 - wall_samples() as i64;
                    drift = drift * 0.98 + err as f64 * 0.02;
                    if counter > 125 && drift.abs() > MAX_DRIFT as f64 {
                        log::debug!("AirPlay 2 stream {:.1} ms off the wall clock; correcting", drift * 1000.0 / RATE as f64);
                        *head = (*head as i64 - drift as i64).max(start_ts as i64) as u64;
                        drift = 0.0;
                        corr_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        }));

        // Sync packets (RTP time ↔ NTP time) once a second.
        if remote_control != 0 {
            let (h, cs) = (head.clone(), control.clone());
            let dest = SocketAddr::new(addr.ip(), remote_control);
            tasks.push(tokio::spawn(async move {
                let mut first = true;
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                loop {
                    tick.tick().await;
                    let head_ts = *h.lock().unwrap();
                    let rtptime = (head_ts - start_ts) as u32 + LATENCY;
                    let ntp = ts_to_ntp(head_ts);
                    let mut p = [0u8; 20];
                    p[0] = if first { 0x90 } else { 0x80 };
                    p[1] = 0xd4;
                    p[2..4].copy_from_slice(&7u16.to_be_bytes());
                    p[4..8].copy_from_slice(&rtptime.wrapping_sub(LATENCY).to_be_bytes());
                    p[8..16].copy_from_slice(&ntp.to_be_bytes());
                    p[16..20].copy_from_slice(&rtptime.to_be_bytes());
                    let _ = cs.send_to(&p, dest).await;
                    first = false;
                }
            }));
        }

        // What the TV sends back on our control port (resend requests).
        let (cs, rs) = (control.clone(), resends.clone());
        tasks.push(tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            loop {
                match cs.recv_from(&mut buf).await {
                    Ok((n, _)) if n >= 2 && buf[1] & 0x7f == 0x55 => {
                        rs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(_) => {}
                    // (An error here mustn't end the task: alive() would
                    // then report the session as dead.)
                    Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                }
            }
        }));
        let name = label.to_string();
        tasks.push(tokio::spawn(async move {
            use std::sync::atomic::Ordering::Relaxed;
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.tick().await;
            loop {
                tick.tick().await;
                log::info!(
                    "AirPlay 2 to {name}: {} packets sent, {} resend requests from it, {} clock corrections",
                    sent.load(Relaxed),
                    resends.load(Relaxed),
                    corrections.load(Relaxed)
                );
            }
        }));

        // Feedback heartbeat keeps the session alive.
        let base = Arc::new(tokio::sync::Mutex::new(Some(base)));
        let b = base.clone();
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            loop {
                tick.tick().await;
                let mut g = b.lock().await;
                let Some(base) = g.as_mut() else { return };
                if let Err(e) = base.feedback().await {
                    log::warn!("AirPlay 2 audio feedback: {e:#}");
                    return;
                }
            }
        }));

        log::info!("paired AirPlay audio to {label} ready (sink {sink})");
        Ok(Self { sink, module_id, pipeline, base, tasks, label: label.to_string(), uri, volume: Mutex::new(1.0) })
    }

    /// Sets the device's own volume (what its remote changes), 0.0-1.0.
    pub async fn set_volume(&self, level: f64) -> Result<()> {
        let level = level.clamp(0.0, 1.0);
        let body = format!("volume: {:.6}\r\n", volume_db(level));
        let mut g = self.base.lock().await;
        let base = g.as_mut().context("the session has ended")?;
        let r = base.conn.request("SET_PARAMETER", &self.uri, "RTSP/1.0", "", Some("text/parameters"), body.as_bytes()).await?;
        if r.status != 200 {
            bail!("the device refused the volume ({})", r.status);
        }
        *self.volume.lock().unwrap() = level;
        Ok(())
    }

    /// The device's volume as last set (0.0-1.0).
    pub fn volume(&self) -> f64 {
        *self.volume.lock().unwrap()
    }

    /// False if the session died (e.g. the Apple TV went to sleep).
    pub fn alive(&self) -> bool {
        self.tasks.iter().all(|t| !t.is_finished())
    }

    pub async fn stop(mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        for t in self.tasks.drain(..) {
            t.abort();
        }
        if let Some(b) = self.base.lock().await.take() {
            b.teardown().await;
        }
        if let Some(id) = self.module_id.take() {
            let _ = crate::audio_out::pactl(&["unload-module", &id]).await;
        }
        log::info!("stopped paired AirPlay audio to {}", self.label);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_and_timeline() {
        assert_eq!(volume_db(0.0), -144.0);
        assert_eq!(volume_db(1.0), 0.0);
        assert_eq!(volume_db(0.5), -15.0);
        // The wall-clock timeline: about RATE samples per second.
        let a = wall_samples();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let d = wall_samples() - a;
        assert!((4_000..=5_500).contains(&d), "{d}");
        // NTP time of a timeline position matches the wall clock it came from.
        let now = ntp_now() >> 32;
        assert!(((ts_to_ntp(wall_samples()) >> 32) as i64 - now as i64).abs() <= 1);
    }
}
