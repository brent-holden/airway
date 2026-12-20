//! Runs the AirPlay receiver in-process with a headless stand-in for its
//! windows, for trying it with `fake_ipad`, `url_mirror_test` or a real
//! device without a desktop:
//!
//!   cargo run --example receiver_harness -- 30 [PIN] &
//!   cargo run --example fake_ipad -- 127.0.0.1 5
//!
//! Exits after the given seconds and lists the windows the receiver opened.
//! The regression suite is `ios_scenarios`.

#[path = "common/headless_ui.rs"]
mod headless_ui;

use airway::receiver::{Receiver, ReceiverEvent, ReceiverSettings};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    gstreamer::init()?;
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(30);
    let (ui_tx, ui_rx) = async_channel::unbounded();
    let ui = headless_ui::Ui::spawn(ui_rx);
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
    let windows = ui.windows();
    for w in &windows {
        println!("window {:?} \"{}\": {} frames, {:?}", w.kind, w.title, w.frames(), w.size());
    }
    let frames: u64 = windows.iter().map(|w| w.frames()).sum();
    println!("video frames received: {frames}");
    // AIRWAY_HARNESS_EXPECT_FRAMES=1: fail when no video got through.
    if std::env::var("AIRWAY_HARNESS_EXPECT_FRAMES").is_ok() && frames == 0 {
        anyhow::bail!("no video frames reached the receiver's output");
    }
    Ok(())
}
