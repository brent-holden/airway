//! AirPlay screen-mirroring receiver, written from scratch apart from the
//! FairPlay key-unwrap (see fairplay.rs).
//!
//! Fixed ports (so the firewall can be opened narrowly):
//!   TCP 7000  RTSP control         TCP 7100  mirror video stream
//!   UDP 7012  audio data           UDP 7013  audio control
//!   UDP 7011  timing (NTP-style)
//!   TCP 7200  DLNA renderer        UDP 1900  DLNA discovery (SSDP)

pub mod access;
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
    /// Someone is using the receiver; `what` is the status line for the window.
    ClientConnected { what: String },
    ClientDisconnected,
    /// Details of what's playing (DLNA media), for the desktop's media
    /// controls; follows `ClientConnected`.
    Media(crate::desktop::NowPlaying),
    Error(String),
}

/// Requests that must run on the GTK main thread.
pub enum UiRequest {
    /// Open the mirror window and hand back the video pipeline's appsrc.
    OpenVideo {
        /// Who the window is for; `CloseVideo` only closes its owner's window.
        owner: u64,
        title: String,
        reply: oneshot::Sender<Option<gstreamer_app::AppSrc>>,
    },
    /// Close the window if `owner` opened it (None: whatever is open).
    CloseVideo { owner: Option<u64> },
    /// Open the mirror window playing a stream URL (another Airway sending
    /// its screen); replies whether it started.
    OpenUrl {
        owner: u64,
        title: String,
        url: String,
        reply: oneshot::Sender<bool>,
    },
    /// Play a URL from a DLNA controller (an Android app): video in the
    /// mirror window, a photo in it, music without a window. Replies with
    /// the pipeline to control (pause, seek, volume). `on_end` is called on
    /// the GTK thread at end of stream (None) or on an error (Some).
    OpenMedia {
        owner: u64,
        title: String,
        url: String,
        kind: crate::video::MediaKind,
        on_end: Box<dyn Fn(Option<String>) + Send>,
        reply: oneshot::Sender<Option<gstreamer::Element>>,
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
    /// "Allow this device?" as a dialog (when notifications don't work).
    AskAllow { name: String, detail: String, reply: oneshot::Sender<access::Decision> },
    /// Open the detailed log in the user's text viewer.
    OpenLog,
    /// Open (or raise) the Airway window, on a page ("devices", "settings").
    ShowWindow(Option<&'static str>),
    /// The state to show in the Airway window (sent whenever it changes).
    View(Box<crate::tray::View>),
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
    /// Ask before a new device plays here.
    pub ask: bool,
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
            ask: c.receiver_ask,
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
    /// Who is using the screen; a new client kicks the old one.
    pub floor: Arc<Floor>,
    /// "Allow this device?"
    pub access: Arc<access::Access>,
    /// Current digest-auth nonce (receiver PIN).
    pub nonce: Mutex<Option<String>>,
    /// Devices that entered the current PIN.
    pub pin_clients: Mutex<Option<pin_pairing::Registry>>,
    /// Flipped to true when the receiver is stopped; every connection exits.
    pub shutdown: tokio::sync::watch::Sender<bool>,
}

/// The single "stage" both receivers share (AirPlay sessions and DLNA
/// playback): whoever claims it kicks the previous holder.
#[derive(Default)]
pub struct Floor(Mutex<Option<(u64, oneshot::Sender<()>)>>);

impl Floor {
    /// Make `id` the holder, kicking any other.
    pub fn claim(&self, id: u64, kill: oneshot::Sender<()>) {
        let mut a = self.0.lock().unwrap();
        if let Some((old, tx)) = a.take()
            && old != id {
            log::info!("new client connected; dropping previous session");
            let _ = tx.send(());
        }
        *a = Some((id, kill));
    }

    pub fn release(&self, id: u64) -> bool {
        let mut a = self.0.lock().unwrap();
        if matches!(&*a, Some((h, _)) if *h == id) {
            *a = None;
            true
        } else {
            false
        }
    }

    pub fn kick(&self) {
        if let Some((_, tx)) = self.0.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }

    /// Nobody holds it (e.g. after the user clicked Disconnect).
    pub fn is_free(&self) -> bool {
        self.0.lock().unwrap().is_none()
    }
}

impl Shared {
    /// Make `conn_id` the streaming connection, kicking any other.
    pub fn claim(&self, conn_id: u64, kill: oneshot::Sender<()>) {
        self.floor.claim(conn_id, kill)
    }

    pub fn release(&self, conn_id: u64) -> bool {
        self.floor.release(conn_id)
    }

    pub fn kick_active(&self) {
        self.floor.kick()
    }
}

pub struct Receiver {
    shared: Arc<Shared>,
    accept_task: JoinHandle<()>,
    adv_task: JoinHandle<()>,
    /// DLNA renderer for Android apps.
    _dlna: Option<crate::dlna::Renderer>,
}

/// Stable, locally-administered pseudo MAC used as the AirPlay device id.
fn device_mac() -> [u8; 6] {
    let path = data_dir().join("device-id");
    if let Ok(s) = std::fs::read(&path)
        && s.len() == 6 {
        return s.try_into().unwrap();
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
        crate::net::udp_socket(port).await.with_context(|| format!("binding UDP {port}"))?,
    ))
}

impl Receiver {
    pub async fn start(
        settings: ReceiverSettings,
        events: mpsc::UnboundedSender<ReceiverEvent>,
        ui: async_channel::Sender<UiRequest>,
        prompts: mpsc::UnboundedSender<access::Prompt>,
    ) -> Result<Self> {
        // With a PIN, DLNA (which can't ask for one) still needs the user's OK.
        let access = Arc::new(access::Access::new(settings.ask || settings.pin.is_some(), Some(prompts)));
        let identity = Identity::load_or_create(&data_dir().join("identity.pem"))?;
        let mac = device_mac();
        let device_id = mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":");
        let pk = identity.public_hex();

        let rtsp = crate::net::tcp_listener(RTSP_PORT)
            .with_context(|| format!("binding TCP {RTSP_PORT} (is another AirPlay receiver running?)"))?;
        let mirror_listener = crate::net::tcp_listener(MIRROR_PORT).with_context(|| format!("binding TCP {MIRROR_PORT}"))?;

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
            floor: Arc::new(Floor::default()),
            access: access.clone(),
            nonce: Mutex::new(None),
            pin_clients: Mutex::new(settings.pin.as_deref().map(pin_pairing::Registry::load)),
            shutdown: tokio::sync::watch::channel(false).0,
        });

        // Without Avahi the receiver still works for anything that knows its
        // address (and DLNA, which has its own discovery), so that's reported
        // rather than refusing to start.
        let adv = mdns::Advertisement::start(&settings.name, &mac, &pk, RTSP_PORT, settings.pin.is_some()).await;
        let ev = shared.events.clone();
        let adv_task = tokio::spawn(async move {
            let msg = match adv {
                Ok(mut adv) => {
                    let msg = adv.failed().await;
                    log::error!("{msg}");
                    let _ = ev.send(ReceiverEvent::Error(msg));
                    // Keep `adv` (and the surviving child) alive until aborted.
                    std::future::pending::<()>().await;
                    return;
                }
                Err(e) => format!("iPads and iPhones can't see this computer: {e:#}"),
            };
            log::error!("{msg}");
            let _ = ev.send(ReceiverEvent::Error(msg));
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

        let dlna = match crate::dlna::Renderer::start(&settings.name, shared.floor.clone(), access, shared.events.clone(), shared.ui.clone()).await {
            Ok(r) => Some(r),
            Err(e) => {
                log::error!("DLNA renderer: {e:#}");
                let _ = shared.events.send(ReceiverEvent::Error(format!("Android (DLNA) unavailable: {e:#}")));
                None
            }
        };

        Ok(Self { shared, accept_task, adv_task, _dlna: dlna })
    }

    /// Drop the connected sender, if any (e.g. user closed the window).
    pub fn disconnect_client(&self) {
        self.shared.kick_active();
    }

    /// Play/pause from the desktop's media controls (DLNA media only; a
    /// mirrored screen can only be stopped).
    pub async fn media_action(&self, a: crate::desktop::MediaAction) {
        if a == crate::desktop::MediaAction::Stop {
            self.disconnect_client();
        } else if let Some(d) = &self._dlna {
            d.control(a).await;
        }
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
