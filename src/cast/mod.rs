//! Chromecast / Google Cast audio output.

pub mod discovery;
pub mod protocol;
pub mod stream;

use anyhow::{Context, Result, bail};
use discovery::CastDevice;
use protocol::{NS_CONNECTION, NS_HEARTBEAT, NS_MEDIA, NS_RECEIVER};
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use stream::Streamer;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// Google's Default Media Receiver app.
const DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";
const SENDER: &str = "sender-airway";

#[derive(Debug, Clone)]
pub enum CastEvent {
    Playing { id: String },
    /// The session ended: failure, or another app took over the device.
    Ended { id: String, name: String, reason: Option<String> },
    /// The device's volume (0.0-1.0), as it reports it.
    Volume { id: String, level: f64 },
}

struct Session {
    device: CastDevice,
    stop: Option<oneshot::Sender<()>>,
    volume: mpsc::UnboundedSender<f64>,
    task: JoinHandle<()>,
}

pub struct CastManager {
    streamer: Option<Streamer>,
    /// Apple TVs playing the stream through their video player: the
    /// stream must stay up for them even with no Cast sessions.
    external: usize,
    sessions: HashMap<String, Session>,
    events: mpsc::UnboundedSender<CastEvent>,
}

impl CastManager {
    pub fn new(events: mpsc::UnboundedSender<CastEvent>) -> Self {
        Self { streamer: None, external: 0, sessions: HashMap::new(), events }
    }

    /// Make sure the null sink + encoder + HTTP server are up (call before
    /// routing audio to `stream::CAST_SINK`).
    pub async fn ensure_stream(&mut self) -> Result<()> {
        if self.streamer.is_none() {
            self.streamer = Some(Streamer::start().await?);
        }
        Ok(())
    }

    /// Start/stop sessions so exactly `wanted` are casting.
    pub async fn sync(&mut self, wanted: &[CastDevice]) -> Result<()> {
        let stale: Vec<String> =
            self.sessions.keys().filter(|id| !wanted.iter().any(|d| &d.id == *id)).cloned().collect();
        for id in stale {
            self.stop_session(&id).await;
        }
        for dev in wanted {
            if self.sessions.contains_key(&dev.id) {
                continue;
            }
            self.ensure_stream().await?;
            let streamer = self.streamer.as_ref().unwrap();
            let url = streamer.url_for(dev.addr, &dev.iface).await?;
            streamer.hub.names.lock().unwrap().insert(dev.addr, dev.name.clone());
            let hub = streamer.hub.clone();
            log::debug!("stream URL for {}: {url}", dev.name);
            let (stop_tx, stop_rx) = oneshot::channel();
            let (vol_tx, vol_rx) = mpsc::unbounded_channel();
            let task = tokio::spawn(run_session(dev.clone(), url, self.events.clone(), stop_rx, vol_rx, hub));
            self.sessions.insert(dev.id.clone(), Session { device: dev.clone(), stop: Some(stop_tx), volume: vol_tx, task });
        }
        self.stop_if_unused().await;
        Ok(())
    }

    async fn stop_if_unused(&mut self) {
        if self.sessions.is_empty() && self.external == 0 {
            if let Some(s) = self.streamer.take() {
                s.stop().await;
            }
        }
    }

    /// The stream's URL for a non-Cast player (an Apple TV playing it in its
    /// video player), starting the stream if needed.
    pub async fn stream_url(&mut self, device: IpAddr, iface: &str) -> Result<String> {
        self.ensure_stream().await?;
        self.streamer.as_ref().unwrap().url_for(device, iface).await
    }

    /// Stops serving the stream to a non-Cast player.
    pub fn revoke(&self, device: IpAddr) {
        if let Some(s) = &self.streamer {
            s.revoke(device);
        }
    }

    /// How many non-Cast players use the stream (it stops when none do and
    /// no Chromecast is casting).
    pub async fn set_external(&mut self, n: usize) {
        self.external = n;
        self.stop_if_unused().await;
    }

    /// Sets a casting device's volume (0.0-1.0).
    pub fn set_volume(&self, id: &str, level: f64) {
        if let Some(s) = self.sessions.get(id) {
            let _ = s.volume.send(level.clamp(0.0, 1.0));
        }
    }

    /// Forget a session that ended on its own.
    pub fn ended(&mut self, id: &str) {
        if let Some(s) = self.sessions.remove(id) {
            if let Some(st) = &self.streamer {
                st.revoke(s.device.addr);
            }
        }
    }

    async fn stop_session(&mut self, id: &str) {
        if let Some(mut s) = self.sessions.remove(id) {
            if let Some(tx) = s.stop.take() {
                let _ = tx.send(());
            }
            // Give it a moment to send STOP to the device.
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut s.task).await;
            s.task.abort();
            if let Some(st) = &self.streamer {
                st.revoke(s.device.addr);
            }
        }
    }

    pub async fn shutdown(&mut self) {
        let _ = self.sync(&[]).await;
    }
}

async fn run_session(
    dev: CastDevice,
    url: String,
    events: mpsc::UnboundedSender<CastEvent>,
    stop: oneshot::Receiver<()>,
    volume: mpsc::UnboundedReceiver<f64>,
    hub: std::sync::Arc<stream::SyncHub>,
) {
    let reason = match session(&dev, &url, &events, stop, volume, &hub).await {
        Ok(None) => return, // we stopped it
        Ok(Some(r)) => Some(r),
        Err(e) => Some(format!("{e:#}")),
    };
    if let Some(r) = &reason {
        log::warn!("cast to {}: {r}", dev.name);
    }
    let _ = events.send(CastEvent::Ended { id: dev.id.clone(), name: dev.name.clone(), reason });
}

/// Returns Ok(None) when stopped by us, Ok(Some(reason)) when the device
/// ended the session.
async fn session(
    dev: &CastDevice,
    url: &str,
    events: &mpsc::UnboundedSender<CastEvent>,
    mut stop: oneshot::Receiver<()>,
    mut volume: mpsc::UnboundedReceiver<f64>,
    hub: &stream::SyncHub,
) -> Result<Option<String>> {
    let addr = SocketAddr::new(dev.addr, dev.port);
    log::info!("casting to {} ({}) at {addr}", dev.name, dev.model);
    let (mut w, mut rx) = protocol::connect(addr, Some(&dev.iface)).await.with_context(|| format!("connecting to {}", dev.name))?;
    let mut req = 1u64;
    let mut next_req = || {
        req += 1;
        req
    };
    w.send(SENDER, "receiver-0", NS_CONNECTION, &json!({"type": "CONNECT"})).await?;
    w.send(SENDER, "receiver-0", NS_RECEIVER, &json!({"type": "LAUNCH", "appId": DEFAULT_MEDIA_RECEIVER, "requestId": next_req()}))
        .await?;

    let mut transport: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut loaded = false;
    let mut playing = false;
    let mut ping = tokio::time::interval(Duration::from_secs(5));
    // Playback position reports feed multi-speaker synchronisation.
    let mut position = tokio::time::interval(Duration::from_secs(2));
    let mut media_session: Option<u64> = None;
    let launch_deadline = tokio::time::Instant::now() + Duration::from_secs(20);

    loop {
        tokio::select! {
            _ = &mut stop => {
                if let Some(sid) = &session_id {
                    let _ = w.send(SENDER, "receiver-0", NS_RECEIVER, &json!({"type": "STOP", "sessionId": sid, "requestId": next_req()})).await;
                }
                log::info!("stopped casting to {}", dev.name);
                return Ok(None);
            }
            Some(level) = volume.recv() => {
                w.send(SENDER, "receiver-0", NS_RECEIVER, &json!({"type": "SET_VOLUME", "volume": {"level": level}, "requestId": next_req()})).await?;
            }
            _ = position.tick(), if playing => {
                if let (Some(tid), Some(ms)) = (&transport, media_session) {
                    w.send(SENDER, tid, NS_MEDIA, &json!({"type": "GET_STATUS", "requestId": next_req(), "mediaSessionId": ms})).await?;
                }
            }
            _ = ping.tick() => {
                w.send(SENDER, "receiver-0", NS_HEARTBEAT, &json!({"type": "PING"})).await?;
                if !loaded && tokio::time::Instant::now() > launch_deadline {
                    bail!("device didn't start the media receiver");
                }
            }
            msg = rx.recv() => {
                let Some(msg) = msg else { bail!("connection to {} lost", dev.name) };
                let j = msg.json();
                let ty = j["type"].as_str().unwrap_or("");
                if ty != "PING" && ty != "PONG" {
                    log::debug!("{} <- [{}] {}", dev.name, msg.namespace.rsplit('.').next().unwrap_or(""), msg.payload);
                }
                match (msg.namespace.as_str(), ty) {
                    (NS_HEARTBEAT, "PING") => {
                        w.send(SENDER, &msg.source, NS_HEARTBEAT, &json!({"type": "PONG"})).await?;
                    }
                    (NS_RECEIVER, "RECEIVER_STATUS") => {
                        if let Some(level) = j["status"]["volume"]["level"].as_f64() {
                            let _ = events.send(CastEvent::Volume { id: dev.id.clone(), level });
                        }
                        let apps = j["status"]["applications"].as_array().cloned().unwrap_or_default();
                        let ours = apps.iter().find(|a| a["appId"] == DEFAULT_MEDIA_RECEIVER);
                        match ours {
                            Some(app) => {
                                let sid = app["sessionId"].as_str().map(str::to_string);
                                if loaded && session_id.is_some() && sid != session_id {
                                    return Ok(Some("another device started casting".into()));
                                }
                                if !loaded {
                                    let tid = app["transportId"].as_str().context("no transportId")?.to_string();
                                    w.send(SENDER, &tid, NS_CONNECTION, &json!({"type": "CONNECT"})).await?;
                                    w.send(SENDER, &tid, NS_MEDIA, &json!({
                                        "type": "LOAD",
                                        "requestId": next_req(),
                                        "autoplay": true,
                                        "currentTime": 0,
                                        "media": {
                                            "contentId": url,
                                            "contentType": "audio/mpeg",
                                            "streamType": "LIVE",
                                            "metadata": {
                                                "metadataType": 3,
                                                "title": "Desktop audio",
                                                "artist": "Airway",
                                            }
                                        }
                                    })).await?;
                                    transport = Some(tid);
                                    session_id = sid;
                                    loaded = true;
                                }
                            }
                            None if loaded => return Ok(Some("casting was stopped on the device".into())),
                            None => {}
                        }
                    }
                    (NS_RECEIVER, "LAUNCH_ERROR") => bail!("launch failed: {}", j["reason"].as_str().unwrap_or("unknown")),
                    (NS_MEDIA, "MEDIA_STATUS") => {
                        if let Some(st) = j["status"].as_array().and_then(|a| a.first()) {
                            let state = st["playerState"].as_str().unwrap_or("");
                            if let Some(ms) = st["mediaSessionId"].as_u64() {
                                media_session = Some(ms);
                            }
                            if let (Some(t), "PLAYING") = (st["currentTime"].as_f64(), state) {
                                hub.status.lock().unwrap().insert(dev.addr, (t, std::time::Instant::now()));
                            }
                            log::debug!("{}: {state}", dev.name);
                            if state == "PLAYING" && !playing {
                                playing = true;
                                log::info!("{} is playing", dev.name);
                                let _ = events.send(CastEvent::Playing { id: dev.id.clone() });
                            }
                            if state == "IDLE" && playing {
                                let why = st["idleReason"].as_str().unwrap_or("stopped");
                                return Ok(Some(format!("playback ended ({why})")));
                            }
                            if state == "IDLE" && st["idleReason"] == "ERROR" {
                                bail!("device couldn't play the stream (is port {} open in the firewall?)", stream::HTTP_PORT);
                            }
                        }
                    }
                    (NS_MEDIA, "LOAD_FAILED") | (NS_MEDIA, "LOAD_CANCELLED") => {
                        bail!("device rejected the stream ({ty}); check that port {} is reachable", stream::HTTP_PORT)
                    }
                    (NS_CONNECTION, "CLOSE") if Some(&msg.source) == transport.as_ref() => {
                        return Ok(Some("casting was stopped on the device".into()));
                    }
                    _ => {}
                }
            }
        }
    }
}
