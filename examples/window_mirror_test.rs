//! Runs the real screen-mirroring pipeline on a picked screen/window (no TV),
//! then decodes the HLS segments it wrote and counts distinct frames in each.
//!   cargo run --example window_mirror_test -- [seconds]
use airway::airplay_video::capture::{self, MIRROR_SINK, Mirror};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

fn distinct_frames(path: &std::path::Path) -> anyhow::Result<(usize, usize)> {
    let p = gst::parse::launch(&format!(
        "filesrc location={} ! tsdemux ! h264parse ! avdec_h264 ! videoconvert ! videoscale ! video/x-raw,format=RGBx,width=64,height=36 ! appsink name=out sync=false",
        path.display()
    ))?
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = p.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
    p.set_state(gst::State::Playing)?;
    let (mut n, mut distinct, mut last) = (0, 0, None::<Vec<u8>>);
    while let Ok(s) = sink.pull_sample() {
        let Some(m) = s.buffer().and_then(|b| b.map_readable().ok()) else { continue };
        n += 1;
        if last.as_deref() != Some(m.as_slice()) {
            distinct += 1;
            last = Some(m.to_vec());
        }
    }
    p.set_state(gst::State::Null)?;
    Ok((n, distinct))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    gst::init()?;
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(20);
    let _ = airway::audio_out::pactl(&["load-module", "module-null-sink", &format!("sink_name={MIRROR_SINK}"), "rate=48000", "channels=2"]).await;
    println!("Pick the window in the dialog and keep it changing.");
    let cast = capture::pick_screen().await?;
    let m = Mirror::start(Some(cast), false, "").await?;
    m.wait_ready().await?;
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
    let mut segs: Vec<_> = std::fs::read_dir(&m.dir)?.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "ts")).collect();
    segs.sort();
    for s in segs.iter().rev().take(8).rev() {
        let (n, d) = distinct_frames(s)?;
        println!("{}  {:>8} bytes  frames {n:>3}  distinct {d:>3}", s.file_name().unwrap().to_string_lossy(), std::fs::metadata(s)?.len());
    }
    if let Some(last) = segs.last() {
        std::fs::copy(last, "/tmp/airway-last-segment.ts")?;
        println!("kept {} as /tmp/airway-last-segment.ts", last.display());
    }
    m.stop();
    let mods = airway::audio_out::pactl(&["list", "short", "modules"]).await.unwrap_or_default();
    for l in mods.lines().filter(|l| l.contains(&format!("sink_name={MIRROR_SINK}"))) {
        if let Some(id) = l.split_whitespace().next() {
            let _ = airway::audio_out::pactl(&["unload-module", id]).await;
        }
    }
    Ok(())
}
