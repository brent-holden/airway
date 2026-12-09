//! Live test: cast the (silent unless something plays into it) Airway stream
//! to a named Chromecast for N seconds and report what the device did.
//!   cargo run --example cast_test -- "Living Room speaker" 15
use airway::cast::{CastEvent, CastManager, discovery};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("airway=info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(name) = args.first().cloned() else {
        anyhow::bail!("usage: cast_test <device name> [seconds]   (see `airway speakers`)");
    };
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(15);
    let devs = discovery::discover().await?;
    let dev = devs.iter().find(|d| d.name == name).cloned().ok_or_else(|| anyhow::anyhow!("{name} not found"))?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut m = CastManager::new(tx);
    m.sync(std::slice::from_ref(&dev)).await?;
    let mut playing = false;
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(secs));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            Some(ev) = rx.recv() => match ev {
                CastEvent::Playing { .. } => { playing = true; println!("PLAYING on {}", dev.name); }
                CastEvent::Ended { reason, .. } => { println!("ENDED: {reason:?}"); break; }
            }
        }
    }
    m.shutdown().await;
    println!("{}", if playing { "OK" } else { "device never reported PLAYING" });
    Ok(())
}
