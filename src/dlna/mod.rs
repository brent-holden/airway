//! DLNA / UPnP AV media renderer, so Android apps (BubbleUPnP, Web Video
//! Caster, LocalCast…) can play videos, music and photos on this computer. It runs alongside the AirPlay receiver
//! and shares its window: whichever starts last takes the screen.
//!
//! A controller finds us over SSDP (UDP 1900), reads our description from the
//! HTTP server here (TCP 7200), then drives three services with SOAP:
//! AVTransport (set URI, play, pause, seek, stop, position), RenderingControl
//! (volume, mute) and ConnectionManager (what formats we take). It can also
//! subscribe to state changes (GENA), which we push to its callback URL.
//!
//! DLNA has no authentication, so the renderer only runs while no receiver
//! PIN is set (see `receiver::Receiver::start`).

pub mod ssdp;
pub mod xml;

use crate::config::data_dir;
use crate::receiver::rtsp::{Request, read_request};
use crate::receiver::access::{self, Access};
use crate::receiver::{Floor, ReceiverEvent, UiRequest};
use crate::video::MediaKind;
use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use xml::{AVT, CMS, Didl, RCS};

pub const HTTP_PORT: u16 = 7200;
/// The renderer's id on the shared floor and as the window owner (AirPlay
/// connections count up from 1).
const OWNER: u64 = u64::MAX - 1;
/// Event subscriptions kept at once (controllers renew theirs; expired ones
/// are dropped).
const MAX_SUBS: usize = 32;
const ICON: &[u8] = include_bytes!("../../data/icons/airway-dlna-120.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Svc {
    AvTransport,
    Rendering,
    Connection,
}

impl Svc {
    fn from_path(p: &str) -> Option<Svc> {
        match p.rsplit('/').next()? {
            "AVTransport" => Some(Svc::AvTransport),
            "RenderingControl" => Some(Svc::Rendering),
            "ConnectionManager" => Some(Svc::Connection),
            _ => None,
        }
    }
    fn urn(self) -> &'static str {
        match self {
            Svc::AvTransport => AVT,
            Svc::Rendering => RCS,
            Svc::Connection => CMS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    NoMedia,
    Stopped,
    Playing,
    Paused,
    Transitioning,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::NoMedia => "NO_MEDIA_PRESENT",
            State::Stopped => "STOPPED",
            State::Playing => "PLAYING",
            State::Paused => "PAUSED_PLAYBACK",
            State::Transitioning => "TRANSITIONING",
        }
    }
}

#[derive(Clone)]
struct Track {
    uri: String,
    meta: String,
    didl: Didl,
}

impl Track {
    fn new(uri: String, meta: String) -> Self {
        let didl = xml::parse_didl(&meta);
        Self { uri, meta, didl }
    }
    fn kind(&self) -> MediaKind {
        xml::media_kind(&self.didl, &self.uri)
    }
    fn title(&self) -> String {
        xml::media_title(&self.didl, &self.uri)
    }
}

struct Player {
    current: Option<Track>,
    next: Option<Track>,
    state: State,
    /// The last attempt to play failed (TransportStatus ERROR_OCCURRED).
    error: bool,
    /// The running pipeline (owned by the window on the GTK thread).
    element: Option<gst::Element>,
    /// Bumped whenever playback starts or stops, so stale end-of-stream and
    /// kick notifications are ignored.
    epoch: u64,
    /// 0-100.
    volume: u32,
    mute: bool,
    /// Who sent the media, for the menu.
    controller: String,
}

struct Sub {
    sid: String,
    svc: Svc,
    callback: String,
    expires: Instant,
    seq: u32,
}

struct Inner {
    name: String,
    uuid: String,
    floor: Arc<Floor>,
    access: Arc<Access>,
    events: mpsc::UnboundedSender<ReceiverEvent>,
    ui: async_channel::Sender<UiRequest>,
    player: tokio::sync::Mutex<Player>,
    subs: Mutex<Vec<Sub>>,
    ended: mpsc::UnboundedSender<(u64, Option<String>)>,
}

pub struct Renderer {
    inner: Arc<Inner>,
    tasks: Vec<JoinHandle<()>>,
    _ssdp: Arc<ssdp::Ssdp>,
}

/// A stable device id, kept with the AirPlay identity.
fn device_uuid() -> String {
    let path = data_dir().join("dlna-uuid");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim();
        if s.len() == 36 {
            return s.to_string();
        }
    }
    let mut b = [0u8; 16];
    openssl::rand::rand_bytes(&mut b).expect("rand");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let u = format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]);
    let _ = std::fs::create_dir_all(data_dir());
    let _ = std::fs::write(&path, &u);
    u
}

fn random_sid() -> String {
    let mut b = [0u8; 16];
    openssl::rand::rand_bytes(&mut b).expect("rand");
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("uuid:{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// "H:MM:SS" for a position or duration.
fn hms(t: Option<gst::ClockTime>) -> String {
    let s = t.map(|t| t.seconds()).unwrap_or(0);
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Parses a seek target: "H+:MM:SS[.F+]" (also "MM:SS" and plain seconds).
fn parse_hms(s: &str) -> Option<gst::ClockTime> {
    let s = s.trim();
    let mut secs = 0f64;
    for part in s.split(':') {
        let v: f64 = part.parse().ok()?;
        if v < 0.0 {
            return None;
        }
        secs = secs * 60.0 + v;
    }
    Some(gst::ClockTime::from_mseconds((secs * 1000.0).round() as u64))
}

/// A short name for who sent the media: the device model from DLNA's
/// X-AV-Client-Info, else the app from the User-Agent, else the address.
fn controller_name(client_info: Option<&str>, ua: Option<&str>, ip: IpAddr) -> String {
    if let Some(info) = client_info {
        // av=5.0; cn="Samsung Electronics"; mn="Galaxy S23"; mv="1.0"
        for part in info.split(';') {
            if let Some(v) = part.trim().strip_prefix("mn=") {
                let v = v.trim().trim_matches('"').trim();
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    const GENERIC: &[&str] = &[
        "upnp", "dlnadoc", "android", "linux", "dalvik", "mozilla", "okhttp", "java", "platinum", "cling", "jupnp",
        "sec_hhp", "windows", "darwin", "ios", "cfnetwork", "http", "x11", "gzip",
    ];
    if let Some(ua) = ua {
        for tok in ua.split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '(' || c == ')') {
            let name = tok.split('/').next().unwrap_or("").trim();
            if name.len() < 3 || name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if GENERIC.iter().any(|g| lower.starts_with(g)) {
                continue;
            }
            return name.to_string();
        }
    }
    format!("a device at {}", ip.to_canonical())
}

/// Linear playbin volume for a 0-100 DLNA volume (cubic, like a mixer).
fn linear_volume(v: u32) -> f64 {
    (v.min(100) as f64 / 100.0).powi(3)
}

type Fault = (u16, &'static str);
type Out = Vec<(&'static str, String)>;

impl Inner {
    fn arg(body: &str, name: &str) -> Result<String, Fault> {
        xml::element(body, name).ok_or((402, "Invalid Args"))
    }

    // ------------------------------------------------------------ playback

    fn transport_actions(p: &Player) -> String {
        let mut a: Vec<&str> = match p.state {
            State::Playing => vec!["Pause", "Stop", "Seek"],
            State::Paused => vec!["Play", "Stop", "Seek"],
            State::Stopped => vec!["Play"],
            State::Transitioning => vec!["Stop"],
            State::NoMedia => vec![],
        };
        if p.next.is_some() {
            a.push("Next");
        }
        a.join(",")
    }

    fn apply_volume(p: &Player) {
        if let Some(e) = &p.element {
            if e.find_property("volume").is_some() {
                e.set_property("volume", linear_volume(p.volume));
                e.set_property("mute", p.mute);
            }
        }
    }

    /// Plays `p.current` from the start: takes the floor (kicking an AirPlay
    /// session) and asks the GTK thread for a window or headless player.
    async fn start_playback(self: &Arc<Self>, p: &mut Player) -> Result<(), Fault> {
        let Some(track) = p.current.clone() else { return Err((701, "Transition not available")) };
        p.epoch += 1;
        let epoch = p.epoch;
        p.element = None;
        let (kill_tx, kill_rx) = oneshot::channel();
        self.floor.claim(OWNER, kill_tx);
        let me = self.clone();
        tokio::spawn(async move {
            // Kicked: another client took the screen, or the user clicked
            // Disconnect or closed the window.
            if kill_rx.await.is_ok() {
                let mut p = me.player.lock().await;
                if p.epoch == epoch {
                    log::info!("DLNA: playback stopped from this computer or by another client");
                    me.stop_playback(&mut p, false);
                    if me.floor.is_free() {
                        let _ = me.events.send(ReceiverEvent::ClientDisconnected);
                    }
                }
            }
        });
        p.state = State::Transitioning;
        p.error = false;
        self.notify_avt(p);

        let kind = track.kind();
        let title = track.title();
        log::info!("DLNA: {} asked to play {:?} \"{title}\" ({})", p.controller, kind, track.uri);
        let ended = self.ended.clone();
        let (tx, rx) = oneshot::channel();
        let req = UiRequest::OpenMedia {
            owner: OWNER,
            title: format!("{title} (from {})", p.controller),
            url: track.uri.clone(),
            kind,
            on_end: Box::new(move |err| {
                let _ = ended.send((epoch, err));
            }),
            reply: tx,
        };
        let element = match self.ui.send(req).await {
            Ok(()) => rx.await.ok().flatten(),
            Err(_) => None,
        };
        let Some(element) = element else {
            // A window reused from the previous item would still show it.
            let _ = self.ui.try_send(UiRequest::CloseVideo { owner: Some(OWNER) });
            self.floor.release(OWNER);
            p.error = true;
            p.state = State::Stopped;
            self.notify_avt(p);
            return Err((716, "Resource not found"));
        };
        p.element = Some(element);
        Self::apply_volume(p);
        p.state = State::Playing;
        self.notify_avt(p);
        let what = match kind {
            MediaKind::Video => format!("Playing \u{201c}{title}\u{201d} from {}", p.controller),
            MediaKind::Audio => format!("Playing \u{201c}{title}\u{201d} from {}", p.controller),
            MediaKind::Image => format!("Showing a photo from {}", p.controller),
        };
        let _ = self.events.send(ReceiverEvent::ClientConnected { what });
        self.publish(p);
        // The duration is known once the stream has started.
        let me = self.clone();
        let epoch = p.epoch;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let p = me.player.lock().await;
            if p.epoch == epoch {
                me.publish(&p);
            }
        });
        Ok(())
    }

    /// Tells the desktop's media controls what's playing.
    fn publish(&self, p: &Player) {
        let Some(t) = &p.current else { return };
        if p.element.is_none() || !matches!(p.state, State::Playing | State::Paused) {
            return;
        }
        let kind = t.kind();
        let length_us = Self::position(p).1.map(|d| d.useconds() as i64);
        let _ = self.events.send(ReceiverEvent::Media(crate::desktop::NowPlaying {
            title: t.didl.title.clone().unwrap_or_else(|| t.title()),
            artist: t.didl.artist.clone(),
            source: p.controller.clone(),
            paused: p.state == State::Paused,
            can_pause: kind != MediaKind::Image,
            length_us,
        }));
    }

    /// Pause/play/stop from this computer (the desktop's media controls).
    async fn control(&self, a: crate::desktop::MediaAction) {
        use crate::desktop::MediaAction;
        let mut p = self.player.lock().await;
        let Some(e) = p.element.clone() else { return };
        let target = match (a, p.state) {
            (MediaAction::Stop, _) => {
                self.stop_playback(&mut p, true);
                return;
            }
            (MediaAction::Pause | MediaAction::PlayPause, State::Playing) => State::Paused,
            (MediaAction::Play | MediaAction::PlayPause, State::Paused) => State::Playing,
            _ => return,
        };
        let gst_state = if target == State::Paused { gst::State::Paused } else { gst::State::Playing };
        let _ = e.set_state(gst_state);
        p.state = target;
        self.notify_avt(&p);
        self.publish(&p);
    }

    /// Lets go of the current pipeline without closing the window, because
    /// the next item is about to play in it (`start_playback` follows).
    fn detach(p: &mut Player) {
        p.epoch += 1;
        if let Some(e) = p.element.take() {
            let _ = e.set_state(gst::State::Paused);
        }
    }

    /// Stops playing and closes our window. `release`: also give up the
    /// floor (false when we were kicked, so it already belongs to someone).
    fn stop_playback(&self, p: &mut Player, release: bool) {
        p.epoch += 1;
        let had = p.element.take().is_some() || p.state == State::Transitioning;
        if had {
            let _ = self.ui.try_send(UiRequest::CloseVideo { owner: Some(OWNER) });
        }
        if release && self.floor.release(OWNER) {
            let _ = self.events.send(ReceiverEvent::ClientDisconnected);
        }
        p.state = if p.current.is_some() { State::Stopped } else { State::NoMedia };
        self.notify_avt(p);
    }

    /// The stream ended (or failed): play the queued next track, if any.
    async fn on_ended(self: &Arc<Self>, epoch: u64, err: Option<String>) {
        let mut p = self.player.lock().await;
        if p.epoch != epoch || p.element.is_none() {
            return;
        }
        match &err {
            Some(e) => log::warn!("DLNA: playback failed: {e}"),
            None => log::info!("DLNA: playback finished"),
        }
        if err.is_none() {
            if let Some(next) = p.next.take() {
                p.current = Some(next);
                let _ = self.start_playback(&mut p).await;
                return;
            }
        }
        self.stop_playback(&mut p, true);
        p.error = err.is_some();
        self.notify_avt(&p);
    }

    // ------------------------------------------------------------ SOAP

    async fn soap(self: &Arc<Self>, svc: Svc, action: &str, body: &str, from: String, peer: IpAddr) -> Result<Out, Fault> {
        // Starting playback needs the user's OK the first time (before the
        // player is locked: the question can take a while).
        if svc == Svc::AvTransport && matches!(action, "SetAVTransportURI" | "SetNextAVTransportURI" | "Play") {
            let detail = format!("a DLNA app at {}", peer.to_canonical());
            if !self.access.admit(&access::device_key(peer), &from, &detail).await {
                return Err((606, "Action not authorized"));
            }
        }
        if svc != Svc::Connection {
            // Every AVTransport/RenderingControl action has InstanceID 0.
            if let Some(id) = xml::element(body, "InstanceID") {
                if id.trim() != "0" {
                    return Err((718, "Invalid InstanceID"));
                }
            }
        }
        match svc {
            Svc::AvTransport => self.avtransport(action, body, from).await,
            Svc::Rendering => self.rendering(action, body).await,
            Svc::Connection => Self::connection(action, body),
        }
    }

    async fn avtransport(self: &Arc<Self>, action: &str, body: &str, from: String) -> Result<Out, Fault> {
        let mut p = self.player.lock().await;
        Ok(match action {
            "SetAVTransportURI" => {
                let uri = Self::arg(body, "CurrentURI")?.trim().to_string();
                let meta = xml::element(body, "CurrentURIMetaData").unwrap_or_default();
                if uri.is_empty() {
                    let active = p.element.is_some();
                    if active {
                        self.stop_playback(&mut p, true);
                    }
                    p.current = None;
                    p.state = State::NoMedia;
                    self.notify_avt(&p);
                    return Ok(vec![]);
                }
                // Only network streams: never let the LAN open local files.
                if !(uri.starts_with("http://") || uri.starts_with("https://")) {
                    log::warn!("DLNA: refusing non-HTTP URI from {from}: {uri}");
                    return Err((714, "Illegal MIME-type"));
                }
                p.controller = from;
                let was_playing = matches!(p.state, State::Playing | State::Transitioning);
                if was_playing {
                    // The new URI plays straight away, in the same window.
                    Self::detach(&mut p);
                } else if p.element.is_some() {
                    self.stop_playback(&mut p, true);
                }
                p.current = Some(Track::new(uri, meta));
                p.state = State::Stopped;
                p.error = false;
                if was_playing {
                    // Changing the URI while playing plays the new one.
                    self.start_playback(&mut p).await?;
                } else {
                    self.notify_avt(&p);
                }
                vec![]
            }
            "SetNextAVTransportURI" => {
                let uri = Self::arg(body, "NextURI")?.trim().to_string();
                let meta = xml::element(body, "NextURIMetaData").unwrap_or_default();
                if uri.is_empty() {
                    p.next = None;
                } else if uri.starts_with("http://") || uri.starts_with("https://") {
                    p.next = Some(Track::new(uri, meta));
                } else {
                    return Err((714, "Illegal MIME-type"));
                }
                self.notify_avt(&p);
                vec![]
            }
            "Play" => {
                match (&p.element, p.state) {
                    (Some(e), State::Paused) => {
                        let _ = e.set_state(gst::State::Playing);
                        p.state = State::Playing;
                        self.notify_avt(&p);
                        self.publish(&p);
                    }
                    (Some(_), _) | (None, State::Transitioning) => {}
                    (None, _) => {
                        if !from.is_empty() {
                            p.controller = from;
                        }
                        self.start_playback(&mut p).await?;
                    }
                }
                vec![]
            }
            "Pause" => {
                match (&p.element, p.state) {
                    (Some(e), State::Playing) => {
                        let _ = e.set_state(gst::State::Paused);
                        p.state = State::Paused;
                        self.notify_avt(&p);
                        self.publish(&p);
                    }
                    (Some(_), State::Paused) => {}
                    _ => return Err((701, "Transition not available")),
                }
                vec![]
            }
            "Stop" => {
                if p.element.is_some() || p.state == State::Transitioning {
                    self.stop_playback(&mut p, true);
                } else if p.current.is_some() && p.state != State::Stopped {
                    p.state = State::Stopped;
                    self.notify_avt(&p);
                }
                vec![]
            }
            "Seek" => {
                let unit = Self::arg(body, "Unit")?;
                let target = Self::arg(body, "Target")?;
                match unit.trim() {
                    "REL_TIME" | "ABS_TIME" => {
                        let t = parse_hms(&target).ok_or((711, "Illegal seek target"))?;
                        let e = p.element.as_ref().ok_or((701, "Transition not available"))?;
                        log::info!("DLNA: seek to {}", hms(Some(t)));
                        e.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, t).map_err(|_| (711, "Illegal seek target"))?;
                    }
                    "TRACK_NR" => {}
                    _ => return Err((710, "Seek mode not supported")),
                }
                vec![]
            }
            "Next" => {
                if let Some(next) = p.next.take() {
                    let playing = p.element.is_some();
                    if playing {
                        Self::detach(&mut p);
                    }
                    p.current = Some(next);
                    if playing {
                        self.start_playback(&mut p).await?;
                    } else {
                        p.state = State::Stopped;
                        self.notify_avt(&p);
                    }
                }
                vec![]
            }
            "Previous" => vec![],
            "SetPlayMode" => {
                if Self::arg(body, "NewPlayMode")?.trim() != "NORMAL" {
                    return Err((712, "Play mode not supported"));
                }
                vec![]
            }
            "GetTransportInfo" => vec![
                ("CurrentTransportState", p.state.as_str().into()),
                ("CurrentTransportStatus", if p.error { "ERROR_OCCURRED" } else { "OK" }.into()),
                ("CurrentSpeed", "1".into()),
            ],
            "GetPositionInfo" => {
                let (pos, dur) = Self::position(&p);
                let cur = p.current.as_ref();
                vec![
                    ("Track", if cur.is_some() { "1" } else { "0" }.into()),
                    ("TrackDuration", hms(dur)),
                    ("TrackMetaData", cur.map(|t| t.meta.clone()).unwrap_or_default()),
                    ("TrackURI", cur.map(|t| t.uri.clone()).unwrap_or_default()),
                    ("RelTime", hms(pos)),
                    ("AbsTime", hms(pos)),
                    ("RelCount", "2147483647".into()),
                    ("AbsCount", "2147483647".into()),
                ]
            }
            "GetMediaInfo" => {
                let (_, dur) = Self::position(&p);
                let cur = p.current.as_ref();
                vec![
                    ("NrTracks", if cur.is_some() { "1" } else { "0" }.into()),
                    ("MediaDuration", hms(dur)),
                    ("CurrentURI", cur.map(|t| t.uri.clone()).unwrap_or_default()),
                    ("CurrentURIMetaData", cur.map(|t| t.meta.clone()).unwrap_or_default()),
                    ("NextURI", p.next.as_ref().map(|t| t.uri.clone()).unwrap_or_default()),
                    ("NextURIMetaData", p.next.as_ref().map(|t| t.meta.clone()).unwrap_or_default()),
                    ("PlayMedium", if cur.is_some() { "NETWORK" } else { "NONE" }.into()),
                    ("RecordMedium", "NOT_IMPLEMENTED".into()),
                    ("WriteStatus", "NOT_IMPLEMENTED".into()),
                ]
            }
            "GetDeviceCapabilities" => vec![
                ("PlayMedia", "NETWORK".into()),
                ("RecMedia", "NOT_IMPLEMENTED".into()),
                ("RecQualityModes", "NOT_IMPLEMENTED".into()),
            ],
            "GetTransportSettings" => vec![("PlayMode", "NORMAL".into()), ("RecQualityMode", "NOT_IMPLEMENTED".into())],
            "GetCurrentTransportActions" => vec![("Actions", Self::transport_actions(&p))],
            _ => return Err((401, "Invalid Action")),
        })
    }

    fn position(p: &Player) -> (Option<gst::ClockTime>, Option<gst::ClockTime>) {
        match &p.element {
            Some(e) => (e.query_position::<gst::ClockTime>(), e.query_duration::<gst::ClockTime>()),
            None => (None, None),
        }
    }

    async fn rendering(self: &Arc<Self>, action: &str, body: &str) -> Result<Out, Fault> {
        let mut p = self.player.lock().await;
        Ok(match action {
            "GetVolume" => vec![("CurrentVolume", p.volume.to_string())],
            "SetVolume" => {
                let v: u32 = Self::arg(body, "DesiredVolume")?.trim().parse().map_err(|_| (402, "Invalid Args"))?;
                p.volume = v.min(100);
                Self::apply_volume(&p);
                self.notify_rcs(&p);
                vec![]
            }
            "GetMute" => vec![("CurrentMute", if p.mute { "1" } else { "0" }.into())],
            "SetMute" => {
                let m = Self::arg(body, "DesiredMute")?;
                p.mute = matches!(m.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                Self::apply_volume(&p);
                self.notify_rcs(&p);
                vec![]
            }
            "ListPresets" => vec![("CurrentPresetNameList", "FactoryDefaults".into())],
            "SelectPreset" => {
                if Self::arg(body, "PresetName")?.trim() != "FactoryDefaults" {
                    return Err((701, "Invalid Name"));
                }
                p.volume = 100;
                p.mute = false;
                Self::apply_volume(&p);
                self.notify_rcs(&p);
                vec![]
            }
            _ => return Err((401, "Invalid Action")),
        })
    }

    fn connection(action: &str, body: &str) -> Result<Out, Fault> {
        Ok(match action {
            "GetProtocolInfo" => vec![("Source", String::new()), ("Sink", xml::sink_protocol_info())],
            "GetCurrentConnectionIDs" => vec![("ConnectionIDs", "0".into())],
            "GetCurrentConnectionInfo" => {
                if Self::arg(body, "ConnectionID")?.trim() != "0" {
                    return Err((706, "Invalid connection reference"));
                }
                vec![
                    ("RcsID", "0".into()),
                    ("AVTransportID", "0".into()),
                    ("ProtocolInfo", String::new()),
                    ("PeerConnectionManager", String::new()),
                    ("PeerConnectionID", "-1".into()),
                    ("Direction", "Input".into()),
                    ("Status", "OK".into()),
                ]
            }
            _ => return Err((401, "Invalid Action")),
        })
    }

    // ------------------------------------------------------------ events

    fn avt_event(p: &Player) -> String {
        let cur = p.current.as_ref();
        let (_, dur) = Self::position(p);
        let lc = xml::last_change(
            "AVT",
            &[
                ("TransportState", "", p.state.as_str().into()),
                ("TransportStatus", "", if p.error { "ERROR_OCCURRED" } else { "OK" }.into()),
                ("CurrentTransportActions", "", Self::transport_actions(p)),
                ("AVTransportURI", "", cur.map(|t| t.uri.clone()).unwrap_or_default()),
                ("AVTransportURIMetaData", "", cur.map(|t| t.meta.clone()).unwrap_or_default()),
                ("CurrentTrackURI", "", cur.map(|t| t.uri.clone()).unwrap_or_default()),
                ("CurrentTrackMetaData", "", cur.map(|t| t.meta.clone()).unwrap_or_default()),
                ("NextAVTransportURI", "", p.next.as_ref().map(|t| t.uri.clone()).unwrap_or_default()),
                ("NextAVTransportURIMetaData", "", p.next.as_ref().map(|t| t.meta.clone()).unwrap_or_default()),
                ("NumberOfTracks", "", if cur.is_some() { "1" } else { "0" }.into()),
                ("CurrentTrack", "", if cur.is_some() { "1" } else { "0" }.into()),
                ("CurrentTrackDuration", "", hms(dur)),
                ("CurrentMediaDuration", "", hms(dur)),
                ("CurrentPlayMode", "", "NORMAL".into()),
                ("TransportPlaySpeed", "", "1".into()),
                ("PlaybackStorageMedium", "", if cur.is_some() { "NETWORK" } else { "NONE" }.into()),
            ],
        );
        xml::propertyset(&[("LastChange", lc)])
    }

    fn rcs_event(p: &Player) -> String {
        let lc = xml::last_change(
            "RCS",
            &[
                ("Volume", " channel=\"Master\"", p.volume.to_string()),
                ("Mute", " channel=\"Master\"", if p.mute { "1" } else { "0" }.into()),
                ("PresetNameList", "", "FactoryDefaults".into()),
            ],
        );
        xml::propertyset(&[("LastChange", lc)])
    }

    fn cms_event() -> String {
        xml::propertyset(&[
            ("SourceProtocolInfo", String::new()),
            ("SinkProtocolInfo", xml::sink_protocol_info()),
            ("CurrentConnectionIDs", "0".into()),
        ])
    }

    fn notify_avt(&self, p: &Player) {
        self.notify(Svc::AvTransport, Self::avt_event(p));
    }

    fn notify_rcs(&self, p: &Player) {
        self.notify(Svc::Rendering, Self::rcs_event(p));
    }

    /// Sends `body` to every live subscriber of `svc`.
    fn notify(&self, svc: Svc, body: String) {
        let mut subs = self.subs.lock().unwrap();
        let now = Instant::now();
        subs.retain(|s| s.expires > now);
        for s in subs.iter_mut().filter(|s| s.svc == svc) {
            let seq = s.seq;
            s.seq = s.seq.checked_add(1).unwrap_or(1);
            tokio::spawn(send_notify(s.callback.clone(), s.sid.clone(), seq, body.clone()));
        }
    }

    /// GENA SUBSCRIBE (new or renewal) and UNSUBSCRIBE.
    async fn subscription(self: &Arc<Self>, svc: Svc, req: &Request, peer: IpAddr) -> (u16, &'static str, Vec<(String, String)>) {
        let h = |k: &str| req.headers.get(k).map(String::as_str);
        let timeout = h("timeout")
            .and_then(|t| t.trim().strip_prefix("Second-").and_then(|s| s.parse::<u64>().ok()))
            .unwrap_or(1800)
            .clamp(60, 1800);
        if req.method == "UNSUBSCRIBE" {
            let sid = h("sid").unwrap_or("").to_string();
            let mut subs = self.subs.lock().unwrap();
            let before = subs.len();
            subs.retain(|s| s.sid != sid);
            return if subs.len() < before { (200, "OK", vec![]) } else { (412, "Precondition Failed", vec![]) };
        }
        let headers = |sid: &str| vec![("SID".into(), sid.to_string()), ("TIMEOUT".into(), format!("Second-{timeout}"))];
        if let Some(sid) = h("sid") {
            let mut subs = self.subs.lock().unwrap();
            return match subs.iter_mut().find(|s| s.sid == sid && s.svc == svc) {
                Some(s) => {
                    s.expires = Instant::now() + Duration::from_secs(timeout);
                    (200, "OK", headers(sid))
                }
                None => (412, "Precondition Failed", vec![]),
            };
        }
        if h("nt") != Some("upnp:event") {
            return (412, "Precondition Failed", vec![]);
        }
        // CALLBACK: <http://192.168.1.40:51234/notify><http://…>; use the first.
        let Some(callback) = h("callback")
            .and_then(|c| c.split('<').nth(1))
            .and_then(|c| c.split('>').next())
            .map(str::trim)
            .filter(|c| c.starts_with("http://"))
            .map(str::to_string)
        else {
            return (412, "Precondition Failed", vec![]);
        };
        // Events only go back to the subscriber itself, so nobody can point
        // Airway at a third host ("CallStranger", CVE-2020-12695).
        if callback_ip(&callback) != Some(peer.to_canonical()) {
            log::warn!("DLNA: refusing event callback {callback} from {}", peer.to_canonical());
            return (412, "Precondition Failed", vec![]);
        }
        {
            let mut subs = self.subs.lock().unwrap();
            let now = Instant::now();
            subs.retain(|s| s.expires > now);
            if subs.len() >= MAX_SUBS {
                return (500, "Internal Server Error", vec![]);
            }
        }
        let sid = random_sid();
        log::debug!("DLNA: {} subscribed to {:?} events at {callback}", sid, svc);
        // The initial event (SEQ 0) has to follow the SUBSCRIBE response.
        let initial = {
            let p = self.player.lock().await;
            match svc {
                Svc::AvTransport => Self::avt_event(&p),
                Svc::Rendering => Self::rcs_event(&p),
                Svc::Connection => Self::cms_event(),
            }
        };
        self.subs.lock().unwrap().push(Sub {
            sid: sid.clone(),
            svc,
            callback: callback.clone(),
            expires: Instant::now() + Duration::from_secs(timeout),
            seq: 1,
        });
        let s = sid.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            send_notify(callback, s, 0, initial).await;
        });
        (200, "OK", headers(&sid))
    }

    // ------------------------------------------------------------ HTTP

    async fn http(self: &Arc<Self>, req: &Request, peer: SocketAddr) -> (u16, &'static str, Vec<(String, String)>, Vec<u8>) {
        let path = req.path.split('?').next().unwrap_or("");
        let xml_type = || vec![("Content-Type".to_string(), "text/xml; charset=\"utf-8\"".to_string())];
        match (req.method.as_str(), path) {
            ("GET" | "HEAD", "/" | "/description.xml") => {
                (200, "OK", xml_type(), xml::device_description(&self.name, &self.uuid).into_bytes())
            }
            ("GET" | "HEAD", "/AVTransport.xml") => (200, "OK", xml_type(), xml::avtransport_scpd().into_bytes()),
            ("GET" | "HEAD", "/RenderingControl.xml") => (200, "OK", xml_type(), xml::rendering_control_scpd().into_bytes()),
            ("GET" | "HEAD", "/ConnectionManager.xml") => (200, "OK", xml_type(), xml::connection_manager_scpd().into_bytes()),
            ("GET" | "HEAD", "/icon.png") => (200, "OK", vec![("Content-Type".into(), "image/png".into())], ICON.to_vec()),
            ("POST", p) if p.starts_with("/ctl/") => {
                let Some(svc) = Svc::from_path(p) else { return (404, "Not Found", vec![], vec![]) };
                let body = String::from_utf8_lossy(&req.body);
                let action = req.headers.get("soapaction").and_then(|a| xml::soap_action(a)).unwrap_or_default();
                let from = controller_name(
                    req.headers.get("x-av-client-info").map(String::as_str),
                    req.headers.get("user-agent").map(String::as_str),
                    peer.ip(),
                );
                if !action.starts_with("Get") {
                    log::debug!("DLNA: {action} from {from}");
                }
                match self.soap(svc, &action, &body, from, peer.ip()).await {
                    Ok(out) => (200, "OK", xml_type(), xml::soap_response(svc.urn(), &action, &out).into_bytes()),
                    Err((code, desc)) => {
                        log::info!("DLNA: {action} failed: {code} {desc}");
                        (500, "Internal Server Error", xml_type(), xml::soap_fault(code, desc).into_bytes())
                    }
                }
            }
            ("SUBSCRIBE" | "UNSUBSCRIBE", p) if p.starts_with("/evt/") => {
                let Some(svc) = Svc::from_path(p) else { return (404, "Not Found", vec![], vec![]) };
                let (s, r, h) = self.subscription(svc, req, peer.ip()).await;
                (s, r, h, vec![])
            }
            _ => (404, "Not Found", vec![], vec![]),
        }
    }
}

/// The IP address in an event callback URL (`http://ip:port/path`).
fn callback_ip(url: &str) -> Option<IpAddr> {
    let rest = url.strip_prefix("http://")?;
    let hostport = rest.split('/').next()?;
    let host = match hostport.strip_prefix('[') {
        Some(v6) => v6.split(']').next()?,
        None => hostport.split(':').next()?,
    };
    host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

/// Delivers one GENA event to a controller's callback URL.
async fn send_notify(callback: String, sid: String, seq: u32, body: String) {
    let Some(rest) = callback.strip_prefix("http://") else { return };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr = if hostport.contains(':') && !hostport.ends_with(']') { hostport.to_string() } else { format!("{hostport}:80") };
    let req = format!(
        "NOTIFY {path} HTTP/1.1\r\nHOST: {hostport}\r\nCONTENT-TYPE: text/xml; charset=\"utf-8\"\r\nNT: upnp:event\r\n\
         NTS: upnp:propchange\r\nSID: {sid}\r\nSEQ: {seq}\r\nCONTENT-LENGTH: {}\r\nCONNECTION: close\r\n\r\n{body}",
        body.len()
    );
    let send = async {
        let mut s = TcpStream::connect(&addr).await?;
        s.write_all(req.as_bytes()).await?;
        let mut b = [0u8; 256];
        let _ = s.read(&mut b).await;
        Ok::<_, std::io::Error>(())
    };
    match tokio::time::timeout(Duration::from_secs(3), send).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log::debug!("DLNA: event to {callback} failed: {e}"),
        Err(_) => log::debug!("DLNA: event to {callback} timed out"),
    }
}

async fn serve(inner: Arc<Inner>, sock: TcpStream, peer: SocketAddr) {
    let (rd, mut wr) = sock.into_split();
    let mut rd = BufReader::new(rd);
    loop {
        let req = match tokio::time::timeout(Duration::from_secs(60), read_request(&mut rd)).await {
            Ok(Ok(Some(r))) => r,
            _ => break,
        };
        let (status, reason, headers, body) = inner.http(&req, peer).await;
        let close = req.protocol == "HTTP/1.0"
            || req.headers.get("connection").is_some_and(|c| c.eq_ignore_ascii_case("close"));
        let mut out = format!(
            "HTTP/1.1 {status} {reason}\r\nServer: Linux/1.0 UPnP/1.0 Airway/{}\r\nContent-Length: {}\r\n",
            env!("CARGO_PKG_VERSION"),
            body.len()
        );
        for (k, v) in &headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        if close {
            out.push_str("Connection: close\r\n");
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        if req.method != "HEAD" {
            bytes.extend_from_slice(&body);
        }
        if wr.write_all(&bytes).await.is_err() || close {
            break;
        }
    }
}

impl Renderer {
    pub async fn start(
        name: &str,
        floor: Arc<Floor>,
        access: Arc<Access>,
        events: mpsc::UnboundedSender<ReceiverEvent>,
        ui: async_channel::Sender<UiRequest>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("::", HTTP_PORT))
            .await
            .with_context(|| format!("binding TCP {HTTP_PORT} (is another Airway running?)"))?;
        let uuid = device_uuid();
        let ssdp = Arc::new(ssdp::Ssdp::start(&uuid, HTTP_PORT)?);
        let (ended_tx, mut ended_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            name: name.to_string(),
            uuid,
            floor,
            access,
            events,
            ui,
            player: tokio::sync::Mutex::new(Player {
                current: None,
                next: None,
                state: State::NoMedia,
                error: false,
                element: None,
                epoch: 0,
                volume: 100,
                mute: false,
                controller: String::new(),
            }),
            subs: Mutex::new(vec![]),
            ended: ended_tx,
        });
        let mut tasks = vec![];
        let s = ssdp.clone();
        tasks.push(tokio::spawn(async move { s.run().await }));
        let i = inner.clone();
        tasks.push(tokio::spawn(async move {
            while let Some((epoch, err)) = ended_rx.recv().await {
                i.on_ended(epoch, err).await;
            }
        }));
        let i = inner.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((sock, peer)) => {
                        let _ = sock.set_nodelay(true);
                        tokio::spawn(serve(i.clone(), sock, peer));
                    }
                    Err(e) => {
                        log::warn!("DLNA accept: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }));
        log::info!("DLNA renderer \"{name}\" listening on TCP {HTTP_PORT}");
        Ok(Self { inner, tasks, _ssdp: ssdp })
    }
}

impl Renderer {
    /// Pause/play/stop from the desktop's media controls.
    pub async fn control(&self, a: crate::desktop::MediaAction) {
        self.inner.control(a).await;
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        if let Ok(mut p) = self.inner.player.try_lock() {
            if p.element.is_some() {
                self.inner.stop_playback(&mut p, true);
            }
        }
        self.inner.subs.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(hms(Some(gst::ClockTime::from_seconds(3723))), "1:02:03");
        assert_eq!(hms(None), "0:00:00");
        assert_eq!(parse_hms("1:02:03.500"), Some(gst::ClockTime::from_mseconds(3_723_500)));
        assert_eq!(parse_hms("00:10"), Some(gst::ClockTime::from_seconds(10)));
        assert_eq!(parse_hms("x"), None);
    }

    #[test]
    fn names_controllers() {
        let ip: IpAddr = "192.168.1.40".parse().unwrap();
        assert_eq!(controller_name(Some("av=5.0; cn=\"Samsung\"; mn=\"Galaxy S23\"; mv=\"1.0\""), None, ip), "Galaxy S23");
        assert_eq!(controller_name(None, Some("Android/14 UPnP/1.0 BubbleUPnP/4.4"), ip), "BubbleUPnP");
        assert_eq!(controller_name(None, Some("okhttp/4.9.0"), ip), "a device at 192.168.1.40");
        assert_eq!(percent_decode("My%20Video%2Fx.mp4"), "My Video/x.mp4");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(callback_ip("http://192.168.1.40:4567/evt"), Some(ip));
        assert_eq!(callback_ip("http://[::ffff:192.168.1.40]:4567/"), Some(ip));
        assert_eq!(callback_ip("http://evil.example/x"), None);
    }
}
