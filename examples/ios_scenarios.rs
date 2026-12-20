//! Regression suite for Airway's AirPlay receiver: runs the receiver
//! in-process with a headless stand-in for its windows, and drives it like
//! real iPhones and iPads do (as seen on hardware), one scenario at a time.
//! Each scenario checks the receiver's side directly: windows opened, their
//! titles, frames decoded, sessions kept or ended.
//!
//!   cargo run --example ios_scenarios                 # all scenarios
//!   cargo run --example ios_scenarios -- rotation     # those whose name contains "rotation"
//!   AIRWAY_SCENARIOS_PIN=4321 cargo run --example ios_scenarios   # against a receiver with a PIN
//!
//! Needs TCP 7000/7100 and UDP 7011-7013 free (run it in a network
//! namespace beside a running Airway: see scripts/ci.sh).

#[path = "common/headless_ui.rs"]
mod headless_ui;
#[path = "common/ios.rs"]
mod ios;

use airway::receiver::{Receiver, ReceiverSettings};
use anyhow::{Result, bail, ensure};
use headless_ui::{Kind, Ui, eventually};
use ios::{Device, Handover, MediaServer, Screen, ServeOpts, Spec, Tone, mirror_for, ready, real};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

type Scenario = (&'static str, &'static str, fn(&Ui) -> Result<()>);

const SCENARIOS: &[Scenario] = &[
    ("mirror_basic", "an iPad mirrors: a window named after it shows its screen, and closes after TEARDOWN", mirror_basic),
    ("mirror_rotation", "the iPad rotates (new SPS/PPS and size mid-stream): the picture keeps decoding", mirror_rotation),
    ("mirror_vanishes", "the iPad goes away without a TEARDOWN: the window closes, and it can mirror again", mirror_vanishes),
    ("second_device", "another device mirrors: the first one's session ends, the window shows the new one", second_device),
    ("airplay_button", "Plex's AirPlay button (no mirroring): the video plays, named after the phone, and the phone controls it", airplay_button),
    ("handover_while_mirroring", "a video handed over while mirroring: mirroring survives and comes back after (0.20.0 regression)", handover_while_mirroring),
    ("failed_start", "the server isn't ready for the first request (Plex starting a stream): the receiver opens it again", failed_start),
    ("plex_hls", "a Plex HLS stream: the receiver asks to pass the video through, and plays it", plex_hls),
    ("another_airway", "another computer running Airway mirrors here (its real sender code): plays, named after it, stops", another_airway),
    ("pin_refused", "with a receiver PIN: a device without it, or with a wrong one, can't play", pin_refused),
];

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    gstreamer::init()?;
    let filter = std::env::args().nth(1).unwrap_or_default();
    let rt = tokio::runtime::Runtime::new()?;
    let (ui_tx, ui_rx) = async_channel::unbounded();
    let ui = Ui::spawn(ui_rx);
    if let Ok(i) = std::env::var("AIRWAY_HARNESS_IFACE") {
        airway::net::set_chosen_iface(Some(i));
    }
    let settings = ReceiverSettings {
        name: "Airway scenarios".into(),
        width: 1920,
        height: 1080,
        max_fps: 30,
        latency_ms: 100,
        // AIRWAY_SCENARIOS_PIN: the same scenarios against a receiver with a
        // PIN (the fake devices pair with it).
        pin: std::env::var("AIRWAY_SCENARIOS_PIN").ok(),
        ask: false,
    };
    let (ev_tx, _ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let (prompt_tx, _prompt_rx) = tokio::sync::mpsc::unbounded_channel();
    let _receiver = rt.block_on(Receiver::start(settings, ev_tx, ui_tx, prompt_tx))?;

    let mut failed = vec![];
    let mut ran = 0;
    for (name, what, f) in SCENARIOS.iter().filter(|(n, _, _)| n.contains(&filter)) {
        ran += 1;
        println!("\n=== {name}: {what}");
        ui.clear();
        match f(&ui) {
            Ok(()) => println!("PASS {name}"),
            Err(e) => {
                println!("FAIL {name}: {e:#}");
                failed.push(*name);
            }
        }
        // Let the receiver finish ending the scenario's sessions.
        std::thread::sleep(Duration::from_millis(800));
    }
    println!("\n{} of {ran} scenarios passed", ran - failed.len());
    if !failed.is_empty() {
        bail!("failed: {}", failed.join(", "));
    }
    ensure!(ran > 0, "no scenario matches {filter:?}");
    Ok(())
}

fn quiet(mut d: Device) -> Device {
    d.c.verbose = false;
    d
}

fn mirror_windows(ui: &Ui) -> Vec<headless_ui::Window> {
    ui.windows().into_iter().filter(|w| w.kind == Kind::Mirror).collect()
}

fn mirror_basic(ui: &Ui) -> Result<()> {
    let mut dev = quiet(Device::connect(&Spec::ipad())?);
    let mut m = dev.start_mirroring()?;
    let (screen, tone) = (Screen::new(776, 540, "ball")?, Tone::new()?);
    let sent = mirror_for(&dev, &mut m, &screen, &tone, Duration::from_secs(3), true)?;
    let w = ui.open_window();
    ensure!(w.as_ref().is_some_and(|w| w.kind == Kind::Mirror), "no mirror window is open");
    let w = w.unwrap();
    ensure!(w.title == "Fake iPad (AirPlay)", "the window is named {:?}, not after the device", w.title);
    ensure!(w.frames() >= (sent as u64) / 3 && w.frames() > 10, "only {} of {sent} frames decoded", w.frames());
    ensure!(w.size() == Some((776, 540)), "decoded at {:?}, not the screen's size", w.size());
    println!("    {sent} frames sent, {} decoded", w.frames());
    dev.teardown()?;
    ensure!(eventually(3, || ui.open_window().is_none()), "the window stayed open after TEARDOWN");
    Ok(())
}

fn mirror_rotation(ui: &Ui) -> Result<()> {
    let mut dev = quiet(Device::connect(&Spec::ipad())?);
    let mut m = dev.start_mirroring()?;
    let tone = Tone::new()?;
    let portrait = Screen::new(498, 1080, "ball")?;
    mirror_for(&dev, &mut m, &portrait, &tone, Duration::from_secs(2), true)?;
    drop(portrait);
    let before = ui.open_window().map(|w| w.frames()).unwrap_or(0);
    ensure!(before > 10, "portrait didn't decode ({before} frames)");
    let psize = ui.open_window().and_then(|w| w.size());
    ensure!(psize == Some((498, 1080)), "portrait decoded at {psize:?}, not 498x1080");
    // Landscape: iOS sends a new codec packet with the new size.
    let landscape = Screen::new(1920, 886, "smpte")?;
    let sent = mirror_for(&dev, &mut m, &landscape, &tone, Duration::from_secs(3), true)?;
    let w = ui.open_window().ok_or_else(|| anyhow::anyhow!("the window closed on rotation"))?;
    let after = w.frames() - before;
    println!("    portrait {before} frames, landscape {after} of {sent} decoded");
    ensure!(after > (sent as u64) / 3, "the picture stopped after rotating ({after} of {sent} frames decoded)");
    // The new size took effect (decoding landscape frames with the portrait
    // SPS still outputs frames, just wrong ones).
    ensure!(w.size() == Some((1920, 886)), "after rotating the picture is {:?}, not 1920x886", w.size());
    ensure!(mirror_windows(ui).len() == 1, "rotating reopened the window");
    dev.teardown()?;
    Ok(())
}

fn mirror_vanishes(ui: &Ui) -> Result<()> {
    let mut dev = quiet(Device::connect(&Spec::ipad())?);
    let mut m = dev.start_mirroring()?;
    let (screen, tone) = (Screen::new(640, 480, "ball")?, Tone::new()?);
    mirror_for(&dev, &mut m, &screen, &tone, Duration::from_secs(2), true)?;
    m.drop_connection();
    drop(dev);
    ensure!(eventually(5, || ui.open_window().is_none()), "the window stayed open after the device went away");
    // It can mirror again straight away.
    let mut dev = quiet(Device::connect(&Spec::ipad())?);
    let mut m = dev.start_mirroring()?;
    mirror_for(&dev, &mut m, &screen, &tone, Duration::from_secs(2), true)?;
    let w = ui.open_window().ok_or_else(|| anyhow::anyhow!("no window when mirroring again"))?;
    ensure!(w.frames() > 10, "mirroring again showed nothing ({} frames)", w.frames());
    dev.teardown()?;
    Ok(())
}

fn second_device(ui: &Ui) -> Result<()> {
    if std::net::TcpStream::connect(("::1", 7000)).is_err() {
        println!("    (skipped: no IPv6 loopback here to act as a second device)");
        return Ok(());
    }
    let mut a = quiet(Device::connect(&Spec::ipad())?);
    let mut ma = a.start_mirroring()?;
    let (screen, tone) = (Screen::new(640, 480, "ball")?, Tone::new()?);
    mirror_for(&a, &mut ma, &screen, &tone, Duration::from_secs(2), true)?;
    let b_spec = Spec { name: "Fake iPad 2".into(), device_id: "AA:BB:CC:DD:EE:02".into(), host: "::1".into(), ..Spec::ipad() };
    let mut b = quiet(Device::connect(&b_spec)?);
    let mut mb = b.start_mirroring()?;
    mirror_for(&b, &mut mb, &screen, &tone, Duration::from_secs(2), true)?;
    ensure!(!a.alive(), "the first device's session wasn't ended");
    let w = ui.open_window().ok_or_else(|| anyhow::anyhow!("no window for the second device"))?;
    ensure!(w.title == "Fake iPad 2 (AirPlay)", "the window shows {:?}, not the second device", w.title);
    ensure!(w.frames() > 10, "the second device's screen didn't decode ({} frames)", w.frames());
    b.teardown()?;
    Ok(())
}

/// Plays a handed-over video through its controls; returns once stopped.
fn drive_video(h: &mut Handover, duration: f64, start: f64) -> Result<()> {
    // Ready, with the real duration (a zero duration made iOS give up), and
    // started where the phone was.
    let d = h.wait_for(20, "ready with a duration", |d| ready(d) && (real(d, "duration") - duration).abs() < 1.5)?;
    println!("    playing: duration {:.1}s, position {:.1}s", real(&d, "duration"), real(&d, "position"));
    if start > 0.0 {
        h.wait_for(10, "the start position", |d| real(d, "position") >= start)?;
    }
    let at = real(&h.info()?, "position");
    std::thread::sleep(Duration::from_millis(1500));
    let later = real(&h.info()?, "position");
    ensure!(later > at + 0.5, "the position doesn't advance while playing ({at} -> {later})");
    h.rate(0.0)?;
    ensure!(real(&h.info()?, "rate") == 0.0, "doesn't report paused");
    std::thread::sleep(Duration::from_millis(400));
    let a = real(&h.info()?, "position");
    std::thread::sleep(Duration::from_millis(1000));
    let b = real(&h.info()?, "position");
    ensure!((b - a).abs() < 0.3, "the position moves while paused ({a} -> {b})");
    h.rate(1.0)?;
    let target = (duration * 0.7).floor();
    h.scrub(target)?;
    h.wait_for(10, "the seek", |d| real(d, "position") >= target - 0.5)?;
    h.remove()?;
    ensure!(!ready(&h.info()?), "still playing after playlistRemove");
    Ok(())
}

fn airplay_button(ui: &Ui) -> Result<()> {
    let server = MediaServer::start(vec![("video.mp4".into(), ios::test_mp4(20)?)], ServeOpts::default())?;
    let spec = Spec::iphone();
    let mut dev = quiet(Device::connect(&spec)?);
    let mut h = Handover::open(&dev)?;
    h.v.verbose = false;
    h.play(&server.url("/video.mp4"), 3.0)?;
    drive_video(&mut h, 20.0, 3.0)?;
    let w = ui.windows().into_iter().find(|w| w.kind == Kind::Url).ok_or_else(|| anyhow::anyhow!("no video window opened"))?;
    ensure!(w.title == "Fake iPhone (AirPlay)", "the video window is named {:?}, not after the phone", w.title);
    ensure!(w.frames() > 10, "the video showed only {} frames", w.frames());
    ensure!(dev.alive(), "the phone's own session was ended by the handover");
    dev.teardown()?;
    Ok(())
}

fn handover_while_mirroring(ui: &Ui) -> Result<()> {
    let server = MediaServer::start(vec![("video.mp4".into(), ios::test_mp4(20)?)], ServeOpts::default())?;
    let spec = Spec::ipad();
    let mut dev = quiet(Device::connect(&spec)?);
    let mut m = dev.start_mirroring()?;
    let (screen, tone) = (Screen::new(640, 480, "ball")?, Tone::new()?);
    mirror_for(&dev, &mut m, &screen, &tone, Duration::from_secs(2), true)?;
    // A real iPad keeps sending its screen while the video plays, and after.
    let stop = Arc::new(AtomicBool::new(false));
    let (handover, pumped) = std::thread::scope(|sc| {
        let pump = sc.spawn(|| -> Result<u32> {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                n += mirror_for(&dev, &mut m, &screen, &tone, Duration::from_millis(200), false)?;
            }
            n += mirror_for(&dev, &mut m, &screen, &tone, Duration::from_secs(3), false)?;
            Ok(n)
        });
        let r = (|| -> Result<()> {
            let mut h = Handover::open(&dev)?;
            h.v.verbose = false;
            h.play(&server.url("/video.mp4"), 0.0)?;
            drive_video(&mut h, 20.0, 0.0)
        })();
        stop.store(true, Ordering::Relaxed);
        (r, pump.join().unwrap())
    });
    handover?;
    let pumped = pumped.map_err(|e| anyhow::anyhow!("the receiver ended the mirror stream during the handover: {e:#}"))?;
    println!("    kept mirroring through the handover ({pumped} frames)");
    ensure!(dev.alive(), "the mirroring session was ended by the handover");
    let wins = ui.windows();
    let url_at = wins.iter().position(|w| w.kind == Kind::Url).ok_or_else(|| anyhow::anyhow!("no video window opened"))?;
    let back = wins.iter().skip(url_at + 1).find(|w| w.kind == Kind::Mirror);
    let back = back.ok_or_else(|| anyhow::anyhow!("the mirror window didn't come back after the video"))?;
    ensure!(back.frames() > 10, "the mirror window came back but showed only {} frames", back.frames());
    dev.teardown()?;
    Ok(())
}

fn failed_start(ui: &Ui) -> Result<()> {
    let opts = ServeOpts { junk: 1, ..Default::default() };
    let server = MediaServer::start(vec![("video.mp4".into(), ios::test_mp4(20)?)], opts)?;
    let spec = Spec::iphone();
    let mut dev = quiet(Device::connect(&spec)?);
    let mut h = Handover::open(&dev)?;
    h.v.verbose = false;
    h.play(&server.url("/video.mp4"), 0.0)?;
    h.wait_for(20, "ready after opening the stream again", |d| ready(d) && real(d, "duration") > 19.0)?;
    let urls: Vec<_> = ui.windows().into_iter().filter(|w| w.kind == Kind::Url).collect();
    ensure!(urls.len() >= 2, "the stream wasn't opened again ({} video windows)", urls.len());
    ensure!(eventually(5, || urls.last().unwrap().frames() > 10), "the reopened stream showed nothing");
    h.remove()?;
    dev.teardown()?;
    Ok(())
}

fn plex_hls(ui: &Ui) -> Result<()> {
    let files = ios::test_hls(12)?;
    let opts = ServeOpts { alias: Some(("start.m3u8".into(), "index.m3u8".into())), ..Default::default() };
    let server = MediaServer::start(files, opts)?;
    // The shape of the URL the Plex app sends (trimmed).
    let url = server.url(
        "/video/:/transcode/universal/start.m3u8?X-Plex-Token=t&directPlay=0&directStream=0&directStreamAudio=0&protocol=hls\
         &X-Plex-Client-Profile-Extra=add-transcode-target(type%3DvideoProfile%26context%3Dall%26protocol%3Dhls%26container%3Dmpegts%26videoCodec%3Dh264%26audioCodec%3Daac)",
    );
    let spec = Spec::iphone();
    let mut dev = quiet(Device::connect(&spec)?);
    let mut h = Handover::open(&dev)?;
    h.v.verbose = false;
    h.play(&url, 0.0)?;
    h.wait_for(20, "the HLS stream ready", |d| ready(d) && real(d, "duration") > 10.0)?;
    let first = server.requests.lock().unwrap().first().cloned().unwrap_or_default();
    ensure!(first.contains("directStream=1") && first.contains("directStreamAudio=1"), "didn't ask Plex to pass the video through: {first}");
    let hevc = ["vah265dec", "vaapih265dec", "nvh265dec", "avdec_h265"].iter().any(|n| gstreamer::ElementFactory::find(n).is_some());
    ensure!(first.contains("videoCodec%3Dh264%2Chevc") == hevc, "HEVC allowed = {}, but this computer can decode HEVC = {hevc}: {first}", !hevc);
    let w = ui.windows().into_iter().find(|w| w.kind == Kind::Url).ok_or_else(|| anyhow::anyhow!("no video window"))?;
    ensure!(eventually(5, || w.frames() > 10), "the HLS stream showed nothing");
    h.remove()?;
    dev.teardown()?;
    Ok(())
}

fn pin_refused(_ui: &Ui) -> Result<()> {
    if std::env::var("AIRWAY_SCENARIOS_PIN").is_err() {
        println!("    (skipped: only with AIRWAY_SCENARIOS_PIN)");
        return Ok(());
    }
    for (label, pin) in [("no PIN", None), ("a wrong PIN", Some("0000".to_string()))] {
        // A device the receiver hasn't seen (a new identity).
        let spec = Spec { name: "Stranger".into(), device_id: "AA:BB:CC:DD:EE:99".into(), pin, ..Spec::ipad() };
        let _ = std::fs::remove_file(std::env::temp_dir().join("airway-fake-AABBCCDDEE99.pem"));
        if let Ok(mut d) = Device::connect(&spec)
            && d.start_mirroring().is_ok() {
            bail!("a device with {label} could mirror");
        }
        println!("    refused a device with {label}");
    }
    Ok(())
}

fn another_airway(ui: &Ui) -> Result<()> {
    let files = ios::test_hls(10)?;
    let server = MediaServer::start(files, ServeOpts::default())?;
    let url = server.url("/index.m3u8");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let pin = std::env::var("AIRWAY_SCENARIOS_PIN").ok();
    let addr: std::net::SocketAddr = "127.0.0.1:7000".parse()?;
    // Airway's own sender (what "Mirror screen to" does with another Airway).
    let mut session = rt.block_on(airway::airplay_video::session::UrlSession::start(addr, None, &url, "Other Airway", pin.as_deref()))?;
    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(500));
        rt.block_on(session.tick())?;
    }
    let w = ui.open_window().ok_or_else(|| anyhow::anyhow!("no window for the other computer"))?;
    ensure!(w.kind == Kind::Url && w.title == "Other Airway (AirPlay)", "window {:?} {:?}", w.kind, w.title);
    ensure!(eventually(5, || w.frames() > 10), "the other computer's screen showed nothing");
    rt.block_on(session.stop());
    ensure!(eventually(5, || ui.open_window().is_none()), "the window stayed open after POST /stop");
    Ok(())
}
