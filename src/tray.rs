//! StatusNotifierItem tray icon (shown on GNOME by the AppIndicator extension).

use crate::audio_out::AirPlaySink;
use crate::cast::discovery::CastDevice;
use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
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
    /// Open the Airway window.
    ShowWindow,
    ToggleGrouping,
    RenameReceiver,
    ReceiverPin,
    SetReceiverPin(Option<String>),
    SetAirPlayPassword { node: String, password: String },
    MirrorTo(String),
    StopMirror,
    SubmitPin { node: String, pin: String },
    SetReceiverName(String),
    FixFirewall,
    ShowHelp,
    Recheck,
    About,
    Refresh,
    Quit,
}

#[derive(Debug, Clone, Default)]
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
    pub airplay2_speakers: bool,
    /// Destination key -> volume (0.0-1.0), for destinations being sent to.
    pub volumes: std::collections::HashMap<String, f64>,
    pub group_destinations: bool,
    /// Problems found by self-diagnosis.
    pub issues: Vec<crate::diagnose::Issue>,
    /// AirPlay sink node -> (short reason for the menu, full advice).
    pub refused: std::collections::HashMap<String, (String, String)>,
    pub fixing_firewall: bool,
    /// Chromecast target keys whose device has confirmed playback.
    pub cast_playing: std::collections::HashSet<String>,
    /// Apple TV node being mirrored to, and whether it's playing yet.
    pub mirroring: Option<(String, bool)>,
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
        match &self.mirroring {
            Some((n, true)) if n == node => Light::On,
            Some((n, false)) if n == node => Light::Connecting,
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
            Command::StopMirror
        } else {
            Command::MirrorTo(node.to_string())
        }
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
        d.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        d
    }
}

fn label(text: impl Into<String>) -> MenuItem<Tray> {
    StandardItem { label: text.into(), enabled: false, ..Default::default() }.into()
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
    /// Tried and failed (the reason is shown at the top of the menu).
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

/// A destination row: coloured status light on the left, the AirPlay or
/// Chromecast glyph on the right (in colour while active).
fn destination(name: String, icon: &str, light: Light, c: Command) -> MenuItem<Tray> {
    let active = matches!(light, Light::On | Light::Connecting);
    let (icon_name, icon_data) = match (active, icon) {
        (true, i) if i == crate::icons::AIRPLAY => (String::new(), crate::icons::AIRPLAY_ACTIVE_PNG.to_vec()),
        (true, i) if i == crate::icons::CHROMECAST => (String::new(), crate::icons::CHROMECAST_ACTIVE_PNG.to_vec()),
        _ => (icon.to_string(), vec![]),
    };
    StandardItem {
        label: format!("{}  {name}", light.glyph()),
        icon_name,
        icon_data,
        activate: Box::new(move |t: &mut Tray| t.send(c.clone())),
        ..Default::default()
    }
    .into()
}

fn check(text: impl Into<String>, checked: bool, c: Command) -> MenuItem<Tray> {
    check_icon(text, "", checked, c)
}

fn check_icon(text: impl Into<String>, icon: &str, checked: bool, c: Command) -> MenuItem<Tray> {
    CheckmarkItem {
        label: text.into(),
        icon_name: icon.into(),
        checked,
        activate: Box::new(move |t: &mut Tray| t.send(c.clone())),
        ..Default::default()
    }
    .into()
}

impl ksni::Tray for Tray {
    /// Left-click on the icon opens the window.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Command::ShowWindow);
    }

    fn id(&self) -> String {
        "airway".into()
    }

    fn title(&self) -> String {
        "Airway".into()
    }

    fn icon_name(&self) -> String {
        if self.view.client.is_some() || self.view.mirroring.is_some() {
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

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let v = &self.view;
        let mut m = vec![action("Open Airway", "window-new-symbolic", Command::ShowWindow), MenuItem::Separator];
        if !v.issues.is_empty() {
            // 🛑 for firewall blocks (things can't work until fixed, and
            // "Fix firewall…" below fixes them); ⚠️ for everything else.
            for i in &v.issues {
                let mark = if i.fix == crate::diagnose::Fix::Firewall { "\u{1f6d1}" } else { "\u{26a0}\u{fe0f}" };
                // (FirewallMaybe: ufw *may* block it, so ⚠️ rather than 🛑.)
                m.push(label(format!("{mark} {}", i.title)));
            }
            if v.issues.iter().any(|i| i.fix.is_firewall()) {
                if v.fixing_firewall {
                    m.push(label("    Updating firewall…"));
                } else {
                    m.push(action("    \u{2757} Fix firewall…", "security-high-symbolic", Command::FixFirewall));
                }
            }
            m.push(action("    Show details…", "dialog-information-symbolic", Command::ShowHelp));
            m.push(MenuItem::Separator);
        }
        m.push(label("Send audio to"));
        let local = if v.targets.is_empty() { Light::On } else { Light::Off };
        m.push(destination("This computer".into(), "computer-symbolic", local, Command::StopSharing));
        let dests = v.destinations();
        let item = |(name, icon, key): (String, &'static str, String)| {
            let light = v.destination_light(&key);
            destination(name, icon, light, Command::ToggleTarget(key))
        };
        if v.group_destinations {
            for (title, icon) in [("AirPlay", crate::icons::AIRPLAY), ("Chromecast", crate::icons::CHROMECAST)] {
                let group: Vec<_> = dests.iter().filter(|d| d.1 == icon).cloned().collect();
                m.push(MenuItem::Separator);
                m.push(StandardItem { label: title.into(), icon_name: icon.into(), enabled: false, ..Default::default() }.into());
                if group.is_empty() {
                    m.push(label(format!("    No {title} devices found")));
                }
                m.extend(group.into_iter().map(item));
            }
        } else {
            if dests.is_empty() {
                m.push(label("    No AirPlay or Chromecast speakers found"));
            }
            m.extend(dests.into_iter().map(item));
        }
        if let Some(err) = &v.audio_error {
            m.push(label(format!("    \u{26a0}\u{fe0f} {err}")));
        }
        // Screen mirroring to Apple TVs.
        let tvs = v.tvs();
        if !tvs.is_empty() {
            m.push(MenuItem::Separator);
            m.push(StandardItem { label: "Mirror screen to".into(), icon_name: "video-display-symbolic".into(), enabled: false, ..Default::default() }.into());
            for d in tvs {
                let light = v.tv_light(&d.node);
                let cmd = v.mirror_command(&d.node);
                m.push(
                    StandardItem {
                        label: format!("{}  {}", light.glyph(), d.label),
                        activate: Box::new(move |t: &mut Tray| t.send(cmd.clone())),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            if let Some(err) = &v.mirror_error {
                m.push(label(format!("    \u{26a0}\u{fe0f} {err}")));
            }
        }
        m.push(MenuItem::Separator);

        m.push(
            StandardItem {
                label: format!(
                    "{}  Receiver: \"{}\"",
                    if v.receiver_on { "🟢" } else { "\u{2003}\u{2009}" },
                    v.receiver_name
                ),
                activate: Box::new(|t: &mut Tray| t.send(Command::ToggleReceiver)),
                ..Default::default()
            }
            .into(),
        );
        if let Some(err) = &v.receiver_error {
            m.push(label(format!("    \u{26a0}\u{fe0f} {err}")));
        } else if let Some(c) = &v.client {
            m.push(label(format!("    {c}")));
            m.push(action("    Disconnect", "media-playback-stop-symbolic", Command::DisconnectClient));
        } else if v.receiver_on {
            m.push(label("    Waiting for an iPad, iPhone or Android app…"));
        } else {
            m.push(label("    Off. Click to let iPads, iPhones and Android apps play here"));
        }
        m.push(MenuItem::Separator);

        m.push(
            SubMenu {
                label: "Settings".into(),
                submenu: vec![
                    check("Open mirror window fullscreen", v.fullscreen, Command::ToggleFullscreen),
                    action("Rename receiver…", "document-edit-symbolic", Command::RenameReceiver),
                    action(
                        if v.receiver_pin_on { "Receiver PIN: on (change…)" } else { "Receiver PIN: off (set…)" },
                        "dialog-password-symbolic",
                        Command::ReceiverPin,
                    ),
                    check("Ask before new devices play here", v.receiver_ask, Command::ToggleAsk),
                    action("Forget allowed devices", "edit-clear-symbolic", Command::ForgetDevices),
                    check("Low-latency AirPlay 2 to speakers (experimental)", v.airplay2_speakers, Command::ToggleAirPlay2),
                    check("Group devices by type", v.group_destinations, Command::ToggleGrouping),
                    check("Remember audio destination", v.restore_audio, Command::ToggleRestoreAudio),
                    check("Start Airway at login", v.autostart, Command::ToggleAutostart),
                    action("Refresh devices", "view-refresh-symbolic", Command::Refresh),
                ],
                ..Default::default()
            }
            .into(),
        );
        m.push(action("About Airway", "help-about-symbolic", Command::About));
        m.push(action("Quit", "application-exit-symbolic", Command::Quit));
        m
    }
}
