//! Mirror window (GTK main thread): appsrc → h264parse → decoder →
//! gtk4paintablesink, shown in a borderless-capable GTK window.

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};
use std::cell::Cell;
use std::rc::Rc;

pub struct VideoWindow {
    window: gtk::ApplicationWindow,
    frames: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pipeline: gst::Pipeline,
    closing: Rc<Cell<bool>>,
    _bus_watch: gst::bus::BusWatchGuard,
}

fn make_sink() -> Result<(gst::Element, gdk::Paintable)> {
    let gtksink = gst::ElementFactory::make("gtk4paintablesink")
        .build()
        .context("gtk4paintablesink missing (install gstreamer1-plugin-gtk4)")?;
    let paintable = gtksink.property::<gdk::Paintable>("paintable");
    let has_gl = paintable.property::<Option<gdk::GLContext>>("gl-context").is_some();
    let sink = if has_gl {
        gst::ElementFactory::make("glsinkbin").property("sink", &gtksink).build()?
    } else {
        let bin = gst::Bin::default();
        let convert = gst::ElementFactory::make("videoconvert").build()?;
        bin.add_many([&convert, &gtksink])?;
        convert.link(&gtksink)?;
        let pad = convert.static_pad("sink").unwrap();
        bin.add_pad(&gst::GhostPad::with_target(&pad)?)?;
        bin.upcast()
    };
    Ok((sink, paintable))
}

/// H.264 decoders in order of preference. Only the first group handles the
/// High profile that iOS uses; OpenH264 is Baseline-only and will produce a
/// corrupted picture from an iPad.
const H264_DECODERS: &[(&str, bool)] = &[
    ("vah264dec", true),
    ("vaapih264dec", true),
    ("nvh264dec", true),
    ("avdec_h264", true),
    ("openh264dec", false),
];

/// Best available H.264 decoder and whether it supports the High profile.
pub fn h264_decoder() -> Option<(&'static str, bool)> {
    let _ = gst::init();
    H264_DECODERS.iter().copied().find(|(n, _)| gst::ElementFactory::find(n).is_some())
}

impl VideoWindow {
    pub fn open(
        app: &gtk::Application,
        title: &str,
        fullscreen: bool,
        latency_ms: u64,
        on_user_close: impl Fn() + 'static,
    ) -> Result<(Self, gst_app::AppSrc)> {
        let pipeline = gst::Pipeline::default();
        let src = gst_app::AppSrc::builder()
            .caps(&"video/x-h264,stream-format=byte-stream,alignment=au".parse::<gst::Caps>()?)
            .is_live(true)
            .do_timestamp(true)
            .format(gst::Format::Time)
            .build();
        let parse = gst::ElementFactory::make("h264parse").build()?;
        let (dec_name, _) = h264_decoder().context("no H.264 decoder installed")?;
        log::info!("video decoder: {dec_name}");
        let decode = gst::ElementFactory::make(dec_name).build()?;
        let queue = gst::ElementFactory::make("queue").build()?;
        let (sink, paintable) = make_sink()?;
        sink.set_property("sync", true);
        pipeline.add_many([src.upcast_ref(), &parse, &decode, &queue, &sink])?;
        gst::Element::link_many([src.upcast_ref(), &parse, &decode, &queue, &sink])?;
        // Count decoded frames (logged on close; handy when diagnosing senders).
        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let f = frames.clone();
        queue.static_pad("src").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if f.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                log::info!("first frame decoded and sent to the window");
            }
            gst::PadProbeReturn::Ok
        });
        // Fixed latency acts as a jitter buffer and keeps video level with audio.
        pipeline.set_latency(gst::ClockTime::from_mseconds(latency_ms));
        let w = Self::build(app, title, fullscreen, on_user_close, pipeline, paintable, frames)?;
        Ok((w, src))
    }

    /// Plays a stream URL (another Airway mirroring to this computer, via
    /// `POST /play`) in the same window, with its sound.
    pub fn open_url(
        app: &gtk::Application,
        title: &str,
        url: &str,
        fullscreen: bool,
        on_user_close: impl Fn() + 'static,
    ) -> Result<Self> {
        let (sink, paintable) = make_sink()?;
        let playbin = gst::ElementFactory::make("playbin")
            .property("uri", url)
            .property("video-sink", &sink)
            .build()
            .context("playbin missing (install gstreamer1-plugins-base)")?;
        let pipeline = playbin.downcast::<gst::Pipeline>().map_err(|_| anyhow::anyhow!("playbin is not a pipeline"))?;
        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let f = frames.clone();
        if let Some(pad) = sink.static_pad("sink") {
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if f.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    log::info!("first frame of the mirrored stream shown");
                }
                gst::PadProbeReturn::Ok
            });
        }
        Self::build(app, title, fullscreen, on_user_close, pipeline, paintable, frames)
    }

    /// The window around a video pipeline, with full-screen controls.
    fn build(
        app: &gtk::Application,
        title: &str,
        fullscreen: bool,
        on_user_close: impl Fn() + 'static,
        pipeline: gst::Pipeline,
        paintable: gdk::Paintable,
        frames: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) -> Result<Self> {
        let bus_watch = pipeline.bus().unwrap().add_watch_local(|_, msg| {
            use gst::MessageView;
            match msg.view() {
                MessageView::Error(e) => log::warn!("video pipeline error: {} ({:?})", e.error(), e.debug()),
                MessageView::Warning(w) => log::debug!("video pipeline warning: {}", w.error()),
                _ => {}
            }
            glib::ControlFlow::Continue
        })?;

        let picture = gtk::Picture::builder()
            .paintable(&paintable)
            .content_fit(gtk::ContentFit::Contain)
            .hexpand(true)
            .vexpand(true)
            .build();
        picture.add_css_class("airway-video");

        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title(title)
            .default_width(1280)
            .default_height(960)
            .build();

        // On-screen controls: a full-screen button that fades in when the
        // mouse moves, and a one-time hint about double-click / F11.
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&picture));
        let fs_button = gtk::Button::from_icon_name("view-fullscreen-symbolic");
        fs_button.set_tooltip_text(Some("Full screen (F11 or double-click)"));
        fs_button.add_css_class("osd");
        fs_button.add_css_class("circular");
        fs_button.add_css_class("airway-fs");
        let controls = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(200)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(16)
            .margin_end(16)
            .child(&fs_button)
            .build();
        overlay.add_overlay(&controls);
        let hint = gtk::Label::new(Some("Double-click or press F11 for full screen"));
        hint.add_css_class("osd");
        hint.add_css_class("airway-hint");
        let hint_box = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(400)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .margin_bottom(32)
            .child(&hint)
            .reveal_child(!fullscreen)
            .build();
        overlay.add_overlay(&hint_box);
        window.set_child(Some(&overlay));
        let hb = hint_box.downgrade();
        glib::timeout_add_seconds_local_once(4, move || {
            if let Some(h) = hb.upgrade() {
                h.set_reveal_child(false);
            }
        });

        let w = window.downgrade();
        fs_button.connect_clicked(move |_| {
            if let Some(w) = w.upgrade() {
                w.set_fullscreened(!w.is_fullscreen());
            }
        });
        let b = fs_button.downgrade();
        window.connect_fullscreened_notify(move |w| {
            if let Some(b) = b.upgrade() {
                let full = w.is_fullscreen();
                b.set_icon_name(if full { "view-restore-symbolic" } else { "view-fullscreen-symbolic" });
                b.set_tooltip_text(Some(if full { "Leave full screen (Esc)" } else { "Full screen (F11 or double-click)" }));
            }
        });

        // Show the controls (and pointer) on mouse movement; hide them, and
        // the pointer when full screen, after two quiet seconds.
        let hide_timer: Rc<std::cell::RefCell<Option<glib::SourceId>>> = Default::default();
        let motion = gtk::EventControllerMotion::new();
        let (c, w, t) = (controls.downgrade(), window.downgrade(), hide_timer.clone());
        let last_pos = Rc::new(Cell::new((f64::NAN, f64::NAN)));
        motion.connect_motion(move |_, x, y| {
            // Ignore synthetic motion with no actual movement.
            if last_pos.get() == (x, y) {
                return;
            }
            last_pos.set((x, y));
            let (Some(c), Some(w)) = (c.upgrade(), w.upgrade()) else { return };
            c.set_reveal_child(true);
            w.set_cursor(None);
            if let Some(id) = t.borrow_mut().take() {
                id.remove();
            }
            let (c2, w2, t2) = (c.downgrade(), w.downgrade(), t.clone());
            let id = glib::timeout_add_seconds_local_once(2, move || {
                t2.borrow_mut().take();
                if let Some(c) = c2.upgrade() {
                    if !c.child().is_some_and(|b| b.state_flags().contains(gtk::StateFlags::PRELIGHT)) {
                        c.set_reveal_child(false);
                    }
                }
                if let Some(w) = w2.upgrade() {
                    if w.is_fullscreen() {
                        w.set_cursor_from_name(Some("none"));
                    }
                }
            });
            *t.borrow_mut() = Some(id);
        });
        window.add_controller(motion);

        let css = gtk::CssProvider::new();
        css.load_from_string(
            ".airway-video, window.airway { background: black; } \
             .airway-fs { min-width: 44px; min-height: 44px; } \
             .airway-hint { padding: 8px 16px; border-radius: 999px; }",
        );
        gtk::style_context_add_provider_for_display(
            &gtk::prelude::WidgetExt::display(&window),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        window.add_css_class("airway");

        // Double-click or F11 toggles fullscreen, Esc leaves it.
        let click = gtk::GestureClick::new();
        let w = window.downgrade();
        click.connect_pressed(move |_, n, _, _| {
            if n == 2 {
                if let Some(w) = w.upgrade() {
                    w.set_fullscreened(!w.is_fullscreen());
                }
            }
        });
        window.add_controller(click);
        let keys = gtk::EventControllerKey::new();
        let w = window.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            let Some(w) = w.upgrade() else { return glib::Propagation::Proceed };
            match key {
                gdk::Key::F11 | gdk::Key::f => {
                    w.set_fullscreened(!w.is_fullscreen());
                    glib::Propagation::Stop
                }
                gdk::Key::Escape if w.is_fullscreen() => {
                    w.unfullscreen();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        window.add_controller(keys);

        let closing = Rc::new(Cell::new(false));
        let c = closing.clone();
        window.connect_close_request(move |_| {
            if !c.get() {
                on_user_close();
            }
            glib::Propagation::Proceed
        });

        if fullscreen {
            window.fullscreen();
        }
        window.present();
        pipeline.set_state(gst::State::Playing).context("video pipeline won't start")?;
        Ok(Self { window, frames, pipeline, closing, _bus_watch: bus_watch })
    }

    pub fn close(self) {
        log::info!("mirror window closed after {} decoded frames", self.frames.load(std::sync::atomic::Ordering::Relaxed));
        self.closing.set(true);
        let _ = self.pipeline.set_state(gst::State::Null);
        self.window.close();
    }
}

impl Drop for VideoWindow {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
