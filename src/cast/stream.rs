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

type Chunk = Arc<Vec<u8>>;

pub struct Streamer {
    pipeline: gst::Pipeline,
    tx: broadcast::Sender<Chunk>,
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

async fn pactl(args: &[&str]) -> Result<String> {
    let out = tokio::process::Command::new("pactl").args(args).output().await?;
    if !out.status.success() {
        anyhow::bail!("pactl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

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

/// Our address on `iface` in the same family as `peer`. Preferred over the
/// routing table, which may point at a VPN (e.g. a Tailscale subnet route
/// covering another VLAN of the home network).
pub async fn iface_ip(iface: &str, peer: IpAddr) -> Option<IpAddr> {
    let fam = if peer.is_ipv4() { "-4" } else { "-6" };
    let out = tokio::process::Command::new("ip").args([fam, "-o", "addr", "show", "dev", iface, "scope", "global"]).output().await.ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            it.position(|w| w == "inet" || w == "inet6")?;
            it.next()?.split('/').next()?.parse::<IpAddr>().ok()
        })
        .next()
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
        let (tx, _) = broadcast::channel::<Chunk>(512);
        let tx2 = tx.clone();
        std::thread::Builder::new().name("cast-encoder".into()).spawn(move || {
            while let Ok(sample) = sink.pull_sample() {
                if let Some(buf) = sample.buffer() {
                    if let Ok(map) = buf.map_readable() {
                        let _ = tx2.send(Arc::new(map.to_vec()));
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
        Ok(Self { pipeline, tx, listeners: Mutex::new(HashMap::new()), token, allowed })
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
                l.insert(iface.to_string(), tokio::spawn(serve(listener, self.tx.clone(), self.token.clone(), self.allowed.clone())));
            }
        }
        self.allowed.lock().unwrap().insert(device);
        let ip = match iface_ip(iface, device).await {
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
    }

    pub async fn stop(self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        for (_, t) in self.listeners.lock().unwrap().drain() {
            t.abort();
        }
        unload_null_sinks().await;
        log::info!("cast stream stopped");
    }
}

async fn serve(listener: TcpListener, tx: broadcast::Sender<Chunk>, token: String, allowed: Arc<Mutex<HashSet<IpAddr>>>) {
    loop {
        let Ok((sock, peer)) = listener.accept().await else { continue };
        let rx = tx.subscribe();
        let ok = allowed.lock().unwrap().contains(&peer.ip().to_canonical());
        let token = token.clone();
        tokio::spawn(async move {
            if let Err(e) = client(sock, peer, rx, &token, ok).await {
                log::debug!("cast client {peer}: {e}");
            }
        });
    }
}

async fn client(mut sock: TcpStream, peer: SocketAddr, mut rx: broadcast::Receiver<Chunk>, token: &str, allowed: bool) -> Result<()> {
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
    loop {
        match rx.recv().await {
            Ok(chunk) => sock.write_all(&chunk).await?,
            Err(broadcast::error::RecvError::Lagged(n)) => log::debug!("cast client lagged {n} chunks"),
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}
