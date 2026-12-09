//! Pre-flight check for AirPlay (RAOP) speakers. PipeWire's RAOP sink gives
//! no feedback when a speaker refuses it (it just tears the sink down), so
//! before routing audio we do the same OPTIONS + ANNOUNCE handshake ourselves
//! and turn the answer into something a person can act on. Nothing plays:
//! we stop before SETUP/RECORD.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[derive(Debug, Clone, PartialEq)]
pub enum Access {
    Ok,
    /// 403: the device's AirPlay access setting excludes us.
    Forbidden,
    /// 401/470: a password or device verification (PIN) is required.
    NeedsAuth(u16),
    Unreachable(String),
    Other(u16),
}

async fn request(
    r: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    w: &mut tokio::net::tcp::OwnedWriteHalf,
    head: &str,
    body: &str,
) -> std::io::Result<u16> {
    w.write_all(head.as_bytes()).await?;
    w.write_all(body.as_bytes()).await?;
    let mut line = String::new();
    r.read_line(&mut line).await?;
    let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut len = 0usize;
    loop {
        line.clear();
        if r.read_line(&mut line).await? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut skip = vec![0u8; len.min(65536)];
    tokio::io::AsyncReadExt::read_exact(r, &mut skip).await?;
    Ok(status)
}

pub async fn probe(ip: IpAddr, port: u16) -> Access {
    match tokio::time::timeout(Duration::from_secs(4), probe_inner(ip, port)).await {
        Ok(a) => a,
        Err(_) => Access::Unreachable("no answer within 4 s".into()),
    }
}

async fn probe_inner(ip: IpAddr, port: u16) -> Access {
    let sock = match TcpStream::connect(SocketAddr::new(ip, port)).await {
        Ok(s) => s,
        Err(e) => return Access::Unreachable(e.to_string()),
    };
    let local = sock.local_addr().map(|a| a.ip()).unwrap_or(ip);
    let (r, mut w) = sock.into_split();
    let mut r = BufReader::new(r);
    let mut sid = [0u8; 4];
    let _ = openssl::rand::rand_bytes(&mut sid);
    let session = u32::from_be_bytes(sid);
    let url = format!("rtsp://{local}/{session}");
    let common = |cseq: u32| {
        format!("CSeq: {cseq}\r\nUser-Agent: Airway/{}\r\nClient-Instance: 00000000{session:08X}\r\n", env!("CARGO_PKG_VERSION"))
    };
    match request(&mut r, &mut w, &format!("OPTIONS * RTSP/1.0\r\n{}\r\n", common(1)), "").await {
        Ok(200) => {}
        Ok(s) => return classify(s),
        Err(e) => return Access::Unreachable(e.to_string()),
    }
    let v = if ip.is_ipv4() { 4 } else { 6 };
    let sdp = format!(
        "v=0\r\no=iTunes {session} 0 IN IP{v} {local}\r\ns=iTunes\r\nc=IN IP{v} {ip}\r\nt=0 0\r\n\
         m=audio 0 RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n"
    );
    let head = format!(
        "ANNOUNCE {url} RTSP/1.0\r\n{}Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n",
        common(2),
        sdp.len()
    );
    let status = match request(&mut r, &mut w, &head, &sdp).await {
        Ok(s) => s,
        Err(e) => return Access::Unreachable(e.to_string()),
    };
    if status == 200 {
        let _ = request(&mut r, &mut w, &format!("TEARDOWN {url} RTSP/1.0\r\n{}\r\n", common(3)), "").await;
    }
    classify(status)
}

fn classify(status: u16) -> Access {
    match status {
        200 => Access::Ok,
        403 => Access::Forbidden,
        401 | 470 => Access::NeedsAuth(status),
        s => Access::Other(s),
    }
}

/// What to tell the user, given the device model from its advertisement.
pub fn advice(name: &str, model: &str, access: &Access) -> Option<String> {
    let mac = model.starts_with("Mac") || model.starts_with("iMac");
    let appletv = model.starts_with("AppleTV");
    let homepod = model.starts_with("AudioAccessory");
    Some(match access {
        Access::Ok => return None,
        Access::Forbidden if appletv => format!(
            "\"{name}\" refused AirPlay from this computer. On the Apple TV open Settings → AirPlay and HomeKit → \
             Allow Access and choose \"Everyone\" or \"Anyone on the Same Network\"."
        ),
        Access::Forbidden if homepod => format!(
            "\"{name}\" refused AirPlay from this computer. In the Home app open Home Settings → Speakers & TV → \
             Allow Speaker & TV Access and choose \"Everyone\" or \"Anyone on the Same Network\"."
        ),
        Access::Forbidden if mac => format!(
            "\"{name}\" refused AirPlay from this computer. On that Mac open System Settings → General → AirDrop & \
             Handoff → AirPlay Receiver and set \"Allow AirPlay for\" to \"Anyone on the same network\" or \"Everyone\"."
        ),
        Access::Forbidden => format!("\"{name}\" refused AirPlay from this computer (403). Check its AirPlay access settings."),
        Access::NeedsAuth(_) => format!(
            "\"{name}\" requires a password or device verification, which PipeWire's AirPlay sender doesn't support. \
             Turn off \"Require Password\"/device verification in its AirPlay settings."
        ),
        Access::Unreachable(e) => format!("Can't reach \"{name}\" ({e})."),
        Access::Other(s) => format!("\"{name}\" rejected the AirPlay session (RTSP {s})."),
    })
}
