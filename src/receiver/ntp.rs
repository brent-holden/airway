//! AirPlay timing: the receiver periodically sends NTP-style requests to the
//! sender's timing port. iOS expects these while a session is up.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;

const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;

fn ntp_now() -> [u8; 8] {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = (d.as_secs() + NTP_EPOCH_OFFSET) as u32;
    let frac = ((d.subsec_nanos() as u64) << 32) / 1_000_000_000;
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&secs.to_be_bytes());
    out[4..].copy_from_slice(&(frac as u32).to_be_bytes());
    out
}

pub async fn run(sock: Arc<UdpSocket>, dst: SocketAddr) {
    let mut req = [0u8; 32];
    req[0] = 0x80;
    req[1] = 0xd2;
    req[3] = 0x07;
    let mut buf = [0u8; 128];
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                req[24..32].copy_from_slice(&ntp_now());
                if let Err(e) = sock.send_to(&req, dst).await {
                    log::debug!("timing request to {dst}: {e}");
                }
            }
            r = sock.recv_from(&mut buf) => {
                if let Ok((n, from)) = r {
                    if n >= 32 && buf[1] & 0x7f == 0x53 {
                        log::trace!("timing reply from {from}");
                    }
                }
            }
        }
    }
}
