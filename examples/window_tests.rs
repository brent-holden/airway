//! Regression tests for Airway's video window (src/video.rs), the real GTK
//! window and GStreamer pipelines, in a headless compositor:
//!
//!   scripts/headless-session.sh cargo run --example window_tests [filter]
//!
//! Checks what's drawn (the picture's size, that it isn't black) and how
//! playback behaves: a rotation mid-stream, an HLS stream, a server slower
//! than the video (buffering), a stream that fails to start.

#[path = "common/ios.rs"]
mod ios;

use airway::video::VideoWindow;
use anyhow::{Result, bail, ensure};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};
use ios::{MediaServer, ServeOpts};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

type Test = (&'static str, &'static str, fn(gtk::Application) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>>>>);

const TESTS: &[Test] = &[
    ("rotation", "mirror window: portrait, then a new SPS/PPS in landscape; the picture follows", |a| Box::pin(rotation(a))),
    ("hls", "video window: an HLS stream (as Plex serves) plays at its size", |a| Box::pin(hls(a))),
    ("slow_server", "video window: a server slower than the video; it pauses to buffer instead of dropping frames", |a| Box::pin(slow_server(a))),
    ("failed_start", "video window: a stream that fails before its first frame is reported, for the session to reopen", |a| Box::pin(failed_start(a))),
];

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    gst::init()?;
    let filter = std::env::args().nth(1).unwrap_or_default();
    let app = gtk::Application::builder().application_id("io.github.brent_holden.AirwayWindowTests").build();
    let result: Rc<RefCell<Option<Result<()>>>> = Default::default();
    let r = result.clone();
    app.connect_activate(move |app| {
        let hold = app.hold();
        let (app, r, filter) = (app.clone(), r.clone(), filter.clone());
        glib::spawn_future_local(async move {
            let mut failed = vec![];
            let mut ran = 0;
            for (name, what, f) in TESTS.iter().filter(|(n, _, _)| n.contains(&filter)) {
                ran += 1;
                println!("\n=== {name}: {what}");
                match f(app.clone()).await {
                    Ok(()) => println!("PASS {name}"),
                    Err(e) => {
                        println!("FAIL {name}: {e:#}");
                        failed.push(*name);
                    }
                }
                for w in app.windows() {
                    w.close();
                }
                sleep(500).await;
            }
            println!("\n{} of {ran} window tests passed", ran - failed.len());
            *r.borrow_mut() = Some(if failed.is_empty() && ran > 0 { Ok(()) } else { Err(anyhow::anyhow!("failed: {}", failed.join(", "))) });
            drop(hold);
            app.quit();
        });
    });
    app.run_with_args(&[] as &[&str]);
    result.borrow_mut().take().unwrap_or_else(|| bail!("the tests didn't run (no display? use scripts/headless-session.sh)"))
}

async fn sleep(ms: u64) {
    glib::timeout_future(Duration::from_millis(ms)).await;
}

/// The video's paintable in the receiver window (window > overlay > picture).
fn paintable(app: &gtk::Application) -> Option<gdk::Paintable> {
    let window = app.windows().into_iter().next()?;
    let pic = window.child()?.downcast::<gtk::Overlay>().ok()?.child()?.downcast::<gtk::Picture>().ok()?;
    pic.paintable()
}

/// The picture's size, and its average brightness (0-255) as drawn.
fn picture(app: &gtk::Application) -> Option<((i32, i32), f64)> {
    let p = paintable(app)?;
    let (w, h) = (p.intrinsic_width(), p.intrinsic_height());
    if w <= 0 || h <= 0 {
        return None;
    }
    let window = app.windows().into_iter().next()?;
    let renderer = window.native()?.renderer()?;
    let snap = gtk::Snapshot::new();
    let (sw, sh) = (w as f64 / 4.0, h as f64 / 4.0);
    p.snapshot(&snap, sw, sh);
    let tex = renderer.render_texture(snap.to_node()?, None);
    let mut d = gdk::TextureDownloader::new(&tex);
    d.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (bytes, _stride) = d.download_bytes();
    let px: Vec<u8> = bytes.to_vec();
    let n = px.len() / 4;
    let sum: u64 = px.chunks(4).map(|c| c[0] as u64 + c[1] as u64 + c[2] as u64).sum();
    Some(((w, h), sum as f64 / (n.max(1) as f64 * 3.0)))
}

/// Waits up to `ms` for `ok`.
async fn eventually(ms: u64, ok: impl Fn() -> bool) -> bool {
    for _ in 0..(ms / 100) {
        if ok() {
            return true;
        }
        sleep(100).await;
    }
    ok()
}

/// An encoder for `w`×`h` test frames in Annex-B (as the mirror stream
/// hands the window), SPS/PPS in the first frame.
fn annexb_screen(w: u32, h: u32, pattern: &str) -> Result<(gst::Pipeline, gst_app::AppSink)> {
    let p = gst::parse::launch(&format!(
        "videotestsrc is-live=true pattern={pattern} ! video/x-raw,width={w},height={h},framerate=30/1 ! videoconvert ! {} ! \
         h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=out sync=false",
        ios::h264_encoder()
    ))?
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = p.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
    p.set_state(gst::State::Playing)?;
    Ok((p, sink))
}

/// Pushes `ms` of frames from `sink` into the window's appsrc.
async fn push_frames(src: &gst_app::AppSrc, sink: &gst_app::AppSink, ms: u64) -> Result<()> {
    let until = std::time::Instant::now() + Duration::from_millis(ms);
    while std::time::Instant::now() < until {
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::ZERO) {
            // Untimestamped, as the mirror stream hands them over.
            if let Some(m) = s.buffer().and_then(|b| b.map_readable().ok()) {
                ensure!(src.push_buffer(gst::Buffer::from_mut_slice(m.to_vec())).is_ok(), "the window's pipeline stopped");
            }
        }
        sleep(15).await;
    }
    Ok(())
}

async fn rotation(app: gtk::Application) -> Result<()> {
    let (w, src) = VideoWindow::open(&app, "Fake iPad (AirPlay)", false, 100, || {})?;
    let (p1, s1) = annexb_screen(498, 1080, "smpte")?;
    push_frames(&src, &s1, 2000).await?;
    let _ = p1.set_state(gst::State::Null);
    let pic = picture(&app);
    println!("    portrait: {pic:?}");
    ensure!(matches!(pic, Some(((498, 1080), b)) if b > 20.0), "portrait isn't showing: {pic:?}");
    let (p2, s2) = annexb_screen(1920, 886, "smpte")?;
    push_frames(&src, &s2, 2500).await?;
    let _ = p2.set_state(gst::State::Null);
    let pic = picture(&app);
    println!("    landscape: {pic:?}");
    ensure!(matches!(pic, Some(((1920, 886), b)) if b > 20.0), "after rotating the picture is {pic:?}, not a landscape picture");
    w.close();
    Ok(())
}

async fn hls(app: gtk::Application) -> Result<()> {
    let server = MediaServer::start(ios::test_hls(10)?, ServeOpts::default())?;
    let failed = Arc::new(AtomicBool::new(false));
    let w = VideoWindow::open_url(&app, "Fake iPhone (AirPlay)", &server.url("/index.m3u8"), false, failed.clone(), || {})?;
    let ok = eventually(10_000, || picture(&app).is_some_and(|(s, b)| s == (640, 360) && b > 20.0)).await;
    let pic = picture(&app);
    println!("    {pic:?}");
    ensure!(ok, "the HLS stream isn't showing: {pic:?}");
    ensure!(!failed.load(Ordering::Relaxed), "the stream was reported as failed");
    w.close();
    Ok(())
}

async fn slow_server(app: gtk::Application) -> Result<()> {
    let data = ios::test_mp4(16)?;
    // About two thirds of the video's own rate: it has to stop and buffer.
    let rate = data.len() * 2 / 3 / 16;
    let server = MediaServer::start(vec![("video.mp4".into(), data)], ServeOpts { rate, ..Default::default() })?;
    let failed = Arc::new(AtomicBool::new(false));
    let w = VideoWindow::open_url(&app, "Fake iPhone (AirPlay)", &server.url("/video.mp4"), false, failed.clone(), || {})?;
    let player = w.element();
    let shown = Rc::new(std::cell::Cell::new(0u64));
    // Count frames reaching the window's sink.
    if let Some(sink) = player.property::<Option<gst::Element>>("video-sink")
        && let Some(pad) = sink.static_pad("sink") {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = tx.send(());
            gst::PadProbeReturn::Ok
        });
        let s = shown.clone();
        glib::timeout_add_local(Duration::from_millis(100), move || {
            while rx.try_recv().is_ok() {
                s.set(s.get() + 1);
            }
            glib::ControlFlow::Continue
        });
    }
    sleep(14_000).await;
    let pos = player.query_position::<gst::ClockTime>().map(|t| t.seconds_f64()).unwrap_or(0.0);
    let expected = pos * 30.0;
    println!("    after 14 s: position {pos:.1}s, {} frames shown of ~{expected:.0}", shown.get());
    ensure!(pos > 3.0, "playback barely moved ({pos:.1}s)");
    // Pausing to buffer shows (nearly) every frame up to the position;
    // playing through an empty buffer drops most of them as late.
    ensure!(shown.get() as f64 >= expected * 0.8, "frames were dropped: {} shown of ~{expected:.0}", shown.get());
    ensure!(!failed.load(Ordering::Relaxed), "the stream was reported as failed");
    w.close();
    Ok(())
}

async fn failed_start(app: gtk::Application) -> Result<()> {
    let server = MediaServer::start(vec![("video.mp4".into(), ios::test_mp4(5)?)], ServeOpts { junk: 1, ..Default::default() })?;
    let failed = Arc::new(AtomicBool::new(false));
    let w = VideoWindow::open_url(&app, "Fake iPhone (AirPlay)", &server.url("/video.mp4"), false, failed.clone(), || {})?;
    ensure!(eventually(10_000, || failed.load(Ordering::Relaxed)).await, "the failure wasn't reported");
    w.close();
    Ok(())
}
