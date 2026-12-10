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

/// What a DLNA controller asked to play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    /// Played without a window.
    Audio,
    /// A photo, shown until the controller stops it.
    Image,
}

/// Called at the end of a stream (None) or on an error (Some).
pub type OnEnd = Box<dyn Fn(Option<String>)>;

pub struct VideoWindow {
    /// None for music, which plays without a window.
    window: Option<gtk::ApplicationWindow>,
    picture: Option<gtk::Picture>,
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

/// The pipeline for DLNA media, the paintable to show it on (None for
/// music), and the element the renderer controls.
fn media_pipeline(url: &str, kind: MediaKind) -> Result<(gst::Pipeline, Option<gdk::Paintable>, gst::Element)> {
    let as_pipeline = |e: &gst::Element| e.clone().downcast::<gst::Pipeline>().map_err(|_| anyhow::anyhow!("playbin is not a pipeline"));
    match kind {
        MediaKind::Audio => {
            let fake = gst::ElementFactory::make("fakesink").build()?;
            let playbin = gst::ElementFactory::make("playbin")
                .property("uri", url)
                .property("video-sink", &fake)
                .build()
                .context("playbin missing (install gstreamer1-plugins-base)")?;
            // Album art in the file would otherwise be "video".
            playbin.set_property_from_str("flags", "audio+soft-volume");
            Ok((as_pipeline(&playbin)?, None, playbin))
        }
        MediaKind::Video => {
            let (sink, paintable) = make_sink()?;
            let playbin = gst::ElementFactory::make("playbin")
                .property("uri", url)
                .property("video-sink", &sink)
                .build()
                .context("playbin missing (install gstreamer1-plugins-base)")?;
            Ok((as_pipeline(&playbin)?, Some(paintable), playbin))
        }
        MediaKind::Image => {
            // uridecodebin ! videoconvert ! imagefreeze ! sink: the one
            // decoded picture is repeated, so it stays up until stopped.
            let (sink, paintable) = make_sink()?;
            let pipeline = gst::Pipeline::default();
            let decode = gst::ElementFactory::make("uridecodebin").property("uri", url).build()?;
            let convert = gst::ElementFactory::make("videoconvert").build()?;
            let freeze = gst::ElementFactory::make("imagefreeze").build().context("imagefreeze missing (install gstreamer1-plugins-good)")?;
            pipeline.add_many([&decode, &convert, &freeze, &sink])?;
            gst::Element::link_many([&convert, &freeze, &sink])?;
            let conv = convert.downgrade();
            decode.connect_pad_added(move |_, pad| {
                let Some(conv) = conv.upgrade() else { return };
                let is_video = pad
                    .current_caps()
                    .or_else(|| Some(pad.query_caps(None)))
                    .is_some_and(|c| c.structure(0).is_some_and(|s| s.name().starts_with("video/")));
                let sinkpad = conv.static_pad("sink").unwrap();
                if is_video && !sinkpad.is_linked() {
                    let _ = pad.link(&sinkpad);
                }
            });
            let element = pipeline.clone().upcast::<gst::Element>();
            Ok((pipeline, Some(paintable), element))
        }
    }
}

/// The mirror window's size and full-screen monitor, kept between sessions
/// (Wayland doesn't let apps place windows, so not its position).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct WindowState {
    width: i32,
    height: i32,
    maximized: bool,
    /// Connector (e.g. "HDMI-1") of the monitor last used full screen.
    fullscreen_monitor: Option<String>,
}

impl Default for WindowState {
    fn default() -> Self {
        Self { width: 1280, height: 960, maximized: false, fullscreen_monitor: None }
    }
}

impl WindowState {
    fn path() -> std::path::PathBuf {
        crate::config::config_dir().join("window.json")
    }
    fn load() -> Self {
        std::fs::read_to_string(Self::path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
    fn save(&self) {
        let _ = std::fs::create_dir_all(crate::config::config_dir());
        let _ = std::fs::write(Self::path(), serde_json::to_string_pretty(self).unwrap_or_default());
    }
}

/// The monitor a window is on, by connector name.
fn window_monitor(w: &gtk::ApplicationWindow) -> Option<String> {
    let surface = w.surface()?;
    let monitor = gtk::prelude::WidgetExt::display(w).monitor_at_surface(&surface)?;
    monitor.connector().map(|c| c.to_string())
}

/// Full screen on the remembered monitor if it's connected, else wherever
/// the window is.
fn go_fullscreen(w: &gtk::ApplicationWindow) {
    let want = WindowState::load().fullscreen_monitor;
    let display = gtk::prelude::WidgetExt::display(w);
    let monitors = display.monitors();
    let found = want.and_then(|name| {
        (0..monitors.n_items())
            .filter_map(|i| monitors.item(i).and_downcast::<gdk::Monitor>())
            .find(|m| m.connector().is_some_and(|c| c == name))
    });
    match found {
        Some(m) => w.fullscreen_on_monitor(&m),
        None => w.fullscreen(),
    }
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
        let w = Self::build(app, title, fullscreen, on_user_close, pipeline, paintable, frames, None)?;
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
        Self::build(app, title, fullscreen, on_user_close, pipeline, paintable, frames, None)
    }

    /// Plays media a DLNA controller sent: a video in the window, a photo
    /// held on screen, or music with no window. Returns the pipeline, which
    /// the DLNA renderer controls (state, seeking, volume) from its thread.
    pub fn open_media(
        app: &gtk::Application,
        title: &str,
        url: &str,
        kind: MediaKind,
        fullscreen: bool,
        on_user_close: impl Fn() + 'static,
        on_end: OnEnd,
    ) -> Result<(Self, gst::Element)> {
        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (pipeline, paintable, element) = media_pipeline(url, kind)?;
        let w = match paintable {
            Some(paintable) => Self::build(app, title, fullscreen, on_user_close, pipeline, paintable, frames, Some(on_end))?,
            None => {
                let bus_watch = Self::watch(&pipeline, Some(on_end))?;
                pipeline.set_state(gst::State::Playing).context("audio pipeline won't start")?;
                Self { window: None, picture: None, frames, pipeline, closing: Rc::new(Cell::new(false)), _bus_watch: bus_watch }
            }
        };
        Ok((w, element))
    }

    /// Whether `kind` can play in this window (video or photo, and this is
    /// a window rather than a window-less music player).
    pub fn can_reuse(&self, kind: MediaKind) -> bool {
        self.window.is_some() && kind != MediaKind::Audio
    }

    /// Plays the next video or photo in this window instead of closing it
    /// and opening another (no flicker in slideshows and playlists). None
    /// when that isn't possible: music, or a window-less player.
    pub fn replace_media(&mut self, title: &str, url: &str, kind: MediaKind, on_end: OnEnd) -> Result<Option<gst::Element>> {
        let (Some(window), Some(picture)) = (&self.window, &self.picture) else { return Ok(None) };
        if !self.can_reuse(kind) {
            return Ok(None);
        }
        let (pipeline, paintable, element) = media_pipeline(url, kind)?;
        let Some(paintable) = paintable else { return Ok(None) };
        let _ = self.pipeline.set_state(gst::State::Null);
        self._bus_watch = Self::watch(&pipeline, Some(on_end))?;
        picture.set_paintable(Some(&paintable));
        window.set_title(Some(title));
        pipeline.set_state(gst::State::Playing).context("video pipeline won't start")?;
        self.pipeline = pipeline;
        Ok(Some(element))
    }

    /// Logs pipeline errors; reports the end of the stream and errors to `on_end`.
    fn watch(pipeline: &gst::Pipeline, on_end: Option<OnEnd>) -> Result<gst::bus::BusWatchGuard> {
        Ok(pipeline.bus().unwrap().add_watch_local(move |_, msg| {
            use gst::MessageView;
            match msg.view() {
                MessageView::Error(e) => {
                    log::warn!("video pipeline error: {} ({:?})", e.error(), e.debug());
                    if let Some(f) = &on_end {
                        f(Some(e.error().to_string()));
                    }
                }
                MessageView::Eos(_) => {
                    if let Some(f) = &on_end {
                        f(None);
                    }
                }
                MessageView::Warning(w) => log::debug!("video pipeline warning: {}", w.error()),
                _ => {}
            }
            glib::ControlFlow::Continue
        })?)
    }

    /// The window around a video pipeline, with full-screen controls.
    #[allow(clippy::too_many_arguments)]
    fn build(
        app: &gtk::Application,
        title: &str,
        fullscreen: bool,
        on_user_close: impl Fn() + 'static,
        pipeline: gst::Pipeline,
        paintable: gdk::Paintable,
        frames: std::sync::Arc<std::sync::atomic::AtomicU64>,
        on_end: Option<OnEnd>,
    ) -> Result<Self> {
        let bus_watch = Self::watch(&pipeline, on_end)?;

        let picture = gtk::Picture::builder()
            .paintable(&paintable)
            .content_fit(gtk::ContentFit::Contain)
            .hexpand(true)
            .vexpand(true)
            .build();
        picture.add_css_class("airway-video");

        let state = WindowState::load();
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title(title)
            .default_width(state.width)
            .default_height(state.height)
            .maximized(state.maximized)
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
        window.connect_close_request(move |w| {
            let mut s = WindowState::load();
            let (width, height) = w.default_size();
            if width > 0 && height > 0 {
                (s.width, s.height) = (width, height);
            }
            s.maximized = w.is_maximized();
            s.save();
            if !c.get() {
                on_user_close();
            }
            glib::Propagation::Proceed
        });

        // Remember the size, and the monitor full screen was last used on.
        window.connect_fullscreened_notify(|w| {
            if w.is_fullscreen() {
                if let Some(m) = window_monitor(w) {
                    let mut s = WindowState::load();
                    if s.fullscreen_monitor.as_deref() != Some(m.as_str()) {
                        s.fullscreen_monitor = Some(m);
                        s.save();
                    }
                }
            }
        });

        if fullscreen {
            go_fullscreen(&window);
        }
        window.present();
        pipeline.set_state(gst::State::Playing).context("video pipeline won't start")?;
        Ok(Self { window: Some(window), picture: Some(picture), frames, pipeline, closing, _bus_watch: bus_watch })
    }

    pub fn close(self) {
        self.closing.set(true);
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(w) = &self.window {
            log::info!("mirror window closed after {} decoded frames", self.frames.load(std::sync::atomic::Ordering::Relaxed));
            w.close();
        }
    }
}

impl Drop for VideoWindow {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
