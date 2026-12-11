//! Google Cast v2 wire protocol: TLS to the device (self-signed cert), then
//! length-prefixed protobuf `CastMessage`s carrying JSON payloads. The
//! protobuf is tiny, so it's hand-encoded instead of pulling in a codegen.

use anyhow::{Context, Result, bail};
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
use serde_json::Value;
use std::net::SocketAddr;
use std::pin::Pin;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_openssl::SslStream;

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
pub const NS_MULTIZONE: &str = "urn:x-cast:com.google.cast.multizone";

#[derive(Debug, Clone, PartialEq)]
pub struct CastMessage {
    pub source: String,
    pub destination: String,
    pub namespace: String,
    pub payload: String,
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn put_str(out: &mut Vec<u8>, field: u64, s: &str) {
    put_varint(out, (field << 3) | 2);
    put_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

impl CastMessage {
    pub fn encode(&self) -> Vec<u8> {
        let mut m = vec![0x08, 0x00]; // protocol_version = CASTV2_1_0
        put_str(&mut m, 2, &self.source);
        put_str(&mut m, 3, &self.destination);
        put_str(&mut m, 4, &self.namespace);
        m.extend_from_slice(&[0x28, 0x00]); // payload_type = STRING
        put_str(&mut m, 6, &self.payload);
        m
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let mut i = 0;
        let varint = |i: &mut usize| -> Result<u64> {
            let mut v = 0u64;
            let mut shift = 0;
            loop {
                let byte = *b.get(*i).context("truncated varint")?;
                *i += 1;
                v |= ((byte & 0x7f) as u64) << shift;
                if byte & 0x80 == 0 {
                    return Ok(v);
                }
                shift += 7;
                if shift > 63 {
                    bail!("varint overflow");
                }
            }
        };
        let mut m = CastMessage {
            source: String::new(),
            destination: String::new(),
            namespace: String::new(),
            payload: String::new(),
        };
        while i < b.len() {
            let key = varint(&mut i)?;
            match key & 7 {
                0 => {
                    varint(&mut i)?;
                }
                2 => {
                    let len = varint(&mut i)? as usize;
                    let data = b.get(i..i + len).context("truncated field")?;
                    i += len;
                    let s = String::from_utf8_lossy(data).into_owned();
                    match key >> 3 {
                        2 => m.source = s,
                        3 => m.destination = s,
                        4 => m.namespace = s,
                        6 => m.payload = s,
                        _ => {}
                    }
                }
                w => bail!("unsupported protobuf wire type {w}"),
            }
        }
        Ok(m)
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.payload).unwrap_or(Value::Null)
    }
}

pub struct CastWriter {
    w: WriteHalf<SslStream<TcpStream>>,
}

impl CastWriter {
    pub async fn send(&mut self, src: &str, dst: &str, ns: &str, payload: &Value) -> Result<()> {
        let msg = CastMessage {
            source: src.into(),
            destination: dst.into(),
            namespace: ns.into(),
            payload: payload.to_string(),
        }
        .encode();
        self.w.write_all(&(msg.len() as u32).to_be_bytes()).await?;
        self.w.write_all(&msg).await?;
        self.w.flush().await?;
        Ok(())
    }
}

/// Connects and returns a writer plus a channel of incoming messages (read by
/// a background task so callers can `select!` safely). The channel closes
/// when the connection drops.
pub async fn connect(addr: SocketAddr, iface: Option<&str>) -> Result<(CastWriter, mpsc::Receiver<CastMessage>)> {
    let sock = if addr.is_ipv4() { tokio::net::TcpSocket::new_v4()? } else { tokio::net::TcpSocket::new_v6()? };
    // Talk to the device over the LAN interface it was found on, not via
    // whatever VPN route might cover its subnet.
    if let Some(i) = iface {
        if let Err(e) = sock.bind_device(Some(i.as_bytes())) {
            log::debug!("cast: can't pin connection to {i}: {e}");
        }
    }
    let tcp = tokio::time::timeout(std::time::Duration::from_secs(5), sock.connect(addr))
        .await
        .context("connection timed out")??;
    let _ = tcp.set_nodelay(true);
    let mut b = SslConnector::builder(SslMethod::tls())?;
    b.set_verify(SslVerifyMode::NONE); // Cast devices use self-signed certs
    // Follow the system crypto policy where one exists (Fedora/RHEL). Other
    // OpenSSL builds (e.g. the Flatpak runtime's) don't know PROFILE=SYSTEM,
    // and trying it there leaves a broken cipher list that newer Google
    // speakers reject ("handshake failure"), so check on a scratch context.
    if system_profile_known() {
        let _ = b.set_cipher_list("PROFILE=SYSTEM");
    }
    let ssl = b.build().configure()?.verify_hostname(false).use_server_name_indication(false).into_ssl("cast")?;
    let mut stream = SslStream::new(ssl, tcp)?;
    Pin::new(&mut stream).connect().await.context("TLS handshake")?;
    let (r, w) = tokio::io::split(stream);
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(read_loop(r, tx));
    Ok((CastWriter { w }, rx))
}

/// Whether this OpenSSL has a system crypto policy (PROFILE=SYSTEM).
fn system_profile_known() -> bool {
    static KNOWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KNOWN.get_or_init(|| SslConnector::builder(SslMethod::tls()).is_ok_and(|mut b| b.set_cipher_list("PROFILE=SYSTEM").is_ok()))
}

async fn read_loop(mut r: ReadHalf<SslStream<TcpStream>>, tx: mpsc::Sender<CastMessage>) {
    loop {
        let mut len = [0u8; 4];
        if r.read_exact(&mut len).await.is_err() {
            return;
        }
        let len = u32::from_be_bytes(len) as usize;
        if len > 1 << 20 {
            return;
        }
        let mut buf = vec![0u8; len];
        if r.read_exact(&mut buf).await.is_err() {
            return;
        }
        match CastMessage::decode(&buf) {
            Ok(m) => {
                if tx.send(m).await.is_err() {
                    return;
                }
            }
            Err(e) => log::debug!("cast: bad message: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let m = CastMessage {
            source: "sender-0".into(),
            destination: "receiver-0".into(),
            namespace: NS_RECEIVER.into(),
            payload: r#"{"type":"LAUNCH","appId":"CC1AD845","requestId":1}"#.repeat(5),
        };
        let enc = m.encode();
        assert_eq!(&enc[..2], &[0x08, 0x00]);
        assert_eq!(CastMessage::decode(&enc).unwrap(), m);
    }
}
