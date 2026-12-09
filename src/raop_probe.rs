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

/// Short reason for the tray menu, e.g. "blocked by its AirPlay settings".
pub fn short_reason(access: &Access) -> &'static str {
    match access {
        Access::Ok => "",
        Access::Forbidden => "blocked by its AirPlay settings",
        Access::NeedsAuth(_) => "needs a password (unsupported)",
        Access::Unreachable(_) => "not reachable",
        Access::Other(_) => "refused",
    }
}

fn kind(model: &str) -> &'static str {
    if model.starts_with("AppleTV") {
        "Apple TV"
    } else if model.starts_with("AudioAccessory") {
        "HomePod"
    } else if model.starts_with("Mac") || model.starts_with("iMac") {
        "Mac"
    } else {
        "device"
    }
}

/// What happened and what to do, in plain words, for one speaker.
pub fn advice(name: &str, model: &str, access: &Access) -> Option<String> {
    let k = kind(model);
    let steps = match k {
        "Apple TV" => "On the Apple TV:\n  1. Open Settings\n  2. Go to AirPlay and HomeKit\n  3. Select Allow Access\n  \
                       4. Choose \"Everyone\" or \"Anyone on the Same Network\"\n  5. Make sure Require Password is off",
        "HomePod" => "On an iPhone or iPad:\n  1. Open the Home app\n  2. Tap ⋯ → Home Settings → Speakers & TV\n  \
                      3. Under Allow Speaker & TV Access, choose \"Everyone\" or \"Anyone on the Same Network\"\n  \
                      4. Make sure Require Password is off",
        "Mac" => "On that Mac:\n  1. Open System Settings → General → AirDrop & Handoff\n  2. Make sure AirPlay Receiver is on\n  \
                  3. Set \"Allow AirPlay for\" to \"Anyone on the same network\" or \"Everyone\"\n  \
                  4. Make sure Require Password is off",
        _ => "Open the speaker's AirPlay settings and allow AirPlay from everyone on the network, without a password.",
    };
    Some(match access {
        Access::Ok => return None,
        Access::Forbidden => format!(
            "{name} ({k}) is set to only accept AirPlay from Apple devices in your Home, so it turned this computer \
             away (it answered \"403 Forbidden\"). This isn't a problem with your computer, network or firewall; \
             it's a setting on the {k} itself, and Apple's default.\n\n{steps}\n\nThen pick {name} in Airway again."
        ),
        Access::NeedsAuth(code) => format!(
            "{name} ({k}) asks for a password or a verification PIN (it answered {code}). PipeWire's AirPlay sender, \
             which Airway uses, doesn't support that.\n\n{steps}\n\nThen pick {name} in Airway again."
        ),
        Access::Unreachable(e) => {
            format!("Airway couldn't reach {name} ({e}). It may be asleep, switched off or on another network.")
        }
        Access::Other(code) => format!("{name} ({k}) refused the AirPlay session (RTSP {code}).\n\n{steps}"),
    })
}
