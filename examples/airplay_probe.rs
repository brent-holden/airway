//! Checks whether each AirPlay speaker will accept audio from this computer
//! (OPTIONS + ANNOUNCE, then TEARDOWN; nothing plays).
//!   cargo run --example airplay_probe [-- "Speaker name"]
use airway::{audio_out, raop_probe};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let only = std::env::args().nth(1);
    for s in audio_out::list("").await? {
        if only.as_ref().is_some_and(|o| *o != s.label) {
            continue;
        }
        let Some(ip) = s.ip else { continue };
        let a = raop_probe::probe(ip, s.port).await;
        println!("{:<26} {:<16} {:?}", s.label, s.model, a);
        if let Some(adv) = raop_probe::advice(&s.label, &s.model, &a) {
            println!("    {}", adv.replace('\n', "\n    "));
        }
    }
    Ok(())
}
