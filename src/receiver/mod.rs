//! AirPlay screen-mirroring receiver, written from scratch apart from the
//! FairPlay key-unwrap (see fairplay.rs).
//!
//! Fixed ports (so the firewall can be opened narrowly):
//!   TCP 7000  RTSP control         TCP 7100  mirror video stream
//!   UDP 7012  audio data           UDP 7013  audio control
//!   UDP 7011  timing (NTP-style)

pub mod audio;
pub mod crypto;
pub mod fairplay;
pub mod mdns;
pub mod mirror;
pub mod ntp;
pub mod pairing;
pub mod pin_pairing;
pub mod rtsp;

use crate::config::{Config, data_dir};
use anyhow::{Context, Result};
use pairing::Identity;
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub const RTSP_PORT: u16 = 7000;
pub const MIRROR_PORT: u16 = 7100;
pub const AUDIO_DATA_PORT: u16 = 7012;
pub const AUDIO_CTRL_PORT: u16 = 7013;
pub const TIMING_PORT: u16 = 7011;

/// Status notifications for the tray/controller.
#[derive(Debug, Clone)]
pub enum ReceiverEvent {
    ClientConnected { name: String },
    ClientDisconnected,
    Error(String),
}

/// Requests that must run on the GTK main thread.
pub enum UiRequest {
    /// Open the mirror window and hand back the video pipeline's appsrc.
    OpenVideo {
        title: String,
        reply: oneshot::Sender<Option<gstreamer_app::AppSrc>>,
    },
    CloseVideo,
    /// Open the mirror window playing a stream URL (another Airway sending
    /// its screen); replies whether it started.
    OpenUrl {
        title: String,
        url: String,
        reply: oneshot::Sender<bool>,
    },
    /// Show the "setup needed" window.
    ShowHelp { title: String, text: String, can_fix: bool, copy: Option<String>, recheck: bool },
    ShowAbout,
    /// Ask for a new receiver name.
    RenameReceiver(String),
    /// Set/change/turn off the receiver PIN.
    ReceiverPin(Option<String>),
    /// Ask for the PIN an Apple TV is showing.
    /// `password`: None = PIN on screen; Some(wrong) = AirPlay password is the code.
    AskPin { node: String, label: String, password: Option<bool> },
    /// Ask for an AirPlay speaker's password.
    /// `pin`: it's another Airway's receiver PIN, not an AirPlay password.
    AskPassword { node: String, label: String, wrong: bool, pin: bool },
    /// Controller finished shutting down; quit the GTK app.
    Quit,
}

#[derive(Clone)]
pub struct ReceiverSettings {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub latency_ms: u64,
    pub pin: Option<String>,
}

impl From<&Config> for ReceiverSettings {
    fn from(c: &Config) -> Self {
        Self {
            name: c.receiver_name.clone(),
            width: c.width,
            height: c.height,
            max_fps: c.max_fps,
            latency_ms: c.latency_ms,
            pin: c.receiver_pin.clone().filter(|p| !p.is_empty()),
        }
    }
}

/// State shared by every RTSP connection.
pub struct Shared {
    pub settings: ReceiverSettings,
    pub identity: Identity,
    pub device_id: String,
    pub txt_airplay: Vec<u8>,
    pub txt_raop: Vec<u8>,
    pub mirror_listener: TcpListener,
    pub audio_data: Arc<UdpSocket>,
    pub audio_ctrl: Arc<UdpSocket>,
    pub timing: Arc<UdpSocket>,
    pub events: mpsc::UnboundedSender<ReceiverEvent>,
    pub ui: async_channel::Sender<UiRequest>,
    /// The connection currently streaming; a new client kicks the old one.
    pub active: Mutex<Option<(u64, oneshot::Sender<()>)>>,
    /// Current digest-auth nonce (receiver PIN).
    pub nonce: Mutex<Option<String>>,
    /// Devices that entered the current PIN.
    pub pin_clients: Mutex<Option<pin_pairing::Registry>>,
    /// Flipped to true when the receiver is stopped; every connection exits.
    pub shutdown: tokio::sync::watch::Sender<bool>,
}

impl Shared {
    /// Make `conn_id` the streaming connection, kicking any other.
    pub fn claim(&self, conn_id: u64, kill: oneshot::Sender<()>) {
        let mut a = self.active.lock().unwrap();
        if let Some((old, tx)) = a.take() {
            if old != conn_id {
                log::info!("new client connected; dropping previous session");
                let _ = tx.send(());
            }
        }
        *a = Some((conn_id, kill));
    }

    pub fn release(&self, conn_id: u64) -> bool {
        let mut a = self.active.lock().unwrap();
        if matches!(&*a, Some((id, _)) if *id == conn_id) {
            *a = None;
            true
        } else {
            false
        }
    }

    pub fn kick_active(&self) {
        if let Some((_, tx)) = self.active.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

pub struct Receiver {
    shared: Arc<Shared>,
    accept_task: JoinHandle<()>,
    adv_task: JoinHandle<()>,
}

/// Stable, locally-administered pseudo MAC used as the AirPlay device id.
fn device_mac() -> [u8; 6] {
    let path = data_dir().join("device-id");
    if let Ok(s) = std::fs::read(&path) {
        if s.len() == 6 {
            return s.try_into().unwrap();
        }
    }
    let mut mac = [0u8; 6];
    openssl::rand::rand_bytes(&mut mac).expect("rand");
    mac[0] = (mac[0] & 0xfc) | 0x02; // unicast, locally administered
    let _ = std::fs::create_dir_all(data_dir());
    let _ = std::fs::write(&path, mac);
    mac
}

async fn bind_udp(port: u16) -> Result<Arc<UdpSocket>> {
    Ok(Arc::new(
        UdpSocket::bind(("::", port)).await.with_context(|| format!("binding UDP {port}"))?,
    ))
}

impl Receiver {
    pub async fn start(
        settings: ReceiverSettings,
        events: mpsc::UnboundedSender<ReceiverEvent>,
        ui: async_channel::Sender<UiRequest>,
    ) -> Result<Self> {
        let identity = Identity::load_or_create(&data_dir().join("identity.pem"))?;
        let mac = device_mac();
        let device_id = mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":");
        let pk = identity.public_hex();

        let rtsp = TcpListener::bind(("::", RTSP_PORT))
            .await
            .with_context(|| format!("binding TCP {RTSP_PORT} (is another AirPlay receiver running?)"))?;
        let mirror_listener = TcpListener::bind(("::", MIRROR_PORT))
            .await
            .with_context(|| format!("binding TCP {MIRROR_PORT}"))?;

        let shared = Arc::new(Shared {
            txt_airplay: mdns::txt_wire(&mdns::airplay_txt(&device_id, &pk, settings.pin.is_some())),
            txt_raop: mdns::txt_wire(&mdns::raop_txt(&pk, settings.pin.is_some())),
            settings: settings.clone(),
            identity,
            device_id,
            mirror_listener,
            audio_data: bind_udp(AUDIO_DATA_PORT).await?,
            audio_ctrl: bind_udp(AUDIO_CTRL_PORT).await?,
            timing: bind_udp(TIMING_PORT).await?,
            events,
            ui,
            active: Mutex::new(None),
            nonce: Mutex::new(None),
            pin_clients: Mutex::new(settings.pin.as_deref().map(pin_pairing::Registry::load)),
            shutdown: tokio::sync::watch::channel(false).0,
        });

        let mut adv = mdns::Advertisement::start(&settings.name, &mac, &pk, RTSP_PORT, settings.pin.is_some()).await?;
        let ev = shared.events.clone();
        let adv_task = tokio::spawn(async move {
            let msg = adv.failed().await;
            log::error!("{msg}");
            let _ = ev.send(ReceiverEvent::Error(msg));
            // Keep `adv` (and the surviving child) alive until we're aborted.
            std::future::pending::<()>().await;
        });

        let sh = shared.clone();
        let accept_task = tokio::spawn(async move {
            let mut next_id = 1u64;
            loop {
                match rtsp.accept().await {
                    Ok((sock, peer)) => {
                        let _ = sock.set_nodelay(true);
                        let id = next_id;
                        next_id += 1;
                        log::info!("connection {id} from {}", peer.ip().to_canonical());
                        tokio::spawn(rtsp::serve(sh.clone(), sock, peer, id));
                    }
                    Err(e) => {
                        log::warn!("accept: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                }
            }
        });

        Ok(Self { shared, accept_task, adv_task })
    }

    /// Drop the connected sender, if any (e.g. user closed the window).
    pub fn disconnect_client(&self) {
        self.shared.kick_active();
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.shared.kick_active();
        let _ = self.shared.shutdown.send(true);
        self.accept_task.abort();
        self.adv_task.abort();
    }
}
