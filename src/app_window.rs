//! The Airway window, built from libadwaita (GNOME's own widgets): a
//! *Devices* page (speakers, mirroring, the receiver) and a *Settings* page,
//! with problems in a banner across the top. Opened from the app grid, the
//! tray icon, or by launching Airway again; closing it hides it.

use crate::tray::{Command, Light, View};
use adw::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

pub struct AppWindow {
    window: adw::ApplicationWindow,
    stack: adw::ViewStack,
    banner: adw::Banner,
    devices: adw::PreferencesPage,
    settings: adw::PreferencesPage,
    cmd: UnboundedSender<Command>,
    /// Groups currently on each page (replaced when the page is rebuilt).
    device_groups: RefCell<Vec<adw::PreferencesGroup>>,
    settings_groups: RefCell<Vec<adw::PreferencesGroup>>,
    /// What the pages were last built from, so a page is only rebuilt when
    /// something on it changed (volumes just move the sliders).
    shown: RefCell<Option<View>>,
    /// The command the banner's button runs.
    banner_cmd: Rc<RefCell<Command>>,
    sliders: RefCell<HashMap<String, gtk::Scale>>,
    /// When the user last moved a slider: outside updates wait a moment so
    /// they don't fight the drag.
    dragged: Rc<Cell<Option<Instant>>>,
}

/// What a device row says under its name.
fn destination_subtitle(v: &View, key: &str, kind: &str) -> String {
    match v.destination_light(key) {
        Light::On => "Playing".into(),
        Light::Connecting => "Connecting…".into(),
        Light::Pin => "Click to pair: type the code the TV shows".into(),
        Light::Password => "Click to enter its password".into(),
        Light::Blocked => v.refused.get(key).map(|r| format!("Refused: {}", r.0)).unwrap_or_else(|| "Refused".into()),
        Light::Failed => "Didn't work. Click to try again".into(),
        Light::Off => kind.into(),
    }
}

fn tv_subtitle(v: &View, node: &str, model: &str) -> String {
    match v.tv_light(node) {
        Light::On => "Mirroring".into(),
        Light::Connecting => "Starting…".into(),
        Light::Pin => "Click to pair: type the code the TV shows".into(),
        Light::Password => "Click to enter its password".into(),
        Light::Failed => "Didn't work. Click to try again".into(),
        _ if model.starts_with("AppleTV3") || model.starts_with("AppleTV2") => "Computer running Airway".into(),
        _ => "Apple TV".into(),
    }
}

impl AppWindow {
    pub fn new(app: &gtk::Application, cmd: UnboundedSender<Command>) -> Rc<Self> {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Airway")
            .default_width(600)
            .default_height(720)
            .hide_on_close(true)
            .build();
        // Closing hides the window; the controller decides whether that
        // also quits ("Keep running in the background" off).
        let tx = cmd.clone();
        window.connect_close_request(move |_| {
            let _ = tx.send(Command::WindowClosed);
            glib::Propagation::Proceed
        });

        let stack = adw::ViewStack::new();
        let devices = adw::PreferencesPage::new();
        let settings = adw::PreferencesPage::new();
        stack.add_titled_with_icon(&devices, Some("devices"), "Devices", "audio-speakers-symbolic");
        stack.add_titled_with_icon(&settings, Some("settings"), "Settings", "emblem-system-symbolic");

        let header = adw::HeaderBar::new();
        let switcher = adw::ViewSwitcher::builder().stack(&stack).policy(adw::ViewSwitcherPolicy::Wide).build();
        header.set_title_widget(Some(&switcher));
        let menu = gtk::gio::Menu::new();
        menu.append(Some("About Airway"), Some("win.about"));
        menu.append(Some("Quit"), Some("win.quit"));
        header.pack_end(&gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&menu).tooltip_text("Main Menu").build());
        for (name, c) in [("about", Command::About), ("quit", Command::Quit)] {
            let a = gtk::gio::SimpleAction::new(name, None);
            let tx = cmd.clone();
            a.connect_activate(move |_, _| {
                let _ = tx.send(c.clone());
            });
            window.add_action(&a);
        }

        let banner = adw::Banner::new("");
        let banner_cmd = Rc::new(RefCell::new(Command::ShowHelp));
        let (tx, bc) = (cmd.clone(), banner_cmd.clone());
        banner.connect_button_clicked(move |_| {
            let _ = tx.send(bc.borrow().clone());
        });

        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&banner);
        view.set_content(Some(&stack));
        window.set_content(Some(&view));

        Rc::new(Self {
            window,
            stack,
            banner,
            devices,
            settings,
            cmd,
            device_groups: Default::default(),
            settings_groups: Default::default(),
            shown: Default::default(),
            banner_cmd,
            sliders: Default::default(),
            dragged: Rc::new(Cell::new(None)),
        })
    }

    pub fn window(&self) -> &adw::ApplicationWindow {
        &self.window
    }

    /// Shows the "devices" or "settings" page.
    pub fn show_page(&self, name: &str) {
        self.stack.set_visible_child_name(name);
    }

    pub fn present(&self) {
        self.window.present();
    }

    /// Shows `v`, rebuilding only the parts that changed.
    pub fn update(&self, v: &View) {
        self.update_banner(v);
        let last = self.shown.replace(Some(v.clone()));
        if last.as_ref().is_none_or(|l| v.devices_page_differs(l)) {
            self.build_devices(v);
        } else if self.dragged.get().is_none_or(|t| t.elapsed() > Duration::from_millis(1500)) {
            for (k, s) in self.sliders.borrow().iter() {
                if let Some(vol) = v.volumes.get(k)
                    && (s.value() - vol).abs() > 0.009 {
                    s.set_value(*vol);
                }
            }
        }
        if last.as_ref().is_none_or(|l| v.settings_page_differs(l)) {
            self.build_settings(v);
        }
    }

    fn update_banner(&self, v: &View) {
        let Some(first) = v.issues.first() else {
            self.banner.set_revealed(false);
            return;
        };
        let more = v.issues.len() - 1;
        let title = if more == 0 { first.title.clone() } else { format!("{} (and {more} more)", first.title) };
        self.banner.set_title(&title);
        let firewall = v.issues.iter().any(|i| i.fix.is_firewall());
        let (label, c) = match (firewall, v.fixing_firewall) {
            (true, true) => ("Updating Firewall…", Command::ShowHelp),
            (true, false) => ("Fix Firewall…", Command::FixFirewall),
            (false, _) => ("Details…", Command::ShowHelp),
        };
        self.banner.set_button_label(Some(label));
        *self.banner_cmd.borrow_mut() = c;
        self.banner.set_revealed(true);
    }

    fn send_on_activate(&self, row: &adw::ActionRow, c: Command) {
        row.set_activatable(true);
        let tx = self.cmd.clone();
        row.connect_activated(move |_| {
            let _ = tx.send(c.clone());
        });
    }

    /// Like send_on_activate, but the row goes busy the moment it's clicked
    /// (before the controller's update arrives), so a second click can't
    /// undo the first.
    fn send_toggle(&self, row: &adw::ActionRow, c: Command) {
        row.set_activatable(true);
        let tx = self.cmd.clone();
        row.connect_activated(move |r| {
            r.set_sensitive(false);
            r.add_suffix(&adw::Spinner::new());
            let _ = tx.send(c.clone());
        });
    }

    fn button(&self, label: &str, c: Command) -> gtk::Button {
        let b = gtk::Button::builder().label(label).valign(gtk::Align::Center).build();
        let tx = self.cmd.clone();
        b.connect_clicked(move |_| {
            let _ = tx.send(c.clone());
        });
        b
    }

    fn switch_row(&self, title: &str, subtitle: Option<&str>, on: bool, c: Command) -> adw::SwitchRow {
        let row = adw::SwitchRow::builder().title(glib::markup_escape_text(title).as_str()).active(on).build();
        if let Some(s) = subtitle {
            row.set_subtitle(glib::markup_escape_text(s).as_str());
        }
        let tx = self.cmd.clone();
        row.connect_active_notify(move |_| {
            let _ = tx.send(c.clone());
        });
        row
    }

    fn replace_groups(page: &adw::PreferencesPage, store: &RefCell<Vec<adw::PreferencesGroup>>, groups: Vec<adw::PreferencesGroup>) {
        for g in store.borrow_mut().drain(..) {
            page.remove(&g);
        }
        for g in &groups {
            page.add(g);
        }
        *store.borrow_mut() = groups;
    }

    fn build_devices(&self, v: &View) {
        self.sliders.borrow_mut().clear();
        let mut groups = vec![];

        // Send audio to.
        let audio = adw::PreferencesGroup::builder()
            .title("Send Audio To")
            .description("Your desktop's sound, on one or more speakers")
            .build();
        let local = adw::ActionRow::builder().title("This Computer").build();
        local.add_prefix(&gtk::Image::from_icon_name("computer-symbolic"));
        if v.targets.is_empty() {
            local.add_suffix(&gtk::Image::from_icon_name("object-select-symbolic"));
        }
        self.send_toggle(&local, Command::StopSharing);
        audio.add(&local);
        let dests = v.destinations();
        if dests.is_empty() {
            audio.add(&adw::ActionRow::builder().title("No speakers found yet").subtitle("AirPlay speakers and Chromecasts on your network appear here").build());
        }
        for (name, icon, key) in dests {
            let kind = if key.starts_with("cast:") { "Chromecast" } else { "AirPlay" };
            let selected = v.targets.contains(&key);
            let busy = v.pending.contains(&key);
            let reconnecting = !selected && v.reconnecting.contains(&key);
            let subtitle = match (busy, selected) {
                (true, true) => "Stopping…".to_string(),
                (true, false) => "Connecting…".to_string(),
                _ if reconnecting => "Dropped out. Reconnecting…".to_string(),
                _ => destination_subtitle(v, &key, kind),
            };
            let row = adw::ActionRow::builder().title(glib::markup_escape_text(&name).as_str()).subtitle(glib::markup_escape_text(&subtitle).as_str()).build();
            row.add_prefix(&gtk::Image::from_icon_name(icon));
            // (An Apple TV playing through its video player shares the
            // Chromecast stream, so it has no volume of its own here.)
            if selected && !busy && !v.tv_player_audio.contains(&key) {
                row.add_suffix(&self.volume_slider(&key, v.volumes.get(&key).copied().unwrap_or(1.0)));
            }
            match v.destination_light(&key) {
                _ if busy || reconnecting => row.add_suffix(&adw::Spinner::new()),
                Light::Connecting => row.add_suffix(&adw::Spinner::new()),
                Light::On => row.add_suffix(&gtk::Image::from_icon_name("object-select-symbolic")),
                _ => {}
            }
            if busy {
                row.set_sensitive(false);
            } else {
                self.send_toggle(&row, Command::ToggleTarget(key));
            }
            audio.add(&row);
        }
        if let Some(err) = &v.audio_error {
            audio.add(&adw::ActionRow::builder().title(glib::markup_escape_text(err).as_str()).css_classes(["error"]).build());
        }
        groups.push(audio);

        // Mirror screen to.
        let tvs = v.tvs();
        if !tvs.is_empty() {
            let mirror = adw::PreferencesGroup::builder().title("Mirror Screen To").description("Your screen or a window, with sound").build();
            for d in tvs {
                let row = adw::ActionRow::builder().title(glib::markup_escape_text(&d.label).as_str()).subtitle(glib::markup_escape_text(&tv_subtitle(v, &d.node, &d.model)).as_str()).build();
                row.add_prefix(&gtk::Image::from_icon_name("video-display-symbolic"));
                let c = v.mirror_command(&d.node);
                let (label, style) = if matches!(c, Command::StopMirror(_)) { ("Stop", "destructive-action") } else { ("Mirror", "suggested-action") };
                let b = self.button(label, c.clone());
                b.add_css_class(style);
                row.add_suffix(&b);
                if v.tv_light(&d.node) == Light::Connecting {
                    row.add_suffix(&adw::Spinner::new());
                }
                self.send_on_activate(&row, c);
                mirror.add(&row);
            }
            if let Some(err) = &v.mirror_error {
                mirror.add(&adw::ActionRow::builder().title(glib::markup_escape_text(err).as_str()).css_classes(["error"]).build());
            }
            groups.push(mirror);
        }

        // Receiver.
        let recv = adw::PreferencesGroup::builder().title("Receiver").description("iPads, iPhones, Android apps and other computers can play here").build();
        let status = match (&v.receiver_error, &v.client, v.receiver_on) {
            (Some(e), _, _) => e.clone(),
            (None, Some(_), _) => format!("As \u{201c}{}\u{201d}", v.receiver_name),
            (None, None, true) => format!("Waiting as \u{201c}{}\u{201d}", v.receiver_name),
            (None, None, false) => "Off".into(),
        };
        let row = self.switch_row("Receive on This Computer", Some(&status), v.receiver_on, Command::ToggleReceiver);
        row.add_prefix(&gtk::Image::from_icon_name("network-receive-symbolic"));
        recv.add(&row);
        if v.client.is_some() {
            let r = adw::ActionRow::builder().title(glib::markup_escape_text(v.client.as_deref().unwrap_or("")).as_str()).build();
            let b = self.button("Disconnect", Command::DisconnectClient);
            b.add_css_class("destructive-action");
            r.add_suffix(&b);
            recv.add(&r);
        }
        groups.push(recv);

        Self::replace_groups(&self.devices, &self.device_groups, groups);
    }

    fn volume_slider(&self, key: &str, level: f64) -> gtk::Scale {
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        scale.set_value(level);
        scale.set_draw_value(false);
        scale.set_width_request(140);
        scale.set_valign(gtk::Align::Center);
        scale.set_tooltip_text(Some("Volume"));
        // Send at most every 150 ms while dragging, plus the final value.
        let tx = self.cmd.clone();
        let dragged = self.dragged.clone();
        let pending: Rc<Cell<bool>> = Default::default();
        let k = key.to_string();
        scale.connect_change_value(move |s, _, value| {
            dragged.set(Some(Instant::now()));
            let value = value.clamp(0.0, 1.0);
            if !pending.replace(true) {
                let (tx, key, pending, s) = (tx.clone(), k.clone(), pending.clone(), s.downgrade());
                glib::timeout_add_local_once(Duration::from_millis(150), move || {
                    pending.set(false);
                    let v = s.upgrade().map(|s| s.value()).unwrap_or(value);
                    let _ = tx.send(Command::SetVolume(key, v));
                });
            }
            glib::Propagation::Proceed
        });
        self.sliders.borrow_mut().insert(key.to_string(), scale.clone());
        scale
    }

    fn build_settings(&self, v: &View) {
        let mut groups = vec![];

        let recv = adw::PreferencesGroup::builder().title("Receiver").build();
        let name = adw::ActionRow::builder().title("Name").subtitle(glib::markup_escape_text(&v.receiver_name).as_str()).build();
        name.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        self.send_on_activate(&name, Command::RenameReceiver);
        recv.add(&name);
        let pin = adw::ActionRow::builder()
            .title("Receiver PIN")
            .subtitle(if v.receiver_pin_on { "On: iPads and iPhones enter it once" } else { "Off" })
            .build();
        pin.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        self.send_on_activate(&pin, Command::ReceiverPin);
        recv.add(&pin);
        recv.add(&self.switch_row("Ask Before New Devices Play Here", Some("A notification asks you the first time"), v.receiver_ask, Command::ToggleAsk));
        let forget = adw::ActionRow::builder().title("Allowed Devices").subtitle("Devices you chose Always Allow for").build();
        forget.add_suffix(&self.button("Forget All", Command::ForgetDevices));
        recv.add(&forget);
        groups.push(recv);

        let play = adw::PreferencesGroup::builder().title("Playback").description("Mirroring Quality takes effect the next time mirroring starts").build();
        play.add(&self.quality_row(v));
        play.add(&self.switch_row("Open Mirror Window Full Screen", None, v.fullscreen, Command::ToggleFullscreen));
        play.add(&self.switch_row("Remember Audio Destination", Some("Send audio to the same speakers next time"), v.restore_audio, Command::ToggleRestoreAudio));
        play.add(&self.switch_row(
            "Low-Latency AirPlay 2 to Speakers",
            Some("Experimental: much less delay; speakers that can't do it play the usual way"),
            v.airplay2_speakers,
            Command::ToggleAirPlay2,
        ));
        groups.push(play);

        // Apple TVs whose sound goes to a Bluetooth speaker drop AirPlay 2
        // audio; their video player (as when mirroring) plays it.
        let tvs: Vec<_> = v.tvs().into_iter().filter(|d| crate::airplay_video::is_video_device(d) && !v.unpaired_tvs.contains(&d.node)).collect();
        if !tvs.is_empty() {
            let g = adw::PreferencesGroup::builder()
                .title("Apple TV Audio")
                .description("Turn this on for an Apple TV whose sound goes to a Bluetooth speaker or headphones, if it stays silent when you send it audio. It plays through the TV's video player instead: a few seconds more delay, and not in sync with other speakers.")
                .build();
            for d in tvs {
                g.add(&self.switch_row(&d.label, Some("Play through the TV's video player"), v.tv_player_audio.contains(&d.node), Command::ToggleTvPlayerAudio(d.node.clone())));
            }
            groups.push(g);
        }

        let net = adw::PreferencesGroup::builder().title("Network").description("Where Airway receives and finds devices").build();
        net.add(&self.network_row(v));
        groups.push(net);

        let trouble = adw::PreferencesGroup::builder().title("Troubleshooting").build();
        let detailed = self.switch_row(
            "Detailed Logging",
            Some("Logs much more, and keeps a copy in a file to send when something goes wrong"),
            v.detailed_logging,
            Command::ToggleDetailedLogging,
        );
        trouble.add(&detailed);
        let open = adw::ActionRow::builder()
            .title("Log File")
            .subtitle(glib::markup_escape_text(&crate::logging::log_path().display().to_string()).as_str())
            .build();
        let b = self.button("Open", Command::OpenLog);
        b.set_sensitive(v.detailed_logging || crate::logging::log_path().exists());
        open.add_suffix(&b);
        trouble.add(&open);

        // Always available, not only when a problem bar shows: also for
        // setting the firewall up ahead of time or after moving networks.
        let fw_cmd = crate::diagnose::fix_command();
        let fw = adw::ActionRow::builder()
            .title("Fix Firewall Configuration")
            .subtitle(glib::markup_escape_text(if crate::diagnose::can_autofix() {
                "Airway's ports, allowed from your local network only. Fix Now asks for your password; copy the command to run it yourself"
            } else {
                "Airway's ports, allowed from your local network only. Airway can't change the firewall from inside its sandbox: copy the command and run it in a terminal"
            }).as_str())
            .build();
        let copy = gtk::Button::builder()
            .icon_name("edit-copy")
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .tooltip_text("Copy the command to fix the firewall")
            .build();
        let copy_w = copy.downgrade();
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&fw_cmd);
            b.set_icon_name("object-select");
            b.set_tooltip_text(Some("Copied"));
            let w = copy_w.clone();
            glib::timeout_add_local_once(Duration::from_millis(1500), move || {
                if let Some(b) = w.upgrade() {
                    b.set_icon_name("edit-copy");
                    b.set_tooltip_text(Some("Copy the command to fix the firewall"));
                }
            });
        });
        fw.add_suffix(&copy);
        if crate::diagnose::can_autofix() {
            let now = self.button("Fix Now", Command::FixFirewall);
            now.add_css_class("suggested-action");
            fw.add_suffix(&now);
        }
        trouble.add(&fw);

        let start = adw::PreferencesGroup::builder().title("Startup").build();
        start.add(&self.switch_row("Start Airway at Login", None, v.autostart, Command::ToggleAutostart));
        start.add(&self.switch_row("Start in the Tray", Some("Don't open this window when Airway starts"), v.start_in_tray, Command::ToggleStartInTray));
        start.add(&self.switch_row(
            "Keep Running When Closed",
            Some("Closing this window leaves Airway playing and receiving"),
            v.keep_running,
            Command::ToggleKeepRunning,
        ));
        groups.push(start);
        groups.push(trouble);

        Self::replace_groups(&self.settings, &self.settings_groups, groups);
    }

    /// Screen-mirroring picture quality (used from the next mirroring).
    fn quality_row(&self, v: &View) -> adw::ComboRow {
        use crate::airplay_video::capture::Quality;
        let labels: Vec<&str> = Quality::ALL.iter().map(|q| q.label()).collect();
        // The choice shows under the title, where it has room (beside it,
        // the longer labels were cut off).
        let row = adw::ComboRow::builder()
            .title("Mirroring Quality")
            .use_subtitle(true)
            .tooltip_text("For mirroring to TVs; takes effect the next time mirroring starts")
            .model(&gtk::StringList::new(&labels))
            .build();
        row.set_selected(Quality::ALL.iter().position(|q| *q == v.mirror_quality).unwrap_or(1) as u32);
        let tx = self.cmd.clone();
        row.connect_selected_notify(move |r| {
            if let Some(q) = Quality::ALL.get(r.selected() as usize) {
                let _ = tx.send(Command::SetMirrorQuality(*q));
            }
        });
        row
    }

    /// Which interface the receiver listens and advertises on and devices
    /// are found on.
    fn network_row(&self, v: &View) -> adw::ComboRow {
        let mut names: Vec<Option<String>> = vec![None];
        let mut labels = vec!["Automatic (all networks)".to_string()];
        for i in &v.interfaces {
            names.push(Some(i.name.clone()));
            labels.push(i.describe());
        }
        // A chosen interface that's gone (unplugged) stays listed.
        if let Some(n) = &v.network
            && !names.iter().any(|x| x.as_deref() == Some(n.as_str())) {
            names.push(Some(n.clone()));
            labels.push(format!("{n} (not connected)"));
        }
        let list = gtk::StringList::new(&labels.iter().map(String::as_str).collect::<Vec<_>>());
        let row = adw::ComboRow::builder()
            .title("Network")
            .use_subtitle(true)
            .tooltip_text("Where Airway receives and finds devices")
            .model(&list)
            .build();
        row.set_selected(names.iter().position(|n| *n == v.network).unwrap_or(0) as u32);
        let tx = self.cmd.clone();
        row.connect_selected_notify(move |r| {
            if let Some(n) = names.get(r.selected() as usize) {
                let _ = tx.send(Command::SetNetwork(n.clone()));
            }
        });
        row
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_out::AirPlaySink;

    fn v() -> View {
        View {
            devices: vec![
                AirPlaySink { node: "k".into(), label: "Kitchen".into(), ip: None, port: 7000, model: "LG".into(), args: None },
                AirPlaySink { node: "tv".into(), label: "Den".into(), ip: None, port: 7000, model: "AppleTV14,1".into(), args: None },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn device_subtitles_say_what_is_happening() {
        let mut v = v();
        assert_eq!(destination_subtitle(&v, "k", "AirPlay"), "AirPlay");
        v.targets.push("k".into());
        assert_eq!(destination_subtitle(&v, "k", "AirPlay"), "Playing");
        v.targets.clear();
        v.refused.insert("k".into(), ("blocked by its settings".into(), String::new()));
        assert_eq!(destination_subtitle(&v, "k", "AirPlay"), "Refused: blocked by its settings");
        v.refused.clear();
        v.failed.insert("k".into());
        assert!(destination_subtitle(&v, "k", "AirPlay").contains("try again"));
    }

    #[test]
    fn tv_subtitles() {
        let mut v = v();
        assert_eq!(tv_subtitle(&v, "tv", "AppleTV14,1"), "Apple TV");
        assert_eq!(tv_subtitle(&v, "x", "AppleTV3,2"), "Computer running Airway");
        v.mirroring.push(("tv".into(), false));
        assert_eq!(tv_subtitle(&v, "tv", "AppleTV14,1"), "Starting…");
        v.mirroring[0].1 = true;
        assert_eq!(tv_subtitle(&v, "tv", "AppleTV14,1"), "Mirroring");
    }
}
