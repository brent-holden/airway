//! Screen capture for mirroring: the xdg-desktop-portal ScreenCast picker
//! (GNOME's normal "share your screen" dialog), a GStreamer pipeline that
//! encodes the screen + desktop audio to a live HLS stream, and a small HTTP
//! server that serves it only to the Apple TV.

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

pub const MIRROR_SINK: &str = "airway_mirror";
pub const HLS_PORT: u16 = 8091;

/// A granted screen-cast: PipeWire remote fd + node, kept alive with the
/// portal session.
pub struct ScreenCast {
    pub fd: OwnedFd,
    pub node: u32,
    _conn: Connection,
}

fn token() -> String {
    let mut b = [0u8; 6];
    let _ = openssl::rand::rand_bytes(&mut b);
    format!("airway{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())
}

/// Calls a portal method that returns a Request, and waits for its Response.
async fn portal_call(
    conn: &Connection,
    proxy: &Proxy<'_>,
    method: &str,
    args: impl serde::Serialize + zbus::zvariant::DynamicType,
    handle_token: &str,
) -> Result<HashMap<String, OwnedValue>> {
    let sender = conn.unique_name().context("no bus name")?.trim_start_matches(':').replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}");
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")?
        .member("Response")?
        .path(path.clone())?
        .build();
    let mut stream = MessageStream::for_match_rule(rule, conn, Some(4)).await?;
    let _: OwnedObjectPath = proxy.call(method, &args).await.with_context(|| format!("portal {method}"))?;
    // The portal answers once, with a Response signal on the request path.
    let Some(Ok(msg)) = stream.next().await else { bail!("no answer from the screen-sharing portal") };
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
    match code {
        0 => Ok(results),
        1 => bail!("screen sharing was cancelled"),
        _ => bail!("screen sharing failed"),
    }
}

/// Shows the screen/window picker and returns the chosen stream. Nothing is
/// remembered: the user picks a screen or window every time.
pub async fn pick_screen() -> Result<ScreenCast> {
    let conn = Connection::session().await?;
    let proxy = Proxy::new(&conn, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.ScreenCast").await?;

    let t = token();
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::from(t.clone()));
    opts.insert("session_handle_token", Value::from(token()));
    let r = portal_call(&conn, &proxy, "CreateSession", (opts,), &t).await?;
    let session: String = r.get("session_handle").and_then(|v| String::try_from(v.try_clone().ok()?).ok()).context("no session")?;
    let session_path = zbus::zvariant::ObjectPath::try_from(session.as_str())?;

    let t = token();
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::from(t.clone()));
    opts.insert("types", Value::from(1u32 | 2u32)); // monitor | window
    opts.insert("multiple", Value::from(false));
    opts.insert("cursor_mode", Value::from(2u32)); // embedded
    opts.insert("persist_mode", Value::from(0u32)); // ask every time
    portal_call(&conn, &proxy, "SelectSources", (&session_path, opts), &t).await?;

    let t = token();
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::from(t.clone()));
    let r = portal_call(&conn, &proxy, "Start", (&session_path, "", opts), &t).await?;
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
        r.get("streams").and_then(|v| v.try_clone().ok()).and_then(|v| v.try_into().ok()).context("no screen stream")?;
    let node = streams.first().context("no screen stream")?.0;

    let opts: HashMap<&str, Value> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = proxy.call("OpenPipeWireRemote", &(&session_path, opts)).await.context("opening the screen stream")?;
    Ok(ScreenCast { fd: fd.into(), node, _conn: conn })
}

/// Factor to correct GNOME's window crop rectangle by. With fractional
/// scaling GNOME draws a shared window at ceil(scale) but gives the window's
/// rectangle at the monitor scale, so cropping by it as-is keeps only part of
/// the window (at 125%: 1.25 vs 2, the top-left 62%). 1.0 when scales are whole.
async fn window_crop_scale() -> f64 {
    type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
    type Monitor = ((String, String, String, String), Vec<Mode>, HashMap<String, OwnedValue>);
    type Logical = (i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedValue>);
    let state = async {
        let conn = Connection::session().await?;
        let proxy = Proxy::new(&conn, "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig").await?;
        let (_, _, logical, _): (u32, Vec<Monitor>, Vec<Logical>, HashMap<String, OwnedValue>) = proxy.call("GetCurrentState", &()).await?;
        anyhow::Ok(logical)
    }
    .await;
    let max = match state {
        Ok(l) => l.iter().map(|m| m.2).fold(1.0f64, f64::max),
        Err(e) => {
            log::debug!("display scale unavailable: {e:#}");
            return 1.0;
        }
    };
    let f = max.ceil() / max;
    log::debug!("display scale {max}: window crop factor {f}");
    f
}

/// Crops a window stream to the window. GNOME sends window frames as large
/// buffers with the window's rectangle in a crop meta; this removes the meta
/// (so no later element applies it a second time, or wrongly) and sets the
/// `videocrop` element to the corrected rectangle instead.
fn install_window_crop(pipeline: &gst::Pipeline, scale: f64) {
    use gstreamer_video::{VideoCropMeta, VideoMeta};
    let (Some(src), Some(crop)) = (pipeline.by_name("src"), pipeline.by_name("crop")) else { return };
    let Some(pad) = src.static_pad("src") else { return };
    let current = Arc::new(Mutex::new((0i32, 0i32, 0i32, 0i32)));
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(gst::PadProbeData::Buffer(buf)) = info.data.as_mut() else { return gst::PadProbeReturn::Ok };
        let Some((x, y, w, h)) = buf.meta::<VideoCropMeta>().map(|m| m.rect()) else { return gst::PadProbeReturn::Ok };
        let Some((bw, bh)) = buf.meta::<VideoMeta>().map(|m| (m.width() as i32, m.height() as i32)) else { return gst::PadProbeReturn::Ok };
        if let Some(m) = buf.make_mut().meta_mut::<VideoCropMeta>() {
            m.remove().ok();
        }
        let sc = |v: u32| (v as f64 * scale).round() as i32;
        let (x, y) = (sc(x).min(bw - 2), sc(y).min(bh - 2));
        let (w, h) = (sc(w).clamp(2, bw - x), sc(h).clamp(2, bh - y));
        // left, top, right, bottom
        let want = (x, y, bw - x - w, bh - y - h);
        let mut cur = current.lock().unwrap();
        if *cur != want {
            log::debug!("window crop: {w}x{h} at {x},{y} of {bw}x{bh}");
            crop.set_property("left", want.0);
            crop.set_property("top", want.1);
            crop.set_property("right", want.2);
            crop.set_property("bottom", want.3);
            *cur = want;
        }
        gst::PadProbeReturn::Ok
    });
}

/// Best available H.264 encoder settings for low-latency streaming.
/// Screen-mirroring picture quality (Settings → Mirroring Quality).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    /// 720p, 30 fps, 4 Mbit/s: easier on busy Wi-Fi.
    Lighter,
    /// 1080p, 30 fps, 8 Mbit/s.
    #[default]
    Standard,
    /// 1080p, 60 fps, 12 Mbit/s: smoother motion.
    Smoother,
    /// 4K, 30 fps, 20 Mbit/s: sharpest, needs a fast network.
    Sharpest,
}

impl Quality {
    pub const ALL: [Quality; 4] = [Quality::Lighter, Quality::Standard, Quality::Smoother, Quality::Sharpest];

    /// (width, height, frames per second, kbit/s)
    pub fn params(self) -> (u32, u32, u32, u32) {
        match self {
            Quality::Lighter => (1280, 720, 30, 4000),
            Quality::Standard => (1920, 1080, 30, 8000),
            Quality::Smoother => (1920, 1080, 60, 12000),
            Quality::Sharpest => (3840, 2160, 30, 20000),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Quality::Lighter => "Lighter (720p): easier on busy Wi-Fi",
            Quality::Standard => "Standard (1080p)",
            Quality::Smoother => "Smoother (1080p, 60 fps)",
            Quality::Sharpest => "Sharpest (4K): needs a fast network",
        }
    }
}

/// The H.264 encoder at `kbps`, with a keyframe every second (`fps`
/// frames), which the 1-second HLS segments need.
fn encoder(fps: u32, kbps: u32) -> String {
    let has = |e: &str| gst::ElementFactory::find(e).is_some();
    if has("vah264enc") {
        format!("vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! vah264enc key-int-max={fps} b-frames=0 bitrate={kbps}")
    } else if has("x264enc") {
        format!("videoconvert ! x264enc tune=zerolatency speed-preset=veryfast key-int-max={fps} bitrate={kbps}")
    } else {
        format!("videoconvert ! openh264enc gop-size={fps} bitrate={}", kbps * 1000)
    }
}

pub struct Mirror {
    pipeline: gst::Pipeline,
    pub dir: PathBuf,
    http: JoinHandle<()>,
    pub token: String,
    allowed: Arc<Mutex<std::collections::HashSet<IpAddr>>>,
    stats: Arc<Stats>,
    _cast: Option<ScreenCast>,
}

/// What each TV has fetched, to tell "playing" from "can't reach us":
/// device -> (opened a connection, video segments served).
#[derive(Default)]
pub struct Stats {
    per: Mutex<std::collections::HashMap<IpAddr, (bool, u64)>>,
}

impl Stats {
    fn connected(&self, ip: IpAddr) {
        self.per.lock().unwrap().entry(ip).or_default().0 = true;
    }
    fn segment(&self, ip: IpAddr) {
        self.per.lock().unwrap().entry(ip).or_default().1 += 1;
    }
}

impl Mirror {
    /// Starts encoding. `video_src` is a GStreamer source description; for
    /// a real screen it's built from the portal stream.
    pub async fn start(cast: Option<ScreenCast>, test_pattern: bool, iface: &str) -> Result<Self> {
        Self::start_with(cast, test_pattern, iface, Quality::default()).await
    }

    /// Like `start`, at a chosen picture quality.
    pub async fn start_with(cast: Option<ScreenCast>, test_pattern: bool, iface: &str, quality: Quality) -> Result<Self> {
        gst::init()?;
        let gpu = gst::ElementFactory::find("vah264enc").is_some();
        // 4K needs the GPU: the CPU can't scale that fast enough.
        let quality = if quality == Quality::Sharpest && !gpu {
            log::warn!("4K mirroring needs a GPU video encoder (VA-API); using Standard");
            Quality::Standard
        } else {
            quality
        };
        let (width, height, fps, kbps) = quality.params();
        let dir = std::env::temp_dir().join(format!("airway-mirror-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let src = match (&cast, test_pattern) {
            (Some(c), _) => format!(
                "pipewiresrc name=src fd={} path={} do-timestamp=true keepalive-time=1000 always-copy=true ! videocrop name=crop",
                c.fd.as_raw_fd(),
                c.node
            ),
            (None, true) => "videotestsrc is-live=true pattern=ball ! timeoverlay font-desc=\"Sans 64\"".into(),
            (None, false) => bail!("no video source"),
        };
        // Scale to the chosen size (letterboxed): on the CPU, as always for
        // up to 1080p, or on the GPU straight into its encoder for 4K.
        let scale_encode = if quality == Quality::Sharpest {
            format!(
                "videorate ! video/x-raw,framerate={fps}/1 ! vapostproc add-borders=true ! \
                 video/x-raw(memory:VAMemory),format=NV12,width={width},height={height},pixel-aspect-ratio=1/1 ! \
                 vah264enc key-int-max={fps} b-frames=0 bitrate={kbps}"
            )
        } else {
            format!(
                "videoconvert ! videoscale add-borders=true ! video/x-raw,width={width},height={height},pixel-aspect-ratio=1/1 ! \
                 videorate ! video/x-raw,framerate={fps}/1 ! {}",
                encoder(fps, kbps)
            )
        };
        let desc = format!(
            "{src} ! queue leaky=downstream max-size-buffers=2 ! {scale_encode} ! h264parse config-interval=-1 ! queue ! hls.video \
             pulsesrc device={MIRROR_SINK}.monitor client-name=Airway ! audioconvert ! audioresample ! \
             audio/x-raw,rate=48000,channels=2 ! avenc_aac bitrate=160000 ! aacparse ! queue ! hls.audio \
             hlssink2 name=hls target-duration=1 playlist-length=4 max-files=10 send-keyframe-requests=true \
             location={dir}/seg%05d.ts playlist-location={dir}/live.m3u8",
            dir = dir.display()
        );
        log::debug!("mirror pipeline: {desc}");
        let pipeline = gst::parse::launch(&desc)?.downcast::<gst::Pipeline>().unwrap();
        if cast.is_some() {
            let scale = window_crop_scale().await;
            install_window_crop(&pipeline, scale);
        }
        pipeline.set_state(gst::State::Playing).context("starting the screen encoder")?;

        let mut t = [0u8; 12];
        openssl::rand::rand_bytes(&mut t)?;
        let token: String = t.iter().map(|b| format!("{b:02x}")).collect();
        let allowed: Arc<Mutex<std::collections::HashSet<IpAddr>>> = Default::default();
        let sock = tokio::net::TcpSocket::new_v6()?;
        sock.set_reuseaddr(true)?;
        if !iface.is_empty() {
            let _ = sock.bind_device(Some(iface.as_bytes()));
        }
        sock.bind(SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), HLS_PORT))
            .with_context(|| format!("binding HTTP port {HLS_PORT}"))?;
        let listener = sock.listen(16)?;
        let stats: Arc<Stats> = Default::default();
        let http = tokio::spawn(serve(listener, dir.clone(), token.clone(), allowed.clone(), stats.clone()));
        Ok(Self { pipeline, dir, http, token, allowed, stats, _cast: cast })
    }

    /// Whether `device` has connected, and how many video segments it fetched.
    pub fn fetched(&self, device: IpAddr) -> (bool, u64) {
        self.stats.per.lock().unwrap().get(&device.to_canonical()).copied().unwrap_or_default()
    }

    /// Lets `device` fetch the stream (alongside any others) and returns
    /// the playlist URL.
    pub fn url_for(&self, device: IpAddr, local: IpAddr) -> String {
        self.allowed.lock().unwrap().insert(device.to_canonical());
        let host = match local {
            IpAddr::V4(a) => a.to_string(),
            IpAddr::V6(a) => format!("[{a}]"),
        };
        format!("http://{host}:{HLS_PORT}/{}/live.m3u8", self.token)
    }

    /// Waits until the first segments exist (Apple TV needs a playlist).
    pub async fn wait_ready(&self) -> Result<()> {
        for _ in 0..80 {
            if let Ok(p) = std::fs::read_to_string(self.dir.join("live.m3u8"))
                && p.matches("#EXTINF").count() >= 2 {
                return Ok(());
            }
            if let Some(bus) = self.pipeline.bus()
                && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
                    && let gst::MessageView::Error(e) = msg.view() {
                    bail!("screen encoder: {}", e.error());
                }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        bail!("the screen encoder produced no video")
    }

    /// Stops letting `device` fetch the stream.
    pub fn forget(&self, device: IpAddr) {
        self.allowed.lock().unwrap().remove(&device.to_canonical());
        self.stats.per.lock().unwrap().remove(&device.to_canonical());
    }

    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        self.http.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn serve(listener: TcpListener, dir: PathBuf, token: String, allowed: Arc<Mutex<std::collections::HashSet<IpAddr>>>, stats: Arc<Stats>) {
    // Connections live in this set so that stopping the server (aborting this
    // task) also closes them. The Apple TV keeps its HTTP connection alive
    // across sessions; a stale handler would answer the next session's
    // requests with the old token (403).
    let mut conns = tokio::task::JoinSet::new();
    loop {
        let (sock, peer) = tokio::select! {
            r = listener.accept() => match r { Ok(v) => v, Err(_) => continue },
            Some(_) = conns.join_next(), if !conns.is_empty() => continue,
        };
        let ip = peer.ip().to_canonical();
        let ok = allowed.lock().unwrap().contains(&ip) || ip.is_loopback();
        log::info!("mirror stream: connection from {ip}{}", if ok { "" } else { " (not allowed)" });
        if ok {
            stats.connected(ip);
        }
        let (dir, token, stats) = (dir.clone(), token.clone(), stats.clone());
        conns.spawn(async move {
            if let Err(e) = handle(sock, ok, &dir, &token, ip, &stats).await {
                log::debug!("mirror stream client {ip}: {e}");
            }
        });
    }
}

async fn handle(mut sock: TcpStream, allowed: bool, dir: &std::path::Path, token: &str, ip: IpAddr, stats: &Stats) -> Result<()> {
    // Keep-alive: AVPlayer reuses the connection for playlist + segments.
    let mut buf = vec![];
    loop {
        let mut chunk = [0u8; 2048];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tokio::time::timeout(std::time::Duration::from_secs(30), sock.read(&mut chunk)).await??;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let req = String::from_utf8_lossy(&buf[..end]).to_string();
        buf.drain(..end + 4);
        let mut first = req.lines().next().unwrap_or("").split_whitespace();
        let method = first.next().unwrap_or("").to_string();
        let path = first.next().unwrap_or("").to_string();
        let range = req.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("range:").map(|v| v.trim().to_string()));
        let file = path.strip_prefix(&format!("/{token}/")).filter(|f| !f.contains('/') && !f.contains(".."));
        let (status, ctype, body) = match (allowed, file) {
            (true, Some(f)) => match tokio::fs::read(dir.join(f)).await {
                Ok(b) => {
                    let ct = if f.ends_with(".m3u8") {
                        "application/vnd.apple.mpegurl"
                    } else if f.ends_with(".mp4") {
                        "video/mp4"
                    } else {
                        "video/mp2t"
                    };
                    if f.ends_with(".ts") {
                        stats.segment(ip);
                    }
                    ("200 OK", ct, b)
                }
                Err(_) => ("404 Not Found", "text/plain", vec![]),
            },
            _ => ("403 Forbidden", "text/plain", vec![]),
        };
        // Byte ranges (AVPlayer asks for them).
        let (status, body, extra) = match (status, range.as_deref().and_then(parse_range)) {
            ("200 OK", Some((start, end))) if start < body.len() => {
                let end = end.unwrap_or(body.len() - 1).min(body.len() - 1);
                let part = body[start..=end].to_vec();
                ("206 Partial Content", part, format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()))
            }
            (s, _) => (s, body, String::new()),
        };
        log::debug!("mirror stream: {ip} {method} {path}{} -> {status} ({} bytes)", range.as_deref().map(|r| format!(" [{r}]")).unwrap_or_default(), body.len());
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n{extra}Accept-Ranges: bytes\r\n\
             Cache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).await?;
        if method != "HEAD" {
            sock.write_all(&body).await?;
        }
    }
}

/// "bytes=START-[END]"
fn parse_range(v: &str) -> Option<(usize, Option<usize>)> {
    let r = v.strip_prefix("bytes=")?;
    let (a, b) = r.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn get(port: u16, path: &str) -> String {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = vec![];
        let _ = tokio::time::timeout(std::time::Duration::from_millis(300), s.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    /// The stream server: only allowed TVs (and loopback) get files, only
    /// under the token, and fetches are counted per TV.
    #[tokio::test]
    async fn serves_allowed_tvs_and_counts_per_tv() {
        let dir = std::env::temp_dir().join(format!("airway-capture-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("live.m3u8"), "#EXTM3U\n").unwrap();
        std::fs::write(dir.join("seg00001.ts"), vec![0x47u8; 188]).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let allowed: Arc<Mutex<std::collections::HashSet<IpAddr>>> = Default::default();
        let stats: Arc<Stats> = Default::default();
        let task = tokio::spawn(serve(listener, dir.clone(), "tok".into(), allowed.clone(), stats.clone()));

        // Loopback is allowed (local tests); right token required.
        assert!(get(port, "/tok/live.m3u8").await.starts_with("HTTP/1.1 200"));
        assert!(get(port, "/tok/seg00001.ts").await.starts_with("HTTP/1.1 200"));
        assert!(get(port, "/wrong/live.m3u8").await.starts_with("HTTP/1.1 403"));
        assert!(get(port, "/tok/../secret").await.starts_with("HTTP/1.1 403"));
        assert!(get(port, "/tok/missing.ts").await.starts_with("HTTP/1.1 404"));
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let (connected, segments) = stats.per.lock().unwrap().get(&lo).copied().unwrap();
        assert!(connected);
        assert_eq!(segments, 1);
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_presets() {
        assert_eq!(Quality::default(), Quality::Standard);
        assert_eq!(Quality::Standard.params(), (1920, 1080, 30, 8000));
        assert_eq!(Quality::Sharpest.params().0, 3840);
        // Saved as words in the config file.
        assert_eq!(serde_json::to_string(&Quality::Smoother).unwrap(), "\"smoother\"");
        assert_eq!(serde_json::from_str::<Quality>("\"lighter\"").unwrap(), Quality::Lighter);
        // A keyframe each second: the GOP is the frame rate.
        gst::init().unwrap();
        assert!(encoder(60, 12000).contains("60"));
    }

    #[test]
    fn byte_ranges() {
        assert_eq!(parse_range("bytes=0-99"), Some((0, Some(99))));
        assert_eq!(parse_range("bytes=100-"), Some((100, None)));
        assert_eq!(parse_range("items=1-2"), None);
    }
}
