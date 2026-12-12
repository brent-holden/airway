//! Where desktop audio goes: routing to AirPlay speakers, Apple TVs,
//! Chromecasts and Apple TVs playing through their video player; volume.

use super::*;
use airway::cast::stream::HTTP_PORT as CAST_STREAM_PORT;

impl Controller {
    pub(super) async fn set_targets(&mut self, targets: Vec<String>) {
        let before = self.view.targets.clone();
        if self.view.targets.is_empty() && !targets.is_empty() {
            // Remember where audio was going so we can put it back.
            if let Some(cur) = audio_out::default_sink().await
                && !audio_out::is_airway_sink(&cur) {
                self.cfg.local_sink = Some(cur);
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
        let nodes = std::mem::take(&mut airplay);
        self.view.audio_error = None;
        let mut sinks = match self.airplay_sinks(&nodes).await {
            Ok((s, failed)) => {
                for (n, _) in &failed {
                    self.view.failed.insert(n.clone());
                }
                if !failed.is_empty() {
                    let why: Vec<&str> = failed.iter().map(|(_, w)| w.as_str()).collect();
                    log::error!("AirPlay: {}", why.join("; "));
                    self.view.audio_error = Some(why.join("; "));
                    applied.retain(|n| !failed.iter().any(|(f, _)| f == n));
                }
                s
            }
            Err(e) => {
                log::error!("AirPlay password sink: {e:#}");
                self.view.audio_error = Some(format!("{e:#}"));
                applied.retain(|n| !self.needs_password.contains(n) && !self.is_paired_tv(n));
                nodes.iter().filter(|n| !self.needs_password.contains(*n) && !self.is_paired_tv(n)).cloned().collect()
            }
        };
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
        let sinks = routing_sinks(sinks, self.mirror_audio);
        match audio_out::apply(&sinks, self.cfg.local_sink.as_deref()).await {
            Ok(()) => self.view.targets = applied,
            Err(e) => {
                log::error!("audio routing: {e:#}");
                self.view.audio_error = Some(format!("{e:#}"));
            }
        }
        // Start/stop Cast sessions after routing so the stream is never
        // torn down while audio is still pointed at it.
        let selected: Vec<_> =
            casts.into_iter().filter(|c| self.view.targets.contains(&tray::cast_key(&c.id))).collect();
        let (sessions, unsynced) = discovery::plan(&selected, &self.view.casts);
        for (dev, covered) in &sessions {
            if covered.len() > 1 || dev.is_group() {
                log::info!("casting to group \"{}\" for synced playback on {} speakers", dev.name, covered.len());
            }
        }
        if !unsynced.is_empty() {
            log::info!("syncing independently-cast speakers: {}", unsynced.join(", "));
        }
        self.cast_cover = sessions.iter().map(|(d, c)| (d.id.clone(), c.clone())).collect();
        let cast_now: Vec<_> = sessions.into_iter().map(|(d, _)| d).collect();
        if let Err(e) = self.cast.sync(&cast_now).await {
            log::error!("chromecast: {e:#}");
            self.view.audio_error = Some(format!("Chromecast: {e:#}"));
        }
        let targets = self.view.targets.clone();
        self.view.cast_playing.retain(|k| targets.contains(k));
        self.cfg.audio_targets = self.view.targets.clone();
        self.cfg.save();
        // Speakers just added start at the volume they had last time.
        for key in targets.iter().filter(|k| !before.contains(k)) {
            if let Some(level) = self.volume_id(key).and_then(|id| self.cfg.volumes.get(&id).copied()) {
                log::info!("restoring {key}'s volume to {:.0}%", level * 100.0);
                self.set_volume(key, level).await;
            }
        }
    }

    /// A destination's identity for remembering its volume, stable across
    /// IP address changes: the Cast id, or an AirPlay device's id (from
    /// its advertised name), else its name.
    pub(super) fn volume_id(&self, key: &str) -> Option<String> {
        volume_id_for(key, self.view.devices.iter().find(|d| d.node == key))
    }

    /// Saves a destination's volume for next time.
    fn remember_volume(&mut self, key: &str, level: f64) {
        if let Some(id) = self.volume_id(key)
            && self.cfg.volumes.get(&id) != Some(&level)
        {
            self.cfg.volumes.insert(id, level);
            self.cfg.save();
        }
    }

    pub(super) async fn cast_event(&mut self, e: CastEvent) {
        match e {
            CastEvent::Playing { id } => {
                // A Chromecast fetched our stream: the firewall lets devices in.
                self.firewall_works().await;
                let covered = self.cast_cover.get(&id).cloned().unwrap_or_else(|| vec![id.clone()]);
                self.view.cast_playing.extend(covered.iter().map(|c| tray::cast_key(c)));
                // Back after dropping out.
                for c in &covered {
                    let key = tray::cast_key(c);
                    if self.dropped.remove(&key).is_some() {
                        log::info!("reconnected {key}");
                        self.view.audio_error = None;
                    }
                }
                self.view.reconnecting.retain(|k| self.dropped.contains_key(k));
            }
            CastEvent::Ended { id, name, reason } => {
                self.cast.ended(&id);
                let covered = self.cast_cover.remove(&id).unwrap_or_else(|| vec![id.clone()]);
                let keys: Vec<String> = covered.iter().map(|c| tray::cast_key(c)).collect();
                let was_playing = keys.iter().any(|k| self.view.cast_playing.contains(k));
                let retrying = keys.iter().any(|k| self.dropped.contains_key(k));
                if self.view.targets.iter().any(|k| keys.contains(k)) {
                    let t: Vec<String> = self.view.targets.iter().filter(|k| !keys.contains(k)).cloned().collect();
                    self.set_targets(t).await;
                }
                let Some(r) = reason else { return };
                match reconnect::cast_end(&r, was_playing, retrying) {
                    // It was playing and got lost: reconnect.
                    reconnect::CastEnd::Reconnect => {
                        log::info!("{name}: {r}");
                        self.view.audio_error = Some(format!("{name} dropped out ({r}); reconnecting…"));
                        self.note_dropped(&keys);
                    }
                    // Someone else chose: don't reconnect these.
                    reconnect::CastEnd::LeaveStopped => {
                        for k in &keys {
                            self.forget_dropped(Some(k));
                        }
                        self.view.audio_error = Some(format!("{name}: {r}"));
                    }
                    // It never started: say why (the firewall, usually).
                    reconnect::CastEnd::Failed => {
                        self.view.failed.extend(keys.iter().cloned());
                        let firewall = self.view.issues.iter().any(|i| i.fix.is_firewall());
                        self.view.audio_error = Some(if firewall && (r.contains("rejected the stream") || r.contains(&CAST_STREAM_PORT.to_string())) {
                            format!("{name} couldn't fetch the audio from this computer: the firewall blocks it. Use Fix Firewall…, then try again.")
                        } else {
                            format!("{name}: {r}")
                        });
                    }
                }
            }
            CastEvent::Volume { id, level } => {
                // (Changed on the device too: remember what it reports.)
                let covered = self.cast_cover.get(&id).cloned().unwrap_or_else(|| vec![id.clone()]);
                for c in covered {
                    let key = tray::cast_key(&c);
                    self.view.volumes.insert(key.clone(), level);
                    self.remember_volume(&key, level);
                }
            }
        }
    }

    /// The PipeWire sink audio for an AirPlay destination goes to: an Apple
    /// TV's own sink, a password speaker's sink, or the speaker's sink.
    pub(super) fn airplay_sink(&self, node: &str) -> String {
        if let Some(s) = self.ap2.get(node) {
            return s.sink.clone();
        }
        if let Some(s) = self.pw_sinks.get(node) {
            return s.node.clone();
        }
        node.to_string()
    }

    /// Sets a destination's volume: a Chromecast's own volume, or the
    /// PipeWire volume of an AirPlay destination's sink (which PipeWire
    /// passes on to AirPlay speakers, and applies to an Apple TV's audio).
    pub(super) async fn set_volume(&mut self, key: &str, level: f64) {
        let level = level.clamp(0.0, 1.0);
        self.remember_volume(key, level);
        if let Some(id) = key.strip_prefix("cast:") {
            // The session that covers this Chromecast (a group plays as one).
            let session = self.cast_cover.iter().find(|(_, m)| m.iter().any(|x| x == id)).map(|(s, _)| s.clone()).unwrap_or_else(|| id.to_string());
            self.cast.set_volume(&session, level);
            let covered = self.cast_cover.get(&session).cloned().unwrap_or_else(|| vec![id.to_string()]);
            for c in covered {
                self.view.volumes.insert(tray::cast_key(&c), level);
            }
        } else if let Some(s) = self.ap2.get(key) {
            // Apple TVs (and AirPlay 2 speakers): the device's own volume.
            if let Err(e) = s.set_volume(level).await {
                log::warn!("volume of {}: {e:#}", s.label);
            }
            self.view.volumes.insert(key.to_string(), level);
        } else {
            let sink = self.airplay_sink(key);
            let pct = format!("{}%", (level * 100.0).round() as u32);
            if let Err(e) = audio_out::pactl(&["set-sink-volume", &sink, &pct]).await {
                log::warn!("volume of {sink}: {e:#}");
            }
            self.view.volumes.insert(key.to_string(), level);
        }
    }

    /// Reads the AirPlay destinations' volumes back (they change with the
    /// volume keys too). Chromecasts report theirs themselves.
    pub(super) async fn refresh_volumes(&mut self) {
        let targets = self.view.targets.clone();
        self.view.volumes.retain(|k, _| targets.contains(k));
        let airplay: Vec<String> = targets.iter().filter(|t| !t.starts_with("cast:") && !self.tv_streams.contains_key(*t)).cloned().collect();
        for t in &airplay {
            if let Some(s) = self.ap2.get(t) {
                self.view.volumes.insert(t.clone(), s.volume());
                continue;
            }
            let sink = self.airplay_sink(t);
            if let Ok(out) = audio_out::pactl(&["get-sink-volume", &sink]).await
                && let Some(v) = audio_out::parse_volume(&out) {
                self.view.volumes.insert(t.clone(), v);
                // (Volume keys change it too: remember that.)
                self.remember_volume(t, v);
            }
        }
    }

    /// An Apple TV we hold a pairing for (streams via paired AirPlay 2).
    pub(super) fn is_paired_tv(&self, node: &str) -> bool {
        self.view
            .devices
            .iter()
            .find(|d| d.node == node)
            .filter(|d| airplay_video::is_video_device(d))
            .and_then(airplay_video::device_id)
            .is_some_and(|id| self.pairings.get(&id).is_some())
    }

    /// Whether an Apple TV's audio plays through its video player (Settings
    /// → Apple TV Audio).
    pub(super) fn tv_player_audio(&self, node: &str) -> bool {
        self.view
            .devices
            .iter()
            .find(|d| d.node == node)
            .and_then(airplay_video::device_id)
            .is_some_and(|id| self.cfg.tv_player_audio.contains(&id))
    }

    /// Has an Apple TV play the Chromecast MP3 stream in its video player
    /// (the route mirroring's sound takes, which works when the TV's sound
    /// goes to a Bluetooth speaker; AirPlay 2 realtime audio doesn't).
    pub(super) async fn start_tv_stream(&mut self, node: &str) -> Result<()> {
        let (dev, addr, iface, id) = self.tv(node)?;
        let addr = airplay_video::reachable(addr, &dev).await;
        let cred = self.pairings.get(&id).cloned().ok_or_else(|| anyhow::anyhow!("not paired"))?;
        let url = self.cast.stream_url(addr.ip(), iface.as_deref().unwrap_or("")).await?;
        let pw = self.saved_password(&dev);
        log::info!("{} plays audio through its video player: {url}", dev.label);
        let sess = session::PlaySession::start(addr, iface.as_deref(), &cred, &url, &self.cfg.receiver_name, pw.as_deref()).await;
        let sess = match sess {
            Ok(s) => s,
            Err(e) => {
                self.cast.revoke(addr.ip());
                self.cast.set_external(self.tv_streams.len()).await;
                return Err(e);
            }
        };
        self.tv_streams.insert(node.to_string(), (sess, addr.ip()));
        self.cast.set_external(self.tv_streams.len()).await;
        Ok(())
    }

    pub(super) async fn stop_tv_stream(&mut self, node: &str) {
        if let Some((sess, ip)) = self.tv_streams.remove(node) {
            sess.stop().await;
            self.cast.revoke(ip);
        }
        self.cast.set_external(self.tv_streams.len()).await;
    }

    /// Speakers streamed with AirPlay 2 (transient pairing) rather than
    /// PipeWire's older AirPlay: those that refuse the older one (HomePods
    /// and Macs on version 27), and every AirPlay speaker with the
    /// low-latency setting on.
    pub(super) fn wants_airplay2(&self, node: &str) -> bool {
        let Some(dev) = self.view.devices.iter().find(|d| d.node == node) else { return false };
        if airplay_video::is_video_device(dev) || airplay_video::is_url_receiver(dev) {
            return false;
        }
        self.ap2_speakers.contains(node) || self.cfg.airplay2_speakers
    }

    pub(super) async fn start_airplay2_speaker(&mut self, node: &str) -> Result<airplay_video::audio::Ap2Sink> {
        let dev = self.view.devices.iter().find(|d| d.node == node).cloned().ok_or_else(|| anyhow::anyhow!("speaker not found"))?;
        let ip = dev.ip.ok_or_else(|| anyhow::anyhow!("no address for {}", dev.label))?;
        let id = airplay_video::device_id(&dev).unwrap_or_else(|| node.trim_start_matches("raop_sink.").replace(|c: char| !c.is_ascii_alphanumeric(), ""));
        let iface = airway::net::route_iface(ip)
            .filter(|i| !i.starts_with("tailscale") && !i.starts_with("wg") && !i.starts_with("tun"))
            .or(airway::net::default_route().map(|(i, _)| i));
        let pw = self.saved_password(&dev);
        log::info!("streaming to {} with AirPlay 2", dev.label);
        let sink = airplay_video::audio::Ap2Sink::start(
            std::net::SocketAddr::new(ip, dev.port),
            iface.as_deref(),
            None,
            &id,
            &dev.label,
            &self.cfg.receiver_name,
            pw.as_deref(),
        )
        .await?;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        Ok(sink)
    }

    pub(super) fn saved_password(&self, dev: &audio_out::AirPlaySink) -> Option<String> {
        let name = raop_password::raop_name(dev.args.as_ref()?)?;
        self.passwords.get(&name).map(str::to_string)
    }

    /// Sink names to route to for the selected AirPlay nodes, starting
    /// password-enabled sinks where needed and stopping unused ones.
    /// Returns the sinks to route to, and the nodes that couldn't start with why.
    pub(super) async fn airplay_sinks(&mut self, nodes: &[String]) -> Result<(Vec<String>, Vec<(String, String)>)> {
        self.pw_sinks.retain(|node, s| nodes.contains(node) && s.alive());
        // Paired Apple TVs no longer selected (or dead) are torn down.
        let gone: Vec<String> = self.ap2.iter().filter(|(n, s)| !nodes.contains(n) || !s.alive()).map(|(n, _)| n.clone()).collect();
        for n in gone {
            if let Some(s) = self.ap2.remove(&n) {
                s.stop().await;
            }
        }
        // Apple TVs playing through their video player, no longer selected.
        let gone: Vec<String> = self.tv_streams.keys().filter(|n| !nodes.contains(n)).cloned().collect();
        for n in gone {
            self.stop_tv_stream(&n).await;
        }
        let mut out = vec![];
        let mut failed: Vec<(String, String)> = vec![];
        for node in nodes {
            if self.is_paired_tv(node) && self.tv_player_audio(node) {
                if !self.tv_streams.contains_key(node)
                    && let Err(e) = self.start_tv_stream(node).await {
                    let label = self.view.devices.iter().find(|d| &d.node == node).map(|d| d.label.clone()).unwrap_or_default();
                    failed.push((node.clone(), format!("{label}: {e:#}")));
                    continue;
                }
                if !out.iter().any(|s| s == CAST_SINK) {
                    out.push(CAST_SINK.to_string());
                }
                continue;
            }
            if let Some(s) = self.ap2.get(node) {
                out.push(s.sink.clone());
                continue;
            }
            if self.is_paired_tv(node) {
                let (dev, addr, iface, id) = self.tv(node)?;
                let cred = self.pairings.get(&id).cloned().unwrap();
                let pw = self.saved_password(&dev);
                let sink = match airplay_video::audio::Ap2Sink::start(addr, iface.as_deref(), Some(&cred), &id, &dev.label, &self.cfg.receiver_name, pw.as_deref()).await {
                    Ok(s) => s,
                    Err(e) => {
                        // Skip just this TV (its plain RAOP sink would be refused
                        // too) and keep the other destinations playing.
                        if let Some(p) = e.downcast_ref::<session::PasswordRequired>() {
                            let wrong = p.wrong;
                            self.ask_password(node, &dev.label, wrong, AfterPair::Audio).await;
                            failed.push((node.clone(), format!("{} needs its AirPlay password", dev.label)));
                        } else {
                            failed.push((node.clone(), format!("{}: {e:#}", dev.label)));
                        }
                        continue;
                    }
                };
                // Give PipeWire a moment to publish the new sink.
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                out.push(sink.sink.clone());
                self.ap2.insert(node.clone(), sink);
                continue;
            }
            if self.wants_airplay2(node) {
                match self.start_airplay2_speaker(node).await {
                    Ok(sink) => {
                        out.push(sink.sink.clone());
                        self.ap2.insert(node.clone(), sink);
                        continue;
                    }
                    Err(e) if self.ap2_speakers.contains(node) => {
                        // It refuses the older AirPlay too: nothing to fall back to.
                        let label = self.view.devices.iter().find(|d| &d.node == node).map(|d| d.label.clone()).unwrap_or_default();
                        failed.push((node.clone(), format!("{label}: {e:#}")));
                        continue;
                    }
                    Err(e) => log::info!("AirPlay 2 to {node} failed ({e:#}); using the older AirPlay"),
                }
            }
            if !self.needs_password.contains(node) {
                out.push(node.clone());
                continue;
            }
            if let Some(s) = self.pw_sinks.get(node) {
                out.push(s.node.clone());
                continue;
            }
            let dev = self.view.devices.iter().find(|d| &d.node == node).cloned();
            let (Some(dev), Some(pw)) = (dev.clone(), dev.as_ref().and_then(|d| self.saved_password(d))) else {
                anyhow::bail!("no saved password for this speaker");
            };
            let args = dev.args.clone().ok_or_else(|| anyhow::anyhow!("speaker details unavailable"))?;
            let sink = PasswordSink::start(&args, &dev.label, &pw).await?;
            out.push(sink.node.clone());
            self.pw_sinks.insert(node.clone(), sink);
        }
        Ok((out, failed))
    }
}

/// How a destination's volume is remembered: Cast ids are stable; AirPlay
/// devices by their id (the MAC in their advertised name), which survives
/// an IP change (their PipeWire node name doesn't), else by name.
pub(super) fn volume_id_for(key: &str, dev: Option<&audio_out::AirPlaySink>) -> Option<String> {
    if key.starts_with("cast:") {
        return Some(key.to_string());
    }
    let dev = dev?;
    Some(match airplay_video::device_id(dev) {
        Some(id) => format!("airplay:{}", id.to_ascii_lowercase()),
        None => format!("airplay-name:{}", dev.label),
    })
}

/// The sinks audio is routed to: each once, plus the mirroring stream's
/// while mirroring (the TVs keep the sound alongside any speakers).
pub(super) fn routing_sinks(mut sinks: Vec<String>, mirroring: bool) -> Vec<String> {
    if mirroring {
        sinks.push(capture::MIRROR_SINK.to_string());
    }
    let mut seen = std::collections::HashSet::new();
    sinks.retain(|s| seen.insert(s.clone()));
    sinks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_identity() {
        assert_eq!(volume_id_for("cast:abc", None).as_deref(), Some("cast:abc"));
        assert_eq!(volume_id_for("raop_sink.x", None), None);
        let mut dev = audio_out::AirPlaySink {
            node: "raop_sink.Kitchen.local.192.168.0.9.7000".into(),
            label: "Kitchen".into(),
            ip: None,
            port: 7000,
            model: "LG".into(),
            args: None,
        };
        // No advertised id: remembered by name.
        assert_eq!(volume_id_for(&dev.node, Some(&dev)).as_deref(), Some("airplay-name:Kitchen"));
        // With one (the MAC before '@' in its RAOP name): by id, whatever
        // its address or node name.
        dev.args = Some(serde_json::json!({"raop.name": "A1B2C3D4E5F6@Kitchen"}));
        assert_eq!(volume_id_for(&dev.node, Some(&dev)).as_deref(), Some("airplay:a1b2c3d4e5f6"));
        dev.node = "raop_sink.Kitchen.local.192.168.0.77.7000".into();
        assert_eq!(volume_id_for(&dev.node, Some(&dev)).as_deref(), Some("airplay:a1b2c3d4e5f6"));
    }

    #[test]
    fn routing() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Chromecasts and Apple TVs playing through their video player share
        // one stream sink: listed once.
        assert_eq!(routing_sinks(s(&[CAST_SINK, "raop.k", CAST_SINK]), false), s(&[CAST_SINK, "raop.k"]));
        // Mirroring keeps its sink in the mix...
        assert_eq!(routing_sinks(s(&["raop.k"]), true), s(&["raop.k", capture::MIRROR_SINK]));
        // ...even with no speakers.
        assert_eq!(routing_sinks(vec![], true), s(&[capture::MIRROR_SINK]));
        assert!(routing_sinks(vec![], false).is_empty());
    }
}
