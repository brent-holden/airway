//! Diagnoses screen/window capture: opens the picker, then reports every
//! second how many frames PipeWire delivers and how many actually differ.
//!   cargo run --example window_capture_test -- [seconds] [pipewiresrc options]
use airway::airplay_video::capture;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    gst::init()?;
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(15);
    let extra = std::env::args().nth(2).unwrap_or_else(|| "do-timestamp=true keepalive-time=1000 always-copy=true".into());
    println!("Pick a window (or screen) in the dialog; make it change while this runs.");
    let cast = capture::pick_screen().await?;
    let desc = format!(
        "pipewiresrc fd={} path={} {extra} name=src ! videoconvert ! videoscale ! video/x-raw,format=RGBx,width=64,height=36 ! appsink name=out sync=false max-buffers=4 drop=true",
        cast.fd.as_raw_fd(),
        cast.node
    );
    println!("pipeline: {desc}");
    let p = gst::parse::launch(&desc)?.downcast::<gst::Pipeline>().unwrap();
    let raw = Arc::new(Mutex::new((0u64, 0u64, String::new()))); // frames from pipewire, distinct frames, caps
    let r = raw.clone();
    p.by_name("src").unwrap().static_pad("src").unwrap().add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
        let mut g = r.lock().unwrap();
        g.0 += 1;
        if let Some(c) = pad.current_caps() {
            g.2 = c.to_string();
        }
        gst::PadProbeReturn::Ok
    });
    let sink = p.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
    let r = raw.clone();
    std::thread::spawn(move || {
        let mut last: Option<Vec<u8>> = None;
        while let Ok(s) = sink.pull_sample() {
            let Some(m) = s.buffer().and_then(|b| b.map_readable().ok()) else { continue };
            let cur = m.to_vec();
            if last.as_ref() != Some(&cur) {
                r.lock().unwrap().1 += 1;
                last = Some(cur);
            }
        }
    });
    p.set_state(gst::State::Playing)?;
    let mut prev = (0, 0);
    for i in 1..=secs {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let g = raw.lock().unwrap().clone();
        println!("{i:>3}s  frames from PipeWire: {:>4}   changed frames: {:>4}", g.0 - prev.0, g.1 - prev.1);
        prev = (g.0, g.1);
        if i == 1 {
            println!("      caps: {}", g.2);
        }
        if let Some(m) = p.bus().unwrap().pop_filtered(&[gst::MessageType::Error]) {
            println!("ERROR: {m:?}");
            break;
        }
    }
    p.set_state(gst::State::Null)?;
    Ok(())
}
