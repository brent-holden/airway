//! Regression test: a client's keep-alive connection must not outlive the
//! mirroring session (the Apple TV reuses it and got 403 for the new token).
use airway::airplay_video::capture::{MIRROR_SINK, Mirror};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn get(c: &mut tokio::net::TcpStream, path: &str) -> std::io::Result<String> {
    c.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\n\r\n").as_bytes()).await?;
    let mut b = vec![0u8; 4096];
    let n = tokio::time::timeout(std::time::Duration::from_secs(3), c.read(&mut b)).await??;
    Ok(String::from_utf8_lossy(&b[..n]).lines().next().unwrap_or("<closed>").to_string())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = airway::audio_out::pactl(&["load-module", "module-null-sink", &format!("sink_name={MIRROR_SINK}"), "rate=48000", "channels=2"]).await?;
    let lo = "127.0.0.1".parse()?;
    let m = Mirror::start(None, true, "").await?;
    m.wait_ready().await?;
    let url = m.url_for(lo, lo);
    let path = url.split_once(":8091").unwrap().1.to_string();
    let mut c = tokio::net::TcpStream::connect("127.0.0.1:8091").await?;
    println!("session 1: {}", get(&mut c, &path).await?);
    m.stop();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let m2 = Mirror::start(None, true, "").await?;
    m2.wait_ready().await?;
    let path2 = m2.url_for(lo, lo).split_once(":8091").unwrap().1.to_string();
    let reused = get(&mut c, &path2).await;
    println!("session 2 on old connection: {reused:?}");
    let mut c2 = tokio::net::TcpStream::connect("127.0.0.1:8091").await?;
    let fresh = get(&mut c2, &path2).await?;
    println!("session 2 on new connection: {fresh}");
    m2.stop();
    let reused_403 = matches!(&reused, Ok(s) if s.contains("403"));
    anyhow::ensure!(!reused_403 && fresh.contains("200"), "stale connection still served");
    println!("OK");
    Ok(())
}
