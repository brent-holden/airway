//! Tries the first pairing step with an Apple TV (shows the PIN if allowed).
//!   cargo run --example appletv_pair_probe -- "Family Room"
use airway::{airplay_video::session, audio_out};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = env_logger::try_init();
    let name = std::env::args().nth(1).unwrap_or("Family Room".into());
    let dev = audio_out::list("").await?.into_iter().find(|d| d.label == name).ok_or_else(|| anyhow::anyhow!("not found"))?;
    let addr = std::net::SocketAddr::new(dev.ip.unwrap(), dev.port);
    match session::pair_start(addr, None).await {
        Ok(_) => {
            println!("{name}: the TV should now be showing a PIN; holding the request open for 60 s");
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
        Err(e) => println!("{name}: {e:#}"),
    }
    Ok(())
}
