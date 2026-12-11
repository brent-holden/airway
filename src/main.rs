use airway::cast::{CastEvent, CastManager, discovery, stream::CAST_SINK};
use airway::airplay_video::{self, Pairings, capture, hap, session};
use airway::raop_password::{PasswordSink, Passwords};
use airway::{audio_out, config, desktop, diagnose, help_window, icons, raop_password, raop_probe, receiver, tray, video};

use anyhow::Result;
use config::Config;
use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use ksni::TrayMethods;
use receiver::{Receiver, ReceiverEvent, ReceiverSettings, UiRequest};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tray::{Command, Tray, View};

const APP_ID: &str = "io.github.brent_holden.Airway";
/// App ID before 0.4.2 (not a domain this project controls).
const OLD_APP_ID: &str = "io.github.airway.Airway";

fn autostart_path() -> PathBuf {
    autostart_path_for(APP_ID)
}

fn autostart_path_for(app_id: &str) -> PathBuf {
    // In a Flatpak, XDG_CONFIG_HOME points inside the sandbox; autostart
    // entries must go to the host's ~/.config/autostart (granted via
    // --filesystem=xdg-config/autostart:create).
    let base = if airway::net::in_flatpak() {
        dirs::home_dir().unwrap_or_default().join(".config")
    } else {
        dirs::config_dir().unwrap_or_default()
    };
    base.join("autostart").join(format!("{app_id}.desktop"))
}

/// Keeps "start at login" working: moves the entry over from the old app ID,
/// and points it at this copy when the program it launches no longer exists
/// (e.g. a removed ~/.local build or an uninstalled Flatpak).
fn migrate_autostart() {
    let old = autostart_path_for(OLD_APP_ID);
    let had_old = old.exists();
    if had_old {
        let _ = std::fs::remove_file(&old);
    }
    // Only repair an entry whose program is gone; a different install that
    // still exists (e.g. a developer build) is left alone.
    let stale = std::fs::read_to_string(autostart_path()).is_ok_and(|s| autostart_is_stale(&s));
    if had_old || stale {
        if let Err(e) = set_autostart(true) {
            log::warn!("updating the start-at-login entry: {e:#}");
        }
        return;
    }
    // 0.10-0.12 wrote "--background", which would override the "Start in
    // the tray" setting at login; drop it (keeping whatever program it runs).
    if let Ok(entry) = std::fs::read_to_string(autostart_path()) {
        if let Some(fixed) = without_background_flag(&entry) {
            let _ = std::fs::write(autostart_path(), fixed);
            log::info!("start-at-login now follows the \"Start in the tray\" setting");
        }
    }
}

/// The entry with " --background" removed from its Exec line, if it had it.
fn without_background_flag(entry: &str) -> Option<String> {
    let mut changed = false;
    let out: Vec<String> = entry
        .lines()
        .map(|l| match l.strip_prefix("Exec=").and_then(|e| e.strip_suffix(" --background")) {
            Some(exec) => {
                changed = true;
                format!("Exec={exec}")
            }
            None => l.to_string(),
        })
        .collect();
    changed.then(|| out.join("\n") + "\n")
}

/// True if a start-at-login entry launches a program that no longer exists:
/// an absolute path that's gone, or a Flatpak that isn't installed. Never
/// true inside the Flatpak sandbox, which can't see the host's files.
fn autostart_is_stale(entry: &str) -> bool {
    !airway::net::in_flatpak() && entry_launches_missing(entry, &|p| p.exists(), &flatpak_installed)
}

fn entry_launches_missing(entry: &str, exists: &dyn Fn(&std::path::Path) -> bool, flatpak: &dyn Fn(&str) -> bool) -> bool {
    let Some(exec) = entry.lines().find_map(|l| l.strip_prefix("Exec=")) else { return false };
    let words: Vec<&str> = exec.split_whitespace().collect();
    match words.as_slice() {
        ["flatpak", "run", rest @ ..] => rest.iter().find(|w| !w.starts_with('-')).is_some_and(|id| !flatpak(id)),
        [prog, ..] if prog.starts_with('/') => !exists(std::path::Path::new(prog)),
        _ => false,
    }
}

/// Whether a Flatpak app is installed (per-user or system-wide).
fn flatpak_installed(id: &str) -> bool {
    let user = dirs::data_dir().unwrap_or_default().join("flatpak/app").join(id);
    let system = std::path::Path::new("/var/lib/flatpak/app").join(id);
    user.exists() || system.exists()
}

#[cfg(test)]
mod autostart_tests {
    use super::entry_launches_missing as missing;
    use std::path::Path;

    #[test]
    fn drops_the_old_background_flag() {
        let old = "[Desktop Entry]\nExec=flatpak run io.github.brent_holden.Airway --background\nIcon=x\n";
        assert_eq!(
            super::without_background_flag(old).as_deref(),
            Some("[Desktop Entry]\nExec=flatpak run io.github.brent_holden.Airway\nIcon=x\n")
        );
        assert_eq!(super::without_background_flag("[Desktop Entry]\nExec=/usr/bin/airway\n"), None);
    }

    #[test]
    fn stale_only_when_program_missing() {
        let exists = |p: &Path| p == Path::new("/usr/bin/airway");
        let installed = |id: &str| id == "io.github.brent_holden.Airway";
        assert!(missing("[Desktop Entry]\nExec=/home/u/.local/bin/airway\n", &exists, &installed));
        assert!(!missing("[Desktop Entry]\nExec=/usr/bin/airway\n", &exists, &installed));
        assert!(!missing("[Desktop Entry]\nExec=flatpak run io.github.brent_holden.Airway\n", &exists, &installed));
        assert!(missing("[Desktop Entry]\nExec=flatpak run io.github.airway.Airway\n", &exists, &installed));
        assert!(missing("[Desktop Entry]\nExec=flatpak run --branch=master io.github.airway.Airway\n", &exists, &installed));
        assert!(!missing("[Desktop Entry]\nExec=airway\n", &exists, &installed));
        assert!(!missing("[Desktop Entry]\nName=Airway\n", &exists, &installed));
    }
}

/// Command the start-at-login entry runs.
fn autostart_exec() -> String {
    if airway::net::in_flatpak() {
        format!("flatpak run {APP_ID}")
    } else {
        std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "airway".into())
    }
}

fn set_autostart(on: bool) -> Result<()> {
    let p = autostart_path();
    if on {
        let exec = autostart_exec();
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(
            &p,
            format!(
                "[Desktop Entry]\nType=Application\nName=Airway\nComment=AirPlay sender and receiver\n\
                 Exec={exec}\nIcon={APP_ID}\nX-GNOME-Autostart-enabled=true\n"
            ),
        )?;
    } else if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

struct Controller {
    /// When Airway started (discovery gets a little time before an empty
    /// menu counts as a problem).
    started: std::time::Instant,
    /// The last issue check found a firewall problem.
    fw_was_blocked: bool,
    /// How often AirPlay discovery was nudged while finding nothing.
    rediscovered: u32,
    cfg: Config,
    view: View,
    receiver: Option<Receiver>,
    events_tx: mpsc::UnboundedSender<ReceiverEvent>,
    ui: async_channel::Sender<UiRequest>,
    tray: Option<ksni::Handle<Tray>>,
    cast: CastManager,
    /// Cast session id -> selected Chromecast ids it plays to (a group
    /// session covers several).
    cast_cover: std::collections::HashMap<String, Vec<String>>,
    passwords: Passwords,
    /// AirPlay node -> running password-enabled sink.
    pw_sinks: std::collections::HashMap<String, PasswordSink>,
    /// AirPlay nodes known to require a password.
    needs_password: std::collections::HashSet<String>,
    pairings: Pairings,
    /// Pairing in progress: node, connection, state, what next, and whether the
    /// code is the TV's AirPlay password (true) or an on-screen PIN.
    pending_pair: Option<(String, session::Conn, hap::PairSetup, AfterPair, bool)>,
    /// Unpaired Apple TVs: whether "Require Password" is on (the password is
    /// then the pairing code). Checked once per TV.
    tv_password: std::collections::HashMap<String, bool>,
    mirror: Option<MirrorState>,
    /// AirPlay node -> paired AirPlay 2 audio stream (Apple TVs).
    ap2: std::collections::HashMap<String, airplay_video::audio::Ap2Sink>,
    /// What to retry once the user enters a paired Apple TV's password.
    after_password: Option<(String, AfterPair)>,
    /// GNOME media controls for what the receiver plays.
    mpris: Option<desktop::Mpris>,
    notifier: Option<desktop::Notifier>,
    /// The "… is playing on this computer" notification.
    client_note: u32,
    /// The "firewall blocks Airway" notification (0: none showing).
    fw_note: u32,
    /// Desktop audio also goes to the mirroring stream (while mirroring).
    mirror_audio: bool,
    /// Apple TVs playing the Chromecast stream in their video player:
    /// node -> (session, address).
    tv_streams: std::collections::HashMap<String, (session::PlaySession, std::net::IpAddr)>,
    /// AirPlay speakers that refuse the older AirPlay (403) and are streamed
    /// with AirPlay 2.
    ap2_speakers: std::collections::HashSet<String>,
    /// "Allow this device?" questions from the receiver.
    prompts_tx: mpsc::UnboundedSender<receiver::access::Prompt>,
    /// Questions waiting on a notification button: id -> answer, asked at.
    asking: std::collections::HashMap<u32, (tokio::sync::oneshot::Sender<receiver::access::Decision>, std::time::Instant)>,
    /// The view last sent to the window.
    ui_view: std::sync::Mutex<String>,
    /// The network (interface/gateway) last seen, to notice moves.
    network: Option<String>,
    /// The network changed since Airway started.
    network_changed: bool,
}

#[derive(Clone, Copy)]
enum AfterPair {
    Mirror,
    Audio,
}

/// Screen mirroring: one capture and stream, watched by one or more TVs.
struct MirrorState {
    capture: capture::Mirror,
    prev_targets: Vec<String>,
    tvs: Vec<MirrorTv>,
}

struct MirrorTv {
    session: session::Mirroring,
    node: String,
    label: String,
    ip: std::net::IpAddr,
    started: std::time::Instant,
    /// The TV fetched video and reported playing (🟢); until then 🟡.
    confirmed: bool,
}

/// How long the TV gets to fetch the stream and start playing.
const MIRROR_CONFIRM: std::time::Duration = std::time::Duration::from_secs(15);

impl Controller {
    async fn start_receiver(&mut self) {
        self.view.receiver_error = None;
        match Receiver::start(ReceiverSettings::from(&self.cfg), self.events_tx.clone(), self.ui.clone(), self.prompts_tx.clone()).await {
            Ok(r) => {
                self.receiver = Some(r);
                self.view.receiver_on = true;
            }
            Err(e) => {
                log::error!("receiver: {e:#}");
                self.view.receiver_error = Some(format!("{e:#}"));
                self.view.receiver_on = false;
            }
        }
    }

    fn stop_receiver(&mut self) {
        self.receiver = None;
        self.view.receiver_on = false;
        self.view.client = None;
        let _ = self.ui.try_send(UiRequest::CloseVideo { owner: None });
    }

    async fn refresh_devices(&mut self) {
        match audio_out::list(&self.cfg.receiver_name).await {
            // Only devices on the network chosen in Settings.
            Ok(d) => self.view.devices = d.into_iter().filter(|d| d.ip.is_none_or(airway::net::on_chosen)).collect(),
            Err(e) => log::warn!("listing AirPlay speakers: {e:#}"),
        }
        self.view.interfaces = airway::net::interfaces();
        self.update_tv_player_view();
    }

    /// Which listed Apple TVs play audio through their video player.
    fn update_tv_player_view(&mut self) {
        self.view.tv_player_audio = self
            .view
            .devices
            .iter()
            .filter(|d| airplay_video::device_id(d).is_some_and(|id| self.cfg.tv_player_audio.contains(&id)))
            .map(|d| d.node.clone())
            .collect();
    }

    /// Chromecasts on the chosen network.
    fn set_casts(&mut self, d: Vec<discovery::CastDevice>) {
        let chosen = airway::net::chosen_iface();
        self.view.casts = d.into_iter().filter(|c| chosen.is_none() || chosen.as_deref() == Some(c.iface.as_str()) || airway::net::on_chosen(c.addr)).collect();
    }

    async fn set_targets(&mut self, targets: Vec<String>) {
        if self.view.targets.is_empty() && !targets.is_empty() {
            // Remember where audio was going so we can put it back.
            if let Some(cur) = audio_out::default_sink().await {
                if !audio_out::is_airway_sink(&cur) {
                    self.cfg.local_sink = Some(cur);
                }
            }
        }
        let mut airplay: Vec<String> = targets.iter().filter(|t| !t.starts_with("cast:")).cloned().collect();
        let casts: Vec<discovery::CastDevice> = self
            .view
            .casts
            .iter()
            .filter(|c| targets.contains(&tray::cast_key(&c.id)))
            .cloned()
            .collect();
        let mut applied: Vec<String> = airplay.clone();
        let nodes = std::mem::take(&mut airplay);
        self.view.audio_error = None;
        let mut sinks = match self.airplay_sinks(&nodes).await {
            Ok((s, failed)) => {
                for (n, _) in &failed {
                    self.view.failed.insert(n.clone());
                }
                if !failed.is_empty() {
                    let why: Vec<&str> = failed.iter().map(|(_, w)| w.as_str()).collect();
                    log::error!("AirPlay: {}", why.join("; "));
                    self.view.audio_error = Some(why.join("; "));
                    applied.retain(|n| !failed.iter().any(|(f, _)| f == n));
                }
                s
            }
            Err(e) => {
                log::error!("AirPlay password sink: {e:#}");
                self.view.audio_error = Some(format!("{e:#}"));
                applied.retain(|n| !self.needs_password.contains(n) && !self.is_paired_tv(n));
                nodes.iter().filter(|n| !self.needs_password.contains(*n) && !self.is_paired_tv(n)).cloned().collect()
            }
        };
        if !casts.is_empty() {
            match self.cast.ensure_stream().await {
                Ok(()) => {
                    sinks.push(CAST_SINK.to_string());
                    applied.extend(casts.iter().map(|c| tray::cast_key(&c.id)));
                }
                Err(e) => {
                    log::error!("chromecast stream: {e:#}");
                    self.view.audio_error = Some(format!("Chromecast: {e:#}"));
                }
            }
        }
        // While mirroring, the TVs keep the sound alongside any speakers.
        if self.mirror_audio {
            sinks.push(capture::MIRROR_SINK.to_string());
        }
        let mut seen = std::collections::HashSet::new();
        sinks.retain(|s| seen.insert(s.clone()));
        match audio_out::apply(&sinks, self.cfg.local_sink.as_deref()).await {
            Ok(()) => self.view.targets = applied,
            Err(e) => {
                log::error!("audio routing: {e:#}");
                self.view.audio_error = Some(format!("{e:#}"));
            }
        }
        // Start/stop Cast sessions after routing so the stream is never
        // torn down while audio is still pointed at it.
        let selected: Vec<_> =
            casts.into_iter().filter(|c| self.view.targets.contains(&tray::cast_key(&c.id))).collect();
        let (sessions, unsynced) = discovery::plan(&selected, &self.view.casts);
        for (dev, covered) in &sessions {
            if covered.len() > 1 || dev.is_group() {
                log::info!("casting to group \"{}\" for synced playback on {} speakers", dev.name, covered.len());
            }
        }
        if !unsynced.is_empty() {
            log::info!("syncing independently-cast speakers: {}", unsynced.join(", "));
        }
        self.cast_cover = sessions.iter().map(|(d, c)| (d.id.clone(), c.clone())).collect();
        let cast_now: Vec<_> = sessions.into_iter().map(|(d, _)| d).collect();
        if let Err(e) = self.cast.sync(&cast_now).await {
            log::error!("chromecast: {e:#}");
            self.view.audio_error = Some(format!("Chromecast: {e:#}"));
        }
        let targets = self.view.targets.clone();
        self.view.cast_playing.retain(|k| targets.contains(k));
        self.cfg.audio_targets = self.view.targets.clone();
        self.cfg.save();
    }

    async fn cast_event(&mut self, e: CastEvent) {
        match e {
            CastEvent::Playing { id } => {
                // A Chromecast fetched our stream: the firewall lets devices in.
                self.firewall_works().await;
                let covered = self.cast_cover.get(&id).cloned().unwrap_or_else(|| vec![id.clone()]);
                self.view.cast_playing.extend(covered.iter().map(|c| tray::cast_key(c)));
            }
            CastEvent::Ended { id, name, reason } => {
                self.cast.ended(&id);
                let covered = self.cast_cover.remove(&id).unwrap_or_else(|| vec![id.clone()]);
                let keys: Vec<String> = covered.iter().map(|c| tray::cast_key(c)).collect();
                if self.view.targets.iter().any(|k| keys.contains(k)) {
                    let t: Vec<String> = self.view.targets.iter().filter(|k| !keys.contains(k)).cloned().collect();
                    self.set_targets(t).await;
                }
                if let Some(r) = reason {
                    self.view.audio_error = Some(format!("{name}: {r}"));
                }
            }
            CastEvent::Volume { id, level } => {
                let covered = self.cast_cover.get(&id).cloned().unwrap_or_else(|| vec![id.clone()]);
                for c in covered {
                    self.view.volumes.insert(tray::cast_key(&c), level);
                }
            }
        }
    }

    /// The PipeWire sink audio for an AirPlay destination goes to: an Apple
    /// TV's own sink, a password speaker's sink, or the speaker's sink.
    fn airplay_sink(&self, node: &str) -> String {
        if let Some(s) = self.ap2.get(node) {
            return s.sink.clone();
        }
        if let Some(s) = self.pw_sinks.get(node) {
            return s.node.clone();
        }
        node.to_string()
    }

    /// Sets a destination's volume: a Chromecast's own volume, or the
    /// PipeWire volume of an AirPlay destination's sink (which PipeWire
    /// passes on to AirPlay speakers, and applies to an Apple TV's audio).
    async fn set_volume(&mut self, key: &str, level: f64) {
        let level = level.clamp(0.0, 1.0);
        if let Some(id) = key.strip_prefix("cast:") {
            // The session that covers this Chromecast (a group plays as one).
            let session = self.cast_cover.iter().find(|(_, m)| m.iter().any(|x| x == id)).map(|(s, _)| s.clone()).unwrap_or_else(|| id.to_string());
            self.cast.set_volume(&session, level);
            let covered = self.cast_cover.get(&session).cloned().unwrap_or_else(|| vec![id.to_string()]);
            for c in covered {
                self.view.volumes.insert(tray::cast_key(&c), level);
            }
        } else if let Some(s) = self.ap2.get(key) {
            // Apple TVs (and AirPlay 2 speakers): the device's own volume.
            if let Err(e) = s.set_volume(level).await {
                log::warn!("volume of {}: {e:#}", s.label);
            }
            self.view.volumes.insert(key.to_string(), level);
        } else {
            let sink = self.airplay_sink(key);
            let pct = format!("{}%", (level * 100.0).round() as u32);
            if let Err(e) = audio_out::pactl(&["set-sink-volume", &sink, &pct]).await {
                log::warn!("volume of {sink}: {e:#}");
            }
            self.view.volumes.insert(key.to_string(), level);
        }
    }

    /// Reads the AirPlay destinations' volumes back (they change with the
    /// volume keys too). Chromecasts report theirs themselves.
    async fn refresh_volumes(&mut self) {
        let targets = self.view.targets.clone();
        self.view.volumes.retain(|k, _| targets.contains(k));
        for t in targets.iter().filter(|t| !t.starts_with("cast:") && !self.tv_streams.contains_key(*t)) {
            if let Some(s) = self.ap2.get(t) {
                self.view.volumes.insert(t.clone(), s.volume());
                continue;
            }
            let sink = self.airplay_sink(t);
            if let Ok(out) = audio_out::pactl(&["get-sink-volume", &sink]).await {
                if let Some(v) = audio_out::parse_volume(&out) {
                    self.view.volumes.insert(t.clone(), v);
                }
            }
        }
    }

    async fn push_view(&self) {
        if let Some(t) = &self.tray {
            let v = self.view.clone();
            t.update(move |tray| tray.view = v).await;
        }
        // The window, when something changed.
        let shown = format!("{:?}", self.view);
        let changed = {
            let mut last = self.ui_view.lock().unwrap();
            let c = *last != shown;
            *last = shown;
            c
        };
        if changed {
            let _ = self.ui.send(UiRequest::View(Box::new(self.view.clone()))).await;
        }
    }

    /// Returns false to quit.
    async fn command(&mut self, c: Command) -> bool {
        match c {
            Command::ToggleTarget(node) => {
                // A retry clears the 🔴 from the last attempt.
                self.view.failed.remove(&node);
                let mut t = self.view.targets.clone();
                if let Some(i) = t.iter().position(|n| *n == node) {
                    t.remove(i);
                } else {
                    // Ask AirPlay speakers first: PipeWire gives no feedback
                    // when a speaker refuses it. Paired Apple TVs skip this.
                    let dev = self.view.devices.iter().find(|d| d.node == node).cloned();
                    if self.is_paired_tv(&node) {
                        t.push(node);
                        self.set_targets(t).await;
                        return true;
                    }
                    if dev.as_ref().is_some_and(airplay_video::is_video_device) {
                        // Unpaired Apple TV: pair (the TV shows a PIN), then play.
                        if let Err(e) = self.begin_pairing(node.clone(), AfterPair::Audio).await {
                            log::warn!("pairing with {}: {e:#}", dev.as_ref().unwrap().label);
                            self.view.audio_error = Some(format!("{}: {e:#}", dev.as_ref().unwrap().label));
                        }
                        return true;
                    }
                    if let Some(dev) = dev {
                        if let Some(ip) = dev.ip {
                            let saved = self.saved_password(&dev);
                            let access = raop_probe::probe_with(ip, dev.port, saved.as_deref()).await;
                            if matches!(access, raop_probe::Access::NeedsPassword | raop_probe::Access::WrongPassword) {
                                self.needs_password.insert(node.clone());
                                let wrong = access == raop_probe::Access::WrongPassword;
                                let _ = self
                                    .ui
                                    .send(UiRequest::AskPassword { node: node.clone(), label: dev.label.clone(), wrong, pin: false })
                                    .await;
                                return true;
                            }
                            if access == raop_probe::Access::OkWithPassword {
                                self.needs_password.insert(node.clone());
                            }
                            if access == raop_probe::Access::Forbidden && airplay_video::is_video_device(&dev) {
                                // Apple TVs accept paired senders whatever their
                                // access setting: pair with the on-screen PIN.
                                if let Err(e) = self.begin_pairing(node.clone(), AfterPair::Audio).await {
                                    log::warn!("pairing with {}: {e:#}", dev.label);
                                    self.view.audio_error = Some(format!("{}: {e:#}", dev.label));
                                }
                                return true;
                            }
                            // Version-27 HomePods and Macs refuse the older
                            // AirPlay but take AirPlay 2: stream that way.
                            let ap2 = access == raop_probe::Access::Forbidden && !airplay_video::is_url_receiver(&dev);
                            if ap2 {
                                self.ap2_speakers.insert(node.clone());
                            }
                            match if ap2 { None } else { raop_probe::advice(&dev.label, &dev.model, &access) } {
                                Some(adv) => {
                                    log::warn!("{}: {access:?}", dev.label);
                                    let why = raop_probe::short_reason(&access).to_string();
                                    self.view.refused.insert(node.clone(), (why, adv.clone()));
                                    self.refresh_issues().await;
                                    // Explain right away, for this speaker.
                                    let _ = self
                                        .ui
                                        .send(UiRequest::ShowHelp {
                                            title: format!("Why can't Airway play to {}?", dev.label),
                                            text: adv,
                                            can_fix: false,
                                            copy: None,
                                            recheck: true,
                                        })
                                        .await;
                                    return true;
                                }
                                None => {
                                    if self.view.refused.remove(&node).is_some() {
                                        self.refresh_issues().await;
                                    }
                                }
                            }
                        }
                    }
                    t.push(node);
                }
                self.set_targets(t).await;
            }
            Command::FixFirewall if !diagnose::can_autofix() => {
                // Sandboxed (or no pkexec): explain and offer the command.
                return Box::pin(self.command(Command::ShowHelp)).await;
            }
            // From the Flatpak sandbox the firewall can't be changed: show the
            // details window with the command to paste instead.
            Command::FixFirewall if !diagnose::can_autofix() => return Box::pin(self.command(Command::ShowHelp)).await,
            Command::FixFirewall => {
                self.view.fixing_firewall = true;
                self.push_view().await;
                match diagnose::fix_firewall().await {
                    Ok(out) => {
                        log::info!("firewall updated:\n{}", out.trim());
                        // The rules are in (ufw's can't be read back to confirm).
                        self.cfg.firewall_verified = self.network_key().await;
                        self.cfg.save();
                    }
                    Err(e) => {
                        log::warn!("firewall fix: {e:#}");
                        self.view.audio_error = Some(format!("Firewall not changed: {e:#}"));
                    }
                }
                self.view.fixing_firewall = false;
                self.refresh_issues().await;
            }
            Command::ShowHelp => {
                let text = self.help_text();
                let fw = self.view.issues.iter().any(|i| i.fix.is_firewall());
                let can_fix = fw && diagnose::can_autofix();
                let copy = fw.then(diagnose::fix_command);
                let title = "Airway — setup needed".to_string();
                let _ = self.ui.send(UiRequest::ShowHelp { title, text, can_fix, copy, recheck: true }).await;
            }
            Command::Recheck => {
                self.probe_airplay().await;
            }
            Command::About => {
                let _ = self.ui.send(UiRequest::ShowAbout).await;
            }
            Command::StopSharing => self.set_targets(vec![]).await,
            Command::ToggleReceiver => {
                if self.receiver.is_some() {
                    self.stop_receiver();
                } else {
                    self.start_receiver().await;
                }
                self.cfg.receiver_enabled = self.receiver.is_some();
                self.cfg.save();
                self.refresh_issues().await;
            }
            Command::DisconnectClient => {
                if let Some(r) = &self.receiver {
                    r.disconnect_client();
                }
            }
            Command::ToggleFullscreen => {
                self.cfg.fullscreen = !self.cfg.fullscreen;
                self.view.fullscreen = self.cfg.fullscreen;
                self.cfg.save();
            }
            Command::ToggleAirPlay2 => {
                self.cfg.airplay2_speakers = !self.cfg.airplay2_speakers;
                self.view.airplay2_speakers = self.cfg.airplay2_speakers;
                self.cfg.save();
                // Re-route current AirPlay speakers the new way.
                let t = self.view.targets.clone();
                if t.iter().any(|n| !n.starts_with("cast:")) {
                    let keep: Vec<String> = self.ap2.keys().filter(|n| self.is_paired_tv(n)).cloned().collect();
                    let gone: Vec<String> = self.ap2.keys().filter(|n| !keep.contains(n)).cloned().collect();
                    for n in gone {
                        if let Some(s) = self.ap2.remove(&n) {
                            s.stop().await;
                        }
                    }
                    self.set_targets(t).await;
                }
            }
            Command::ToggleAsk => {
                self.cfg.receiver_ask = !self.cfg.receiver_ask;
                self.view.receiver_ask = self.cfg.receiver_ask;
                self.cfg.save();
                if self.receiver.is_some() {
                    self.stop_receiver();
                    self.start_receiver().await;
                }
            }
            Command::ForgetDevices => {
                receiver::access::forget_saved();
                log::info!("forgot every always-allowed device");
                if self.receiver.is_some() {
                    self.stop_receiver();
                    self.start_receiver().await;
                }
            }
            Command::ToggleRestoreAudio => {
                self.cfg.restore_audio = !self.cfg.restore_audio;
                self.view.restore_audio = self.cfg.restore_audio;
                self.cfg.save();
            }
            // Another Airway's receiver PIN (or an old Apple TV's password):
            // save it and mirror again.
            Command::SetAirPlayPassword { node, password }
                if self.view.devices.iter().any(|d| d.node == node && airplay_video::is_url_receiver(d)) =>
            {
                if let Some(name) = self.view.devices.iter().find(|d| d.node == node).and_then(|d| d.args.as_ref()).and_then(raop_password::raop_name) {
                    self.passwords.set(&name, Some(password));
                }
                self.after_password = None;
                return Box::pin(self.command(Command::MirrorTo(node))).await;
            }
            Command::SetAirPlayPassword { node, password } if self.is_paired_tv(&node) => {
                // Paired Apple TV with "Require Password": save it, then retry
                // (the TV checks it during the session).
                if let Some(name) = self.view.devices.iter().find(|d| d.node == node).and_then(|d| d.args.as_ref()).and_then(raop_password::raop_name) {
                    self.passwords.set(&name, Some(password));
                }
                let then = self.after_password.take().filter(|(n, _)| *n == node).map(|(_, t)| t).unwrap_or(AfterPair::Mirror);
                return match then {
                    AfterPair::Mirror => Box::pin(self.command(Command::MirrorTo(node))).await,
                    AfterPair::Audio => {
                        let mut t = self.view.targets.clone();
                        if !t.contains(&node) {
                            t.push(node);
                        }
                        self.set_targets(t).await;
                        true
                    }
                };
            }
            Command::SetAirPlayPassword { node, password } => {
                let Some(dev) = self.view.devices.iter().find(|d| d.node == node).cloned() else { return true };
                let (Some(ip), Some(name)) = (dev.ip, dev.args.as_ref().and_then(raop_password::raop_name)) else {
                    return true;
                };
                match raop_probe::probe_with(ip, dev.port, Some(&password)).await {
                    raop_probe::Access::OkWithPassword | raop_probe::Access::Ok => {
                        log::info!("password accepted by {}", dev.label);
                        self.passwords.set(&name, Some(password));
                        self.needs_password.insert(node.clone());
                        self.view.refused.remove(&node);
                        self.refresh_issues().await;
                        if !self.view.targets.contains(&node) {
                            let mut t = self.view.targets.clone();
                            t.push(node);
                            self.set_targets(t).await;
                        }
                    }
                    raop_probe::Access::WrongPassword => {
                        let _ = self.ui.send(UiRequest::AskPassword { node, label: dev.label, wrong: true, pin: false }).await;
                    }
                    other => {
                        self.view.audio_error = raop_probe::advice(&dev.label, &dev.model, &other);
                    }
                }
            }
            Command::MirrorTo(node) => {
                if let Err(e) = self.mirror_to(node.clone()).await {
                    log::error!("screen mirroring: {e:#}");
                    self.view.mirroring.retain(|(n, _)| *n != node);
                    self.view.mirror_error = Some(format!("{e:#}"));
                }
            }
            Command::StopMirror(Some(node)) => self.stop_mirror_to(&node).await,
            Command::StopMirror(None) => self.stop_mirror().await,
            Command::SubmitPin { node, pin } => {
                if let Some((n, conn, ps, then, by_password)) = self.pending_pair.take() {
                    if n == node {
                        match session::pair_finish(conn, ps, &pin).await {
                            Ok(cred) => return self.paired(node, cred, by_password.then_some(pin), then).await,
                            Err(e) if by_password => {
                                log::warn!("pairing with password: {e:#}");
                                if let Err(e) = self.ask_pairing_code(node, then, true, true).await {
                                    self.view.audio_error = Some(format!("Pairing failed: {e:#}"));
                                }
                            }
                            Err(e) => {
                                log::warn!("pairing: {e:#}");
                                self.view.audio_error = Some(format!("Pairing failed: {e:#}"));
                            }
                        }
                    }
                }
            }
            Command::ReceiverPin => {
                let _ = self.ui.send(UiRequest::ReceiverPin(self.cfg.receiver_pin.clone())).await;
            }
            Command::SetReceiverPin(pin) => {
                let pin = pin.filter(|p| p.len() >= 4 && p.chars().all(|c| c.is_ascii_digit()));
                if pin != self.cfg.receiver_pin {
                    log::info!("receiver PIN {}", if pin.is_some() { "set" } else { "turned off" });
                    self.cfg.receiver_pin = pin;
                    self.cfg.save();
                    self.view.receiver_pin_on = self.cfg.receiver_pin.is_some();
                    if self.receiver.is_some() {
                        // Re-advertise (pw=true/false) and apply to new connections.
                        self.stop_receiver();
                        self.start_receiver().await;
                    }
                }
            }
            Command::RenameReceiver => {
                let _ = self.ui.send(UiRequest::RenameReceiver(self.cfg.receiver_name.clone())).await;
            }
            Command::SetReceiverName(name) => {
                if let Some(name) = config::clean_receiver_name(&name) {
                    if name != self.cfg.receiver_name {
                        log::info!("renaming receiver to \"{name}\"");
                        self.cfg.receiver_name = name.clone();
                        self.cfg.save();
                        self.view.receiver_name = name;
                        if self.receiver.is_some() {
                            // Re-advertise under the new name.
                            self.stop_receiver();
                            self.start_receiver().await;
                        }
                        self.refresh_devices().await; // our own name is filtered from AirPlay speakers
                    }
                }
            }
            Command::ToggleAutostart => {
                let on = !autostart_path().exists();
                if let Err(e) = set_autostart(on) {
                    log::error!("autostart: {e:#}");
                }
                self.view.autostart = autostart_path().exists();
            }
            Command::SetVolume(key, level) => self.set_volume(&key, level).await,
            Command::ShowWindow(page) => {
                let _ = self.ui.send(UiRequest::ShowWindow(page)).await;
            }
            Command::Refresh => {
                self.probe_airplay().await;
                let _ = audio_out::ensure_discovery().await;
                audio_out::rediscover(self.view.devices.is_empty()).await;
                self.refresh_devices().await;
                if let Ok(c) = discovery::discover().await {
                    self.set_casts(c);
                }
            }
            Command::Quit => return false,
            Command::WindowClosed => {
                if !self.cfg.keep_running {
                    return false;
                }
                if !self.cfg.told_background {
                    self.cfg.told_background = true;
                    self.cfg.save();
                    if let Some(n) = &self.notifier {
                        n.notify(
                            "Airway is still running",
                            "It keeps playing and receiving in the background. Open it again from the app grid; to quit, use Quit in its menu.",
                            &[],
                            0,
                        )
                        .await;
                    }
                }
            }
            Command::ToggleTvPlayerAudio(node) => {
                let id = self.view.devices.iter().find(|d| d.node == node).and_then(airplay_video::device_id);
                if let Some(id) = id {
                    if let Some(i) = self.cfg.tv_player_audio.iter().position(|x| *x == id) {
                        self.cfg.tv_player_audio.remove(i);
                    } else {
                        self.cfg.tv_player_audio.push(id);
                    }
                    self.cfg.save();
                    self.update_tv_player_view();
                    // Re-route it the new way if audio is going there now.
                    if self.view.targets.contains(&node) {
                        if let Some(s) = self.ap2.remove(&node) {
                            s.stop().await;
                        }
                        self.stop_tv_stream(&node).await;
                        let t = self.view.targets.clone();
                        self.set_targets(t).await;
                    }
                }
            }
            Command::ToggleStartInTray => {
                self.cfg.start_in_tray = !self.cfg.start_in_tray;
                self.view.start_in_tray = self.cfg.start_in_tray;
                self.cfg.save();
            }
            Command::SetNetwork(iface) => {
                if iface != self.cfg.network {
                    log::info!("network for receiving and discovery: {}", iface.as_deref().unwrap_or("automatic"));
                    self.cfg.network = iface.clone();
                    self.cfg.save();
                    airway::net::set_chosen_iface(iface.clone());
                    self.view.network = iface;
                    if self.receiver.is_some() {
                        self.stop_receiver();
                        self.start_receiver().await;
                    }
                    let _ = audio_out::ensure_discovery().await;
                    audio_out::rediscover(false).await;
                    self.refresh_devices().await;
                    if let Ok(c) = discovery::discover().await {
                        self.set_casts(c);
                    }
                    self.refresh_issues().await;
                }
            }
            Command::ToggleKeepRunning => {
                self.cfg.keep_running = !self.cfg.keep_running;
                self.view.keep_running = self.cfg.keep_running;
                self.cfg.save();
            }
        }
        true
    }

    /// Address, interface and pairing for an Apple TV node.
    fn tv(&self, node: &str) -> Result<(audio_out::AirPlaySink, std::net::SocketAddr, Option<String>, String)> {
        let dev = self.view.devices.iter().find(|d| d.node == node).cloned().ok_or_else(|| anyhow::anyhow!("Apple TV not found"))?;
        let ip = dev.ip.ok_or_else(|| anyhow::anyhow!("no address for {}", dev.label))?;
        let id = airplay_video::device_id(&dev).ok_or_else(|| anyhow::anyhow!("no id for {}", dev.label))?;
        let iface = airway::net::route_iface(ip)
            .filter(|i| !i.starts_with("tailscale") && !i.starts_with("wg") && !i.starts_with("tun"))
            .or(airway::net::default_route().map(|(i, _)| i));
        Ok((dev.clone(), std::net::SocketAddr::new(ip, dev.port), iface, id))
    }

    /// Pairs with an Apple TV. Normally it shows a PIN to type in; with
    /// "Require Password" on, tvOS shows nothing and the AirPlay password is
    /// the pairing code instead, so saved passwords are tried first.
    async fn begin_pairing(&mut self, node: String, then: AfterPair) -> Result<()> {
        let (dev, addr, iface, _) = self.tv(&node)?;
        let by_password = airplay_video::password_protected(addr, iface.as_deref()).await;
        log::info!(
            "pairing with {} at {addr} (via {}){}",
            dev.label,
            iface.as_deref().unwrap_or("default route"),
            if by_password { ", using its password" } else { "" }
        );
        if by_password {
            for pw in self.candidate_passwords(&dev) {
                let (conn, ps) = session::pair_start(addr, iface.as_deref()).await?;
                if let Ok(cred) = session::pair_finish(conn, ps, &pw).await {
                    log::info!("{} accepted a saved AirPlay password for pairing", dev.label);
                    Box::pin(self.paired(node, cred, Some(pw), then)).await;
                    return Ok(());
                }
            }
        }
        self.ask_pairing_code(node, then, by_password, false).await
    }

    /// Starts pair-setup and asks the user for the code (PIN or password).
    async fn ask_pairing_code(&mut self, node: String, then: AfterPair, by_password: bool, wrong: bool) -> Result<()> {
        let (dev, addr, iface, _) = self.tv(&node)?;
        let (conn, ps) = session::pair_start(addr, iface.as_deref()).await?;
        self.pending_pair = Some((node.clone(), conn, ps, then, by_password));
        let password = by_password.then_some(wrong);
        let _ = self.ui.send(UiRequest::AskPin { node, label: dev.label.clone(), password }).await;
        Ok(())
    }

    /// Saved password worth trying for pairing: only this TV's own (e.g.
    /// after "Forget pairing"). A new TV always asks; passwords aren't tried
    /// on other devices without the user saying so.
    fn candidate_passwords(&self, dev: &audio_out::AirPlaySink) -> Vec<String> {
        self.saved_password(dev).into_iter().collect()
    }

    /// Stores a new pairing (and the password that made it) and carries on.
    async fn paired(&mut self, node: String, cred: hap::Credentials, password: Option<String>, then: AfterPair) -> bool {
        let dev = self.view.devices.iter().find(|d| d.node == node).cloned();
        if let Some(dev) = &dev {
            if let Some(id) = airplay_video::device_id(dev) {
                log::info!("paired with {}", dev.label);
                self.pairings.set(&id, Some(cred));
            }
            if let (Some(pw), Some(name)) = (password, dev.args.as_ref().and_then(raop_password::raop_name)) {
                self.passwords.set(&name, Some(pw));
            }
        }
        self.view.refused.remove(&node);
        self.refresh_issues().await;
        match then {
            AfterPair::Mirror => Box::pin(self.command(Command::MirrorTo(node))).await,
            AfterPair::Audio => Box::pin(self.command(Command::ToggleTarget(node))).await,
        }
    }

    /// Starts mirroring to an Apple TV or another Airway (pairing first if
    /// needed). While already mirroring, the TV joins the same stream.
    async fn mirror_to(&mut self, node: String) -> Result<()> {
        if self.mirror.as_ref().is_some_and(|m| m.tvs.iter().any(|t| t.node == node)) {
            return Ok(());
        }
        let (dev, addr, iface, id) = self.tv(&node)?;
        let addr = airplay_video::reachable(addr, &dev).await;
        let ip = addr.ip();
        // Another Airway (or an old Apple TV) plays a URL: no pairing.
        let url_receiver = airplay_video::is_url_receiver(&dev);
        let cred = match self.pairings.get(&id).cloned() {
            _ if url_receiver => None,
            Some(c) => Some(c),
            // First time: the TV shows a PIN; ask for it, then come back here.
            None => return self.begin_pairing(node, AfterPair::Mirror).await,
        };

        self.view.mirroring.retain(|(n, _)| *n != node);
        self.view.mirroring.push((node.clone(), false));
        self.view.mirror_failed = None;
        self.view.mirror_error = None;
        self.push_view().await;
        if self.mirror.is_none() {
            let cast = capture::pick_screen().await?;
            // Desktop audio goes to the TVs with the picture. Clear leftovers
            // first (e.g. from a crash): with duplicates, audio and the encoder
            // can end up on different sinks and the TV gets no sound.
            unload_mirror_sinks().await;
            let _ = audio_out::pactl(&[
                "load-module",
                "module-null-sink",
                &format!("sink_name={}", capture::MIRROR_SINK),
                "sink_properties=device.description=Screen-mirroring",
                "rate=48000",
                "channels=2",
            ])
            .await;
            // The sound moves to the TVs: speakers stop (and come back when
            // mirroring ends, unless others are picked meanwhile).
            let prev_targets = self.view.targets.clone();
            self.mirror_audio = true;
            self.set_targets(vec![]).await;
            let cap = match capture::Mirror::start(Some(cast), false, iface.as_deref().unwrap_or("")).await {
                Ok(c) => c,
                Err(e) => {
                    self.restore_after_mirror(prev_targets).await;
                    return Err(e);
                }
            };
            if let Err(e) = cap.wait_ready().await {
                cap.stop();
                self.restore_after_mirror(prev_targets).await;
                return Err(e);
            }
            self.mirror = Some(MirrorState { capture: cap, prev_targets, tvs: vec![] });
        }
        let m = self.mirror.as_ref().unwrap();
        let local = iface.as_deref().and_then(|i| airway::net::iface_addr(i, ip)).unwrap_or(ip);
        let url = m.capture.url_for(ip, local);
        log::info!("mirroring to {} via {url}", dev.label);
        let pw = self.saved_password(&dev);
        let started = match &cred {
            Some(cred) => session::PlaySession::start(addr, iface.as_deref(), cred, &url, &self.cfg.receiver_name, pw.as_deref())
                .await
                .map(session::Mirroring::Tv),
            None => session::UrlSession::start(addr, iface.as_deref(), &url, &self.cfg.receiver_name, pw.as_deref())
                .await
                .map(session::Mirroring::Url),
        };
        let sess = match started {
            Ok(s) => s,
            Err(e) => {
                self.view.mirroring.retain(|(n, _)| *n != node);
                if let Some(m) = &self.mirror {
                    m.capture.forget(ip);
                }
                self.stop_mirror_if_idle().await;
                if let Some(p) = e.downcast_ref::<session::PasswordRequired>() {
                    self.ask_password(&node, &dev.label, p.wrong, AfterPair::Mirror).await;
                    return Ok(());
                }
                return Err(e);
            }
        };
        // Stay 🟡 until the TV has actually fetched video and is playing
        // (checked every tick); "accepted the request" isn't "working".
        self.mirror.as_mut().unwrap().tvs.push(MirrorTv {
            session: sess,
            node,
            label: dev.label.clone(),
            ip,
            started: std::time::Instant::now(),
            confirmed: false,
        });
        Ok(())
    }

    /// 🟡 → 🟢 once a TV has fetched video and reports playing; 🔴 with the
    /// reason if that hasn't happened within MIRROR_CONFIRM (that TV only).
    async fn check_mirror(&mut self) {
        let firewall_blocked = self.view.issues.iter().any(|i| i.fix == diagnose::Fix::Firewall);
        let firewall_maybe = self.view.issues.iter().any(|i| i.fix == diagnose::Fix::FirewallMaybe);
        let Some(m) = self.mirror.as_mut() else { return };
        let mut confirmed_now = false;
        let mut failed: Vec<(String, String, bool)> = vec![];
        for t in m.tvs.iter_mut().filter(|t| !t.confirmed) {
            let (connected, segments) = m.capture.fetched(t.ip);
            if segments > 0 && t.session.has_played() {
                t.confirmed = true;
                confirmed_now = true;
                log::info!("mirroring to {} confirmed ({segments} segments fetched)", t.label);
                if let Some(e) = self.view.mirroring.iter_mut().find(|(n, _)| *n == t.node) {
                    e.1 = true;
                }
                continue;
            }
            if t.started.elapsed() < MIRROR_CONFIRM {
                continue;
            }
            let label = &t.label;
            let why = if !connected {
                if firewall_maybe {
                    format!("{label} couldn't reach this computer to fetch the stream: the firewall (ufw) is probably blocking it. Use Fix firewall…, then try again.")
                } else if firewall_blocked {
                    format!("{label} couldn't reach this computer to fetch the stream: the firewall blocks it. Use Fix firewall…, then try again.")
                } else {
                    format!("{label} couldn't reach this computer to fetch the stream (TCP port {}). Check the firewall, or a VPN routing your network.", capture::HLS_PORT)
                }
            } else if segments == 0 {
                format!("{label} connected but didn't fetch any video. Try again.")
            } else {
                format!("{label} received the stream but didn't start playing. Try again.")
            };
            failed.push((t.node.clone(), why, connected));
        }
        if confirmed_now {
            self.view.mirror_error = None;
            self.firewall_works().await;
        }
        for (node, why, connected) in failed {
            log::warn!("screen mirroring failed: {why}");
            if !connected && self.cfg.firewall_verified.take().is_some() {
                // It couldn't reach us after all: forget any earlier
                // evidence that the firewall lets devices in.
                self.cfg.save();
            }
            self.stop_mirror_to(&node).await;
            self.view.mirror_failed = Some(node);
            self.view.mirror_error = Some(why);
        }
    }

    /// Identifies the current network (default-route interface and gateway),
    /// for remembering that the firewall lets devices in on it.
    async fn network_key(&self) -> Option<String> {
        diagnose::lan().await.map(|(dev, gw)| format!("{dev}/{}", gw.map(|g| g.to_string()).unwrap_or_default()))
    }

    /// A device just streamed from this computer, so the firewall lets them
    /// in on this network: drop the "may block" warning (ufw systems).
    async fn firewall_works(&mut self) {
        let key = self.network_key().await;
        if key.is_some() && self.cfg.firewall_verified != key {
            self.cfg.firewall_verified = key;
            self.cfg.save();
            self.refresh_issues().await;
        }
    }

    /// Prompts for a paired Apple TV's AirPlay password, then retries.
    async fn ask_password(&mut self, node: &str, label: &str, wrong: bool, then: AfterPair) {
        log::info!("{label} asks for its AirPlay password{}", if wrong { " (saved one was rejected)" } else { "" });
        self.after_password = Some((node.to_string(), then));
        let pin = self.view.devices.iter().any(|d| d.node == node && airplay_video::is_url_receiver(d));
        let _ = self.ui.send(UiRequest::AskPassword { node: node.to_string(), label: label.to_string(), wrong, pin }).await;
    }

    /// Puts desktop audio back after mirroring: on the speakers picked
    /// while mirroring, else on those playing before it started.
    async fn restore_after_mirror(&mut self, prev: Vec<String>) {
        self.mirror_audio = false;
        let t = if self.view.targets.is_empty() { prev } else { self.view.targets.clone() };
        self.set_targets(t).await;
        unload_mirror_sinks().await;
    }

    /// Stops mirroring to every TV.
    async fn stop_mirror(&mut self) {
        self.view.mirroring.clear();
        if let Some(m) = self.mirror.take() {
            log::info!("stopping screen mirroring");
            for t in m.tvs {
                t.session.stop().await;
            }
            m.capture.stop();
            self.restore_after_mirror(m.prev_targets).await;
        }
    }

    /// Stops mirroring to one TV; the others keep going.
    async fn stop_mirror_to(&mut self, node: &str) {
        self.view.mirroring.retain(|(n, _)| n != node);
        if let Some(m) = self.mirror.as_mut() {
            if let Some(i) = m.tvs.iter().position(|t| t.node == node) {
                let t = m.tvs.remove(i);
                log::info!("stopping screen mirroring to {}", t.label);
                m.capture.forget(t.ip);
                t.session.stop().await;
            }
        }
        self.stop_mirror_if_idle().await;
    }

    /// Ends the capture once no TV is watching.
    async fn stop_mirror_if_idle(&mut self) {
        if self.mirror.as_ref().is_some_and(|m| m.tvs.is_empty()) {
            self.stop_mirror().await;
        }
    }

    /// An Apple TV we hold a pairing for (streams via paired AirPlay 2).
    fn is_paired_tv(&self, node: &str) -> bool {
        self.view
            .devices
            .iter()
            .find(|d| d.node == node)
            .filter(|d| airplay_video::is_video_device(d))
            .and_then(airplay_video::device_id)
            .is_some_and(|id| self.pairings.get(&id).is_some())
    }

    /// Whether an Apple TV's audio plays through its video player (Settings
    /// → Apple TV Audio).
    fn tv_player_audio(&self, node: &str) -> bool {
        self.view
            .devices
            .iter()
            .find(|d| d.node == node)
            .and_then(airplay_video::device_id)
            .is_some_and(|id| self.cfg.tv_player_audio.contains(&id))
    }

    /// Has an Apple TV play the Chromecast MP3 stream in its video player
    /// (the route mirroring's sound takes, which works when the TV's sound
    /// goes to a Bluetooth speaker; AirPlay 2 realtime audio doesn't).
    async fn start_tv_stream(&mut self, node: &str) -> Result<()> {
        let (dev, addr, iface, id) = self.tv(node)?;
        let addr = airplay_video::reachable(addr, &dev).await;
        let cred = self.pairings.get(&id).cloned().ok_or_else(|| anyhow::anyhow!("not paired"))?;
        let url = self.cast.stream_url(addr.ip(), iface.as_deref().unwrap_or("")).await?;
        let pw = self.saved_password(&dev);
        log::info!("{} plays audio through its video player: {url}", dev.label);
        let sess = session::PlaySession::start(addr, iface.as_deref(), &cred, &url, &self.cfg.receiver_name, pw.as_deref()).await;
        let sess = match sess {
            Ok(s) => s,
            Err(e) => {
                self.cast.revoke(addr.ip());
                self.cast.set_external(self.tv_streams.len()).await;
                return Err(e);
            }
        };
        self.tv_streams.insert(node.to_string(), (sess, addr.ip()));
        self.cast.set_external(self.tv_streams.len()).await;
        Ok(())
    }

    async fn stop_tv_stream(&mut self, node: &str) {
        if let Some((sess, ip)) = self.tv_streams.remove(node) {
            sess.stop().await;
            self.cast.revoke(ip);
        }
        self.cast.set_external(self.tv_streams.len()).await;
    }

    /// Speakers streamed with AirPlay 2 (transient pairing) rather than
    /// PipeWire's older AirPlay: those that refuse the older one (HomePods
    /// and Macs on version 27), and every AirPlay speaker with the
    /// low-latency setting on.
    fn wants_airplay2(&self, node: &str) -> bool {
        let Some(dev) = self.view.devices.iter().find(|d| d.node == node) else { return false };
        if airplay_video::is_video_device(dev) || airplay_video::is_url_receiver(dev) {
            return false;
        }
        self.ap2_speakers.contains(node) || self.cfg.airplay2_speakers
    }

    async fn start_airplay2_speaker(&mut self, node: &str) -> Result<airplay_video::audio::Ap2Sink> {
        let dev = self.view.devices.iter().find(|d| d.node == node).cloned().ok_or_else(|| anyhow::anyhow!("speaker not found"))?;
        let ip = dev.ip.ok_or_else(|| anyhow::anyhow!("no address for {}", dev.label))?;
        let id = airplay_video::device_id(&dev).unwrap_or_else(|| node.trim_start_matches("raop_sink.").replace(|c: char| !c.is_ascii_alphanumeric(), ""));
        let iface = airway::net::route_iface(ip)
            .filter(|i| !i.starts_with("tailscale") && !i.starts_with("wg") && !i.starts_with("tun"))
            .or(airway::net::default_route().map(|(i, _)| i));
        let pw = self.saved_password(&dev);
        log::info!("streaming to {} with AirPlay 2", dev.label);
        let sink = airplay_video::audio::Ap2Sink::start(
            std::net::SocketAddr::new(ip, dev.port),
            iface.as_deref(),
            None,
            &id,
            &dev.label,
            &self.cfg.receiver_name,
            pw.as_deref(),
        )
        .await?;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        Ok(sink)
    }

    fn saved_password(&self, dev: &audio_out::AirPlaySink) -> Option<String> {
        let name = raop_password::raop_name(dev.args.as_ref()?)?;
        self.passwords.get(&name).map(str::to_string)
    }

    /// Sink names to route to for the selected AirPlay nodes, starting
    /// password-enabled sinks where needed and stopping unused ones.
    /// Returns the sinks to route to, and the nodes that couldn't start with why.
    async fn airplay_sinks(&mut self, nodes: &[String]) -> Result<(Vec<String>, Vec<(String, String)>)> {
        self.pw_sinks.retain(|node, s| nodes.contains(node) && s.alive());
        // Paired Apple TVs no longer selected (or dead) are torn down.
        let gone: Vec<String> = self.ap2.iter().filter(|(n, s)| !nodes.contains(n) || !s.alive()).map(|(n, _)| n.clone()).collect();
        for n in gone {
            if let Some(s) = self.ap2.remove(&n) {
                s.stop().await;
            }
        }
        // Apple TVs playing through their video player, no longer selected.
        let gone: Vec<String> = self.tv_streams.keys().filter(|n| !nodes.contains(n)).cloned().collect();
        for n in gone {
            self.stop_tv_stream(&n).await;
        }
        let mut out = vec![];
        let mut failed: Vec<(String, String)> = vec![];
        for node in nodes {
            if self.is_paired_tv(node) && self.tv_player_audio(node) {
                if !self.tv_streams.contains_key(node) {
                    if let Err(e) = self.start_tv_stream(node).await {
                        let label = self.view.devices.iter().find(|d| &d.node == node).map(|d| d.label.clone()).unwrap_or_default();
                        failed.push((node.clone(), format!("{label}: {e:#}")));
                        continue;
                    }
                }
                if !out.iter().any(|s| s == CAST_SINK) {
                    out.push(CAST_SINK.to_string());
                }
                continue;
            }
            if let Some(s) = self.ap2.get(node) {
                out.push(s.sink.clone());
                continue;
            }
            if self.is_paired_tv(node) {
                let (dev, addr, iface, id) = self.tv(node)?;
                let cred = self.pairings.get(&id).cloned().unwrap();
                let pw = self.saved_password(&dev);
                let sink = match airplay_video::audio::Ap2Sink::start(addr, iface.as_deref(), Some(&cred), &id, &dev.label, &self.cfg.receiver_name, pw.as_deref()).await {
                    Ok(s) => s,
                    Err(e) => {
                        // Skip just this TV (its plain RAOP sink would be refused
                        // too) and keep the other destinations playing.
                        if let Some(p) = e.downcast_ref::<session::PasswordRequired>() {
                            let wrong = p.wrong;
                            self.ask_password(node, &dev.label, wrong, AfterPair::Audio).await;
                            failed.push((node.clone(), format!("{} needs its AirPlay password", dev.label)));
                        } else {
                            failed.push((node.clone(), format!("{}: {e:#}", dev.label)));
                        }
                        continue;
                    }
                };
                // Give PipeWire a moment to publish the new sink.
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                out.push(sink.sink.clone());
                self.ap2.insert(node.clone(), sink);
                continue;
            }
            if self.wants_airplay2(node) {
                match self.start_airplay2_speaker(node).await {
                    Ok(sink) => {
                        out.push(sink.sink.clone());
                        self.ap2.insert(node.clone(), sink);
                        continue;
                    }
                    Err(e) if self.ap2_speakers.contains(node) => {
                        // It refuses the older AirPlay too: nothing to fall back to.
                        let label = self.view.devices.iter().find(|d| &d.node == node).map(|d| d.label.clone()).unwrap_or_default();
                        failed.push((node.clone(), format!("{label}: {e:#}")));
                        continue;
                    }
                    Err(e) => log::info!("AirPlay 2 to {node} failed ({e:#}); using the older AirPlay"),
                }
            }
            if !self.needs_password.contains(node) {
                out.push(node.clone());
                continue;
            }
            if let Some(s) = self.pw_sinks.get(node) {
                out.push(s.node.clone());
                continue;
            }
            let dev = self.view.devices.iter().find(|d| &d.node == node).cloned();
            let (Some(dev), Some(pw)) = (dev.clone(), dev.as_ref().and_then(|d| self.saved_password(d))) else {
                anyhow::bail!("no saved password for this speaker");
            };
            let args = dev.args.clone().ok_or_else(|| anyhow::anyhow!("speaker details unavailable"))?;
            let sink = PasswordSink::start(&args, &dev.label, &pw).await?;
            out.push(sink.node.clone());
            self.pw_sinks.insert(node.clone(), sink);
        }
        Ok((out, failed))
    }

    /// Re-run firewall/routing diagnosis and fold in refused AirPlay speakers.
    async fn refresh_issues(&mut self) {
        let verified = self.cfg.firewall_verified.is_some() && self.cfg.firewall_verified == self.network_key().await;
        let inp = diagnose::Inputs {
            receiver_on: self.receiver.is_some(),
            verified,
            airplay: self.view.devices.iter().filter_map(|d| Some((d.label.clone(), d.ip?))).collect(),
            video: self
                .view
                .devices
                .iter()
                .filter(|d| airplay_video::is_video_device(d))
                .filter_map(|d| Some((d.label.clone(), d.ip?)))
                .collect(),
            cast: self.view.casts.iter().map(|d| (d.name.clone(), d.addr)).collect(),
        };
        let mut issues = diagnose::firewall_issues(&inp).await;
        // The firewall just went from blocking to open: devices missed while
        // it blocked mDNS won't show up until something asks again.
        let fw_blocked = issues.iter().any(|i| i.fix.is_firewall());
        if self.fw_was_blocked && !fw_blocked {
            log::info!("firewall opened; looking for AirPlay devices again");
            audio_out::rediscover(self.view.devices.is_empty()).await;
        }
        self.fw_was_blocked = fw_blocked;
        // Newly blocked (moved to another network, or the rules were
        // removed): say so outside the window too, once, with the fix.
        let hard_blocked = issues.iter().any(|i| i.fix == diagnose::Fix::Firewall);
        if hard_blocked && self.fw_note == 0 {
            if let Some(n) = &self.notifier {
                let what = issues.iter().find(|i| i.fix == diagnose::Fix::Firewall).map(|i| i.title.clone()).unwrap_or_default();
                let body = if self.network_changed {
                    format!("{what}. This is a different network from the one the firewall was set up for.")
                } else {
                    format!("{what}.")
                };
                self.fw_note = n.notify("The firewall blocks Airway", &body, &[("fix-firewall", "Fix firewall…")], 0).await;
            }
        } else if !hard_blocked && self.fw_note != 0 {
            if let Some(n) = &self.notifier {
                n.close(std::mem::take(&mut self.fw_note)).await;
            }
        }
        // Nothing found after giving discovery time: say why it might be
        // (unless the firewall's mDNS block is already reported).
        let avahi = diagnose::avahi_running().await;
        let discovery_blocked = issues.iter().any(|i| i.title.starts_with("Firewall blocks finding"));
        let nothing = self.view.devices.is_empty() && self.view.casts.is_empty();
        if !avahi || (nothing && !discovery_blocked && self.started.elapsed() > std::time::Duration::from_secs(25)) {
            let suspect = !matches!(diagnose::firewall_kind().await, diagnose::FirewallKind::Firewalld | diagnose::FirewallKind::Ufw { enabled: Some(false) });
            let already = issues.iter().any(|i| i.fix == diagnose::Fix::FirewallMaybe);
            issues.push(diagnose::nothing_found_issue(avahi, suspect && !already));
        }
        // 🔒 = needs a code (unpaired Apple TV, or an AirPlay password);
        // those aren't problems, so they stay out of the warning list.
        let tvs: Vec<(String, bool)> = self
            .view
            .devices
            .iter()
            .filter(|d| airplay_video::is_video_device(d))
            .map(|d| (d.node.clone(), self.is_paired_tv(&d.node)))
            .collect();
        self.view.unpaired_tvs = tvs.iter().filter(|(_, p)| !p).map(|(n, _)| n.clone()).collect();
        // Apple TVs are reached by pairing, which covers audio and mirroring.
        // With "Require Password" on, the password is the pairing code: show
        // 🔒 for those and 🔢 (a code shown on the TV) for the rest.
        let unknown: Vec<String> = self.view.unpaired_tvs.iter().filter(|n| !self.tv_password.contains_key(*n)).cloned().collect();
        let probes: Vec<_> = unknown
            .iter()
            .filter_map(|n| self.tv(n).ok().map(|(_, addr, iface, _)| (n.clone(), addr, iface)))
            .map(|(n, addr, iface)| async move { (n, airplay_video::password_protected(addr, iface.as_deref()).await) })
            .collect();
        for (n, pw) in futures_util::future::join_all(probes).await {
            self.tv_password.insert(n, pw);
        }
        let (pw_tvs, pin_tvs): (Vec<String>, Vec<String>) =
            self.view.unpaired_tvs.iter().cloned().partition(|n| self.tv_password.get(n).copied().unwrap_or(false));
        self.view.needs_pin = pin_tvs.into_iter().collect();
        let tv_nodes: std::collections::HashSet<String> = tvs.iter().map(|(n, _)| n.clone()).collect();
        let refused = &self.view.refused;
        self.view.needs_password = refused
            .iter()
            .filter(|(n, (why, _))| !tv_nodes.contains(*n) && (why == "needs a password" || why == "wrong password"))
            .map(|(n, _)| n.clone())
            .chain(pw_tvs)
            .collect();
        self.view.refused.retain(|n, _| !tv_nodes.contains(n));
        let broken: Vec<&(String, String)> = self
            .view
            .refused
            .iter()
            .filter(|(n, _)| !self.view.needs_pin.contains(*n) && !self.view.needs_password.contains(*n))
            .map(|(_, v)| v)
            .collect();
        if !broken.is_empty() {
            let mut advice: Vec<String> = broken.iter().map(|(_, a)| a.clone()).collect();
            advice.sort();
            let n = advice.len();
            issues.push(diagnose::Issue {
                title: if n == 1 {
                    "1 AirPlay device needs a setting changed".into()
                } else {
                    format!("{n} AirPlay devices need a setting changed")
                },
                detail: format!(
                    "By default, Apple TVs, HomePods and Macs only accept AirPlay from Apple devices in your Home. \
                     When Airway asked each one to play, it said no. Nothing is wrong with this computer or your \
                     network: the fix is one setting on each device.\n\n{}",
                    advice.join("\n\n· · ·\n\n")
                ),
                fix: diagnose::Fix::None,
            });
        }
        if issues != self.view.issues {
            for i in &issues {
                log::warn!("setup needed: {}", i.title);
            }
        }
        self.view.issues = issues;
    }

    /// Check every AirPlay speaker's access (handshake only, nothing plays).
    async fn probe_airplay(&mut self) {
        // Apple TVs use pairing, not the older AirPlay this probe checks.
        let checks = self.view.devices.iter().filter(|d| !airplay_video::is_video_device(d)).filter_map(|d| {
            let d = d.clone();
            let ip = d.ip?;
            let pw = self.saved_password(&d);
            Some(tokio::spawn(async move {
                let a = raop_probe::probe_with(ip, d.port, pw.as_deref()).await;
                let entry = raop_probe::advice(&d.label, &d.model, &a)
                    .map(|adv| (raop_probe::short_reason(&a).to_string(), adv));
                let protected = matches!(
                    a,
                    raop_probe::Access::NeedsPassword | raop_probe::Access::WrongPassword | raop_probe::Access::OkWithPassword
                );
                (d.node.clone(), entry, matches!(a, raop_probe::Access::Unreachable(_)), protected, a == raop_probe::Access::Forbidden)
            }))
        });
        let handles: Vec<_> = checks.collect();
        let mut refused = std::collections::HashMap::new();
        for h in handles {
            if let Ok((node, advice, unreachable, protected, forbidden)) = h.await {
                if protected {
                    self.needs_password.insert(node.clone());
                }
                // Refusing the older AirPlay (version-27 HomePods and Macs):
                // they're streamed with AirPlay 2 instead, so no warning.
                if forbidden {
                    self.ap2_speakers.insert(node);
                    continue;
                }
                // Unreachable speakers are usually just asleep; don't nag.
                if let (Some(a), false) = (advice, unreachable) {
                    refused.insert(node, a);
                }
            }
        }
        self.view.refused = refused;
        self.refresh_issues().await;
    }

    fn help_text(&self) -> String {
        if self.view.issues.is_empty() {
            return "Everything looks good: no firewall, routing or speaker access problems were found.".into();
        }
        self.view
            .issues
            .iter()
            .map(|i| format!("⚠ {}\n\n{}", i.title, i.detail))
            .collect::<Vec<_>>()
            .join("\n\n────────────────────\n\n")
    }

    async fn event(&mut self, e: ReceiverEvent) {
        match e {
            ReceiverEvent::ClientConnected { what } => {
                let new_session = self.view.client.is_none();
                self.view.client = Some(what.clone());
                // A mirrored screen: shown in the media controls, stop only.
                // (DLNA media follows with the details in `Media`.)
                let source = what.rsplit(" from ").next().unwrap_or("").to_string();
                self.set_now_playing(Some(desktop::NowPlaying {
                    title: what.clone(),
                    artist: None,
                    source,
                    paused: false,
                    can_pause: false,
                    length_us: None,
                }))
                .await;
                if new_session {
                    if let Some(n) = &self.notifier {
                        self.client_note = n.notify(&what, "on this computer", &[("disconnect", "Disconnect")], self.client_note).await;
                    }
                }
            }
            ReceiverEvent::ClientDisconnected => {
                self.view.client = None;
                self.set_now_playing(None).await;
                if let Some(n) = &self.notifier {
                    n.close(std::mem::take(&mut self.client_note)).await;
                }
            }
            ReceiverEvent::Media(np) => self.set_now_playing(Some(np)).await,
            ReceiverEvent::Error(msg) => self.view.receiver_error = Some(msg),
        }
    }

    async fn set_now_playing(&mut self, np: Option<desktop::NowPlaying>) {
        if let Some(m) = &mut self.mpris {
            m.update(np).await;
        }
    }

    /// "Allow this device?": a notification with buttons that stays up,
    /// else a dialog.
    async fn ask_allow(&mut self, p: receiver::access::Prompt) {
        let summary = format!("{} wants to play on this computer", p.name);
        let id = match &self.notifier {
            Some(n) => n.ask(&summary, &p.detail, &[("deny", "Deny"), ("allow", "Allow"), ("always", "Always allow")]).await,
            None => 0,
        };
        if id != 0 {
            self.asking.insert(id, (p.reply, std::time::Instant::now()));
        } else {
            let _ = self.ui.send(UiRequest::AskAllow { name: p.name, detail: p.detail, reply: p.reply }).await;
        }
    }

    /// A button in one of our notifications was clicked.
    async fn notification_action(&mut self, id: u32, key: &str) {
        use receiver::access::Decision;
        if let Some((reply, _)) = self.asking.remove(&id) {
            let d = match key {
                "allow" | "default" => Decision::AllowOnce,
                "always" => Decision::AlwaysAllow,
                _ => Decision::Deny,
            };
            let _ = reply.send(d);
            return;
        }
        match key {
            "disconnect" if id == self.client_note => {
                if let Some(r) = &self.receiver {
                    r.disconnect_client();
                }
            }
            "fix-firewall" => {
                self.fw_note = 0;
                // The RPM/.deb fix it after a password prompt; the Flatpak
                // shows the command to run.
                let cmd = if diagnose::can_autofix() { Command::FixFirewall } else { Command::ShowHelp };
                Box::pin(self.command(cmd)).await;
            }
            _ => {}
        }
    }
}

async fn controller(
    cmd_tx: mpsc::UnboundedSender<Command>,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    ui: async_channel::Sender<UiRequest>,
    window_opened: bool,
) {
    let cfg = Config::load();
    airway::net::set_chosen_iface(cfg.network.clone());
    if let Some(i) = &cfg.network {
        log::info!("receiving and finding devices on {i} only");
    }
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (prompts_tx, mut prompts_rx) = mpsc::unbounded_channel();
    let (cast_tx, mut cast_rx) = mpsc::unbounded_channel();
    migrate_autostart();
    let mut c = Controller {
        started: std::time::Instant::now(),
        fw_was_blocked: false,
        rediscovered: 0,
        view: View {
            receiver_name: cfg.receiver_name.clone(),
            fullscreen: cfg.fullscreen,
            restore_audio: cfg.restore_audio,
            receiver_ask: cfg.receiver_ask,
            keep_running: cfg.keep_running,
            start_in_tray: cfg.start_in_tray,
            network: cfg.network.clone(),
            interfaces: airway::net::interfaces(),
            airplay2_speakers: cfg.airplay2_speakers,
            receiver_pin_on: cfg.receiver_pin.is_some(),
            autostart: autostart_path().exists(),
            ..Default::default()
        },
        cfg,
        receiver: None,
        events_tx,
        ui: ui.clone(),
        tray: None,
        cast: CastManager::new(cast_tx),
        cast_cover: Default::default(),
        passwords: Passwords::load(),
        pw_sinks: Default::default(),
        needs_password: Default::default(),
        pairings: Pairings::load(),
        pending_pair: None,
        tv_password: Default::default(),
        mirror: None,
        ap2: Default::default(),
        after_password: None,
        mpris: None,
        notifier: None,
        client_note: 0,
        fw_note: 0,
        prompts_tx,
        ap2_speakers: Default::default(),
        tv_streams: Default::default(),
        mirror_audio: false,
        asking: Default::default(),
        ui_view: Default::default(),
        network: None,
        network_changed: false,
    };
    let (media_tx, mut media_rx) = mpsc::unbounded_channel();
    match desktop::Mpris::start(media_tx).await {
        Ok(m) => c.mpris = Some(m),
        Err(e) => log::warn!("media controls (MPRIS) unavailable: {e:#}"),
    }
    let (note_tx, mut note_rx) = mpsc::unbounded_channel();
    match desktop::Notifier::start(note_tx).await {
        Ok(n) => c.notifier = Some(n),
        Err(e) => log::warn!("notifications unavailable: {e:#}"),
    }

    // Leftovers from a crash or kill mid-mirror; and never treat one of our
    // own sinks as the local speakers (older versions could save that).
    unload_mirror_sinks().await;
    if c.cfg.local_sink.as_deref().is_some_and(audio_out::is_airway_sink) {
        c.cfg.local_sink = None;
        c.cfg.save();
    }

    if let Err(e) = audio_out::ensure_discovery().await {
        log::warn!("AirPlay speaker discovery unavailable: {e:#}");
    }
    c.refresh_devices().await;
    match discovery::discover().await {
        Ok(d) => c.set_casts(d),
        Err(e) => log::warn!("Chromecast discovery unavailable: {e:#}"),
    }
    // Chromecast discovery is slow (a few seconds), so it runs in the background.
    let (casts_tx, mut casts_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            if let Ok(d) = discovery::discover().await {
                if casts_tx.send(d).is_err() {
                    return;
                }
            }
        }
    });
    // Pick up routing that's already active (e.g. after a restart), or clean
    // up after a crash.
    if let Some(cur) = audio_out::default_sink().await {
        if cur.starts_with("raop_sink.") {
            c.view.targets = vec![cur];
        } else if audio_out::is_airway_sink(&cur) {
            let _ = audio_out::apply(&[], c.cfg.local_sink.as_deref()).await;
        }
    }
    if c.cfg.restore_audio && c.view.targets.is_empty() && !c.cfg.audio_targets.is_empty() {
        // Receivers may still be appearing on the network; wait briefly.
        for _ in 0..10 {
            if c.cfg.audio_targets.iter().all(|t| {
                c.view.devices.iter().any(|d| &d.node == t) || c.view.casts.iter().any(|d| tray::cast_key(&d.id) == *t)
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            c.refresh_devices().await;
        }
        let t = c.cfg.audio_targets.clone();
        c.set_targets(t).await;
    }
    if c.cfg.receiver_enabled {
        c.start_receiver().await;
    }
    c.probe_airplay().await;

    match (Tray { view: c.view.clone(), cmd: cmd_tx.clone() }).spawn().await {
        Ok(h) => c.tray = Some(h),
        Err(e) => {
            log::info!("no tray host ({e}): Airway is reached from the app grid. On GNOME, the \"AppIndicator and KStatusNotifierItem Support\" extension adds the tray icon.");
            // No icon and no window: say Airway is there.
            if !window_opened {
                if let Some(n) = &c.notifier {
                    n.notify("Airway is running in the background", "Open it from the app grid.", &[], 0).await;
                }
            }
        }
    }

    let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
    let mut ticks = 0u64;
    let mut mirror_tick = tokio::time::interval(std::time::Duration::from_secs(2));
    // Don't "catch up" on ticks missed while not mirroring.
    mirror_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    loop {
        tokio::select! {
            Some(cmd) = cmd_rx.recv() => {
                let volume_change = matches!(cmd, Command::SetVolume(..));
                // Starting or stopping a speaker takes a moment: show it as
                // busy straight away (the window disables its row meanwhile).
                let busy = match &cmd {
                    Command::ToggleTarget(k) => Some(k.clone()),
                    _ => None,
                };
                if let Some(k) = &busy {
                    c.view.pending.insert(k.clone());
                    c.push_view().await;
                }
                let go_on = c.command(cmd).await;
                if let Some(k) = &busy {
                    c.view.pending.remove(k);
                }
                if !go_on { break; }
                if !volume_change {
                    c.refresh_volumes().await;
                }
            }
            Some(ev) = events_rx.recv() => c.event(ev).await,
            Some(a) = media_rx.recv() => {
                if let Some(r) = &c.receiver {
                    r.media_action(a).await;
                }
            }
            Some((id, key)) = note_rx.recv() => c.notification_action(id, &key).await,
            Some(p) = prompts_rx.recv() => c.ask_allow(p).await,
            Some(ev) = cast_rx.recv() => c.cast_event(ev).await,
            Some(d) = casts_rx.recv() => c.set_casts(d),
            _ = mirror_tick.tick(), if c.mirror.is_some() || !c.tv_streams.is_empty() => {
                // Apple TVs playing audio through their video player: keep
                // them alive (and playing); drop one whose session ended.
                let mut dead = vec![];
                for (node, (sess, _)) in c.tv_streams.iter_mut() {
                    if let Err(e) = sess.tick().await {
                        dead.push((node.clone(), e));
                    }
                }
                for (node, e) in dead {
                    log::warn!("audio through {node}'s video player ended: {e:#}");
                    let t: Vec<String> = c.view.targets.iter().filter(|n| **n != node).cloned().collect();
                    c.stop_tv_stream(&node).await;
                    c.set_targets(t).await;
                    c.view.audio_error = Some(format!("Audio stopped: {e:#}"));
                }
                let mut ended = vec![];
                if let Some(m) = c.mirror.as_mut() {
                    for t in m.tvs.iter_mut() {
                        if let Err(e) = t.session.tick().await {
                            ended.push((t.node.clone(), t.label.clone(), e));
                        }
                    }
                }
                for (node, label, e) in ended {
                    log::warn!("screen mirroring to {label} ended: {e:#}");
                    c.stop_mirror_to(&node).await;
                    c.view.mirror_error = Some(format!("Mirroring to {label} stopped: {e:#}"));
                }
                c.check_mirror().await;
            }
            _ = tick.tick() => {
                c.refresh_volumes().await;
                // Moved to another network: the firewall rules (LAN-only)
                // and discovery need a fresh look straight away.
                let net = c.network_key().await;
                if net != c.network {
                    if c.network.is_some() {
                        log::info!("network changed: {} -> {}", c.network.as_deref().unwrap_or("none"), net.as_deref().unwrap_or("none"));
                        c.network_changed = true;
                        if let Some(n) = &c.notifier {
                            n.close(std::mem::take(&mut c.fw_note)).await;
                        }
                        audio_out::rediscover(false).await;
                        c.refresh_issues().await;
                    }
                    c.network = net;
                }
                c.refresh_devices().await;
                // Questions nobody answered in time: the sender gave up.
                let expired: Vec<u32> = c.asking.iter().filter(|(_, (_, t))| t.elapsed() > receiver::access::ASK_TIMEOUT).map(|(id, _)| *id).collect();
                for id in expired {
                    c.asking.remove(&id);
                    if let Some(n) = &c.notifier {
                        n.close(id).await;
                    }
                }
                ticks += 1;
                if ticks % 30 == 0 {
                    c.probe_airplay().await; // every 5 min (also refreshes issues)
                }
                // Look for AirPlay devices again every 30 s (Chromecasts are
                // re-discovered every 20 s in the background). PipeWire's own
                // discovery asks once and then backs off for up to an hour, so
                // devices it missed (e.g. while the firewall blocked mDNS)
                // would otherwise stay missing. Restarting its module is only
                // done while there are no AirPlay devices at all, and less
                // often after the first ten minutes.
                if ticks % 3 == 0 {
                    let none = c.view.devices.is_empty();
                    let restart = none && (c.rediscovered < 20 || ticks % 60 == 0);
                    if restart {
                        c.rediscovered += 1;
                    }
                    audio_out::rediscover(restart).await;
                    c.refresh_devices().await;
                }
                if ticks % 30 != 0 && (ticks % 6 == 0 || ticks == 3) {
                    c.refresh_issues().await; // every minute
                }
                // A receiver we were sending to vanished from the network.
                let before = c.view.targets.len();
                let devices = c.view.devices.clone();
                c.view.targets.retain(|t| t.starts_with("cast:") || devices.iter().any(|d| &d.node == t));
                if c.view.targets.len() != before {
                    let t = c.view.targets.clone();
                    c.set_targets(t).await;
                }
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = sigterm.recv() => break,
        }
        c.push_view().await;
    }

    log::info!("shutting down");
    if !c.view.targets.is_empty() {
        let _ = audio_out::apply(&[], c.cfg.local_sink.as_deref()).await;
    }
    let tvs: Vec<String> = c.tv_streams.keys().cloned().collect();
    for n in tvs {
        c.stop_tv_stream(&n).await;
    }
    c.cast.shutdown().await;
    c.stop_mirror().await;
    for (_, s) in c.ap2.drain() {
        s.stop().await;
    }
    c.stop_receiver();
    if let Some(t) = c.tray.take() {
        t.shutdown().await;
    }
    let _ = ui.send(UiRequest::Quit).await;
}

async fn print_speakers() -> Result<()> {
    audio_out::ensure_discovery().await?;
    let cfg = Config::load();
    for d in audio_out::list(&cfg.receiver_name).await? {
        println!("AirPlay     {:<28} {}", d.label, d.node);
    }
    for d in discovery::discover().await? {
        println!("Chromecast  {:<28} {} ({}:{})", d.name, d.model, d.addr, d.port);
    }
    Ok(())
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Runtime::new()?;
    // Started at login: stay in the tray until asked for the window.
    let background = args.first().map(String::as_str) == Some("--background");
    match args.first().map(String::as_str) {
        None | Some("--background") => {}
        Some("speakers") => return rt.block_on(print_speakers()),
        Some("--version") => {
            println!("airway {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(_) => {
            println!(
                "Usage: airway            run Airway (or open its window if it's running)\n       \
                 airway --background   start in the tray, whatever the setting\n       \
                 airway speakers   list AirPlay and Chromecast speakers\n\n\
                 Config: {}",
                config::config_dir().join("config.json").display()
            );
            return Ok(());
        }
    }

    gstreamer::init()?;
    adw::init()?;
    icons::install();
    // One instance: launching Airway again (from the app grid) opens the
    // running one's window.
    let app = gtk::Application::builder().application_id(APP_ID).build();
    let (ui_tx, ui_rx) = async_channel::unbounded::<UiRequest>();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let ctl_cmd_tx = cmd_tx.clone();

    let hold = std::cell::RefCell::new(None);
    let started = std::cell::Cell::new(false);
    // The controller only runs in the first instance (a second launch just
    // activates it and exits).
    let ctl = std::cell::RefCell::new(Some((ctl_cmd_tx, cmd_rx, ui_tx.clone())));
    let rt_handle = rt.handle().clone();
    let show_tx = ui_tx.clone();
    app.connect_activate(move |app| {
        if started.replace(true) {
            let _ = show_tx.try_send(UiRequest::ShowWindow(None));
            return;
        }
        let open = !background && !Config::load().start_in_tray;
        if let Some((a, b, c)) = ctl.borrow_mut().take() {
            rt_handle.spawn(controller(a, b, c, open));
        }
        if open {
            let _ = show_tx.try_send(UiRequest::ShowWindow(None));
        }
        *hold.borrow_mut() = Some(app.hold());
        let app = app.clone();
        let ui_rx = ui_rx.clone();
        let cmd_tx = cmd_tx.clone();
        glib::spawn_future_local(async move {
            // The open window and who opened it (an AirPlay connection or
            // the DLNA renderer).
            let mut window: Option<(u64, video::VideoWindow)> = None;
            let mut app_window: Option<std::rc::Rc<airway::app_window::AppWindow>> = None;
            let mut last_view: Option<tray::View> = None;
            let close = |w: &mut Option<(u64, video::VideoWindow)>| {
                if let Some((_, w)) = w.take() {
                    w.close();
                }
            };
            while let Ok(req) = ui_rx.recv().await {
                let disconnect = {
                    let tx = cmd_tx.clone();
                    move || {
                        let _ = tx.send(Command::DisconnectClient);
                    }
                };
                match req {
                    UiRequest::OpenVideo { owner, title, reply } => {
                        close(&mut window);
                        let cfg = Config::load();
                        match video::VideoWindow::open(&app, &title, cfg.fullscreen, cfg.latency_ms, disconnect) {
                            Ok((w, src)) => {
                                window = Some((owner, w));
                                let _ = reply.send(Some(src));
                            }
                            Err(e) => {
                                log::error!("video window: {e:#}");
                                let _ = reply.send(None);
                            }
                        }
                    }
                    UiRequest::OpenUrl { owner, title, url, reply } => {
                        close(&mut window);
                        let cfg = Config::load();
                        match video::VideoWindow::open_url(&app, &title, &url, cfg.fullscreen, disconnect) {
                            Ok(w) => {
                                window = Some((owner, w));
                                let _ = reply.send(true);
                            }
                            Err(e) => {
                                log::error!("video window: {e:#}");
                                let _ = reply.send(false);
                            }
                        }
                    }
                    UiRequest::OpenMedia { owner, title, url, kind, on_end, reply } => {
                        // The next video or photo from the same sender reuses
                        // its window (no flicker between slideshow photos).
                        if let Some((_, w)) = window.as_mut().filter(|(o, w)| *o == owner && w.can_reuse(kind)) {
                            let element = w.replace_media(&title, &url, kind, on_end).unwrap_or_else(|e| {
                                log::error!("media player: {e:#}");
                                None
                            });
                            let _ = reply.send(element);
                            continue;
                        }
                        close(&mut window);
                        let cfg = Config::load();
                        match video::VideoWindow::open_media(&app, &title, &url, kind, cfg.fullscreen, disconnect, on_end) {
                            Ok((w, element)) => {
                                window = Some((owner, w));
                                let _ = reply.send(Some(element));
                            }
                            Err(e) => {
                                log::error!("media player: {e:#}");
                                let _ = reply.send(None);
                            }
                        }
                    }
                    UiRequest::CloseVideo { owner } => {
                        if owner.is_none() || window.as_ref().map(|(o, _)| *o) == owner {
                            close(&mut window);
                        }
                    }
                    UiRequest::ShowHelp { title, text, can_fix, copy, recheck } => {
                        let tx = cmd_tx.clone();
                        let tx2 = cmd_tx.clone();
                        let recheck: Option<Box<dyn Fn()>> = recheck.then(|| {
                            Box::new(move || {
                                let _ = tx2.send(Command::Recheck);
                            }) as Box<dyn Fn()>
                        });
                        help_window::show(&app, &title, &text, can_fix, copy, move || {
                            let _ = tx.send(Command::FixFirewall);
                        }, recheck);
                    }
                    UiRequest::ShowAbout => {
                        // Over the Airway window when it's open, else on its own.
                        let parent = app_window.as_ref().map(|w| w.window().clone()).filter(|w| w.is_visible());
                        help_window::about(parent.as_ref().map(|w| w.upcast_ref::<gtk::Widget>()));
                    }
                    UiRequest::AskPin { node, label, password } => {
                        let tx = cmd_tx.clone();
                        help_window::pin(&app, &label, password, move |pin| {
                            let _ = tx.send(Command::SubmitPin { node: node.clone(), pin });
                        });
                    }
                    UiRequest::AskPassword { node, label, wrong, pin } => {
                        let tx = cmd_tx.clone();
                        help_window::password(&app, &label, wrong, pin, move |password| {
                            let _ = tx.send(Command::SetAirPlayPassword { node: node.clone(), password });
                        });
                    }
                    UiRequest::ReceiverPin(current) => {
                        let tx = cmd_tx.clone();
                        help_window::receiver_pin(&app, current.as_deref(), move |pin| {
                            let _ = tx.send(Command::SetReceiverPin(pin));
                        });
                    }
                    UiRequest::RenameReceiver(current) => {
                        let tx = cmd_tx.clone();
                        help_window::rename(&app, &current, move |name| {
                            let _ = tx.send(Command::SetReceiverName(name));
                        });
                    }
                    UiRequest::AskAllow { name, detail, reply } => {
                        let reply = std::cell::RefCell::new(Some(reply));
                        help_window::allow_device(&app, &name, &detail, move |d| {
                            use receiver::access::Decision;
                            if let Some(r) = reply.borrow_mut().take() {
                                let _ = r.send(match d {
                                    Some(true) => Decision::AlwaysAllow,
                                    Some(false) => Decision::AllowOnce,
                                    None => Decision::Deny,
                                });
                            }
                        });
                    }
                    UiRequest::ShowWindow(page) => {
                        let w = app_window.get_or_insert_with(|| airway::app_window::AppWindow::new(&app, cmd_tx.clone()));
                        if let Some(v) = &last_view {
                            w.update(v);
                        }
                        if let Some(p) = page {
                            w.show_page(p);
                        }
                        w.present();
                    }
                    UiRequest::View(v) => {
                        if let Some(w) = &app_window {
                            w.update(&v);
                        }
                        last_view = Some(*v);
                    }
                    UiRequest::Quit => break,
                }
            }
            close(&mut window);
            app.quit();
        });
    });

    let _ = app.run_with_args(&[] as &[&str]);
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    Ok(())
}

/// Removes every screen-mirroring null sink (ours, current or left over).
async fn unload_mirror_sinks() {
    let mods = audio_out::pactl(&["list", "short", "modules"]).await.unwrap_or_default();
    for l in mods.lines().filter(|l| l.contains(&format!("sink_name={}", capture::MIRROR_SINK))) {
        if let Some(id) = l.split_whitespace().next() {
            let _ = audio_out::pactl(&["unload-module", id]).await;
        }
    }
}
