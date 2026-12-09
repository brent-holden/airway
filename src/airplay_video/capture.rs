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
    while let Some(Ok(msg)) = stream.next().await {
        let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
        return match code {
            0 => Ok(results),
            1 => bail!("screen sharing was cancelled"),
            _ => bail!("screen sharing failed"),
        };
    }
    bail!("no answer from the screen-sharing portal")
}

/// Shows the screen/window picker and returns the chosen stream.
/// `restore` remembers the last choice (portal restore token).
pub async fn pick_screen(restore: Option<String>) -> Result<(ScreenCast, Option<String>)> {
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
    opts.insert("persist_mode", Value::from(2u32)); // until revoked
    if let Some(rt) = &restore {
        opts.insert("restore_token", Value::from(rt.clone()));
    }
    portal_call(&conn, &proxy, "SelectSources", (&session_path, opts), &t).await?;

    let t = token();
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::from(t.clone()));
    let r = portal_call(&conn, &proxy, "Start", (&session_path, "", opts), &t).await?;
    let new_restore = r.get("restore_token").and_then(|v| String::try_from(v.try_clone().ok()?).ok());
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
        r.get("streams").and_then(|v| v.try_clone().ok()).and_then(|v| v.try_into().ok()).context("no screen stream")?;
    let node = streams.first().context("no screen stream")?.0;

    let opts: HashMap<&str, Value> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = proxy.call("OpenPipeWireRemote", &(&session_path, opts)).await.context("opening the screen stream")?;
    Ok((ScreenCast { fd: fd.into(), node, _conn: conn }, new_restore))
}

/// Best available H.264 encoder settings for low-latency streaming.
fn encoder() -> String {
    let has = |e: &str| gst::ElementFactory::find(e).is_some();
    if has("vah264enc") {
        "vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! vah264enc key-int-max=30 b-frames=0 bitrate=8000".into()
    } else if has("x264enc") {
        "videoconvert ! x264enc tune=zerolatency speed-preset=veryfast key-int-max=30 bitrate=8000".into()
    } else {
        "videoconvert ! openh264enc gop-size=30 bitrate=8000000".into()
    }
}

pub struct Mirror {
    pipeline: gst::Pipeline,
    pub dir: PathBuf,
    http: JoinHandle<()>,
    pub token: String,
    allowed: Arc<Mutex<Option<IpAddr>>>,
    _cast: Option<ScreenCast>,
}

impl Mirror {
    /// Starts encoding. `video_src` is a GStreamer source description; for
    /// a real screen it's built from the portal stream.
    pub async fn start(cast: Option<ScreenCast>, test_pattern: bool, iface: &str) -> Result<Self> {
        gst::init()?;
        let dir = std::env::temp_dir().join(format!("airway-mirror-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let src = match (&cast, test_pattern) {
            (Some(c), _) => format!(
                "pipewiresrc fd={} path={} do-timestamp=true keepalive-time=1000 always-copy=true",
                c.fd.as_raw_fd(),
                c.node
            ),
            (None, true) => "videotestsrc is-live=true pattern=ball ! timeoverlay font-desc=\"Sans 64\"".into(),
            (None, false) => bail!("no video source"),
        };
        let desc = format!(
            "{src} ! queue leaky=downstream max-size-buffers=2 ! videoconvert ! videoscale add-borders=true ! \
             video/x-raw,width=1920,height=1080,pixel-aspect-ratio=1/1 ! videorate ! video/x-raw,framerate=30/1 ! \
             {enc} ! h264parse config-interval=-1 ! queue ! hls.video \
             pulsesrc device={MIRROR_SINK}.monitor client-name=Airway ! audioconvert ! audioresample ! \
             audio/x-raw,rate=48000,channels=2 ! avenc_aac bitrate=160000 ! aacparse ! queue ! hls.audio \
             hlssink2 name=hls target-duration=1 playlist-length=4 max-files=10 send-keyframe-requests=true \
             location={dir}/seg%05d.ts playlist-location={dir}/live.m3u8",
            enc = encoder(),
            dir = dir.display()
        );
        log::debug!("mirror pipeline: {desc}");
        let pipeline = gst::parse::launch(&desc)?.downcast::<gst::Pipeline>().unwrap();
        pipeline.set_state(gst::State::Playing).context("starting the screen encoder")?;

        let mut t = [0u8; 12];
        openssl::rand::rand_bytes(&mut t)?;
        let token: String = t.iter().map(|b| format!("{b:02x}")).collect();
        let allowed: Arc<Mutex<Option<IpAddr>>> = Default::default();
        let sock = tokio::net::TcpSocket::new_v6()?;
        sock.set_reuseaddr(true)?;
        if !iface.is_empty() {
            let _ = sock.bind_device(Some(iface.as_bytes()));
        }
        sock.bind(SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), HLS_PORT))
            .with_context(|| format!("binding HTTP port {HLS_PORT}"))?;
        let listener = sock.listen(16)?;
        let http = tokio::spawn(serve(listener, dir.clone(), token.clone(), allowed.clone()));
        Ok(Self { pipeline, dir, http, token, allowed, _cast: cast })
    }

    /// Lets `device` fetch the stream and returns the playlist URL.
    pub fn url_for(&self, device: IpAddr, local: IpAddr) -> String {
        *self.allowed.lock().unwrap() = Some(device);
        let host = match local {
            IpAddr::V4(a) => a.to_string(),
            IpAddr::V6(a) => format!("[{a}]"),
        };
        format!("http://{host}:{HLS_PORT}/{}/live.m3u8", self.token)
    }

    /// Waits until the first segments exist (Apple TV needs a playlist).
    pub async fn wait_ready(&self) -> Result<()> {
        for _ in 0..80 {
            if let Ok(p) = std::fs::read_to_string(self.dir.join("live.m3u8")) {
                if p.matches("#EXTINF").count() >= 2 {
                    return Ok(());
                }
            }
            if let Some(bus) = self.pipeline.bus() {
                if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
                    if let gst::MessageView::Error(e) = msg.view() {
                        bail!("screen encoder: {}", e.error());
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        bail!("the screen encoder produced no video")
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

async fn serve(listener: TcpListener, dir: PathBuf, token: String, allowed: Arc<Mutex<Option<IpAddr>>>) {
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
        let ok = *allowed.lock().unwrap() == Some(ip) || ip.is_loopback();
        log::info!("mirror stream: connection from {ip}{}", if ok { "" } else { " (not allowed)" });
        let (dir, token) = (dir.clone(), token.clone());
        conns.spawn(async move {
            if let Err(e) = handle(sock, ok, &dir, &token, ip).await {
                log::debug!("mirror stream client {ip}: {e}");
            }
        });
    }
}

async fn handle(mut sock: TcpStream, allowed: bool, dir: &std::path::Path, token: &str, ip: IpAddr) -> Result<()> {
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
