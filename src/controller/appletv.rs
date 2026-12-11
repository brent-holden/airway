//! Pairing with Apple TVs (on-screen PIN or AirPlay password).

use super::*;

impl Controller {
    /// Address, interface and pairing for an Apple TV node.
    pub(super) fn tv(&self, node: &str) -> Result<(audio_out::AirPlaySink, std::net::SocketAddr, Option<String>, String)> {
        let dev = self.view.devices.iter().find(|d| d.node == node).cloned().ok_or_else(|| anyhow::anyhow!("Apple TV not found"))?;
        let ip = dev.ip.ok_or_else(|| anyhow::anyhow!("no address for {}", dev.label))?;
        let id = airplay_video::device_id(&dev).ok_or_else(|| anyhow::anyhow!("no id for {}", dev.label))?;
        let iface = airway::net::route_iface(ip)
            .filter(|i| !i.starts_with("tailscale") && !i.starts_with("wg") && !i.starts_with("tun"))
            .or(airway::net::default_route().map(|(i, _)| i));
        Ok((dev.clone(), std::net::SocketAddr::new(ip, dev.port), iface, id))
    }

    /// Pairs with an Apple TV. Normally it shows a PIN to type in; with
    /// "Require Password" on, tvOS shows nothing and the AirPlay password is
    /// the pairing code instead, so saved passwords are tried first.
    pub(super) async fn begin_pairing(&mut self, node: String, then: AfterPair) -> Result<()> {
        let (dev, addr, iface, _) = self.tv(&node)?;
        let by_password = airplay_video::password_protected(addr, iface.as_deref()).await;
        log::info!(
            "pairing with {} at {addr} (via {}){}",
            dev.label,
            iface.as_deref().unwrap_or("default route"),
            if by_password { ", using its password" } else { "" }
        );
        if by_password {
            for pw in self.candidate_passwords(&dev) {
                let (conn, ps) = session::pair_start(addr, iface.as_deref()).await?;
                if let Ok(cred) = session::pair_finish(conn, ps, &pw).await {
                    log::info!("{} accepted a saved AirPlay password for pairing", dev.label);
                    Box::pin(self.paired(node, cred, Some(pw), then)).await;
                    return Ok(());
                }
            }
        }
        self.ask_pairing_code(node, then, by_password, false).await
    }

    /// Starts pair-setup and asks the user for the code (PIN or password).
    pub(super) async fn ask_pairing_code(&mut self, node: String, then: AfterPair, by_password: bool, wrong: bool) -> Result<()> {
        let (dev, addr, iface, _) = self.tv(&node)?;
        let (conn, ps) = session::pair_start(addr, iface.as_deref()).await?;
        self.pending_pair = Some((node.clone(), conn, ps, then, by_password));
        let password = by_password.then_some(wrong);
        let _ = self.ui.send(UiRequest::AskPin { node, label: dev.label.clone(), password }).await;
        Ok(())
    }

    /// Saved password worth trying for pairing: only this TV's own (e.g.
    /// after "Forget pairing"). A new TV always asks; passwords aren't tried
    /// on other devices without the user saying so.
    pub(super) fn candidate_passwords(&self, dev: &audio_out::AirPlaySink) -> Vec<String> {
        self.saved_password(dev).into_iter().collect()
    }

    /// Stores a new pairing (and the password that made it) and carries on.
    pub(super) async fn paired(&mut self, node: String, cred: hap::Credentials, password: Option<String>, then: AfterPair) -> bool {
        let dev = self.view.devices.iter().find(|d| d.node == node).cloned();
        if let Some(dev) = &dev {
            if let Some(id) = airplay_video::device_id(dev) {
                log::info!("paired with {}", dev.label);
                self.pairings.set(&id, Some(cred));
            }
            if let (Some(pw), Some(name)) = (password, dev.args.as_ref().and_then(raop_password::raop_name)) {
                self.passwords.set(&name, Some(pw));
            }
        }
        self.view.refused.remove(&node);
        self.refresh_issues().await;
        match then {
            AfterPair::Mirror => Box::pin(self.command(Command::MirrorTo(node))).await,
            AfterPair::Audio => Box::pin(self.command(Command::ToggleTarget(node))).await,
        }
    }

    /// Prompts for a paired Apple TV's AirPlay password, then retries.
    pub(super) async fn ask_password(&mut self, node: &str, label: &str, wrong: bool, then: AfterPair) {
        log::info!("{label} asks for its AirPlay password{}", if wrong { " (saved one was rejected)" } else { "" });
        self.after_password = Some((node.to_string(), then));
        let pin = self.view.devices.iter().any(|d| d.node == node && airplay_video::is_url_receiver(d));
        let _ = self.ui.send(UiRequest::AskPassword { node: node.to_string(), label: label.to_string(), wrong, pin }).await;
    }
}
