//! The Airway window: everything in the tray menu, for desktops without a
//! tray (stock GNOME without the AppIndicator extension) and as a roomier
//! place for settings and per-speaker volume. Opened from the app grid, the
//! tray menu, or by launching Airway again; closing it just hides it.

use crate::tray::{Command, Light, View};
use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

pub struct AppWindow {
    window: gtk::ApplicationWindow,
    content: gtk::Box,
    cmd: UnboundedSender<Command>,
    /// What the window was last built from (minus volumes), so it's only
    /// rebuilt when something visible changed.
    shape: RefCell<String>,
    /// Volume sliders by destination key, updated in place.
    sliders: RefCell<HashMap<String, gtk::Scale>>,
    /// When the user last moved a slider: outside updates wait a moment so
    /// they don't fight the drag.
    dragged: Rc<Cell<Option<Instant>>>,
}

fn section_title(text: &str) -> gtk::Label {
    let l = gtk::Label::builder().label(text).xalign(0.0).margin_top(12).build();
    l.add_css_class("heading");
    l
}

fn list() -> gtk::ListBox {
    let l = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
    l.add_css_class("boxed-list");
    l.add_css_class("frame");
    l
}

fn dim(text: &str) -> gtk::Label {
    let l = gtk::Label::builder().label(text).xalign(0.0).wrap(true).build();
    l.add_css_class("dim-label");
    l
}

/// A row with a status light, an icon, a name, and whatever goes on the right.
fn row(light: Light, icon: &str, name: &str, end: Option<&gtk::Widget>) -> gtk::Box {
    let b = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(10).margin_top(8).margin_bottom(8).margin_start(10).margin_end(10).build();
    b.append(&gtk::Label::new(Some(light.glyph())));
    let img = gtk::Image::from_icon_name(icon);
    b.append(&img);
    b.append(&gtk::Label::builder().label(name).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build());
    if let Some(e) = end {
        b.append(e);
    }
    b
}

impl AppWindow {
    pub fn new(app: &gtk::Application, cmd: UnboundedSender<Command>) -> Rc<Self> {
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Airway")
            .default_width(460)
            .default_height(640)
            .hide_on_close(true)
            .build();
        // Closing hides the window; the controller decides whether that
        // also quits ("Keep running in the background" off).
        let tx = cmd.clone();
        window.connect_close_request(move |_| {
            let _ = tx.send(Command::WindowClosed);
            glib::Propagation::Proceed
        });
        let header = gtk::HeaderBar::new();
        let menu = gtk::gio::Menu::new();
        menu.append(Some("Refresh devices"), Some("win.refresh"));
        menu.append(Some("About Airway"), Some("win.about"));
        menu.append(Some("Quit"), Some("win.quit"));
        let menu_button = gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&menu).build();
        header.pack_end(&menu_button);
        window.set_titlebar(Some(&header));
        for (name, c) in [("refresh", Command::Refresh), ("about", Command::About), ("quit", Command::Quit)] {
            let a = gtk::gio::SimpleAction::new(name, None);
            let tx = cmd.clone();
            a.connect_activate(move |_, _| {
                let _ = tx.send(c.clone());
            });
            window.add_action(&a);
        }

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .margin_top(12)
            .margin_bottom(24)
            .margin_start(18)
            .margin_end(18)
            .build();
        let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(&content).build();
        window.set_child(Some(&scroll));
        Rc::new(Self {
            window,
            content,
            cmd,
            shape: RefCell::new(String::new()),
            sliders: Default::default(),
            dragged: Rc::new(Cell::new(None)),
        })
    }

    pub fn window(&self) -> &gtk::ApplicationWindow {
        &self.window
    }

    pub fn present(&self) {
        self.window.present();
    }

    /// Shows `v`: rebuilt if anything but volumes changed, else the sliders
    /// move.
    pub fn update(&self, v: &View) {
        let mut no_vol = v.clone();
        no_vol.volumes.clear();
        let shape = format!("{no_vol:?}");
        if *self.shape.borrow() != shape {
            *self.shape.borrow_mut() = shape;
            self.rebuild(v);
        } else if self.dragged.get().is_none_or(|t| t.elapsed() > Duration::from_millis(1500)) {
            for (k, s) in self.sliders.borrow().iter() {
                if let Some(vol) = v.volumes.get(k) {
                    if (s.value() - vol).abs() > 0.009 {
                        s.set_value(*vol);
                    }
                }
            }
        }
    }

    fn button(&self, label: &str, c: Command) -> gtk::Button {
        let b = gtk::Button::with_label(label);
        let tx = self.cmd.clone();
        b.connect_clicked(move |_| {
            let _ = tx.send(c.clone());
        });
        b
    }

    fn switch_row(&self, list: &gtk::ListBox, label: &str, on: bool, c: Command) {
        let sw = gtk::Switch::builder().active(on).valign(gtk::Align::Center).build();
        let tx = self.cmd.clone();
        sw.connect_state_set(move |_, _| {
            let _ = tx.send(c.clone());
            glib::Propagation::Proceed
        });
        let b = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(10).margin_top(8).margin_bottom(8).margin_start(10).margin_end(10).build();
        b.append(&gtk::Label::builder().label(label).xalign(0.0).hexpand(true).wrap(true).build());
        b.append(&sw);
        list.append(&b);
    }

    fn rebuild(&self, v: &View) {
        while let Some(c) = self.content.first_child() {
            self.content.remove(&c);
        }
        self.sliders.borrow_mut().clear();

        // Problems, with the fix.
        if !v.issues.is_empty() {
            let frame = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
            frame.add_css_class("card");
            for i in &v.issues {
                let mark = if i.fix == crate::diagnose::Fix::Firewall { "\u{1f6d1}" } else { "\u{26a0}\u{fe0f}" };
                frame.append(&gtk::Label::builder().label(format!("{mark} {}", i.title)).xalign(0.0).wrap(true).margin_start(10).margin_end(10).margin_top(6).build());
            }
            let buttons = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(8).margin_start(10).margin_end(10).margin_bottom(8).build();
            if v.issues.iter().any(|i| i.fix.is_firewall()) {
                let fix = self.button(if v.fixing_firewall { "Updating firewall…" } else { "Fix firewall…" }, Command::FixFirewall);
                fix.set_sensitive(!v.fixing_firewall);
                fix.add_css_class("suggested-action");
                buttons.append(&fix);
            }
            buttons.append(&self.button("Details…", Command::ShowHelp));
            frame.append(&buttons);
            self.content.append(&frame);
        }

        // Send audio to.
        self.content.append(&section_title("Send audio to"));
        let audio = list();
        let local = if v.targets.is_empty() { Light::On } else { Light::Off };
        audio.append(&self.destination_row("This computer", "computer-symbolic", local, Command::StopSharing, None));
        let dests = v.destinations();
        if dests.is_empty() {
            audio.append(&dim("No AirPlay or Chromecast speakers found yet").tap(|l| {
                l.set_margin_top(8);
                l.set_margin_bottom(8);
                l.set_margin_start(10);
            }));
        }
        for (name, icon, key) in dests {
            let light = v.destination_light(&key);
            let vol = v.targets.contains(&key).then(|| (key.clone(), v.volumes.get(&key).copied().unwrap_or(1.0)));
            audio.append(&self.destination_row(&name, icon, light, Command::ToggleTarget(key), vol));
        }
        self.content.append(&audio);
        if let Some(err) = &v.audio_error {
            self.content.append(&dim(&format!("\u{26a0}\u{fe0f} {err}")));
        }

        // Mirror screen to.
        let tvs = v.tvs();
        if !tvs.is_empty() {
            self.content.append(&section_title("Mirror screen to"));
            let mirror = list();
            for d in tvs {
                let light = v.tv_light(&d.node);
                let r = row(light, "video-display-symbolic", &d.label, None);
                let click = gtk::GestureClick::new();
                let tx = self.cmd.clone();
                let c = v.mirror_command(&d.node);
                click.connect_released(move |_, _, _, _| {
                    let _ = tx.send(c.clone());
                });
                r.add_controller(click);
                mirror.append(&r);
            }
            self.content.append(&mirror);
            if let Some(err) = &v.mirror_error {
                self.content.append(&dim(&format!("\u{26a0}\u{fe0f} {err}")));
            }
        }

        // Receiver.
        self.content.append(&section_title("Receiver"));
        let recv = list();
        self.switch_row(&recv, &format!("Receive as \u{201c}{}\u{201d}", v.receiver_name), v.receiver_on, Command::ToggleReceiver);
        let status = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(10).margin_top(8).margin_bottom(8).margin_start(10).margin_end(10).build();
        status.append(&dim(&v.receiver_status()).tap(|l| l.set_hexpand(true)));
        if v.client.is_some() {
            status.append(&self.button("Disconnect", Command::DisconnectClient));
        }
        recv.append(&status);
        self.content.append(&recv);

        // Settings.
        self.content.append(&section_title("Settings"));
        let settings = list();
        self.switch_row(&settings, "Ask before new devices play here", v.receiver_ask, Command::ToggleAsk);
        self.switch_row(&settings, "Open mirror window full screen", v.fullscreen, Command::ToggleFullscreen);
        self.switch_row(&settings, "Remember audio destination", v.restore_audio, Command::ToggleRestoreAudio);
        self.switch_row(&settings, "Low-latency AirPlay 2 to speakers (experimental)", v.airplay2_speakers, Command::ToggleAirPlay2);
        self.switch_row(&settings, "Start in the tray (don't open this window)", v.start_in_tray, Command::ToggleStartInTray);
        self.switch_row(&settings, "Keep running in the background when the window is closed", v.keep_running, Command::ToggleKeepRunning);
        self.switch_row(&settings, "Start Airway at login", v.autostart, Command::ToggleAutostart);
        settings.append(&self.network_row(v));
        self.content.append(&settings);
        let buttons = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).column_spacing(8).row_spacing(8).margin_top(4).build();
        buttons.append(&self.button("Rename receiver…", Command::RenameReceiver));
        buttons.append(&self.button(if v.receiver_pin_on { "Receiver PIN: on…" } else { "Receiver PIN: off…" }, Command::ReceiverPin));
        buttons.append(&self.button("Forget allowed devices", Command::ForgetDevices));
        self.content.append(&buttons);
    }

    /// Settings → Network: which interface the receiver listens and
    /// advertises on and devices are found on.
    fn network_row(&self, v: &View) -> gtk::Box {
        let mut names: Vec<Option<String>> = vec![None];
        let mut labels = vec!["Automatic (all networks)".to_string()];
        for i in &v.interfaces {
            names.push(Some(i.name.clone()));
            labels.push(i.describe());
        }
        // A chosen interface that's gone (unplugged) stays listed.
        if let Some(n) = &v.network {
            if !names.iter().any(|x| x.as_deref() == Some(n.as_str())) {
                names.push(Some(n.clone()));
                labels.push(format!("{n} (not connected)"));
            }
        }
        let list = gtk::StringList::new(&labels.iter().map(String::as_str).collect::<Vec<_>>());
        let dd = gtk::DropDown::builder().model(&list).valign(gtk::Align::Center).build();
        let sel = names.iter().position(|n| *n == v.network).unwrap_or(0);
        dd.set_selected(sel as u32);
        let tx = self.cmd.clone();
        dd.connect_selected_notify(move |d| {
            if let Some(n) = names.get(d.selected() as usize) {
                let _ = tx.send(Command::SetNetwork(n.clone()));
            }
        });
        let b = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).margin_top(8).margin_bottom(8).margin_start(10).margin_end(10).build();
        b.append(&gtk::Label::builder().label("Network for receiving and finding devices").xalign(0.0).build());
        b.append(&dd);
        b
    }

    /// An audio destination: click to toggle; a volume slider under it
    /// while audio goes there.
    fn destination_row(&self, name: &str, icon: &str, light: Light, c: Command, vol: Option<(String, f64)>) -> gtk::Box {
        let col = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
        let r = row(light, icon, name, None);
        let click = gtk::GestureClick::new();
        let tx = self.cmd.clone();
        click.connect_released(move |_, _, _, _| {
            let _ = tx.send(c.clone());
        });
        r.add_controller(click);
        col.append(&r);
        if let Some((key, level)) = vol {
            let slider_key = key.clone();
            let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
            scale.set_value(level);
            scale.set_draw_value(false);
            scale.set_margin_start(44);
            scale.set_margin_end(10);
            scale.set_margin_bottom(6);
            scale.set_tooltip_text(Some("Volume"));
            // Send at most every 150 ms while dragging, plus the final value.
            let tx = self.cmd.clone();
            let dragged = self.dragged.clone();
            let pending: Rc<Cell<bool>> = Default::default();
            scale.connect_change_value(move |s, _, value| {
                dragged.set(Some(Instant::now()));
                let value = value.clamp(0.0, 1.0);
                if !pending.replace(true) {
                    let (tx, key, pending, s) = (tx.clone(), key.clone(), pending.clone(), s.downgrade());
                    glib::timeout_add_local_once(Duration::from_millis(150), move || {
                        pending.set(false);
                        let v = s.upgrade().map(|s| s.value()).unwrap_or(value);
                        let _ = tx.send(Command::SetVolume(key, v));
                    });
                }
                glib::Propagation::Proceed
            });
            self.sliders.borrow_mut().insert(slider_key, scale.clone());
            col.append(&scale);
        }
        col
    }
}

/// `let x = make().tap(|x| tweak(x));`
trait Tap: Sized {
    fn tap(self, f: impl FnOnce(&Self)) -> Self {
        f(&self);
        self
    }
}
impl<T> Tap for T {}
