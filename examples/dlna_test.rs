//! End-to-end test of the DLNA renderer without the tray or a window: starts
//! the real renderer (SSDP + HTTP on 7200) with a headless player, serves a
//! generated test tone over HTTP, then acts like an Android controller:
//! M-SEARCH, read the description, subscribe to events, SetAVTransportURI,
//! Play, position, Pause, Seek, volume, queue a next track, Stop.
//!
//!   cargo run --example dlna_test
//!
//! Needs nothing else on TCP 7200.

use airway::dlna::{self, xml};
use airway::receiver::access::{Access, Decision, Prompt};
use airway::receiver::{Floor, ReceiverEvent, UiRequest};
use anyhow::{Context, Result, bail, ensure};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

const BASE: &str = "127.0.0.1:7200";

/// A 6-second WAV tone, made with GStreamer.
fn make_tone() -> Result<Vec<u8>> {
    let path = std::env::temp_dir().join(format!("airway-dlna-test-{}.wav", std::process::id()));
    let p = gst::parse::launch(&format!(
        "audiotestsrc num-buffers=258 samplesperbuffer=1024 ! audio/x-raw,rate=44100,channels=2 ! wavenc ! filesink location={}",
        path.display()
    ))?;
    p.set_state(gst::State::Playing)?;
    p.bus().unwrap().timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Eos, gst::MessageType::Error]);
    p.set_state(gst::State::Null)?;
    let b = std::fs::read(&path)?;
    let _ = std::fs::remove_file(&path);
    Ok(b)
}

/// Serves the tone at /tone.wav and /next.wav (with Range support, which
/// souphttpsrc uses when seeking).
async fn media_server(tone: Arc<Vec<u8>>) -> Result<u16> {
    let l = TcpListener::bind("127.0.0.1:0").await?;
    let port = l.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let tone = tone.clone();
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = BufReader::new(r);
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut range = None;
                    loop {
                        let mut h = String::new();
                        if r.read_line(&mut h).await.unwrap_or(0) == 0 {
                            return;
                        }
                        if h.trim().is_empty() {
                            break;
                        }
                        if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                            range = v.trim().split('-').next().and_then(|x| x.parse::<usize>().ok());
                        }
                    }
                    let head = line.starts_with("HEAD");
                    let start = range.unwrap_or(0).min(tone.len());
                    let body = &tone[start..];
                    let status = if range.is_some() {
                        format!("206 Partial Content\r\nContent-Range: bytes {start}-{}/{}", tone.len() - 1, tone.len())
                    } else {
                        "200 OK".into()
                    };
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: audio/wav\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    if w.write_all(hdr.as_bytes()).await.is_err() || (!head && w.write_all(body).await.is_err()) {
                        return;
                    }
                }
            });
        }
    });
    Ok(port)
}

/// Stands in for the GTK thread: plays OpenMedia requests with a headless
/// playbin and reports end of stream.
fn fake_ui(rx: async_channel::Receiver<UiRequest>, log: Arc<Mutex<Vec<String>>>) {
    std::thread::spawn(move || {
        let mut current: Option<(u64, gst::Element)> = None;
        while let Ok(req) = rx.recv_blocking() {
            match req {
                UiRequest::OpenMedia { owner, title, url, kind, on_end, reply } => {
                    if let Some((_, e)) = current.take() {
                        let _ = e.set_state(gst::State::Null);
                    }
                    log.lock().unwrap().push(format!("open {kind:?} {title}"));
                    let pb = gst::ElementFactory::make("playbin")
                        .property("uri", &url)
                        .property("audio-sink", gst::ElementFactory::make("fakesink").property("sync", true).build().unwrap())
                        .property("video-sink", gst::ElementFactory::make("fakesink").build().unwrap())
                        .build()
                        .unwrap();
                    pb.set_state(gst::State::Playing).unwrap();
                    let bus = pb.bus().unwrap();
                    std::thread::spawn(move || {
                        for msg in bus.iter_timed(gst::ClockTime::NONE) {
                            match msg.view() {
                                gst::MessageView::Eos(_) => return on_end(None),
                                gst::MessageView::Error(e) => return on_end(Some(e.error().to_string())),
                                _ => {}
                            }
                        }
                    });
                    current = Some((owner, pb.clone()));
                    let _ = reply.send(Some(pb));
                }
                UiRequest::CloseVideo { owner } => {
                    if owner.is_none() || current.as_ref().map(|c| c.0) == owner {
                        if let Some((_, e)) = current.take() {
                            let _ = e.set_state(gst::State::Null);
                            log.lock().unwrap().push("close".into());
                        }
                    }
                }
                _ => {}
            }
        }
    });
}

async fn http(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Result<(u16, String, String)> {
    let mut s = TcpStream::connect(BASE).await?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {BASE}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).await?;
    let mut raw = vec![];
    s.read_to_end(&mut raw).await?;
    let out = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = out.split_once("\r\n\r\n").context("bad response")?;
    let status = head.split_whitespace().nth(1).context("no status")?.parse()?;
    Ok((status, head.to_string(), body.to_string()))
}

async fn soap(svc: &str, action: &str, args: &str) -> Result<(u16, String)> {
    let urn = format!("urn:schemas-upnp-org:service:{svc}:1");
    let body = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
         <u:{action} xmlns:u=\"{urn}\">{args}</u:{action}></s:Body></s:Envelope>"
    );
    let sa = format!("\"{urn}#{action}\"");
    let (st, _, b) = http(
        "POST",
        &format!("/ctl/{svc}"),
        &[("SOAPACTION", &sa), ("Content-Type", "text/xml; charset=\"utf-8\""), ("User-Agent", "Android/14 UPnP/1.0 DlnaTest/1.0")],
        &body,
    )
    .await?;
    Ok((st, b))
}

async fn ok(svc: &str, action: &str, args: &str) -> Result<String> {
    let (st, b) = soap(svc, action, args).await?;
    ensure!(st == 200, "{action}: HTTP {st}: {b}");
    Ok(b)
}

async fn transport_state() -> Result<String> {
    let b = ok("AVTransport", "GetTransportInfo", "<InstanceID>0</InstanceID>").await?;
    xml::element(&b, "CurrentTransportState").context("no state")
}

async fn position() -> Result<(String, String)> {
    let b = ok("AVTransport", "GetPositionInfo", "<InstanceID>0</InstanceID>").await?;
    Ok((xml::element(&b, "RelTime").unwrap_or_default(), xml::element(&b, "TrackDuration").unwrap_or_default()))
}

fn step(s: &str) {
    println!("✔ {s}");
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    gst::init()?;
    let tone = Arc::new(make_tone()?);
    let media = media_server(tone).await?;
    let (ui_tx, ui_rx) = async_channel::unbounded();
    let ui_log = Arc::new(Mutex::new(vec![]));
    fake_ui(ui_rx, ui_log.clone());
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let floor = Arc::new(Floor::default());
    // "Allow this device?": answered Allow, and counted.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<Prompt>();
    let asked: Arc<Mutex<Vec<String>>> = Default::default();
    let a = asked.clone();
    tokio::spawn(async move {
        while let Some(p) = prompt_rx.recv().await {
            a.lock().unwrap().push(p.name.clone());
            let _ = p.reply.send(Decision::AllowOnce);
        }
    });
    let access = Arc::new(Access::new(true, Some(prompt_tx)));
    let _r = dlna::Renderer::start("Airway DLNA test", floor.clone(), access, ev_tx, ui_tx).await?;

    // 1. SSDP search, as a controller would.
    let u = UdpSocket::bind("0.0.0.0:0").await?;
    let search = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
    u.send_to(search.as_bytes(), "239.255.255.250:1900").await?;
    let mut buf = [0u8; 1500];
    let mut location = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while location.is_none() {
        let Ok(Ok((n, _))) = tokio::time::timeout_at(deadline, u.recv_from(&mut buf)).await else { break };
        let m = String::from_utf8_lossy(&buf[..n]);
        if m.contains("Airway/") {
            location = m.lines().find_map(|l| l.strip_prefix("LOCATION: ").map(str::to_string));
        }
    }
    match &location {
        Some(l) => step(&format!("SSDP multicast search answered: {l}")),
        None => println!("✘ no answer to the multicast search (is UDP 1900 open in the firewall?)"),
    }
    // Unicast search on loopback (never firewalled) checks the SSDP handler.
    u.send_to(search.replace("239.255.255.250", "127.0.0.1").as_bytes(), "127.0.0.1:1900").await?;
    let (n, _) = tokio::time::timeout(Duration::from_secs(3), u.recv_from(&mut buf)).await.context("no SSDP answer on loopback")??;
    let m = String::from_utf8_lossy(&buf[..n]);
    ensure!(m.starts_with("HTTP/1.1 200 OK") && m.contains("LOCATION: http://127.0.0.1:7200/description.xml"), "SSDP reply: {m}");
    step("SSDP search answered over loopback");

    // 2. Description and service descriptions.
    let (st, _, desc) = http("GET", "/description.xml", &[], "").await?;
    ensure!(st == 200 && desc.contains("MediaRenderer:1") && desc.contains("Airway DLNA test"), "description");
    for s in ["AVTransport", "RenderingControl", "ConnectionManager"] {
        let (st, _, b) = http("GET", &format!("/{s}.xml"), &[], "").await?;
        ensure!(st == 200 && b.contains("<actionList>"), "{s} SCPD");
    }
    let (st, _, _) = http("GET", "/icon.png", &[], "").await?;
    ensure!(st == 200, "icon");
    step("description, SCPDs and icon served");

    // 3. Subscribe to AVTransport events.
    let cb = TcpListener::bind("127.0.0.1:0").await?;
    let cb_port = cb.local_addr()?.port();
    let events: Arc<Mutex<Vec<String>>> = Default::default();
    let ev = events.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = cb.accept().await {
            let mut s = s;
            let mut data = vec![0u8; 65536];
            let mut got = 0;
            // Read until the body (Content-Length) is complete.
            loop {
                let Ok(n) = s.read(&mut data[got..]).await else { break };
                if n == 0 {
                    break;
                }
                got += n;
                let t = String::from_utf8_lossy(&data[..got]);
                if let Some((h, b)) = t.split_once("\r\n\r\n") {
                    let len: usize = h
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                        .unwrap_or(0);
                    if b.len() >= len {
                        break;
                    }
                }
            }
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
            ev.lock().unwrap().push(String::from_utf8_lossy(&data[..got]).into_owned());
        }
    });
    let callback = format!("<http://127.0.0.1:{cb_port}/evt>");
    let (st, head, _) = http("SUBSCRIBE", "/evt/AVTransport", &[("CALLBACK", &callback), ("NT", "upnp:event"), ("TIMEOUT", "Second-300")], "").await?;
    ensure!(st == 200 && head.contains("SID: uuid:"), "subscribe: {head}");
    let sid = head.lines().find_map(|l| l.strip_prefix("SID: ")).unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(400)).await;
    ensure!(events.lock().unwrap().iter().any(|e| e.contains("SEQ: 0") && e.contains("NO_MEDIA_PRESENT")), "initial event");
    step("subscribed; initial event says NO_MEDIA_PRESENT");

    let (st, _, _) = http("SUBSCRIBE", "/evt/AVTransport", &[("CALLBACK", "<http://10.9.9.9:4000/evt>"), ("NT", "upnp:event")], "").await?;
    ensure!(st == 412, "callback to another host must be refused (got {st})");
    step("event callback to a third host refused");

    // 4. Refuses local files.
    let (st, b) = soap("AVTransport", "SetAVTransportURI", "<InstanceID>0</InstanceID><CurrentURI>file:///etc/passwd</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>").await?;
    ensure!(st == 500 && b.contains("<errorCode>714</errorCode>"), "file:// must be refused");
    step("file:// URI refused");

    // 5. Set URI + Play.
    let meta = xml::escape(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\"><item id=\"1\" parentID=\"0\" restricted=\"1\">\
         <dc:title>Test tone</dc:title><upnp:class>object.item.audioItem.musicTrack</upnp:class>\
         <res protocolInfo=\"http-get:*:audio/wav:*\">x</res></item></DIDL-Lite>",
    );
    let uri = format!("http://127.0.0.1:{media}/tone.wav");
    ok("AVTransport", "SetAVTransportURI", &format!("<InstanceID>0</InstanceID><CurrentURI>{uri}</CurrentURI><CurrentURIMetaData>{meta}</CurrentURIMetaData>")).await?;
    ensure!(transport_state().await? == "STOPPED", "STOPPED after SetAVTransportURI");
    ensure!(*asked.lock().unwrap() == vec!["DlnaTest".to_string()], "asked {:?}", asked.lock().unwrap());
    step("asked once whether DlnaTest may play (answered Allow)");
    ok("AVTransport", "Play", "<InstanceID>0</InstanceID><Speed>1</Speed>").await?;
    ensure!(transport_state().await? == "PLAYING", "PLAYING after Play");
    let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv()).await?.context("no event")?;
    match ev {
        ReceiverEvent::ClientConnected { what } => {
            ensure!(what.contains("Test tone") && what.contains("DlnaTest"), "menu text: {what}");
            step(&format!("playing; menu says: {what}"));
        }
        other => bail!("unexpected event {other:?}"),
    }
    ensure!(ui_log.lock().unwrap().iter().any(|l| l.starts_with("open Audio Test tone")), "opened as audio: {:?}", ui_log.lock().unwrap());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (pos, dur) = position().await?;
    ensure!(pos != "0:00:00" && (dur == "0:00:05" || dur == "0:00:06"), "position {pos} / {dur}");
    step(&format!("position {pos} of {dur}"));
    ensure!(events.lock().unwrap().iter().any(|e| e.contains("PLAYING")), "PLAYING event");
    step("PLAYING event delivered");

    // 6. Pause, seek, resume.
    ok("AVTransport", "Pause", "<InstanceID>0</InstanceID>").await?;
    ensure!(transport_state().await? == "PAUSED_PLAYBACK", "paused");
    ok("AVTransport", "Seek", "<InstanceID>0</InstanceID><Unit>REL_TIME</Unit><Target>0:00:04</Target>").await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (pos, _) = position().await?;
    ensure!(pos == "0:00:04" || pos == "0:00:03", "seeked to {pos}");
    ok("AVTransport", "Play", "<InstanceID>0</InstanceID><Speed>1</Speed>").await?;
    ensure!(transport_state().await? == "PLAYING", "resumed");
    step(&format!("pause, seek (now {pos}), resume"));

    // 7. Volume.
    ok("RenderingControl", "SetVolume", "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>40</DesiredVolume>").await?;
    let b = ok("RenderingControl", "GetVolume", "<InstanceID>0</InstanceID><Channel>Master</Channel>").await?;
    ensure!(xml::element(&b, "CurrentVolume").as_deref() == Some("40"), "volume");
    step("volume set to 40");

    // 8. Next track plays by itself at the end.
    let next = format!("http://127.0.0.1:{media}/next.wav");
    ok("AVTransport", "SetNextAVTransportURI", &format!("<InstanceID>0</InstanceID><NextURI>{next}</NextURI><NextURIMetaData></NextURIMetaData>")).await?;
    let mut advanced = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let b = ok("AVTransport", "GetPositionInfo", "<InstanceID>0</InstanceID>").await?;
        if xml::element(&b, "TrackURI").as_deref() == Some(next.as_str()) {
            advanced = true;
            break;
        }
    }
    ensure!(advanced, "didn't move on to the next track");
    ensure!(transport_state().await? == "PLAYING", "next track playing");
    step("moved on to the queued next track");

    // 9. Disconnect from the tray (floor kicked) stops it.
    floor.kick();
    tokio::time::sleep(Duration::from_millis(300)).await;
    ensure!(transport_state().await? == "STOPPED", "kick stops playback");
    step("Disconnect from the menu stops playback");

    // 10. Play again, then Stop from the controller.
    ok("AVTransport", "Play", "<InstanceID>0</InstanceID><Speed>1</Speed>").await?;
    ok("AVTransport", "Stop", "<InstanceID>0</InstanceID>").await?;
    ensure!(transport_state().await? == "STOPPED", "stopped");
    ensure!(floor.is_free(), "floor released");
    step("Stop releases the screen");

    ensure!(asked.lock().unwrap().len() == 1, "asked again: {:?}", asked.lock().unwrap());
    step("not asked again");
    let (st, _, _) = http("UNSUBSCRIBE", "/evt/AVTransport", &[("SID", &sid)], "").await?;
    ensure!(st == 200, "unsubscribe");
    let (st, b) = soap("AVTransport", "Bogus", "<InstanceID>0</InstanceID>").await?;
    ensure!(st == 500 && b.contains("<errorCode>401</errorCode>"), "unknown action fault");
    step("unsubscribe and SOAP faults");
    println!("\nAll DLNA checks passed ({} events received).", events.lock().unwrap().len());
    Ok(())
}
