//! StatusNotifierItem tray icon (shown on GNOME by the AppIndicator extension):
//! a status light that opens the Airway window, which holds everything.
//! Also the `View` and `Command` types the window and controller share.

use crate::audio_out::AirPlaySink;
use crate::cast::discovery::CastDevice;
use ksni::menu::StandardItem;
use ksni::{MenuItem, ToolTip};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub enum Command {
    ToggleTarget(String),
    StopSharing,
    ToggleReceiver,
    DisconnectClient,
    ToggleFullscreen,
    ToggleAutostart,
    ToggleRestoreAudio,
    /// "Ask before new devices play here".
    ToggleAsk,
    /// "Low-latency AirPlay 2 to speakers".
    ToggleAirPlay2,
    ForgetDevices,
    /// Volume (0.0-1.0) of a destination we're sending to.
    SetVolume(String, f64),
    /// Open the Airway window, on the "devices" or "settings" page (None:
    /// whichever was showing).
    ShowWindow(Option<&'static str>),
    /// The window was closed.
    WindowClosed,
    /// "Keep running in the background when the window is closed".
    ToggleKeepRunning,
    /// "Start in the tray".
    ToggleStartInTray,
    /// Play an Apple TV's audio through its video player (node).
    ToggleTvPlayerAudio(String),
    /// Interface to receive and find devices on (None = automatic).
    SetNetwork(Option<String>),
    RenameReceiver,
    ReceiverPin,
    SetReceiverPin(Option<String>),
    SetAirPlayPassword { node: String, password: String },
    MirrorTo(String),
    /// Stop mirroring to one TV (None: to all).
    StopMirror(Option<String>),
    SubmitPin { node: String, pin: String },
    SetReceiverName(String),
    FixFirewall,
    ShowHelp,
    Recheck,
    About,
    Refresh,
    Quit,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    pub devices: Vec<AirPlaySink>,
    pub casts: Vec<CastDevice>,
    /// AirPlay sink node names and `cast:<id>` keys.
    pub targets: Vec<String>,
    pub audio_error: Option<String>,
    /// Why the last screen-mirroring attempt failed (shown under the TVs).
    pub mirror_error: Option<String>,
    pub receiver_on: bool,
    pub receiver_name: String,
    pub receiver_error: Option<String>,
    pub client: Option<String>,
    pub fullscreen: bool,
    pub autostart: bool,
    pub restore_audio: bool,
    pub receiver_ask: bool,
    pub keep_running: bool,
    pub start_in_tray: bool,
    /// Apple TV nodes whose audio plays through their video player.
    pub tv_player_audio: std::collections::HashSet<String>,
    /// The chosen interface (None = automatic), and the ones to choose from.
    pub network: Option<String>,
    pub interfaces: Vec<crate::net::NetIface>,
    pub airplay2_speakers: bool,
    /// Destinations being started or stopped right now.
    pub pending: std::collections::HashSet<String>,
    /// Destination key -> volume (0.0-1.0), for destinations being sent to.
    pub volumes: std::collections::HashMap<String, f64>,
    /// Problems found by self-diagnosis.
    pub issues: Vec<crate::diagnose::Issue>,
    /// AirPlay sink node -> (short reason shown with it, full advice).
    pub refused: std::collections::HashMap<String, (String, String)>,
    pub fixing_firewall: bool,
    /// Chromecast target keys whose device has confirmed playback.
    pub cast_playing: std::collections::HashSet<String>,
    /// TVs being mirrored to, and whether each is playing yet.
    pub mirroring: Vec<(String, bool)>,
    /// Apple TV whose last mirroring attempt failed (🔴 until retried).
    pub mirror_failed: Option<String>,
    /// Destinations whose last attempt failed (🔴 until retried).
    pub failed: std::collections::HashSet<String>,
    /// AirPlay nodes that need a PIN first (unpaired Apple TVs).
    pub needs_pin: std::collections::HashSet<String>,
    /// AirPlay nodes that need a password first.
    pub needs_password: std::collections::HashSet<String>,
    pub receiver_pin_on: bool,
    /// Apple TVs that still need pairing for screen mirroring.
    pub unpaired_tvs: std::collections::HashSet<String>,
}

pub struct Tray {
    pub view: View,
    pub cmd: UnboundedSender<Command>,
}

impl Tray {
    fn send(&self, c: Command) {
        let _ = self.cmd.send(c);
    }
}

pub fn cast_key(id: &str) -> String {
    format!("cast:{id}")
}

impl View {
    /// All destinations as (label, icon, key), sorted by name.
    /// The status light of an audio destination.
    pub fn destination_light(&self, key: &str) -> Light {
        let selected = self.targets.iter().any(|t| t == key);
        match self.refused.get(key) {
            _ if !selected && self.failed.contains(key) => Light::Failed,
            _ if !selected && self.needs_password.contains(key) => Light::Password,
            _ if !selected && self.needs_pin.contains(key) => Light::Pin,
            Some(_) if !selected => Light::Blocked,
            _ if selected && key.starts_with("cast:") && !self.cast_playing.contains(key) => Light::Connecting,
            _ if selected => Light::On,
            _ => Light::Off,
        }
    }

    /// Devices the screen can be mirrored to.
    pub fn tvs(&self) -> Vec<&AirPlaySink> {
        self.devices.iter().filter(|d| crate::airplay_video::can_mirror_to(d)).collect()
    }

    /// The status light of a mirroring target.
    pub fn tv_light(&self, node: &str) -> Light {
        match self.mirroring.iter().find(|(n, _)| n == node) {
            Some((_, true)) => Light::On,
            Some((_, false)) => Light::Connecting,
            _ if self.mirror_failed.as_deref() == Some(node) => Light::Failed,
            // (Audio "refused" doesn't apply: video uses pairing.)
            _ if self.unpaired_tvs.contains(node) && self.needs_password.contains(node) => Light::Password,
            _ if self.unpaired_tvs.contains(node) => Light::Pin,
            _ => Light::Off,
        }
    }

    /// What clicking a mirroring target does: stop, or start mirroring.
    pub fn mirror_command(&self, node: &str) -> Command {
        if matches!(self.tv_light(node), Light::On | Light::Connecting) {
            Command::StopMirror(Some(node.to_string()))
        } else {
            Command::MirrorTo(node.to_string())
        }
    }

    /// Whether the window's Devices page shows something different for
    /// `other` (volumes aside: those just move the sliders).
    pub fn devices_page_differs(&self, o: &View) -> bool {
        self.devices != o.devices
            || self.casts != o.casts
            || self.targets != o.targets
            || self.refused != o.refused
            || self.failed != o.failed
            || self.needs_pin != o.needs_pin
            || self.needs_password != o.needs_password
            || self.cast_playing != o.cast_playing
            || self.pending != o.pending
            || self.mirroring != o.mirroring
            || self.mirror_failed != o.mirror_failed
            || self.unpaired_tvs != o.unpaired_tvs
            || self.receiver_on != o.receiver_on
            || self.receiver_name != o.receiver_name
            || self.receiver_error != o.receiver_error
            || self.client != o.client
            || self.audio_error != o.audio_error
            || self.mirror_error != o.mirror_error
            || self.tv_player_audio != o.tv_player_audio
    }

    /// Paired Apple TVs (node, name), as listed under Settings → Apple TV Audio.
    pub fn paired_tvs(&self) -> Vec<(String, String)> {
        self.tvs()
            .into_iter()
            .filter(|d| crate::airplay_video::is_video_device(d) && !self.unpaired_tvs.contains(&d.node))
            .map(|d| (d.node.clone(), d.label.clone()))
            .collect()
    }

    /// Whether the window's Settings page shows something different for `other`.
    pub fn settings_page_differs(&self, o: &View) -> bool {
        self.receiver_name != o.receiver_name
            || self.receiver_pin_on != o.receiver_pin_on
            || self.receiver_ask != o.receiver_ask
            || self.fullscreen != o.fullscreen
            || self.restore_audio != o.restore_audio
            || self.airplay2_speakers != o.airplay2_speakers
            || self.network != o.network
            || self.interfaces != o.interfaces
            || self.autostart != o.autostart
            || self.start_in_tray != o.start_in_tray
            || self.keep_running != o.keep_running
            || self.tv_player_audio != o.tv_player_audio
            || self.paired_tvs() != o.paired_tvs()
    }

    /// The receiver's status line.
    pub fn receiver_status(&self) -> String {
        if let Some(err) = &self.receiver_error {
            format!("\u{26a0}\u{fe0f} {err}")
        } else if let Some(c) = &self.client {
            c.clone()
        } else if self.receiver_on {
            "Waiting for an iPad, iPhone or Android app…".into()
        } else {
            "Off. Turn it on to let iPads, iPhones and Android apps play here".into()
        }
    }

    pub fn destinations(&self) -> Vec<(String, &'static str, String)> {
        let mut d: Vec<_> = self
            .devices
            .iter()
            .map(|s| (s.label.clone(), crate::icons::AIRPLAY, s.node.clone()))
            .chain(self.casts.iter().map(|c| (c.name.clone(), crate::icons::CHROMECAST, cast_key(&c.id))))
            .collect();
        d.sort_by_key(|a| a.0.to_lowercase());
        d
    }
}

fn action(text: impl Into<String>, icon: &str, c: Command) -> MenuItem<Tray> {
    StandardItem {
        label: text.into(),
        icon_name: icon.into(),
        activate: Box::new(move |t: &mut Tray| t.send(c.clone())),
        ..Default::default()
    }
    .into()
}

/// Status light shown at the start of a destination's label.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Light {
    Off,
    Connecting,
    On,
    /// Needs a PIN (Apple TV pairing): click to enter the code it shows.
    Pin,
    /// Needs an AirPlay password: click to enter it.
    Password,
    /// Something else is wrong (see the details at the top).
    Blocked,
    /// Tried and failed (the reason is shown in the window).
    Failed,
}

impl Light {
    pub fn glyph(self) -> &'static str {
        match self {
            Light::On => "🟢",
            Light::Connecting => "🟡",
            Light::Pin => "🔢",
            Light::Password => "🔒",
            Light::Blocked => "\u{26a0}\u{fe0f}",
            Light::Failed => "🔴",
            // Unselected: blank space the width of an emoji so names align.
            Light::Off => "\u{2003}\u{2009}",
        }
    }
}

impl ksni::Tray for Tray {
    /// Left-click on the icon opens the window.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Command::ShowWindow(None));
    }

    fn id(&self) -> String {
        "airway".into()
    }

    fn title(&self) -> String {
        "Airway".into()
    }

    fn icon_name(&self) -> String {
        if self.view.client.is_some() || !self.view.mirroring.is_empty() {
            crate::icons::MIRRORING
        } else if !self.view.targets.is_empty() {
            crate::icons::AUDIO
        } else {
            crate::icons::IDLE
        }
        .into()
    }

    fn icon_theme_path(&self) -> String {
        crate::icons::theme_path().to_string_lossy().into_owned()
    }

    fn tool_tip(&self) -> ToolTip {
        let v = &self.view;
        let mut lines = vec![];
        if let Some(c) = &v.client {
            lines.push(c.clone());
        } else if v.receiver_on {
            lines.push(format!("Receiving as \"{}\"", v.receiver_name));
        }
        if !v.targets.is_empty() {
            let names: Vec<_> =
                v.destinations().into_iter().filter(|(_, _, k)| v.targets.contains(k)).map(|(l, _, _)| l).collect();
            lines.push(format!("Audio → {}", names.join(", ")));
        }
        ToolTip { title: "Airway".into(), description: lines.join("\n"), ..Default::default() }
    }

    /// Everything is in the window; the menu just opens it.
    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            action("Devices", "audio-speakers-symbolic", Command::ShowWindow(Some("devices"))),
            action("Settings", "preferences-system-symbolic", Command::ShowWindow(Some("settings"))),
            action("Refresh Devices", "view-refresh-symbolic", Command::Refresh),
            action("About", "help-about-symbolic", Command::About),
            action("Quit", "application-exit-symbolic", Command::Quit),
        ]
    }
}
