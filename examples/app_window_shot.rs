//! Renders the Airway window with sample devices to a PNG, to check its
//! layout without running Airway (use a headless compositor to keep it off
//! screen):
//!
//!   cargo run --example app_window_shot -- out.png
//!
//! The sample devices are made up, so the picture is safe to publish
//! (scripts/readme-screenshot.sh makes docs/screenshot.png this way).
//! AIRWAY_SHOT_PAGE=settings|about picks the page, AIRWAY_SHOT_ISSUE=1 adds
//! the problem banner, and AIRWAY_SHOT_HEIGHT sets the window height.

use airway::app_window::AppWindow;
use airway::audio_out::AirPlaySink;
use airway::cast::discovery::CastDevice;
use airway::tray::View;
use gtk4 as gtk;
use gtk4::prelude::*;

fn speaker(node: &str, label: &str, model: &str) -> AirPlaySink {
    AirPlaySink { node: node.into(), label: label.into(), ip: None, port: 7000, model: model.into(), args: None }
}

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "airway-window.png".into());
    let app = gtk::Application::builder().application_id("io.github.brent_holden.AirwayShot").build();
    app.connect_activate(move |app| {
        let _ = adw::init();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let w = AppWindow::new(app, tx);
        let mut v = View {
            devices: vec![
                speaker("raop_sink.kitchen", "Kitchen", "AudioAccessory5,1"),
                speaker("raop_sink.living", "Living Room", "AppleTV14,1"),
                speaker("raop_sink.office", "Office Speaker", "Speaker"),
            ],
            casts: vec![CastDevice {
                id: "abc".into(),
                name: "Nest Hub".into(),
                model: "Google Nest Hub".into(),
                addr: "192.168.1.20".parse().unwrap(),
                port: 8009,
                iface: "wlan0".into(),
                members: vec![],
            }],
            targets: vec!["raop_sink.kitchen".into(), "cast:abc".into()],
            receiver_on: true,
            receiver_name: "Airway (laptop)".into(),
            client: Some("Playing \u{201c}Holiday.mp4\u{201d} from BubbleUPnP".into()),
            receiver_ask: true,
            restore_audio: true,
            keep_running: true,
            start_in_tray: false,
            network: Some("wlp0s20f3".into()),
            interfaces: vec![
                airway::net::NetIface { name: "wlp0s20f3".into(), kind: "Wi-Fi", addr: Some("192.168.1.12".parse().unwrap()) },
                airway::net::NetIface { name: "tailscale0".into(), kind: "VPN", addr: Some("100.64.0.7".parse().unwrap()) },
            ],
            ..Default::default()
        };
        v.cast_playing.insert("cast:abc".into());
        v.volumes.insert("raop_sink.kitchen".into(), 0.6);
        v.volumes.insert("cast:abc".into(), 0.35);
        if std::env::var("AIRWAY_SHOT_ISSUE").is_ok_and(|v| v == "1") {
            v.issues.push(airway::diagnose::Issue {
                title: "Firewall blocks the receiver".into(),
                detail: String::new(),
                fix: airway::diagnose::Fix::Firewall,
            });
        }
        w.update(&v);
        // Tall enough to show every section by default.
        let height = std::env::var("AIRWAY_SHOT_HEIGHT").ok().and_then(|h| h.parse().ok()).unwrap_or(980);
        w.window().set_default_size(600, height);
        w.present();
        match std::env::var("AIRWAY_SHOT_PAGE").as_deref() {
            Ok("settings") => w.show_page("settings"),
            Ok("about") => airway::help_window::about(Some(w.window().upcast_ref())),
            _ => {}
        }
        let window = w.window().clone();
        let out = out.clone();
        let app = app.clone();
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
            let paintable = gtk::WidgetPaintable::new(Some(&window));
            let (wd, ht) = (window.width() as f64, window.height() as f64);
            let snap = gtk::Snapshot::new();
            paintable.snapshot(&snap, wd, ht);
            if let (Some(node), Some(renderer)) = (snap.to_node(), window.native().and_then(|n| n.renderer())) {
                let tex = renderer.render_texture(node, None);
                tex.save_to_png(&out).unwrap();
                println!("saved {out}");
            }
            app.quit();
        });
    });
    app.run_with_args(&[] as &[&str]);
}
