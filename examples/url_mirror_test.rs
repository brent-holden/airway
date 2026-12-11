//! End-to-end test of mirroring to another Airway: acts as the sender. It
//! serves the live test-pattern stream, sends `POST /play` to an Airway
//! receiver, and checks that the receiver fetches the video.
//!   cargo run --example url_mirror_test -- [receiver host:port] [seconds] [receiver PIN]
use airway::airplay_video::capture::{MIRROR_SINK, Mirror};
use airway::airplay_video::session::{Conn, UrlSession};
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = env_logger::try_init();
    let addr: SocketAddr = std::env::args().nth(1).unwrap_or("127.0.0.1:7000".into()).parse()?;
    let secs: u64 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(10);
    let pin = std::env::args().nth(3);

    // The receiver says it's Airway in /info.
    let mut c = Conn::open(addr, None).await?;
    let r = c.request("GET", "/info", "RTSP/1.0", "", None, &[]).await?;
    let airway = r.plist().and_then(|d| d.get("airway").and_then(|v| v.as_string().map(str::to_string)));
    println!("receiver /info: status {}, airway version {:?}", r.status, airway);
    anyhow::ensure!(airway.is_some(), "not an Airway receiver");
    drop(c);

    let _ = airway::audio_out::pactl(&["load-module", "module-null-sink", &format!("sink_name={MIRROR_SINK}"), "rate=48000", "channels=2"]).await;
    let m = Mirror::start(None, true, "").await?;
    m.wait_ready().await?;
    let local = if addr.ip().is_loopback() {
        addr.ip()
    } else {
        airway::net::route_iface(addr.ip()).and_then(|i| airway::net::iface_addr(&i, addr.ip())).unwrap_or(addr.ip())
    };
    let url = m.url_for(addr.ip(), local);
    println!("stream: {url}");

    let mut s = UrlSession::start(addr, None, &url, "Airway test sender", pin.as_deref()).await?;
    println!("receiver accepted /play");
    for i in 1..=secs {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        s.tick().await?;
        let (connected, segments) = m.fetched(addr.ip());
        println!("{i:>3}s  receiver connected: {connected}  segments fetched: {segments}");
    }
    let (_, segments) = m.fetched(addr.ip());
    s.stop().await;
    m.stop();
    let mods = airway::audio_out::pactl(&["list", "short", "modules"]).await.unwrap_or_default();
    for l in mods.lines().filter(|l| l.contains(&format!("sink_name={MIRROR_SINK}"))) {
        if let Some(id) = l.split_whitespace().next() {
            let _ = airway::audio_out::pactl(&["unload-module", id]).await;
        }
    }
    anyhow::ensure!(segments > 0, "the receiver never fetched the stream");
    println!("OK: the receiver played the stream ({segments} segments)");
    Ok(())
}
