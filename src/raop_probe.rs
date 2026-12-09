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
    /// Accepted after answering a password challenge.
    OkWithPassword,
    /// 403: the device's AirPlay access setting excludes us.
    Forbidden,
    /// 401: a password is required (and we don't have one).
    NeedsPassword,
    /// 401 again after sending the saved password.
    WrongPassword,
    /// 470: device verification (on-screen PIN) is required.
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
    Ok(request_h(r, w, head, body).await?.0)
}

async fn request_h(
    r: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    w: &mut tokio::net::tcp::OwnedWriteHalf,
    head: &str,
    body: &str,
) -> std::io::Result<(u16, Option<String>)> {
    w.write_all(head.as_bytes()).await?;
    w.write_all(body.as_bytes()).await?;
    let mut line = String::new();
    r.read_line(&mut line).await?;
    let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut len = 0usize;
    let mut auth = None;
    loop {
        line.clear();
        if r.read_line(&mut line).await? == 0 || line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        if lower.starts_with("www-authenticate:") {
            auth = Some(line["www-authenticate:".len()..].trim().to_string());
        }
    }
    let mut skip = vec![0u8; len.min(65536)];
    tokio::io::AsyncReadExt::read_exact(r, &mut skip).await?;
    Ok((status, auth))
}

/// RTSP Authorization header for a WWW-Authenticate challenge, the way
/// PipeWire's RAOP sink answers it (user "iTunes").
pub fn authorization(challenge: &str, method: &str, uri: &str, password: &str) -> Option<String> {
    use openssl::hash::{MessageDigest, hash};
    const USER: &str = "iTunes";
    let md5 = |s: String| -> String {
        hash(MessageDigest::md5(), s.as_bytes()).map(|d| d.iter().map(|b| format!("{b:02x}")).collect()).unwrap_or_default()
    };
    let param = |k: &str| -> Option<String> {
        let i = challenge.find(&format!("{k}=\""))? + k.len() + 2;
        Some(challenge[i..].split('"').next()?.to_string())
    };
    if challenge.starts_with("Basic") {
        let enc = openssl::base64::encode_block(format!("{USER}:{password}").as_bytes());
        return Some(format!("Basic {enc}"));
    }
    if challenge.starts_with("Digest") {
        let (realm, nonce) = (param("realm")?, param("nonce")?);
        let ha1 = md5(format!("{USER}:{realm}:{password}"));
        let ha2 = md5(format!("{method}:{uri}"));
        let resp = md5(format!("{ha1}:{nonce}:{ha2}"));
        return Some(format!("Digest username=\"{USER}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{resp}\""));
    }
    None
}

pub async fn probe(ip: IpAddr, port: u16) -> Access {
    probe_with(ip, port, None).await
}

/// Like `probe`, answering a password challenge with `password` if given.
pub async fn probe_with(ip: IpAddr, port: u16, password: Option<&str>) -> Access {
    match tokio::time::timeout(Duration::from_secs(4), probe_inner(ip, port, password)).await {
        Ok(a) => a,
        Err(_) => Access::Unreachable("no answer within 4 s".into()),
    }
}

async fn probe_inner(ip: IpAddr, port: u16, password: Option<&str>) -> Access {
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
    // Password-protected speakers challenge the very first request.
    let mut auth_for: Option<String> = None; // the challenge, once seen
    let mut cseq = 1u32;
    match request_h(&mut r, &mut w, &format!("OPTIONS * RTSP/1.0\r\n{}\r\n", common(cseq)), "").await {
        Ok((200, _)) => {}
        Ok((401, ch)) => {
            let (Some(pw), Some(ch)) = (password, ch) else { return Access::NeedsPassword };
            cseq += 1;
            let a = authorization(&ch, "OPTIONS", "*", pw).unwrap_or_default();
            match request(&mut r, &mut w, &format!("OPTIONS * RTSP/1.0\r\n{}Authorization: {a}\r\n\r\n", common(cseq)), "").await {
                Ok(200) => auth_for = Some(ch),
                Ok(401) => return Access::WrongPassword,
                Ok(s) => return classify(s),
                Err(e) => return Access::Unreachable(e.to_string()),
            }
        }
        Ok((s, _)) => return classify(s),
        Err(e) => return Access::Unreachable(e.to_string()),
    }
    cseq += 1;
    let v = if ip.is_ipv4() { 4 } else { 6 };
    let sdp = format!(
        "v=0\r\no=iTunes {session} 0 IN IP{v} {local}\r\ns=iTunes\r\nc=IN IP{v} {ip}\r\nt=0 0\r\n\
         m=audio 0 RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n"
    );
    let announce = |cseq: u32, auth: Option<String>| {
        let auth = auth.map(|a| format!("Authorization: {a}\r\n")).unwrap_or_default();
        format!(
            "ANNOUNCE {url} RTSP/1.0\r\n{}{auth}Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n",
            common(cseq),
            sdp.len()
        )
    };
    let pre_auth = match (&auth_for, password) {
        (Some(ch), Some(pw)) => authorization(ch, "ANNOUNCE", &url, pw),
        _ => None,
    };
    let (mut status, challenge) = match request_h(&mut r, &mut w, &announce(cseq, pre_auth), &sdp).await {
        Ok(s) => s,
        Err(e) => return Access::Unreachable(e.to_string()),
    };
    cseq += 1;
    if status == 200 && auth_for.is_some() {
        let _ = request(&mut r, &mut w, &format!("TEARDOWN {url} RTSP/1.0\r\n{}\r\n", common(cseq)), "").await;
        return Access::OkWithPassword;
    }
    if status == 401 && auth_for.is_some() {
        return Access::WrongPassword;
    }
    if status == 401 {
        if let (Some(pw), Some(ch)) = (password, challenge.as_deref()) {
            let auth = authorization(ch, "ANNOUNCE", &url, pw);
            status = match request(&mut r, &mut w, &announce(cseq, auth), &sdp).await {
                Ok(s) => s,
                Err(e) => return Access::Unreachable(e.to_string()),
            };
            cseq += 1;
            if status == 401 {
                return Access::WrongPassword;
            }
            if status == 200 {
                let _ = request(&mut r, &mut w, &format!("TEARDOWN {url} RTSP/1.0\r\n{}\r\n", common(cseq)), "").await;
                return Access::OkWithPassword;
            }
        }
    }
    if status == 200 {
        let _ = request(&mut r, &mut w, &format!("TEARDOWN {url} RTSP/1.0\r\n{}\r\n", common(cseq)), "").await;
    }
    classify(status)
}

fn classify(status: u16) -> Access {
    match status {
        200 => Access::Ok,
        403 => Access::Forbidden,
        401 => Access::NeedsPassword,
        470 => Access::NeedsAuth(status),
        s => Access::Other(s),
    }
}

/// Short reason for the tray menu, e.g. "blocked by its AirPlay settings".
pub fn short_reason(access: &Access) -> &'static str {
    match access {
        Access::Ok | Access::OkWithPassword => "",
        Access::Forbidden => "blocked by its settings",
        Access::NeedsPassword => "needs a password",
        Access::WrongPassword => "wrong password",
        Access::NeedsAuth(_) => "needs device verification",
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
                       4. Choose \"Anyone on the Same Network\" (or \"Everyone\")\n  \
                       5. Optional: turn on Require Password. Airway will ask for it and remember it",
        "HomePod" => "On an iPhone or iPad:\n  1. Open the Home app\n  2. Tap ⋯ → Home Settings → Speakers & TV\n  \
                      3. Under Allow Speaker & TV Access, choose \"Anyone on the Same Network\" (or \"Everyone\")\n  \
                      4. Optional: turn on Require Password. Airway will ask for it and remember it",
        "Mac" => "On that Mac:\n  1. Open System Settings → General → AirDrop & Handoff\n  2. Make sure AirPlay Receiver is on\n  \
                  3. Set \"Allow AirPlay for\" to \"Anyone on the same network\" (or \"Everyone\")\n  \
                  4. Optional: turn on Require Password. Airway will ask for it and remember it",
        _ => "Open the speaker's AirPlay settings and allow AirPlay from everyone on the network, without a password.",
    };
    Some(match access {
        Access::Ok | Access::OkWithPassword => return None,
        Access::Forbidden if k == "Apple TV" => format!(
            "{name} is set to only accept AirPlay from Apple devices in your Home, but Airway can still play to it \
             by pairing: click {name} in Airway's menu, and type the 4-digit code the TV shows. You only do this once."
        ),
        Access::Forbidden => format!(
            "{name} ({k}) is set to only accept AirPlay from Apple devices in your Home, so it turned this computer \
             away (it answered \"403 Forbidden\"). This isn't a problem with your computer, network or firewall; \
             it's a setting on the {k} itself, and Apple's default.\n\n\
             A password can't get past this setting: it only admits devices signed into your Apple Home, which a \
             Linux computer can't join. To allow Airway, with or without a password:\n\n{steps}\n\n\
             Then pick {name} in Airway again."
        ),
        Access::NeedsPassword => format!(
            "{name} ({k}) is protected with an AirPlay password. Click it in Airway's menu and enter the password; \
             Airway remembers it."
        ),
        Access::WrongPassword => format!(
            "The password Airway has saved for {name} was rejected. Click {name} in Airway's menu to enter it again."
        ),
        Access::NeedsAuth(code) => format!(
            "{name} ({k}) asks for on-screen device verification (a PIN; it answered {code}), which PipeWire's \
             AirPlay sender doesn't support. Turn off device verification in its AirPlay settings.\n\n{steps}\n\n\
             Then pick {name} in Airway again."
        ),
        Access::Unreachable(e) => {
            format!("Airway couldn't reach {name} ({e}). It may be asleep, switched off or on another network.")
        }
        Access::Other(code) => format!("{name} ({k}) refused the AirPlay session (RTSP {code}).\n\n{steps}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_matches_rfc2617() {
        // HA1 = MD5("iTunes:raop:secret"), HA2 = MD5("ANNOUNCE:rtsp://x/1")
        let a = authorization("Digest realm=\"raop\", nonce=\"abc\"", "ANNOUNCE", "rtsp://x/1", "secret").unwrap();
        use openssl::hash::{MessageDigest, hash};
        let md5 = |s: &str| hash(MessageDigest::md5(), s.as_bytes()).unwrap().iter().map(|b| format!("{b:02x}")).collect::<String>();
        let expect = md5(&format!("{}:abc:{}", md5("iTunes:raop:secret"), md5("ANNOUNCE:rtsp://x/1")));
        assert!(a.contains(&format!("response=\"{expect}\"")), "{a}");
        assert!(a.starts_with("Digest username=\"iTunes\""));
        assert_eq!(authorization("Basic realm=\"raop\"", "ANNOUNCE", "u", "pw").unwrap(), "Basic aVR1bmVzOnB3");
    }
}
