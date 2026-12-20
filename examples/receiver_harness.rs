//! Runs the AirPlay receiver in-process with a headless video output, so
//! `fake_ipad` can test the whole receiver protocol without a desktop (CI):
//!
//!   cargo run --example receiver_harness -- 30 &
//!   cargo run --example fake_ipad -- 127.0.0.1 5
//!
//! Exits after the given seconds; prints how many video frames arrived.

use airway::receiver::{Receiver, ReceiverEvent, ReceiverSettings, UiRequest};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    gst::init()?;
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(30);
    let (ui_tx, ui_rx) = async_channel::unbounded::<UiRequest>();
    let frames = Arc::new(AtomicU64::new(0));
    let f = frames.clone();
    // How many mirror windows opened, and the frame count when the last one
    // did (to check a reopened window gets frames).
    let opens = Arc::new(AtomicU64::new(0));
    let last_open_at = Arc::new(AtomicU64::new(0));
    let (o, lo) = (opens.clone(), last_open_at.clone());
    // Stands in for the GTK side: video goes to a fakesink, counted.
    std::thread::spawn(move || {
        // The open "window" and who opened it; CloseVideo only closes its
        // owner's, as in the app.
        let mut current: Option<(u64, gst::Pipeline)> = None;
        while let Ok(req) = ui_rx.recv_blocking() {
            match req {
                UiRequest::OpenVideo { owner, title, reply } => {
                    o.fetch_add(1, Ordering::Relaxed);
                    lo.store(f.load(Ordering::Relaxed), Ordering::Relaxed);
                    if let Some((_, p)) = current.take() {
                        let _ = p.set_state(gst::State::Null);
                    }
                    let pipeline = gst::Pipeline::default();
                    let src = gst_app::AppSrc::builder()
                        .caps(&"video/x-h264,stream-format=byte-stream,alignment=au".parse::<gst::Caps>().unwrap())
                        .is_live(true)
                        .do_timestamp(true)
                        .format(gst::Format::Time)
                        .build();
                    let sink = gst::ElementFactory::make("fakesink").property("sync", false).build().unwrap();
                    pipeline.add_many([src.upcast_ref(), &sink]).unwrap();
                    src.link(&sink).unwrap();
                    let f = f.clone();
                    sink.static_pad("sink").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        f.fetch_add(1, Ordering::Relaxed);
                        gst::PadProbeReturn::Ok
                    });
                    pipeline.set_state(gst::State::Playing).unwrap();
                    println!("mirror window \"{title}\" opened for connection {owner}");
                    current = Some((owner, pipeline));
                    let _ = reply.send(Some(src));
                }
                UiRequest::CloseVideo { owner } => {
                    let mine = owner.is_none() || current.as_ref().map(|(o, _)| *o) == owner;
                    if mine && let Some((_, p)) = current.take() {
                        let _ = p.set_state(gst::State::Null);
                    }
                }
                UiRequest::OpenUrl { owner, title, url, failed, reply } => {
                    // A headless player, so url_mirror_test and fake_ipad's
                    // video handover can run against the harness.
                    if let Some((_, p)) = current.take() {
                        let _ = p.set_state(gst::State::Null);
                    }
                    let fake = |name: &str| gst::ElementFactory::make("fakesink").name(name).property("sync", true).build().unwrap();
                    let playbin = gst::ElementFactory::make("playbin3")
                        .property("uri", &url)
                        .property("video-sink", fake("v"))
                        .property("audio-sink", fake("a"))
                        .build()
                        .unwrap();
                    let pipeline = playbin.clone().downcast::<gst::Pipeline>().unwrap();
                    // Like the app's window: report a stream that fails
                    // before its first frame, so the session reopens it.
                    let shown = Arc::new(AtomicU64::new(0));
                    let s2 = shown.clone();
                    let vsink = playbin.property::<gst::Element>("video-sink");
                    vsink.static_pad("sink").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        s2.fetch_add(1, Ordering::Relaxed);
                        gst::PadProbeReturn::Ok
                    });
                    pipeline.bus().unwrap().set_sync_handler(move |_, msg| {
                        if let gst::MessageView::Error(e) = msg.view()
                            && shown.load(Ordering::Relaxed) == 0
                            && !failed.swap(true, Ordering::Relaxed) {
                            println!("URL failed before its first frame: {}", e.error());
                        }
                        gst::BusSyncReply::Pass
                    });
                    println!("playing URL {url} in window \"{title}\"");
                    let _ = pipeline.set_state(gst::State::Playing);
                    current = Some((owner, pipeline));
                    let _ = reply.send(Some(playbin));
                }
                _ => {}
            }
        }
    });
    let settings = ReceiverSettings {
        name: "Airway receiver test".into(),
        width: 1280,
        height: 960,
        max_fps: 30,
        latency_ms: 100,
        pin: std::env::args().nth(2),
        ask: false,
    };
    // AIRWAY_HARNESS_IFACE=lo keeps it beside a running Airway that's
    // limited to another network.
    if let Ok(i) = std::env::var("AIRWAY_HARNESS_IFACE") {
        airway::net::set_chosen_iface(Some(i));
    }
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let (prompt_tx, _prompt_rx) = tokio::sync::mpsc::unbounded_channel();
    let _r = Receiver::start(settings, ev_tx, ui_tx, prompt_tx).await?;
    println!("receiver ready");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            Some(ev) = ev_rx.recv() => match ev {
                ReceiverEvent::ClientConnected { what } => println!("event: {what}"),
                ReceiverEvent::ClientDisconnected => println!("event: client disconnected"),
                ReceiverEvent::Error(e) => println!("event: error: {e}"),
                ReceiverEvent::Media(_) => {}
            },
        }
    }
    let n = frames.load(Ordering::Relaxed);
    println!("video frames received: {n}");
    // AIRWAY_HARNESS_EXPECT_FRAMES=1: fail when no video got through.
    if std::env::var("AIRWAY_HARNESS_EXPECT_FRAMES").is_ok() && n == 0 {
        anyhow::bail!("no video frames reached the receiver's output");
    }
    // AIRWAY_HARNESS_EXPECT_REOPEN=1: the mirror window came back after a
    // handed-over video, and showed the mirrored screen again.
    if std::env::var("AIRWAY_HARNESS_EXPECT_REOPEN").is_ok() {
        let (opened, since) = (opens.load(Ordering::Relaxed), n - last_open_at.load(Ordering::Relaxed));
        println!("mirror windows opened: {opened}; frames in the last: {since}");
        if opened < 2 || since == 0 {
            anyhow::bail!("the mirror window didn't come back after the video");
        }
    }
    Ok(())
}
