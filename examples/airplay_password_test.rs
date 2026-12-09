//! Tests password-protected AirPlay end to end against a stand-in receiver
//! that demands Digest auth (like an AirPort Express / Apple TV with
//! "Require Password"):
//!   1. Airway's pre-check: no password / wrong / right.
//!   2. PipeWire's own RAOP sender, started by Airway via pw-cli with the
//!      password, authenticates and starts streaming.
//!
//!   cargo run --example airplay_password_test
use airway::raop_password::PasswordSink;
use airway::raop_probe::{self, Access, authorization};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const PASSWORD: &str = "hunter2";
const NONCE: &str = "4d61726b";

#[derive(Default, Debug)]
struct Seen {
    auth_ok: usize,
    auth_bad: usize,
    record: usize,
    agents: Vec<String>,
}

async fn fake_receiver(l: TcpListener, seen: Arc<Mutex<Seen>>) {
    loop {
        let Ok((s, _)) = l.accept().await else { return };
        let seen = seen.clone();
        tokio::spawn(async move {
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut parts = line.split_whitespace();
                let (method, uri) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
                let (mut cseq, mut len, mut auth, mut agent) = (String::new(), 0usize, None::<String>, String::new());
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).await.unwrap();
                    let t = h.trim_end();
                    if t.is_empty() {
                        break;
                    }
                    let (k, v) = t.split_once(':').map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string())).unwrap_or_default();
                    match k.as_str() {
                        "cseq" => cseq = v,
                        "content-length" => len = v.parse().unwrap_or(0),
                        "authorization" => auth = Some(v),
                        "user-agent" => agent = v,
                        _ => {}
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).await.unwrap();
                let challenge = format!("Digest realm=\"raop\", nonce=\"{NONCE}\"");
                let valid = auth.as_deref() == authorization(&challenge, &method, &uri, PASSWORD).as_deref();
                let mut extra = String::new();
                // Like real password-protected receivers: every request
                // must carry valid credentials for its method and URI.
                let status = match method.as_str() {
                    _ if !valid => {
                        if let Some(a) = &auth {
                            seen.lock().unwrap().auth_bad += 1;
                            eprintln!("   [fake] bad credentials on {method} {uri}: {a}");
                        }
                        extra = format!("WWW-Authenticate: {challenge}\r\n");
                        "401 Unauthorized"
                    }
                    "ANNOUNCE" => {
                        let mut s = seen.lock().unwrap();
                        s.auth_ok += 1;
                        s.agents.push(agent.clone());
                        "200 OK"
                    }
                    "SETUP" => {
                        extra = "Transport: RTP/AVP/UDP;unicast;mode=record;server_port=6150;control_port=6151;timing_port=6152\r\nSession: 1\r\n".into();
                        "200 OK"
                    }
                    "RECORD" => {
                        seen.lock().unwrap().record += 1;
                        extra = "Audio-Latency: 11025\r\n".into();
                        "200 OK"
                    }
                    _ => "200 OK",
                };
                let resp = format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\nServer: AirTunes/105.1\r\n{extra}Content-Length: 0\r\n\r\n");
                if w.write_all(resp.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let l = TcpListener::bind("127.0.0.1:0").await?;
    let port = l.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    tokio::spawn(fake_receiver(l, seen.clone()));
    let ip = "127.0.0.1".parse()?;

    println!("1. Airway pre-check");
    let a = raop_probe::probe_with(ip, port, None).await;
    println!("   no password    -> {a:?}");
    assert_eq!(a, Access::NeedsPassword);
    let a = raop_probe::probe_with(ip, port, Some("wrong")).await;
    println!("   wrong password -> {a:?}");
    assert_eq!(a, Access::WrongPassword);
    let a = raop_probe::probe_with(ip, port, Some(PASSWORD)).await;
    println!("   right password -> {a:?}");
    assert_eq!(a, Access::OkWithPassword);
    seen.lock().unwrap().auth_ok = 0;
    seen.lock().unwrap().agents.clear();

    println!("2. PipeWire RAOP sender with the password (via pw-cli)");
    let args = json!({
        "raop.ip": "127.0.0.1", "raop.port": port, "raop.name": "000000000000@Fake Speaker",
        "raop.hostname": "fake-speaker.local", "raop.transport": "udp",
        "raop.encryption.type": "none", "raop.audio.codec": "PCM", "device.model": "AirPort10,115"
    });
    let sink = PasswordSink::start(&args, "Fake Speaker", PASSWORD).await?;
    println!("   sink created: {}", sink.node);
    // Play a moment of silence into it so PipeWire connects.
    let status = tokio::process::Command::new("gst-launch-1.0")
        .args(["-q", "audiotestsrc", "wave=silence", "num-buffers=150", "!", "audio/x-raw,rate=44100,channels=2", "!", "pulsesink"])
        .arg(format!("device={}", sink.node))
        .status()
        .await?;
    assert!(status.success());
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let s = seen.lock().unwrap();
    println!("   receiver saw: {} authenticated ANNOUNCE ({:?}), {} rejected, {} RECORD", s.auth_ok, s.agents, s.auth_bad, s.record);
    assert!(s.agents.iter().any(|a| a.contains("PipeWire")), "PipeWire must authenticate");
    assert!(s.record >= 1, "PipeWire must start streaming");
    println!("OK");
    Ok(())
}
