//! Local test of the mirroring stream: encodes a test pattern + the mirror
//! sink's audio to live HLS, serves it, and checks it's playable.
//!   cargo run --example mirror_hls_test -- [lighter|standard|smoother|sharpest]
use airway::airplay_video::capture::{MIRROR_SINK, Mirror, Quality};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = airway::audio_out::pactl(&["load-module", "module-null-sink", &format!("sink_name={MIRROR_SINK}"), "rate=48000", "channels=2"]).await?;
    let quality: Quality = match std::env::args().nth(1) {
        Some(q) => serde_json::from_str(&format!("\"{q}\""))?,
        None => Quality::default(),
    };
    println!("quality: {quality:?} {:?}", quality.params());
    let m = Mirror::start_with(None, true, "", quality).await?;
    let t0 = std::time::Instant::now();
    m.wait_ready().await?;
    println!("playlist ready after {:.1}s", t0.elapsed().as_secs_f64());
    let url = m.url_for("127.0.0.1".parse()?, "127.0.0.1".parse()?);
    let pl = reqwest_lite(&url).await?;
    println!("playlist:\n{}", pl.lines().take(8).collect::<Vec<_>>().join("\n"));
    // Decode the stream over HTTP like a player would, for a few seconds.
    use gstreamer as gst;
    use gstreamer::prelude::*;
    let p = gst::parse::launch(&format!(
        "uridecodebin uri={url} name=d d. ! video/x-raw ! identity name=v ! fakesink d. ! audio/x-raw ! identity name=a ! fakesink"
    ))?
    .downcast::<gst::Pipeline>()
    .unwrap();
    let counts = std::sync::Arc::new([std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)]);
    for (i, n) in ["v", "a"].iter().enumerate() {
        let c = counts.clone();
        p.by_name(n).unwrap().static_pad("src").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            c[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
    }
    p.set_state(gst::State::Playing)?;
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    let err = p.bus().unwrap().pop_filtered(&[gst::MessageType::Error]);
    p.set_state(gst::State::Null)?;
    let (v, a) = (counts[0].load(std::sync::atomic::Ordering::Relaxed), counts[1].load(std::sync::atomic::Ordering::Relaxed));
    println!("decoded over HTTP in 6 s: {v} video frames, {a} audio buffers, error: {:?}", err.map(|m| format!("{m:?}")));
    if v == 0 || a == 0 {
        anyhow::bail!("stream not playable");
    }
    m.stop();
    let mods = airway::audio_out::pactl(&["list", "short", "modules"]).await?;
    for l in mods.lines().filter(|l| l.contains(MIRROR_SINK)) {
        let _ = airway::audio_out::pactl(&["unload-module", l.split_whitespace().next().unwrap()]).await;
    }
    Ok(())
}

async fn reqwest_lite(url: &str) -> anyhow::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_at(rest.find('/').unwrap());
    let mut s = tokio::net::TcpStream::connect(host).await?;
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).await?;
    let mut buf = vec![0u8; 65536];
    let n = s.read(&mut buf).await?;
    let txt = String::from_utf8_lossy(&buf[..n]).to_string();
    Ok(txt.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
}
