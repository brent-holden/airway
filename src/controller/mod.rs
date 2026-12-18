//! The controller: owns Airway's state and runs everything on the tokio
//! side (the GTK side shows windows). Split by area into child modules.

use airway::cast::{CastEvent, CastManager, discovery, stream::CAST_SINK};
use airway::airplay_video::{self, Pairings, capture, hap, session};
use airway::raop_password::{PasswordSink, Passwords};
use airway::{audio_out, config, desktop, diagnose, raop_password, raop_probe, receiver, tray};
use anyhow::Result;
use config::Config;
use ksni::TrayMethods;
use receiver::{Receiver, ReceiverEvent, ReceiverSettings, UiRequest};
use tokio::sync::mpsc;
use tray::{Command, Tray, View};
use crate::autostart::*;
use mirror::unload_mirror_sinks;

mod appletv;
mod audio;
mod issues;
mod mirror;
mod reconnect;

pub(crate) struct Controller {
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
    /// Destinations that dropped out by themselves, being reconnected.
    dropped: std::collections::HashMap<String, reconnect::Dropped>,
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
    ui_view: std::sync::Mutex<Option<View>>,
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

    async fn push_view(&self) {
        if let Some(t) = &self.tray {
            let v = self.view.clone();
            t.update(move |tray| tray.view = v).await;
        }
        // The window, when something changed.
        let changed = {
            let mut last = self.ui_view.lock().unwrap();
            let c = last.as_ref() != Some(&self.view);
            if c {
                *last = Some(self.view.clone());
            }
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
                // The user decides now: no reconnecting behind their back.
                self.forget_dropped(Some(&node));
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
                    if let Some(dev) = dev
                        && let Some(ip) = dev.ip {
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
            Command::StopSharing => {
                self.forget_dropped(None);
                self.set_targets(vec![]).await
            }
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
                if let Some((n, conn, ps, then, by_password)) = self.pending_pair.take()
                    && n == node {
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
                if let Some(name) = config::clean_receiver_name(&name)
                    && name != self.cfg.receiver_name {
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
            Command::SetMirrorQuality(q) => {
                self.cfg.mirror_quality = q;
                self.view.mirror_quality = q;
                self.cfg.save();
                log::info!("mirroring quality: {q:?} (from the next time mirroring starts)");
            }
            Command::ToggleDetailedLogging => {
                self.cfg.detailed_logging = !self.cfg.detailed_logging;
                self.view.detailed_logging = self.cfg.detailed_logging;
                self.cfg.save();
                airway::logging::set_detailed(self.cfg.detailed_logging);
            }
            Command::OpenLog => {
                let _ = self.ui.send(UiRequest::OpenLog).await;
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
                if new_session
                    && let Some(n) = &self.notifier {
                    self.client_note = n.notify(&what, "on this computer", &[("disconnect", "Disconnect")], self.client_note).await;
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

pub(crate) async fn controller(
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
            detailed_logging: cfg.detailed_logging,
            mirror_quality: cfg.mirror_quality,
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
        dropped: Default::default(),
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
            if let Ok(d) = discovery::discover().await
                && casts_tx.send(d).is_err() {
                return;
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

    // In a Flatpak every app has its own PID namespace (Airway is usually
    // PID 2), so ksni's well-known name `StatusNotifierItem-<pid>-<n>`
    // collides with other sandboxed tray apps and one icon goes missing.
    // Register under our unique bus name (`:1.NNN`) instead, which can't.
    let tray = Tray { view: c.view.clone(), cmd: cmd_tx.clone() };
    match tray.disable_dbus_name(airway::net::in_flatpak()).spawn().await {
        Ok(h) => c.tray = Some(h),
        Err(e) => {
            log::info!("no tray host ({e}): Airway is reached from the app grid. On GNOME, the \"AppIndicator and KStatusNotifierItem Support\" extension adds the tray icon.");
            // No icon and no window: say Airway is there.
            if !window_opened
                && let Some(n) = &c.notifier {
                n.notify("Airway is running in the background", "Open it from the app grid.", &[], 0).await;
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
                    c.note_dropped(std::slice::from_ref(&node));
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
                if ticks.is_multiple_of(30) {
                    c.probe_airplay().await; // every 5 min (also refreshes issues)
                }
                // Look for AirPlay devices again every 30 s (Chromecasts are
                // re-discovered every 20 s in the background). PipeWire's own
                // discovery asks once and then backs off for up to an hour, so
                // devices it missed (e.g. while the firewall blocked mDNS)
                // would otherwise stay missing. Restarting its module is only
                // done while there are no AirPlay devices at all, and less
                // often after the first ten minutes.
                if ticks.is_multiple_of(3) {
                    let none = c.view.devices.is_empty();
                    let restart = none && (c.rediscovered < 20 || ticks.is_multiple_of(60));
                    if restart {
                        c.rediscovered += 1;
                    }
                    audio_out::rediscover(restart).await;
                    c.refresh_devices().await;
                }
                if !ticks.is_multiple_of(30) && (ticks.is_multiple_of(6) || ticks == 3) {
                    c.refresh_issues().await; // every minute
                }
                // A receiver we were sending to vanished from the network, or
                // an Apple TV's session died (it went to sleep): reconnect.
                let devices = c.view.devices.clone();
                let mut lost: Vec<String> = c.view.targets.iter().filter(|t| !t.starts_with("cast:") && !devices.iter().any(|d| &d.node == *t)).cloned().collect();
                lost.extend(c.ap2.iter().filter(|(n, s)| !s.alive() && c.view.targets.contains(n)).map(|(n, _)| n.clone()));
                if !lost.is_empty() {
                    let t: Vec<String> = c.view.targets.iter().filter(|t| !lost.contains(t)).cloned().collect();
                    c.set_targets(t).await;
                    c.note_dropped(&lost);
                }
                c.reconnect_due().await;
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
