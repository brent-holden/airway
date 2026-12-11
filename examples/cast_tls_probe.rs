//! Opens (and closes) the Cast TLS connection to a device, nothing else:
//!   cargo run --example cast_tls_probe -- 192.168.0.179
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::init();
    let ip: std::net::IpAddr = std::env::args().nth(1).expect("device IP").parse()?;
    match airway::cast::protocol::connect(std::net::SocketAddr::new(ip, 8009), None).await {
        Ok(_) => println!("TLS OK"),
        Err(e) => println!("TLS failed: {e:#}"),
    }
    Ok(())
}
