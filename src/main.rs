use airway::cast::discovery;
use airway::{audio_out, config, help_window, icons, receiver, tray, video};

use anyhow::Result;
use config::Config;
use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use receiver::UiRequest;
use tokio::sync::mpsc;
use tray::Command;

mod autostart;
mod controller;
use controller::controller;

pub(crate) const APP_ID: &str = "io.github.brent_holden.Airway";
/// App ID before 0.4.2 (not a domain this project controls).
pub(crate) const OLD_APP_ID: &str = "io.github.airway.Airway";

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

/// The Wayland protocol GTK uses to draw at exactly the display's fractional
/// scale (e.g. 125%).
const FRACTIONAL_SCALE_PROTOCOL: &str = "wp_fractional_scale_manager_v1";

/// The GDK_WAYLAND_DISABLE value that keeps GTK off fractional scaling, given
/// the current one; None when nothing needs changing.
///
/// Sharing just Airway's window in a video call (Google Meet in Chrome, via
/// GNOME's screen-cast portal) showed only its top-left part at a fractional
/// display scale like 125%: a window drawn at exactly 1.25× is cropped as if
/// it were drawn at 1×. Without the protocol, GTK draws at the next whole
/// scale (2×) and GNOME scales it down, as for Chrome's own windows, which
/// share whole. At whole scales (100%, 200%) nothing changes.
/// AIRWAY_FRACTIONAL_SCALING=1 keeps GTK's fractional scaling.
fn gdk_wayland_disable(current: Option<&str>, keep_fractional: bool) -> Option<String> {
    let current = current.unwrap_or("");
    if keep_fractional || current.split([':', ',', ' ']).any(|p| p == FRACTIONAL_SCALE_PROTOCOL) {
        return None;
    }
    Some(if current.is_empty() {
        FRACTIONAL_SCALE_PROTOCOL.to_string()
    } else {
        format!("{current}:{FRACTIONAL_SCALE_PROTOCOL}")
    })
}

fn main() -> Result<()> {
    let keep_fractional = std::env::var("AIRWAY_FRACTIONAL_SCALING").is_ok_and(|v| v == "1");
    if let Some(value) = gdk_wayland_disable(std::env::var("GDK_WAYLAND_DISABLE").ok().as_deref(), keep_fractional) {
        // SAFETY: first thing in main, before any other thread exists.
        unsafe { std::env::set_var("GDK_WAYLAND_DISABLE", value) };
    }
    airway::logging::init();
    airway::logging::set_detailed(Config::load().detailed_logging);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Runtime::new()?;
    // Started at login: stay in the tray until asked for the window.
    let background = args.first().map(String::as_str) == Some("--background");
    match args.first().map(String::as_str) {
        None | Some("--background") => {}
        Some("speakers") => return rt.block_on(print_speakers()),
        Some("--version") => {
            println!("airway {}", airway::VERSION);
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
                    UiRequest::OpenUrl { owner, title, url, failed, reply } => {
                        close(&mut window);
                        let cfg = Config::load();
                        match video::VideoWindow::open_url(&app, &title, &url, cfg.fullscreen, failed, disconnect) {
                            Ok(w) => {
                                let _ = reply.send(Some(w.element()));
                                window = Some((owner, w));
                            }
                            Err(e) => {
                                log::error!("video window: {e:#}");
                                let _ = reply.send(None);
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
                    UiRequest::OpenLog => {
                        let file = gtk::gio::File::for_path(airway::logging::log_path());
                        gtk::FileLauncher::new(Some(&file)).launch(None::<&gtk::Window>, None::<&gtk::gio::Cancellable>, |r| {
                            if let Err(e) = r {
                                log::warn!("opening the log: {e}");
                            }
                        });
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


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdk_wayland_disable_adds_the_fractional_scale_protocol() {
        assert_eq!(gdk_wayland_disable(None, false).as_deref(), Some("wp_fractional_scale_manager_v1"));
        assert_eq!(gdk_wayland_disable(Some(""), false).as_deref(), Some("wp_fractional_scale_manager_v1"));
        assert_eq!(
            gdk_wayland_disable(Some("zwp_tablet_manager_v2"), false).as_deref(),
            Some("zwp_tablet_manager_v2:wp_fractional_scale_manager_v1")
        );
        assert_eq!(gdk_wayland_disable(Some("wp_fractional_scale_manager_v1"), false), None);
        assert_eq!(gdk_wayland_disable(Some("a:wp_fractional_scale_manager_v1"), false), None);
        assert_eq!(gdk_wayland_disable(None, true), None); // AIRWAY_FRACTIONAL_SCALING=1
    }
}
