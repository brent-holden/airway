//! Mirror video stream (TCP 7100): 128-byte headers, AES-CTR encrypted
//! AVCC H.264 payloads, plus unencrypted SPS/PPS "codec" packets.

use super::crypto::{AesCtr, key16};
use super::{Shared, UiRequest};
use anyhow::{Context, Result, bail};
use gstreamer as gst;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

const START: [u8; 4] = [0, 0, 0, 1];

pub fn stream_cipher(aes_key: &[u8; 16], stream_connection_id: u64) -> Result<AesCtr> {
    let k = key16(&[format!("AirPlayStreamKey{stream_connection_id}").as_bytes(), aes_key]);
    let iv = key16(&[format!("AirPlayStreamIV{stream_connection_id}").as_bytes(), aes_key]);
    AesCtr::new(&k, &iv)
}

/// Rewrites length-prefixed (AVCC) NAL units to Annex-B start codes in place.
/// Returns false if the lengths don't add up (i.e. decryption is off).
pub fn avcc_to_annexb(buf: &mut [u8]) -> bool {
    let mut i = 0usize;
    while i + 4 <= buf.len() {
        let n = u32::from_be_bytes(buf[i..i + 4].try_into().unwrap()) as usize;
        if n == 0 || n > buf.len() - i - 4 {
            return false;
        }
        buf[i..i + 4].copy_from_slice(&START);
        if buf[i + 4] & 0x80 != 0 {
            return false; // forbidden_zero_bit
        }
        i += 4 + n;
    }
    i == buf.len()
}

/// Parses the avcC record in a type-1 packet into Annex-B SPS+PPS.
pub fn parse_avcc_config(p: &[u8]) -> Result<Vec<u8>> {
    if p.len() >= 8 && &p[4..8] == b"hvc1" {
        bail!("sender chose H.265, which this receiver does not advertise");
    }
    if p.len() < 11 {
        bail!("short codec packet");
    }
    let sps_len = u16::from_be_bytes([p[6], p[7]]) as usize;
    let sps = p.get(8..8 + sps_len).context("truncated SPS")?;
    let pps_len_at = 8 + sps_len + 1;
    let pps_len = u16::from_be_bytes([
        *p.get(pps_len_at).context("truncated")?,
        *p.get(pps_len_at + 1).context("truncated")?,
    ]) as usize;
    let pps = p.get(pps_len_at + 2..pps_len_at + 2 + pps_len).context("truncated PPS")?;
    let mut out = Vec::with_capacity(8 + sps_len + pps_len);
    out.extend_from_slice(&START);
    out.extend_from_slice(sps);
    out.extend_from_slice(&START);
    out.extend_from_slice(pps);
    Ok(out)
}

fn profile_name(idc: u8) -> &'static str {
    match idc {
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 => "High",
        110 => "High 10",
        122 => "High 4:2:2",
        244 => "High 4:4:4",
        _ => "(unknown profile)",
    }
}

async fn open_video(shared: &Shared, owner: u64, title: String) -> Option<gstreamer_app::AppSrc> {
    let (tx, rx) = oneshot::channel();
    shared.ui.send(UiRequest::OpenVideo { owner, title, reply: tx }).await.ok()?;
    rx.await.ok().flatten()
}

pub async fn run(shared: Arc<Shared>, owner: u64, aes_key: [u8; 16], scid: u64, title: String) {
    match stream(&shared, owner, aes_key, scid, title).await {
        Ok(()) => log::info!("mirror stream ended"),
        Err(e) => log::warn!("mirror stream: {e:#}"),
    }
    let _ = shared.ui.send(UiRequest::CloseVideo { owner: Some(owner) }).await;
}

async fn stream(shared: &Shared, owner: u64, aes_key: [u8; 16], scid: u64, title: String) -> Result<()> {
    let (mut sock, peer) = tokio::time::timeout(Duration::from_secs(30), shared.mirror_listener.accept())
        .await
        .context("sender never opened the mirror stream")??;
    let _ = sock.set_nodelay(true);
    log::info!("mirror stream connected from {peer}");

    let mut cipher = stream_cipher(&aes_key, scid)?;
    let mut appsrc = Some(open_video(shared, owner, title.clone()).await.context("could not open video output")?);
    // An app on this device (Plex) handing a video over takes the window;
    // the device keeps mirroring meanwhile, and gives up on the video too if
    // this stream ends. So it carries on without a window (still decrypting,
    // to keep the cipher in step) and reopens the window after the video.
    let device = peer.ip().to_canonical();
    let video_has_window = || shared.videos.lock().unwrap().contains(&device);

    let mut header = [0u8; 128];
    let mut pending_config: Option<Vec<u8>> = None;
    // The latest SPS/PPS, to start a reopened window with.
    let mut last_config: Option<Vec<u8>> = None;
    let mut bad_frames = 0u32;
    let mut frames = 0u64;
    let mut warned_decoder = false;
    loop {
        if let Err(e) = sock.read_exact(&mut header).await {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(());
            }
            return Err(e.into());
        }
        let size = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        if size > 32 * 1024 * 1024 {
            bail!("absurd mirror payload size {size}");
        }
        let mut payload = vec![0u8; size];
        sock.read_exact(&mut payload).await?;

        match header[4] {
            0x00 => {
                cipher.apply(&mut payload);
                if !avcc_to_annexb(&mut payload) {
                    bad_frames += 1;
                    if bad_frames == 1 || bad_frames.is_multiple_of(100) {
                        log::warn!("mirror frame failed to decrypt cleanly ({bad_frames} so far)");
                    }
                    continue;
                }
                let with_config = pending_config.is_some();
                let mut data = match pending_config.take() {
                    Some(mut cfg) => {
                        cfg.extend_from_slice(&payload);
                        cfg
                    }
                    None => payload,
                };
                frames += 1;
                if frames == 1 {
                    log::info!("first video frame decoded from stream");
                }
                if appsrc.is_none() {
                    if video_has_window() {
                        continue;
                    }
                    log::info!("the video ended; showing the mirrored screen again");
                    appsrc = Some(open_video(shared, owner, title.clone()).await.context("could not reopen video output")?);
                    if !with_config && let Some(cfg) = &last_config {
                        let mut d = cfg.clone();
                        d.extend_from_slice(&data);
                        data = d;
                    }
                }
                if let Some(src) = &appsrc
                    && src.push_buffer(gst::Buffer::from_mut_slice(data)).is_err() {
                    if !video_has_window() {
                        bail!("video pipeline stopped");
                    }
                    log::info!("a video from this device took the window; mirroring continues without it");
                    appsrc = None;
                }
            }
            0x01 => {
                let w = f32::from_le_bytes(header[56..60].try_into().unwrap());
                let h = f32::from_le_bytes(header[60..64].try_into().unwrap());
                let profile = payload.get(1).copied().unwrap_or(0);
                let level = payload.get(3).copied().unwrap_or(0);
                log::info!("video format: {w}x{h}, H.264 {} level {}.{}", profile_name(profile), level / 10, level % 10);
                if profile != 66 && !warned_decoder {
                    warned_decoder = true;
                    if let Some((dec, false)) = crate::video::h264_decoder() {
                        let msg = format!(
                            "Video will be corrupted: only {dec} (Baseline-only) is installed, \
                             but the sender uses H.264 {}. Install a full H.264 decoder (see README).",
                            profile_name(profile)
                        );
                        log::error!("{msg}");
                        let _ = shared.events.send(super::ReceiverEvent::Error(
                            "No H.264 High-profile decoder — video will be corrupted (see README)".into(),
                        ));
                    }
                }
                let cfg = parse_avcc_config(&payload)?;
                last_config = Some(cfg.clone());
                pending_config = Some(cfg);
            }
            // 0x02 heartbeat (old protocol), 0x05 streaming report plist.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_conversion() {
        let mut b = vec![0, 0, 0, 2, 0x65, 0xAA, 0, 0, 0, 1, 0x41];
        assert!(avcc_to_annexb(&mut b));
        assert_eq!(b, vec![0, 0, 0, 1, 0x65, 0xAA, 0, 0, 0, 1, 0x41]);
        let mut bad = vec![0, 0, 0, 9, 0x65];
        assert!(!avcc_to_annexb(&mut bad));
    }

    #[test]
    fn avcc_config() {
        // avcC: version, profile, compat, level, 0xff, 0xe1, spslen, sps, numpps, ppslen, pps
        let p = [1, 0x64, 0, 0x28, 0xff, 0xe1, 0, 3, 0x67, 0x64, 0x00, 1, 0, 2, 0x68, 0xee];
        let out = parse_avcc_config(&p).unwrap();
        assert_eq!(out, vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0, 0, 0, 1, 0x68, 0xee]);
    }

    #[test]
    fn stream_cipher_is_deterministic() {
        let mut a = vec![0u8; 20];
        let mut b = vec![0u8; 20];
        stream_cipher(&[3; 16], 12345).unwrap().apply(&mut a);
        stream_cipher(&[3; 16], 12345).unwrap().apply(&mut b);
        assert_eq!(a, b);
        let mut c = vec![0u8; 20];
        stream_cipher(&[3; 16], 12346).unwrap().apply(&mut c);
        assert_ne!(a, c);
    }
}
