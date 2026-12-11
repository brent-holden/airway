//! Self-diagnosis: firewall and network problems, AirPlay speakers
//! that refuse this computer.

use super::*;

impl Controller {
    /// Identifies the current network (default-route interface and gateway),
    /// for remembering that the firewall lets devices in on it.
    pub(super) async fn network_key(&self) -> Option<String> {
        diagnose::lan().await.map(|(dev, gw)| format!("{dev}/{}", gw.map(|g| g.to_string()).unwrap_or_default()))
    }

    /// A device just streamed from this computer, so the firewall lets them
    /// in on this network: drop the "may block" warning (ufw systems).
    pub(super) async fn firewall_works(&mut self) {
        let key = self.network_key().await;
        if key.is_some() && self.cfg.firewall_verified != key {
            self.cfg.firewall_verified = key;
            self.cfg.save();
            self.refresh_issues().await;
        }
    }

    /// Re-run firewall/routing diagnosis and fold in refused AirPlay speakers.
    pub(super) async fn refresh_issues(&mut self) {
        let verified = self.cfg.firewall_verified.is_some() && self.cfg.firewall_verified == self.network_key().await;
        let inp = diagnose::Inputs {
            receiver_on: self.receiver.is_some(),
            verified,
            airplay: self.view.devices.iter().filter_map(|d| Some((d.label.clone(), d.ip?))).collect(),
            video: self
                .view
                .devices
                .iter()
                .filter(|d| airplay_video::is_video_device(d))
                .filter_map(|d| Some((d.label.clone(), d.ip?)))
                .collect(),
            cast: self.view.casts.iter().map(|d| (d.name.clone(), d.addr)).collect(),
        };
        let mut issues = diagnose::firewall_issues(&inp).await;
        // The firewall just went from blocking to open: devices missed while
        // it blocked mDNS won't show up until something asks again.
        let fw_blocked = issues.iter().any(|i| i.fix.is_firewall());
        if self.fw_was_blocked && !fw_blocked {
            log::info!("firewall opened; looking for AirPlay devices again");
            audio_out::rediscover(self.view.devices.is_empty()).await;
        }
        self.fw_was_blocked = fw_blocked;
        // Newly blocked (moved to another network, or the rules were
        // removed): say so outside the window too, once, with the fix.
        let hard_blocked = issues.iter().any(|i| i.fix == diagnose::Fix::Firewall);
        if hard_blocked && self.fw_note == 0 {
            if let Some(n) = &self.notifier {
                let what = issues.iter().find(|i| i.fix == diagnose::Fix::Firewall).map(|i| i.title.clone()).unwrap_or_default();
                let body = if self.network_changed {
                    format!("{what}. This is a different network from the one the firewall was set up for.")
                } else {
                    format!("{what}.")
                };
                self.fw_note = n.notify("The firewall blocks Airway", &body, &[("fix-firewall", "Fix firewall…")], 0).await;
            }
        } else if !hard_blocked && self.fw_note != 0 {
            if let Some(n) = &self.notifier {
                n.close(std::mem::take(&mut self.fw_note)).await;
            }
        }
        // Nothing found after giving discovery time: say why it might be
        // (unless the firewall's mDNS block is already reported).
        let avahi = diagnose::avahi_running().await;
        let discovery_blocked = issues.iter().any(|i| i.title.starts_with("Firewall blocks finding"));
        let nothing = self.view.devices.is_empty() && self.view.casts.is_empty();
        if !avahi || (nothing && !discovery_blocked && self.started.elapsed() > std::time::Duration::from_secs(25)) {
            let suspect = !matches!(diagnose::firewall_kind().await, diagnose::FirewallKind::Firewalld | diagnose::FirewallKind::Ufw { enabled: Some(false) });
            let already = issues.iter().any(|i| i.fix == diagnose::Fix::FirewallMaybe);
            issues.push(diagnose::nothing_found_issue(avahi, suspect && !already));
        }
        // 🔒 = needs a code (unpaired Apple TV, or an AirPlay password);
        // those aren't problems, so they stay out of the warning list.
        let tvs: Vec<(String, bool)> = self
            .view
            .devices
            .iter()
            .filter(|d| airplay_video::is_video_device(d))
            .map(|d| (d.node.clone(), self.is_paired_tv(&d.node)))
            .collect();
        self.view.unpaired_tvs = tvs.iter().filter(|(_, p)| !p).map(|(n, _)| n.clone()).collect();
        // Apple TVs are reached by pairing, which covers audio and mirroring.
        // With "Require Password" on, the password is the pairing code: show
        // 🔒 for those and 🔢 (a code shown on the TV) for the rest.
        let unknown: Vec<String> = self.view.unpaired_tvs.iter().filter(|n| !self.tv_password.contains_key(*n)).cloned().collect();
        let probes: Vec<_> = unknown
            .iter()
            .filter_map(|n| self.tv(n).ok().map(|(_, addr, iface, _)| (n.clone(), addr, iface)))
            .map(|(n, addr, iface)| async move { (n, airplay_video::password_protected(addr, iface.as_deref()).await) })
            .collect();
        for (n, pw) in futures_util::future::join_all(probes).await {
            self.tv_password.insert(n, pw);
        }
        let (pw_tvs, pin_tvs): (Vec<String>, Vec<String>) =
            self.view.unpaired_tvs.iter().cloned().partition(|n| self.tv_password.get(n).copied().unwrap_or(false));
        self.view.needs_pin = pin_tvs.into_iter().collect();
        let tv_nodes: std::collections::HashSet<String> = tvs.iter().map(|(n, _)| n.clone()).collect();
        let refused = &self.view.refused;
        self.view.needs_password = refused
            .iter()
            .filter(|(n, (why, _))| !tv_nodes.contains(*n) && (why == "needs a password" || why == "wrong password"))
            .map(|(n, _)| n.clone())
            .chain(pw_tvs)
            .collect();
        self.view.refused.retain(|n, _| !tv_nodes.contains(n));
        let broken: Vec<&(String, String)> = self
            .view
            .refused
            .iter()
            .filter(|(n, _)| !self.view.needs_pin.contains(*n) && !self.view.needs_password.contains(*n))
            .map(|(_, v)| v)
            .collect();
        if !broken.is_empty() {
            let mut advice: Vec<String> = broken.iter().map(|(_, a)| a.clone()).collect();
            advice.sort();
            let n = advice.len();
            issues.push(diagnose::Issue {
                title: if n == 1 {
                    "1 AirPlay device needs a setting changed".into()
                } else {
                    format!("{n} AirPlay devices need a setting changed")
                },
                detail: format!(
                    "By default, Apple TVs, HomePods and Macs only accept AirPlay from Apple devices in your Home. \
                     When Airway asked each one to play, it said no. Nothing is wrong with this computer or your \
                     network: the fix is one setting on each device.\n\n{}",
                    advice.join("\n\n· · ·\n\n")
                ),
                fix: diagnose::Fix::None,
            });
        }
        if issues != self.view.issues {
            for i in &issues {
                log::warn!("setup needed: {}", i.title);
            }
        }
        self.view.issues = issues;
    }

    /// Check every AirPlay speaker's access (handshake only, nothing plays).
    pub(super) async fn probe_airplay(&mut self) {
        // Apple TVs use pairing, not the older AirPlay this probe checks.
        let checks = self.view.devices.iter().filter(|d| !airplay_video::is_video_device(d)).filter_map(|d| {
            let d = d.clone();
            let ip = d.ip?;
            let pw = self.saved_password(&d);
            Some(tokio::spawn(async move {
                let a = raop_probe::probe_with(ip, d.port, pw.as_deref()).await;
                let entry = raop_probe::advice(&d.label, &d.model, &a)
                    .map(|adv| (raop_probe::short_reason(&a).to_string(), adv));
                let protected = matches!(
                    a,
                    raop_probe::Access::NeedsPassword | raop_probe::Access::WrongPassword | raop_probe::Access::OkWithPassword
                );
                (d.node.clone(), entry, matches!(a, raop_probe::Access::Unreachable(_)), protected, a == raop_probe::Access::Forbidden)
            }))
        });
        let handles: Vec<_> = checks.collect();
        let mut refused = std::collections::HashMap::new();
        for h in handles {
            if let Ok((node, advice, unreachable, protected, forbidden)) = h.await {
                if protected {
                    self.needs_password.insert(node.clone());
                }
                // Refusing the older AirPlay (version-27 HomePods and Macs):
                // they're streamed with AirPlay 2 instead, so no warning.
                if forbidden {
                    self.ap2_speakers.insert(node);
                    continue;
                }
                // Unreachable speakers are usually just asleep; don't nag.
                if let (Some(a), false) = (advice, unreachable) {
                    refused.insert(node, a);
                }
            }
        }
        self.view.refused = refused;
        self.refresh_issues().await;
    }
}
