//! Exercises the audio routing code against local sinks (no AirPlay devices
//! are touched): single target, multi-target combine-sink, then restore.
use airway::audio_out;

async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (a, b) = (args[0].clone(), args[1].clone());
    let original = audio_out::default_sink().await.unwrap();
    audio_out::apply(std::slice::from_ref(&a), Some(&original)).await?;
    settle().await;
    assert_eq!(audio_out::default_sink().await.as_deref(), Some(a.as_str()));
    println!("single target ok");
    audio_out::apply(&[a.clone(), b.clone()], Some(&original)).await?;
    settle().await;
    assert_eq!(audio_out::default_sink().await.as_deref(), Some(audio_out::COMBINE_SINK));
    println!("combine sink ok");
    audio_out::apply(&[], Some(&original)).await?;
    settle().await;
    assert_eq!(audio_out::default_sink().await.as_deref(), Some(original.as_str()));
    let mods = tokio::process::Command::new("pactl").args(["list", "short", "modules"]).output().await?;
    assert!(!String::from_utf8_lossy(&mods.stdout).contains(audio_out::COMBINE_SINK), "combine sink unloaded");
    println!("restore ok");
    Ok(())
}
