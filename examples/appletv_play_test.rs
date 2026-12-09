//! Plays a test stream on a paired Apple TV and reports what the TV did.
//!   cargo run --example appletv_play_test -- "Family Room" mp4|hls [seconds]
use airway::airplay_video::{self, Pairings, capture::Mirror, session::PlaySession};
use airway::audio_out;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("airway=debug")).init();
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (name, mode) = (a[0].clone(), a.get(1).cloned().unwrap_or("mp4".into()));
    let secs: u64 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(12);
    let dev = audio_out::list("").await?.into_iter().find(|d| d.label == name).ok_or_else(|| anyhow::anyhow!("not found"))?;
    let id = airplay_video::device_id(&dev).unwrap();
    let cred = Pairings::load().get(&id).cloned().ok_or_else(|| anyhow::anyhow!("not paired"))?;
    let ip = dev.ip.unwrap();
    let iface = airway::net::default_route().map(|(i, _)| i).unwrap();
    let local = airway::net::iface_addr(&iface, ip).unwrap();
    let _ = audio_out::pactl(&["load-module", "module-null-sink", "sink_name=airway_mirror", "rate=48000", "channels=2"]).await;
    let m = Mirror::start(None, true, &iface).await?;
    m.wait_ready().await?;
    let mut url = m.url_for(ip, local);
    if mode == "mp4" {
        // A short silent test clip, served from the same place.
        let out = m.dir.join("test.mp4");
        let st = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "gst-launch-1.0 -q videotestsrc num-buffers=600 pattern=smpte ! video/x-raw,width=1280,height=720,framerate=30/1 ! \
                 videoconvert ! openh264enc ! h264parse ! mp4mux faststart=true ! filesink location={}",
                out.display()
            ))
            .status()
            .await?;
        anyhow::ensure!(st.success(), "couldn't make test.mp4");
        url = url.replace("live.m3u8", "test.mp4");
    }
    println!("playing {url}");
    let mut s = PlaySession::start(std::net::SocketAddr::new(ip, dev.port), Some(&iface), &cred, &url, "Airway test", None).await?;
    for _ in 0..(secs / 2) {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Err(e) = s.tick().await {
            println!("tick: {e:#}");
            break;
        }
    }
    s.stop().await;
    m.stop();
    let mods = audio_out::pactl(&["list", "short", "modules"]).await?;
    for l in mods.lines().filter(|l| l.contains("airway_mirror")) {
        let _ = audio_out::pactl(&["unload-module", l.split_whitespace().next().unwrap()]).await;
    }
    Ok(())
}
