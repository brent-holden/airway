//! Checks the MPRIS player: its bus name appears only while something plays,
//! its properties, and that Pause/Stop calls arrive. Run on a private bus:
//!
//!   dbus-run-session -- cargo run --example mpris_test

use airway::desktop::{MediaAction, Mpris, NowPlaying};
use anyhow::{Result, ensure};
use std::time::Duration;
use zbus::Connection;

async fn has_name(c: &Connection) -> Result<bool> {
    let dbus = zbus::fdo::DBusProxy::new(c).await?;
    Ok(dbus.name_has_owner("org.mpris.MediaPlayer2.Airway".try_into()?).await?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut m = Mpris::start(tx).await?;
    let c = Connection::session().await?;
    ensure!(!has_name(&c).await?, "name owned while idle");
    m.update(Some(NowPlaying {
        title: "Test tone".into(),
        artist: Some("Band".into()),
        source: "BubbleUPnP".into(),
        paused: false,
        can_pause: true,
        length_us: Some(6_000_000),
    }))
    .await;
    ensure!(has_name(&c).await?, "name not owned while playing");
    let p = zbus::Proxy::new(&c, "org.mpris.MediaPlayer2.Airway", "/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player").await?;
    let status: String = p.get_property("PlaybackStatus").await?;
    ensure!(status == "Playing", "status {status}");
    let meta: std::collections::HashMap<String, zbus::zvariant::OwnedValue> = p.get_property("Metadata").await?;
    let title: String = meta["xesam:title"].clone().try_into()?;
    ensure!(title == "Test tone", "title {title}");
    p.call_method("Pause", &()).await?;
    ensure!(tokio::time::timeout(Duration::from_secs(1), rx.recv()).await? == Some(MediaAction::Pause), "pause");
    p.call_method("Stop", &()).await?;
    ensure!(tokio::time::timeout(Duration::from_secs(1), rx.recv()).await? == Some(MediaAction::Stop), "stop");
    m.update(None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    ensure!(!has_name(&c).await?, "name still owned after stop");
    println!("MPRIS checks passed");
    Ok(())
}
