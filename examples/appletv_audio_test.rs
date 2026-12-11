//! Opens a paired AirPlay 2 audio stream to an Apple TV for a few seconds
//! (silence) and reports how far the TV lets it get.
use airway::airplay_video::{self, Pairings, audio::Ap2Sink};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("airway=debug")).init();
    let name = std::env::args().nth(1).unwrap_or("Family Room".into());
    let dev = airway::audio_out::list("").await?.into_iter().find(|d| d.label == name).ok_or_else(|| anyhow::anyhow!("not found"))?;
    let id = airplay_video::device_id(&dev).unwrap();
    let cred = Pairings::load().get(&id).cloned().ok_or_else(|| anyhow::anyhow!("not paired"))?;
    let iface = airway::net::default_route().map(|(i, _)| i);
    match Ap2Sink::start(std::net::SocketAddr::new(dev.ip.unwrap(), dev.port), iface.as_deref(), Some(&cred), &id, &name, "Airway test", None).await {
        Ok(s) => {
            println!("audio stream accepted; streaming silence for 6 s");
            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
            println!("still alive: {}", s.alive());
            s.stop().await;
        }
        Err(e) => println!("audio stream refused: {e:#}"),
    }
    Ok(())
}
