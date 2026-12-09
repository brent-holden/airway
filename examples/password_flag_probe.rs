//! Prints whether each AirPlay device advertises "Require Password".
use airway::{airplay_video, audio_out};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    for d in audio_out::list("").await? {
        if let Some(ip) = d.ip {
            let t = std::time::Instant::now();
            let p = airplay_video::password_protected(std::net::SocketAddr::new(ip, d.port), None).await;
            println!("{:<28} {:<15} password: {p} ({} ms)", d.label, ip, t.elapsed().as_millis());
        }
    }
    Ok(())
}
