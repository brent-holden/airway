//! Acts like an iPad starting Screen Mirroring against a running Airway (or
//! `receiver_harness`): pairing (with the receiver PIN if given), FairPlay,
//! SETUP, then encrypted H.264 test video and AAC audio.
//!
//!   cargo run --example fake_ipad -- [host] [seconds] [receiver PIN]
//!
//! With FAKE_IPAD_VIDEO=1 it then also hands a video over the way the Plex
//! app does, while still mirroring. The regression suite with every
//! scenario is `ios_scenarios`; this is for trying a real Airway by hand.

#[path = "common/ios.rs"]
mod ios;

use anyhow::{Result, ensure};
use ios::{Device, Handover, MediaServer, Screen, ServeOpts, Spec, Tone, mirror_for, ready, real};
use std::time::Duration;

fn main() -> Result<()> {
    gstreamer::init()?;
    let args: Vec<String> = std::env::args().collect();
    let spec = Spec {
        host: args.get(1).cloned().unwrap_or("127.0.0.1".into()),
        pin: args.get(3).cloned(),
        ..Spec::ipad()
    };
    let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10);

    println!("pairing and setup with {}", spec.host);
    let mut dev = Device::connect(&spec)?;
    let mut m = dev.start_mirroring()?;
    println!("mirroring for {secs}s (encoder: {})", ios::h264_encoder());
    let (screen, tone) = (Screen::new(1280, 960, "ball")?, Tone::new()?);
    let frames = mirror_for(&dev, &mut m, &screen, &tone, Duration::from_secs(secs), true)?;
    println!("sent {frames} video frames");

    if std::env::var_os("FAKE_IPAD_VIDEO").is_some() {
        println!("handing a video over");
        let server = MediaServer::start(vec![("video.mp4".into(), ios::test_mp4(20)?)], ServeOpts::default())?;
        let mut h = Handover::open(&dev)?;
        h.play(&server.url("/video.mp4"), 0.0)?;
        let d = h.wait_for(20, "the video ready", |d| ready(d) && real(d, "duration") > 19.0)?;
        println!("  playing: duration {:.1}s", real(&d, "duration"));
        std::thread::sleep(Duration::from_secs(3));
        h.remove()?;
        ensure!(dev.alive(), "the mirroring session didn't survive the handover");
    }
    dev.teardown()?;
    println!("OK");
    Ok(())
}
