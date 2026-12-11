//! Screen mirroring to one or more TVs from a single capture.

use super::*;

impl Controller {
    /// Starts mirroring to an Apple TV or another Airway (pairing first if
    /// needed). While already mirroring, the TV joins the same stream.
    pub(super) async fn mirror_to(&mut self, node: String) -> Result<()> {
        if self.mirror.as_ref().is_some_and(|m| m.tvs.iter().any(|t| t.node == node)) {
            return Ok(());
        }
        let (dev, addr, iface, id) = self.tv(&node)?;
        let addr = airplay_video::reachable(addr, &dev).await;
        let ip = addr.ip();
        // Another Airway (or an old Apple TV) plays a URL: no pairing.
        let url_receiver = airplay_video::is_url_receiver(&dev);
        let cred = match self.pairings.get(&id).cloned() {
            _ if url_receiver => None,
            Some(c) => Some(c),
            // First time: the TV shows a PIN; ask for it, then come back here.
            None => return self.begin_pairing(node, AfterPair::Mirror).await,
        };

        self.view.mirroring.retain(|(n, _)| *n != node);
        self.view.mirroring.push((node.clone(), false));
        self.view.mirror_failed = None;
        self.view.mirror_error = None;
        self.push_view().await;
        if self.mirror.is_none() {
            let cast = capture::pick_screen().await?;
            // Desktop audio goes to the TVs with the picture. Clear leftovers
            // first (e.g. from a crash): with duplicates, audio and the encoder
            // can end up on different sinks and the TV gets no sound.
            unload_mirror_sinks().await;
            let _ = audio_out::pactl(&[
                "load-module",
                "module-null-sink",
                &format!("sink_name={}", capture::MIRROR_SINK),
                "sink_properties=device.description=Screen-mirroring",
                "rate=48000",
                "channels=2",
            ])
            .await;
            // The sound moves to the TVs: speakers stop (and come back when
            // mirroring ends, unless others are picked meanwhile).
            let prev_targets = self.view.targets.clone();
            self.mirror_audio = true;
            self.forget_dropped(None);
            self.set_targets(vec![]).await;
            let cap = match capture::Mirror::start_with(Some(cast), false, iface.as_deref().unwrap_or(""), self.cfg.mirror_quality).await {
                Ok(c) => c,
                Err(e) => {
                    self.restore_after_mirror(prev_targets).await;
                    return Err(e);
                }
            };
            if let Err(e) = cap.wait_ready().await {
                cap.stop();
                self.restore_after_mirror(prev_targets).await;
                return Err(e);
            }
            self.mirror = Some(MirrorState { capture: cap, prev_targets, tvs: vec![] });
        }
        let m = self.mirror.as_ref().unwrap();
        let local = iface.as_deref().and_then(|i| airway::net::iface_addr(i, ip)).unwrap_or(ip);
        let url = m.capture.url_for(ip, local);
        log::info!("mirroring to {} via {url}", dev.label);
        let pw = self.saved_password(&dev);
        let started = match &cred {
            Some(cred) => session::PlaySession::start(addr, iface.as_deref(), cred, &url, &self.cfg.receiver_name, pw.as_deref())
                .await
                .map(session::Mirroring::Tv),
            None => session::UrlSession::start(addr, iface.as_deref(), &url, &self.cfg.receiver_name, pw.as_deref())
                .await
                .map(session::Mirroring::Url),
        };
        let sess = match started {
            Ok(s) => s,
            Err(e) => {
                self.view.mirroring.retain(|(n, _)| *n != node);
                if let Some(m) = &self.mirror {
                    m.capture.forget(ip);
                }
                self.stop_mirror_if_idle().await;
                if let Some(p) = e.downcast_ref::<session::PasswordRequired>() {
                    self.ask_password(&node, &dev.label, p.wrong, AfterPair::Mirror).await;
                    return Ok(());
                }
                return Err(e);
            }
        };
        // Stay 🟡 until the TV has actually fetched video and is playing
        // (checked every tick); "accepted the request" isn't "working".
        self.mirror.as_mut().unwrap().tvs.push(MirrorTv {
            session: sess,
            node,
            label: dev.label.clone(),
            ip,
            started: std::time::Instant::now(),
            confirmed: false,
        });
        Ok(())
    }

    /// 🟡 → 🟢 once a TV has fetched video and reports playing; 🔴 with the
    /// reason if that hasn't happened within MIRROR_CONFIRM (that TV only).
    pub(super) async fn check_mirror(&mut self) {
        let firewall_blocked = self.view.issues.iter().any(|i| i.fix == diagnose::Fix::Firewall);
        let firewall_maybe = self.view.issues.iter().any(|i| i.fix == diagnose::Fix::FirewallMaybe);
        let Some(m) = self.mirror.as_mut() else { return };
        let mut confirmed_now = false;
        let mut failed: Vec<(String, String, bool)> = vec![];
        for t in m.tvs.iter_mut().filter(|t| !t.confirmed) {
            let (connected, segments) = m.capture.fetched(t.ip);
            if segments > 0 && t.session.has_played() {
                t.confirmed = true;
                confirmed_now = true;
                log::info!("mirroring to {} confirmed ({segments} segments fetched)", t.label);
                if let Some(e) = self.view.mirroring.iter_mut().find(|(n, _)| *n == t.node) {
                    e.1 = true;
                }
                continue;
            }
            if t.started.elapsed() < MIRROR_CONFIRM {
                continue;
            }
            let label = &t.label;
            let why = if !connected {
                if firewall_maybe {
                    format!("{label} couldn't reach this computer to fetch the stream: the firewall (ufw) is probably blocking it. Use Fix Firewall…, then try again.")
                } else if firewall_blocked {
                    format!("{label} couldn't reach this computer to fetch the stream: the firewall blocks it. Use Fix Firewall…, then try again.")
                } else {
                    format!("{label} couldn't reach this computer to fetch the stream (TCP port {}). Check the firewall, or a VPN routing your network.", capture::HLS_PORT)
                }
            } else if segments == 0 {
                format!("{label} connected but didn't fetch any video. Try again.")
            } else {
                format!("{label} received the stream but didn't start playing. Try again.")
            };
            failed.push((t.node.clone(), why, connected));
        }
        if confirmed_now {
            self.view.mirror_error = None;
            self.firewall_works().await;
        }
        for (node, why, connected) in failed {
            log::warn!("screen mirroring failed: {why}");
            if !connected && self.cfg.firewall_verified.take().is_some() {
                // It couldn't reach us after all: forget any earlier
                // evidence that the firewall lets devices in.
                self.cfg.save();
            }
            self.stop_mirror_to(&node).await;
            self.view.mirror_failed = Some(node);
            self.view.mirror_error = Some(why);
        }
    }

    /// Puts desktop audio back after mirroring: on the speakers picked
    /// while mirroring, else on those playing before it started.
    pub(super) async fn restore_after_mirror(&mut self, prev: Vec<String>) {
        self.mirror_audio = false;
        let t = targets_after_mirror(&self.view.targets, prev);
        self.set_targets(t).await;
        unload_mirror_sinks().await;
    }

    /// Stops mirroring to every TV.
    pub(super) async fn stop_mirror(&mut self) {
        self.view.mirroring.clear();
        if let Some(m) = self.mirror.take() {
            log::info!("stopping screen mirroring");
            for t in m.tvs {
                t.session.stop().await;
            }
            m.capture.stop();
            self.restore_after_mirror(m.prev_targets).await;
        }
    }

    /// Stops mirroring to one TV; the others keep going.
    pub(super) async fn stop_mirror_to(&mut self, node: &str) {
        self.view.mirroring.retain(|(n, _)| n != node);
        if let Some(m) = self.mirror.as_mut()
            && let Some(i) = m.tvs.iter().position(|t| t.node == node) {
            let t = m.tvs.remove(i);
            log::info!("stopping screen mirroring to {}", t.label);
            m.capture.forget(t.ip);
            t.session.stop().await;
        }
        self.stop_mirror_if_idle().await;
    }

    /// Ends the capture once no TV is watching.
    pub(super) async fn stop_mirror_if_idle(&mut self) {
        if self.mirror.as_ref().is_some_and(|m| m.tvs.is_empty()) {
            self.stop_mirror().await;
        }
    }
}

/// Removes every screen-mirroring null sink (ours, current or left over).
pub(super) async fn unload_mirror_sinks() {
    let mods = audio_out::pactl(&["list", "short", "modules"]).await.unwrap_or_default();
    for l in mods.lines().filter(|l| l.contains(&format!("sink_name={}", capture::MIRROR_SINK))) {
        if let Some(id) = l.split_whitespace().next() {
            let _ = audio_out::pactl(&["unload-module", id]).await;
        }
    }
}

/// Where audio goes when mirroring ends: the speakers picked while
/// mirroring, else those playing before it started.
pub(super) fn targets_after_mirror(current: &[String], before: Vec<String>) -> Vec<String> {
    if current.is_empty() { before } else { current.to_vec() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_after_mirroring() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Nothing picked meanwhile: back to what played before.
        assert_eq!(targets_after_mirror(&[], s(&["kitchen"])), s(&["kitchen"]));
        // Picked during mirroring: those stay (the old bug stopped them).
        assert_eq!(targets_after_mirror(&s(&["cast:hub"]), s(&[])), s(&["cast:hub"]));
        assert_eq!(targets_after_mirror(&s(&["cast:hub"]), s(&["kitchen"])), s(&["cast:hub"]));
    }
}
