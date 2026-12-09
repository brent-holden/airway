//! Prints a Cast group's members (no app is launched, nothing plays).
//!   cargo run --example multizone -- "Group name"
use airway::cast::{discovery, protocol};
use serde_json::json;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let name = std::env::args().nth(1).ok_or_else(|| anyhow::anyhow!("usage: multizone <group name>"))?;
    let devs = discovery::discover().await?;
    let g = devs.iter().find(|d| d.name == name).ok_or_else(|| anyhow::anyhow!("not found"))?;
    let (mut w, mut rx) = protocol::connect(std::net::SocketAddr::new(g.addr, g.port), Some(&g.iface)).await?;
    w.send("sender-0", "receiver-0", protocol::NS_CONNECTION, &json!({"type":"CONNECT"})).await?;
    w.send("sender-0", "receiver-0", "urn:x-cast:com.google.cast.multizone", &json!({"type":"GET_STATUS","requestId":1})).await?;
    let t = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(t);
    loop {
        tokio::select! {
            _ = &mut t => break,
            Some(m) = rx.recv() => if m.namespace.ends_with("multizone") { println!("{}", m.payload); }
        }
    }
    for d in &devs { println!("mdns id {:<36} {}", d.id, d.name); }
    Ok(())
}
