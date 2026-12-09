//! RTP audio (UDP 6000 data / 6001 control). Payloads are AES-CBC encrypted;
//! codec is AAC-ELD while mirroring, ALAC or AAC-LC for audio-only AirPlay.

use super::Shared;
use super::crypto::audio_cbc_decrypt;
use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::sync::Arc;
use tokio::sync::watch;

const RATE: u64 = 44100;

fn caps_for(ct: u8) -> Result<(&'static str, &'static str)> {
    let has = |e: &str| gst::ElementFactory::find(e).is_some();
    let aac_dec = if has("fdkaacdec") { "fdkaacdec" } else { "avdec_aac" };
    Ok(match ct {
        1 => ("audio/x-raw,format=S16BE,layout=interleaved,rate=44100,channels=2", "identity"),
        2 => (
            "audio/x-alac,channels=2,rate=44100,stream-format=raw,\
             codec_data=(buffer)00000024616c616300000000000001600010280a0e0200ff00000000000000000000ac44",
            "avdec_alac",
        ),
        4 => ("audio/mpeg,mpegversion=4,channels=2,rate=44100,stream-format=raw,codec_data=(buffer)1210", aac_dec),
        8 => ("audio/mpeg,mpegversion=4,channels=2,rate=44100,stream-format=raw,codec_data=(buffer)f8e85000", aac_dec),
        other => bail!("unsupported audio codec type {other}"),
    })
}

struct Player {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    volume: gst::Element,
    base: Option<(u32, gst::ClockTime)>,
    latency: gst::ClockTime,
    last_seq: Option<u16>,
    packets: u64,
}

impl Player {
    fn new(ct: u8, latency_ms: u64) -> Result<Self> {
        gst::init()?;
        let (caps, dec) = caps_for(ct)?;
        let desc = format!(
            "appsrc name=src is-live=true format=time ! queue ! {dec} ! audioconvert ! audioresample ! \
             volume name=vol ! autoaudiosink sync=true"
        );
        let pipeline = gst::parse::launch(&desc)?.downcast::<gst::Pipeline>().unwrap();
        let src = pipeline.by_name("src").unwrap().downcast::<gst_app::AppSrc>().unwrap();
        src.set_caps(Some(&caps.parse::<gst::Caps>()?));
        let volume = pipeline.by_name("vol").unwrap();
        pipeline.set_state(gst::State::Playing).context("audio pipeline won't start")?;
        Ok(Self {
            pipeline,
            src,
            volume,
            base: None,
            latency: gst::ClockTime::from_mseconds(latency_ms),
            last_seq: None,
            packets: 0,
        })
    }

    fn push(&mut self, pkt: &mut [u8], key: &[u8; 16], iv: &[u8; 16]) {
        if pkt.len() < 12 || pkt[1] & 0x7f != 0x60 {
            return;
        }
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        let ts = u32::from_be_bytes(pkt[4..8].try_into().unwrap());
        if let Some(last) = self.last_seq {
            let d = seq.wrapping_sub(last) as i16;
            if d <= 0 {
                return; // duplicate or late
            }
        }
        self.last_seq = Some(seq);
        let payload = &mut pkt[12..];
        audio_cbc_decrypt(key, iv, payload);

        let now = self.pipeline.current_running_time().unwrap_or(gst::ClockTime::ZERO);
        let pts = match self.base {
            Some((ts0, rt0)) => {
                let delta = ts.wrapping_sub(ts0) as i32 as i64;
                let off = delta * 1_000_000_000 / RATE as i64;
                let pts = rt0.nseconds() as i64 + off;
                // Rebase if we drifted out of the jitter window (clock drift,
                // sender pause, or a timestamp jump).
                let ahead = pts - now.nseconds() as i64;
                if ahead < 0 || ahead > (self.latency.nseconds() as i64) * 3 + 300_000_000 {
                    None
                } else {
                    Some(gst::ClockTime::from_nseconds(pts as u64))
                }
            }
            None => None,
        };
        let pts = pts.unwrap_or_else(|| {
            let rt0 = now + self.latency;
            self.base = Some((ts, rt0));
            rt0
        });
        let mut buf = gst::Buffer::from_slice(payload.to_vec());
        buf.get_mut().unwrap().set_pts(pts);
        let _ = self.src.push_buffer(buf);
        self.packets += 1;
        if self.packets == 1 || self.packets % 500 == 0 {
            if let Some(bus) = self.pipeline.bus() {
                while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
                    if let gst::MessageView::Error(e) = msg.view() {
                        log::warn!("audio pipeline error: {} ({:?})", e.error(), e.debug());
                    }
                }
            }
        }
        if self.packets == 1 {
            log::info!("audio playing");
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        log::info!("audio stopped after {} packets", self.packets);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

pub async fn run(shared: Arc<Shared>, key: [u8; 16], iv: [u8; 16], ct: u8, mut volume: watch::Receiver<f64>) {
    let mut player = match Player::new(ct, shared.settings.latency_ms) {
        Ok(p) => p,
        Err(e) => {
            log::warn!("audio: {e:#}");
            return;
        }
    };
    player.volume.set_property("volume", *volume.borrow());
    let mut data = vec![0u8; 4096];
    let mut ctrl = vec![0u8; 4096];
    loop {
        tokio::select! {
            r = shared.audio_data.recv_from(&mut data) => {
                if let Ok((n, _)) = r {
                    player.push(&mut data[..n], &key, &iv);
                }
            }
            r = shared.audio_ctrl.recv_from(&mut ctrl) => {
                // 0x56 = retransmitted packet, wrapped in a 4-byte header.
                if let Ok((n, _)) = r {
                    if n > 16 && ctrl[1] & 0x7f == 0x56 {
                        player.push(&mut ctrl[4..n], &key, &iv);
                    }
                }
            }
            r = volume.changed() => {
                if r.is_err() { break; }
                player.volume.set_property("volume", *volume.borrow());
            }
        }
    }
}
