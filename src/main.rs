use airway::cast::{CastEvent, CastManager, discovery, stream::CAST_SINK};
use airway::{audio_out, config, icons, receiver, tray, video};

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

const APP_ID: &str = "io.github.airway.Airway";

fn autostart_path() -> PathBuf {
    dirs::config_dir().unwrap_or_default().join("autostart").join(format!("{APP_ID}.desktop"))
}

fn set_autostart(on: bool) -> Result<()> {
    let p = autostart_path();
    if on {
        let exe = std::env::current_exe()?;
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(
            &p,
            format!(
                "[Desktop Entry]\nType=Application\nName=Airway\nComment=AirPlay sender and receiver\n\
                 Exec={}\nIcon={APP_ID}\nX-GNOME-Autostart-enabled=true\n",
                exe.display()
            ),
        )?;
    } else if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

struct Controller {
    cfg: Config,
    view: View,
    receiver: Option<Receiver>,
    events_tx: mpsc::UnboundedSender<ReceiverEvent>,
    ui: async_channel::Sender<UiRequest>,
    tray: Option<ksni::Handle<Tray>>,
    cast: CastManager,
}

impl Controller {
    async fn start_receiver(&mut self) {
        self.view.receiver_error = None;
        match Receiver::start(ReceiverSettings::from(&self.cfg), self.events_tx.clone(), self.ui.clone()).await {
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
        let _ = self.ui.try_send(UiRequest::CloseVideo);
    }

    async fn refresh_devices(&mut self) {
        match audio_out::list(&self.cfg.receiver_name).await {
            Ok(d) => self.view.devices = d,
            Err(e) => log::warn!("listing AirPlay speakers: {e:#}"),
        }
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
        let mut sinks = std::mem::take(&mut airplay);
        self.view.audio_error = None;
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
        match audio_out::apply(&sinks, self.cfg.local_sink.as_deref()).await {
            Ok(()) => self.view.targets = applied,
            Err(e) => {
                log::error!("audio routing: {e:#}");
                self.view.audio_error = Some(format!("{e:#}"));
            }
        }
        // Start/stop Cast sessions after routing so the stream is never
        // torn down while audio is still pointed at it.
        let cast_now: Vec<_> =
            casts.into_iter().filter(|c| self.view.targets.contains(&tray::cast_key(&c.id))).collect();
        if let Err(e) = self.cast.sync(&cast_now).await {
            log::error!("chromecast: {e:#}");
            self.view.audio_error = Some(format!("Chromecast: {e:#}"));
        }
        self.cfg.audio_targets = self.view.targets.clone();
        self.cfg.save();
    }

    async fn cast_event(&mut self, e: CastEvent) {
        match e {
            CastEvent::Playing { .. } => {}
            CastEvent::Ended { id, name, reason } => {
                self.cast.ended(&id);
                let key = tray::cast_key(&id);
                if self.view.targets.contains(&key) {
                    let t: Vec<String> = self.view.targets.iter().filter(|k| **k != key).cloned().collect();
                    self.set_targets(t).await;
                }
                if let Some(r) = reason {
                    self.view.audio_error = Some(format!("{name}: {r}"));
                }
            }
        }
    }

    async fn push_view(&self) {
        if let Some(t) = &self.tray {
            let v = self.view.clone();
            t.update(move |tray| tray.view = v).await;
        }
    }

    /// Returns false to quit.
    async fn command(&mut self, c: Command) -> bool {
        match c {
            Command::ToggleTarget(node) => {
                let mut t = self.view.targets.clone();
                if let Some(i) = t.iter().position(|n| *n == node) {
                    t.remove(i);
                } else {
                    t.push(node);
                }
                self.set_targets(t).await;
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
            Command::ToggleRestoreAudio => {
                self.cfg.restore_audio = !self.cfg.restore_audio;
                self.view.restore_audio = self.cfg.restore_audio;
                self.cfg.save();
            }
            Command::ToggleGrouping => {
                self.cfg.group_destinations = !self.cfg.group_destinations;
                self.view.group_destinations = self.cfg.group_destinations;
                self.cfg.save();
            }
            Command::ToggleAutostart => {
                let on = !autostart_path().exists();
                if let Err(e) = set_autostart(on) {
                    log::error!("autostart: {e:#}");
                }
                self.view.autostart = autostart_path().exists();
            }
            Command::Refresh => {
                let _ = audio_out::ensure_discovery().await;
                self.refresh_devices().await;
                if let Ok(c) = discovery::discover().await {
                    self.view.casts = c;
                }
            }
            Command::EditConfig => {
                let _ = tokio::process::Command::new("xdg-open")
                    .arg(config::config_dir().join("config.json"))
                    .spawn();
            }
            Command::Quit => return false,
        }
        true
    }

    fn event(&mut self, e: ReceiverEvent) {
        match e {
            ReceiverEvent::ClientConnected { name } => self.view.client = Some(name),
            ReceiverEvent::ClientDisconnected => self.view.client = None,
            ReceiverEvent::Error(msg) => self.view.receiver_error = Some(msg),
        }
    }
}

async fn controller(
    cmd_tx: mpsc::UnboundedSender<Command>,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    ui: async_channel::Sender<UiRequest>,
) {
    let cfg = Config::load();
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (cast_tx, mut cast_rx) = mpsc::unbounded_channel();
    let mut c = Controller {
        view: View {
            receiver_name: cfg.receiver_name.clone(),
            fullscreen: cfg.fullscreen,
            restore_audio: cfg.restore_audio,
            group_destinations: cfg.group_destinations,
            autostart: autostart_path().exists(),
            ..Default::default()
        },
        cfg,
        receiver: None,
        events_tx,
        ui: ui.clone(),
        tray: None,
        cast: CastManager::new(cast_tx),
    };

    if let Err(e) = audio_out::ensure_discovery().await {
        log::warn!("AirPlay speaker discovery unavailable: {e:#}");
    }
    c.refresh_devices().await;
    match discovery::discover().await {
        Ok(d) => c.view.casts = d,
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

    match (Tray { view: c.view.clone(), cmd: cmd_tx.clone() }).spawn().await {
        Ok(h) => c.tray = Some(h),
        Err(e) => log::error!(
            "no tray host available ({e}). On GNOME, enable the \"AppIndicator and KStatusNotifierItem Support\" extension."
        ),
    }

    let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    loop {
        tokio::select! {
            Some(cmd) = cmd_rx.recv() => {
                if !c.command(cmd).await { break; }
            }
            Some(ev) = events_rx.recv() => c.event(ev),
            Some(ev) = cast_rx.recv() => c.cast_event(ev).await,
            Some(d) = casts_rx.recv() => c.view.casts = d,
            _ = tick.tick() => {
                c.refresh_devices().await;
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
    c.cast.shutdown().await;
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
    match args.first().map(String::as_str) {
        None => {}
        Some("speakers") => return rt.block_on(print_speakers()),
        Some("--version") => {
            println!("airway {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(_) => {
            println!(
                "Usage: airway            run the tray daemon\n       \
                 airway speakers   list AirPlay and Chromecast speakers\n\n\
                 Config: {}",
                config::config_dir().join("config.json").display()
            );
            return Ok(());
        }
    }

    gstreamer::init()?;
    icons::install();
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let (ui_tx, ui_rx) = async_channel::unbounded::<UiRequest>();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let ctl_cmd_tx = cmd_tx.clone();

    let hold = std::cell::RefCell::new(None);
    let started = std::cell::Cell::new(false);
    app.connect_activate(move |app| {
        if started.replace(true) {
            return;
        }
        *hold.borrow_mut() = Some(app.hold());
        let app = app.clone();
        let ui_rx = ui_rx.clone();
        let cmd_tx = cmd_tx.clone();
        glib::spawn_future_local(async move {
            let mut window: Option<video::VideoWindow> = None;
            while let Ok(req) = ui_rx.recv().await {
                match req {
                    UiRequest::OpenVideo { title, reply } => {
                        if let Some(w) = window.take() {
                            w.close();
                        }
                        let cfg = Config::load();
                        let tx = cmd_tx.clone();
                        match video::VideoWindow::open(&app, &title, cfg.fullscreen, cfg.latency_ms, move || {
                            let _ = tx.send(Command::DisconnectClient);
                        }) {
                            Ok((w, src)) => {
                                window = Some(w);
                                let _ = reply.send(Some(src));
                            }
                            Err(e) => {
                                log::error!("video window: {e:#}");
                                let _ = reply.send(None);
                            }
                        }
                    }
                    UiRequest::CloseVideo => {
                        if let Some(w) = window.take() {
                            w.close();
                        }
                    }
                    UiRequest::Quit => break,
                }
            }
            if let Some(w) = window.take() {
                w.close();
            }
            app.quit();
        });
    });

    rt.spawn(controller(ctl_cmd_tx, cmd_rx, ui_tx));
    let _ = app.run_with_args(&[] as &[&str]);
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    Ok(())
}
