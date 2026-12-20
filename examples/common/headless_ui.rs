//! Stands in for Airway's GTK side in receiver tests: it answers the
//! receiver's `UiRequest`s with headless pipelines and keeps a log of the
//! windows it "opened" (kind, owner, title, frames decoded), for tests to
//! check. Mirror windows decode with the decoder the app would pick, so a
//! decoder that chokes (on a rotation, say) shows as missing frames; URL
//! windows play with playbin3, as the app does.
#![allow(dead_code)]

use airway::receiver::UiRequest;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Mirror,
    Url,
}

/// One window the receiver opened.
#[derive(Clone)]
pub struct Window {
    pub kind: Kind,
    pub owner: u64,
    pub title: String,
    /// Frames decoded (mirror) or shown (URL) in it.
    pub frames: Arc<AtomicU64>,
    pub url: Option<String>,
    /// The size of the decoded picture, as last negotiated.
    pub size: Arc<Mutex<Option<(i32, i32)>>>,
}

impl Window {
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
    pub fn size(&self) -> Option<(i32, i32)> {
        *self.size.lock().unwrap()
    }
}

#[derive(Default)]
pub struct Ui {
    /// Every window opened, in order.
    log: Mutex<Vec<Window>>,
    /// The open window's index in `log`, and its pipeline.
    current: Mutex<Option<(usize, gst::Pipeline)>>,
}

impl Ui {
    /// Handles `UiRequest`s from `rx` on a thread.
    pub fn spawn(rx: async_channel::Receiver<UiRequest>) -> Arc<Ui> {
        let ui = Arc::new(Ui::default());
        let u = ui.clone();
        std::thread::spawn(move || {
            while let Ok(req) = rx.recv_blocking() {
                u.handle(req);
            }
        });
        ui
    }

    /// Every window opened so far.
    pub fn windows(&self) -> Vec<Window> {
        self.log.lock().unwrap().clone()
    }

    /// The open window, if any.
    pub fn open_window(&self) -> Option<Window> {
        let i = self.current.lock().unwrap().as_ref().map(|(i, _)| *i)?;
        self.log.lock().unwrap().get(i).cloned()
    }

    /// Forget the log (between scenarios).
    pub fn clear(&self) {
        self.close();
        self.log.lock().unwrap().clear();
    }

    fn close(&self) {
        if let Some((_, p)) = self.current.lock().unwrap().take() {
            let _ = p.set_state(gst::State::Null);
        }
    }

    fn open(&self, w: Window, p: gst::Pipeline) {
        self.close();
        let mut log = self.log.lock().unwrap();
        log.push(w);
        *self.current.lock().unwrap() = Some((log.len() - 1, p));
    }

    /// Tracks the size of what reaches `pad` (raw video caps).
    fn size_of(pad: &gst::Pad) -> Arc<Mutex<Option<(i32, i32)>>> {
        let size: Arc<Mutex<Option<(i32, i32)>>> = Default::default();
        let s = size.clone();
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(e)) = &info.data
                && let gst::EventView::Caps(c) = e.view()
                && let Some(st) = c.caps().structure(0)
                && let (Ok(w), Ok(h)) = (st.get::<i32>("width"), st.get::<i32>("height")) {
                *s.lock().unwrap() = Some((w, h));
            }
            gst::PadProbeReturn::Ok
        });
        size
    }

    fn counter(pad: &gst::Pad) -> Arc<AtomicU64> {
        let n = Arc::new(AtomicU64::new(0));
        let c = n.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            c.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
        n
    }

    fn handle(&self, req: UiRequest) {
        match req {
            UiRequest::OpenVideo { owner, title, reply } => {
                let pipeline = gst::Pipeline::default();
                let src = gst_app::AppSrc::builder()
                    .caps(&"video/x-h264,stream-format=byte-stream,alignment=au".parse::<gst::Caps>().unwrap())
                    .is_live(true)
                    .do_timestamp(true)
                    .format(gst::Format::Time)
                    .build();
                let parse = gst::ElementFactory::make("h264parse").build().unwrap();
                let sink = gst::ElementFactory::make("fakesink").property("sync", false).build().unwrap();
                // The decoder the app would use (hardware if available).
                let dec = airway::video::h264_decoder().and_then(|(n, _)| gst::ElementFactory::make(n).build().ok());
                match &dec {
                    Some(d) => {
                        pipeline.add_many([src.upcast_ref(), &parse, d, &sink]).unwrap();
                        gst::Element::link_many([src.upcast_ref(), &parse, d, &sink]).unwrap();
                    }
                    None => {
                        pipeline.add_many([src.upcast_ref(), &parse, &sink]).unwrap();
                        gst::Element::link_many([src.upcast_ref(), &parse, &sink]).unwrap();
                    }
                }
                let frames = Self::counter(&sink.static_pad("sink").unwrap());
                let size = Self::size_of(&sink.static_pad("sink").unwrap());
                pipeline.set_state(gst::State::Playing).unwrap();
                println!("    [ui] mirror window \"{title}\" opened for connection {owner}");
                self.open(Window { kind: Kind::Mirror, owner, title, frames, url: None, size }, pipeline);
                let _ = reply.send(Some(src));
            }
            UiRequest::OpenUrl { owner, title, url, failed, reply } => {
                let fake = |name: &str| gst::ElementFactory::make("fakesink").name(name).property("sync", true).build().unwrap();
                let vsink = fake("v");
                let frames = Self::counter(&vsink.static_pad("sink").unwrap());
                let size = Self::size_of(&vsink.static_pad("sink").unwrap());
                let playbin = gst::ElementFactory::make("playbin3")
                    .property("uri", &url)
                    .property("video-sink", &vsink)
                    .property("audio-sink", fake("a"))
                    .build()
                    .unwrap();
                let pipeline = playbin.clone().downcast::<gst::Pipeline>().unwrap();
                // Like the app's window: report a stream that fails before
                // its first frame, so the session opens it again.
                let shown = frames.clone();
                pipeline.bus().unwrap().set_sync_handler(move |_, msg| {
                    if let gst::MessageView::Error(e) = msg.view()
                        && shown.load(Ordering::Relaxed) == 0
                        && !failed.swap(true, Ordering::Relaxed) {
                        println!("    [ui] stream failed before its first frame: {}", e.error());
                    }
                    gst::BusSyncReply::Pass
                });
                let _ = pipeline.set_state(gst::State::Playing);
                println!("    [ui] video window \"{title}\" opened for connection {owner}");
                self.open(Window { kind: Kind::Url, owner, title, frames, url: Some(url), size }, pipeline);
                let _ = reply.send(Some(playbin));
            }
            UiRequest::CloseVideo { owner } => {
                let mine = owner.is_none()
                    || self.open_window().map(|w| w.owner) == owner;
                if mine {
                    self.close();
                }
            }
            UiRequest::OpenMedia { reply, .. } => {
                let _ = reply.send(None);
            }
            _ => {}
        }
    }
}

/// Waits up to `secs` for `ok`, polling every 100 ms.
pub fn eventually(secs: u64, ok: impl Fn() -> bool) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < until {
        if ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    ok()
}

/// Whether a stand-in decoder is installed (tests can't check decoding
/// without one).
pub fn have_decoder() -> bool {
    airway::video::h264_decoder().is_some()
}

pub fn flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}
