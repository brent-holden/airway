//! Live MP3 stream of a PipeWire null sink, served over HTTP to Cast devices.
//!
//! Desktop audio is routed into the `airway_cast` null sink; GStreamer
//! records its monitor, encodes MP3, and every connected Cast device gets
//! the same frames. Only devices we're casting to may connect, and the URL
//! carries a random token.

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

pub const CAST_SINK: &str = "airway_cast";
pub const HTTP_PORT: u16 = 8090;

/// One MP3 frame (or a few) with its place on the stream timeline.
pub struct Frame {
    /// Stream position of the start of this chunk (ns since encoder start).
    pub pts: u64,
    pub dur: u64,
    pub data: Vec<u8>,
}

type Chunk = Arc<Frame>;

/// Per-speaker bookkeeping for synchronisation.
#[derive(Default, Debug)]
pub struct ClientSync {
    /// Stream position of the first chunk this speaker received.
    pub first_pts: Option<u64>,
    /// Media duration delivered so far (what the speaker can have played).
    pub sent: u64,
    /// Frames skipped on purpose: (media delivered before the skip, skipped).
    pub drops: Vec<(u64, u64)>,
    /// Still to skip.
    pub pending_drop: u64,
}

impl ClientSync {
    /// Stream position the speaker is playing after `played` ns of media.
    pub fn content_pos(&self, played: u64) -> Option<u64> {
        let skipped: u64 = self.drops.iter().filter(|(at, _)| *at <= played).map(|(_, d)| d).sum();
        Some(self.first_pts? + played + skipped)
    }

    /// True while a skip hasn't reached the speaker's playhead yet.
    pub fn settling(&self, played: u64) -> bool {
        self.pending_drop > 0 || self.drops.iter().any(|(at, _)| *at > played)
    }
}

/// Shared between the encoder, HTTP clients and the sync loop.
#[derive(Default)]
pub struct SyncHub {
    /// Latest encoded position and when it was produced.
    pub head: Mutex<Option<(u64, std::time::Instant)>>,
    pub clients: Mutex<HashMap<IpAddr, ClientSync>>,
    /// Latest playback report per speaker: (currentTime s, received at).
    pub status: Mutex<HashMap<IpAddr, (f64, std::time::Instant)>>,
    pub names: Mutex<HashMap<IpAddr, String>>,
}

impl SyncHub {
    /// Stream position "now" at instant `t`.
    fn position_at(&self, t: std::time::Instant) -> Option<u64> {
        let (pts, at) = (*self.head.lock().unwrap())?;
        Some(if t >= at { pts + (t - at).as_nanos() as u64 } else { pts.saturating_sub((at - t).as_nanos() as u64) })
    }

    /// End-to-end delay of each speaker (capture → its output), in ns.
    pub fn latencies(&self) -> Vec<(IpAddr, i64, bool)> {
        let status = self.status.lock().unwrap();
        let clients = self.clients.lock().unwrap();
        let mut out = vec![];
        for (ip, (cur, at)) in status.iter() {
            if at.elapsed() > std::time::Duration::from_secs(4) {
                continue;
            }
            let Some(c) = clients.get(ip) else { continue };
            if *cur < 3.0 {
                continue; // still starting up; position reports are unreliable
            }
            let played = (*cur * 1e9) as u64;
            let (Some(pos), Some(now)) = (c.content_pos(played), self.position_at(*at)) else { continue };
            out.push((*ip, now as i64 - pos as i64, c.settling(played)));
        }
        out
    }
}

/// Keeps speakers that play independently (not as a Cast group) in step:
/// every speaker is brought down to the delay of the quickest one by
/// skipping MP3 frames in its feed, which makes it jump ahead without
/// stalling. Re-checked continuously to undo clock drift.
async fn sync_loop(hub: Arc<SyncHub>) {
    const TOLERANCE: i64 = 25_000_000; // 25 ms
    // Skipping withholds audio in real time; keep each step well inside a
    // speaker's buffer so it jumps ahead instead of running dry.
    const MAX_STEP: i64 = 400_000_000;
    let mut history: HashMap<IpAddr, Vec<i64>> = HashMap::new();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    loop {
        tick.tick().await;
        let lat = hub.latencies();
        if log::log_enabled!(log::Level::Trace) {
            let names = hub.names.lock().unwrap();
            let status = hub.status.lock().unwrap();
            let clients = hub.clients.lock().unwrap();
            for (ip, l, settling) in &lat {
                let c = &clients[ip];
                log::trace!(
                    "{}: latency {} ms, played {:.2}s, sent {:.2}s, skipped {} ms, pending {} ms{}",
                    names.get(ip).map(String::as_str).unwrap_or("?"),
                    l / 1_000_000,
                    status[ip].0,
                    c.sent as f64 / 1e9,
                    c.drops.iter().map(|d| d.1).sum::<u64>() / 1_000_000,
                    c.pending_drop / 1_000_000,
                    if *settling { " (settling)" } else { "" }
                );
            }
        }
        for (ip, l, settling) in &lat {
            if *settling {
                history.remove(ip); // measure afresh once the skip has landed
                continue;
            }
            let h = history.entry(*ip).or_default();
            h.push(*l);
            if h.len() > 5 {
                h.remove(0);
            }
        }
        history.retain(|ip, _| lat.iter().any(|(i, _, _)| i == ip));
        if lat.len() < 2 {
            continue;
        }
        // Median of recent samples smooths out status jitter.
        let med = |ip: &IpAddr| -> Option<i64> {
            let mut h = history.get(ip)?.clone();
            if h.len() < 3 {
                return None;
            }
            h.sort();
            Some(h[h.len() / 2])
        };
        let names = hub.names.lock().unwrap().clone();
        let name = |ip: &IpAddr| names.get(ip).cloned().unwrap_or_else(|| ip.to_string());
        let settled: Vec<(IpAddr, i64)> =
            lat.iter().filter(|(_, _, s)| !s).filter_map(|(ip, _, _)| Some((*ip, med(ip)?))).collect();
        if settled.len() < 2 || lat.iter().any(|(_, _, s)| *s) {
            continue; // wait for earlier corrections to reach the playheads
        }
        let target = settled.iter().map(|(_, l)| *l).min().unwrap();
        log::debug!(
            "cast sync: {}",
            settled.iter().map(|(ip, l)| format!("{} {:+} ms", name(ip), (l - target) / 1_000_000)).collect::<Vec<_>>().join(", ")
        );
        let mut clients = hub.clients.lock().unwrap();
        for (ip, l) in settled {
            let behind = l - target;
            if behind > TOLERANCE {
                if let Some(c) = clients.get_mut(&ip) {
                    let step = behind.min(MAX_STEP);
                    log::info!("cast sync: {} is {} ms behind; skipping {} ms", name(&ip), behind / 1_000_000, step / 1_000_000);
                    c.pending_drop += step as u64;
                    history.remove(&ip);
                }
            }
        }
    }
}

pub struct Streamer {
    pipeline: gst::Pipeline,
    tx: broadcast::Sender<Chunk>,
    pub hub: Arc<SyncHub>,
    sync: JoinHandle<()>,
    /// One HTTP listener per interface, bound to that interface so replies
    /// leave the way requests came in, even if a VPN route claims the
    /// device's subnet.
    listeners: Mutex<HashMap<String, JoinHandle<()>>>,
    token: String,
    allowed: Arc<Mutex<HashSet<IpAddr>>>,
}

/// TCP listener on [::]:port, optionally pinned to `iface` (SO_BINDTODEVICE;
/// allowed for unprivileged sockets since Linux 5.7).
fn bind_listener(iface: Option<&str>) -> Result<TcpListener> {
    let sock = tokio::net::TcpSocket::new_v6()?;
    sock.set_reuseaddr(true)?;
    if let Some(i) = iface {
        sock.bind_device(Some(i.as_bytes())).with_context(|| format!("binding stream socket to {i}"))?;
    }
    sock.bind(SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), HTTP_PORT))
        .with_context(|| format!("binding HTTP port {HTTP_PORT}"))?;
    Ok(sock.listen(64)?)
}

use crate::audio_out::pactl;

async fn unload_null_sinks() {
    let Ok(mods) = pactl(&["list", "short", "modules"]).await else { return };
    for line in mods.lines() {
        if line.contains("module-null-sink") && line.contains(&format!("sink_name={CAST_SINK}")) {
            if let Some(id) = line.split_whitespace().next() {
                let _ = pactl(&["unload-module", id]).await;
            }
        }
    }
}

/// Our address as seen from `peer` (the interface the kernel would route by).
pub async fn local_ip_for(peer: IpAddr) -> Result<IpAddr> {
    let bind: SocketAddr = if peer.is_ipv4() { "0.0.0.0:0".parse()? } else { "[::]:0".parse()? };
    let s = UdpSocket::bind(bind).await?;
    s.connect((peer, 9)).await?;
    Ok(s.local_addr()?.ip())
}

impl Streamer {
    pub async fn start() -> Result<Self> {
        gst::init()?;
        unload_null_sinks().await;
        pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={CAST_SINK}"),
            "sink_properties=device.description=Chromecast",
            "rate=44100",
            "channels=2",
        ])
        .await
        .context("creating the Chromecast null sink")?;


        let pipeline = gst::parse::launch(&format!(
            "pulsesrc device={CAST_SINK}.monitor client-name=Airway ! \
             audio/x-raw,rate=44100,channels=2 ! audioconvert ! \
             lamemp3enc target=bitrate bitrate=256 cbr=true ! mpegaudioparse ! \
             appsink name=out sync=false max-buffers=200 drop=true"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = pipeline.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
        let (tx, _) = broadcast::channel::<Chunk>(1024);
        let tx2 = tx.clone();
        let hub: Arc<SyncHub> = Default::default();
        let hub2 = hub.clone();
        std::thread::Builder::new().name("cast-encoder".into()).spawn(move || {
            let mut pos: u64 = 0;
            while let Ok(sample) = sink.pull_sample() {
                if let Some(buf) = sample.buffer() {
                    // mpegaudioparse gives frame durations (1152 samples).
                    let dur = buf.duration().map(|d| d.nseconds()).unwrap_or(26_122_449);
                    if let Ok(map) = buf.map_readable() {
                        let frame = Frame { pts: pos, dur, data: map.to_vec() };
                        pos += dur;
                        *hub2.head.lock().unwrap() = Some((pos, std::time::Instant::now()));
                        let _ = tx2.send(Arc::new(frame));
                    }
                }
            }
        })?;
        pipeline.set_state(gst::State::Playing).context("starting the cast encoder")?;

        let mut tok = [0u8; 12];
        openssl::rand::rand_bytes(&mut tok)?;
        let token: String = tok.iter().map(|b| format!("{b:02x}")).collect();
        let allowed: Arc<Mutex<HashSet<IpAddr>>> = Default::default();
        log::info!("cast stream encoder running");
        let sync = tokio::spawn(sync_loop(hub.clone()));
        Ok(Self { pipeline, tx, hub, sync, listeners: Mutex::new(HashMap::new()), token, allowed })
    }

    /// Stream URL for `device`, and allow that device to fetch it.
    pub async fn url_for(&self, device: IpAddr, iface: &str) -> Result<String> {
        {
            let mut l = self.listeners.lock().unwrap();
            if !l.contains_key(iface) {
                let listener = bind_listener(Some(iface)).or_else(|e| {
                    log::warn!("{e:#}; falling back to an unbound listener");
                    bind_listener(None)
                })?;
                log::info!("cast stream listening on port {HTTP_PORT} ({iface})");
                l.insert(
                    iface.to_string(),
                    tokio::spawn(serve(listener, self.tx.clone(), self.token.clone(), self.allowed.clone(), self.hub.clone())),
                );
            }
        }
        self.allowed.lock().unwrap().insert(device);
        let ip = match crate::net::iface_addr(iface, device) {
            Some(ip) => ip,
            None => local_ip_for(device).await?,
        };
        let host = match ip {
            IpAddr::V4(a) => a.to_string(),
            IpAddr::V6(a) => format!("[{a}]"),
        };
        Ok(format!("http://{host}:{HTTP_PORT}/{}.mp3", self.token))
    }

    pub fn revoke(&self, device: IpAddr) {
        self.allowed.lock().unwrap().remove(&device);
        self.hub.clients.lock().unwrap().remove(&device);
        self.hub.status.lock().unwrap().remove(&device);
    }

    pub async fn stop(self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        self.sync.abort();
        for (_, t) in self.listeners.lock().unwrap().drain() {
            t.abort();
        }
        unload_null_sinks().await;
        log::info!("cast stream stopped");
    }
}

async fn serve(
    listener: TcpListener,
    tx: broadcast::Sender<Chunk>,
    token: String,
    allowed: Arc<Mutex<HashSet<IpAddr>>>,
    hub: Arc<SyncHub>,
) {
    loop {
        let Ok((sock, peer)) = listener.accept().await else { continue };
        let rx = tx.subscribe();
        let ok = allowed.lock().unwrap().contains(&peer.ip().to_canonical());
        let token = token.clone();
        let hub = hub.clone();
        tokio::spawn(async move {
            if let Err(e) = client(sock, peer, rx, &token, ok, hub).await {
                log::debug!("cast client {peer}: {e}");
            }
        });
    }
}

async fn client(
    mut sock: TcpStream,
    peer: SocketAddr,
    mut rx: broadcast::Receiver<Chunk>,
    token: &str,
    allowed: bool,
    hub: Arc<SyncHub>,
) -> Result<()> {
    let _ = sock.set_nodelay(true);
    let mut req = Vec::new();
    let mut buf = [0u8; 1024];
    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), sock.read(&mut buf)).await??;
        if n == 0 || req.len() > 16384 {
            return Ok(());
        }
        req.extend_from_slice(&buf[..n]);
    }
    let req = String::from_utf8_lossy(&req);
    let mut first = req.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("");
    let path = first.next().unwrap_or("");
    if !allowed || path != format!("/{token}.mp3") {
        log::warn!("rejected stream request from {} for {path}", peer.ip().to_canonical());
        sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        return Ok(());
    }
    log::info!("{} started streaming", peer.ip().to_canonical());
    sock.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nCache-Control: no-cache, no-store\r\n\
          Access-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
    )
    .await?;
    if method == "HEAD" {
        return Ok(());
    }
    let ip = peer.ip().to_canonical();
    // A new connection (e.g. the device reconnected) starts a new timeline.
    hub.clients.lock().unwrap().insert(ip, ClientSync::default());
    loop {
        match rx.recv().await {
            Ok(chunk) => {
                let send = {
                    let mut clients = hub.clients.lock().unwrap();
                    let c = clients.entry(ip).or_default();
                    if c.first_pts.is_none() {
                        c.first_pts = Some(chunk.pts);
                        true
                    } else if c.pending_drop >= chunk.dur {
                        // Skip this frame: the speaker jumps ahead by its length.
                        c.pending_drop -= chunk.dur;
                        let at = c.sent;
                        match c.drops.last_mut() {
                            Some(last) if last.0 == at => last.1 += chunk.dur,
                            _ => c.drops.push((at, chunk.dur)),
                        }
                        false
                    } else if c.pending_drop >= chunk.dur / 2 {
                        // Less than a frame left: round to the nearest frame.
                        c.pending_drop = 0;
                        let at = c.sent;
                        match c.drops.last_mut() {
                            Some(last) if last.0 == at => last.1 += chunk.dur,
                            _ => c.drops.push((at, chunk.dur)),
                        }
                        false
                    } else {
                        c.pending_drop = 0;
                        true
                    }
                };
                if send {
                    sock.write_all(&chunk.data).await?;
                    if let Some(c) = hub.clients.lock().unwrap().get_mut(&ip) {
                        c.sent += chunk.dur;
                    }
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                // Lost frames shift this speaker ahead just like a skip.
                log::debug!("cast client lagged {n} chunks");
            }
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_position_accounts_for_skips_once_reached() {
        let c = ClientSync { first_pts: Some(1_000), sent: 10_000, drops: vec![(5_000, 300)], pending_drop: 0 };
        assert_eq!(c.content_pos(4_000), Some(5_000), "skip not reached yet");
        assert!(c.settling(4_000));
        assert_eq!(c.content_pos(6_000), Some(7_300), "skip reached: jumped ahead");
        assert!(!c.settling(6_000));
    }
}
