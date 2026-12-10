//! Sending desktop audio to AirPlay receivers, through PipeWire's built-in
//! RAOP support (module-raop-discover creates one sink per receiver). We
//! route by switching the default sink and moving live streams; for several
//! receivers at once we load a combine-sink over them.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::process::Command;

pub const COMBINE_SINK: &str = "airway_multiroom";

#[derive(Debug, Clone, PartialEq)]
pub struct AirPlaySink {
    pub node: String,
    pub label: String,
    pub ip: Option<std::net::IpAddr>,
    pub port: u16,
    pub model: String,
    /// The RAOP module arguments PipeWire discovered (to recreate the sink
    /// with a password).
    pub args: Option<Value>,
}

/// RAOP details per sink node name, from the module arguments PipeWire's
/// raop-discover used to create each sink.
async fn raop_details() -> std::collections::HashMap<String, (std::net::IpAddr, u16, String, Value)> {
    let mut out = std::collections::HashMap::new();
    let Ok(text) = pactl(&["list", "modules"]).await else { return out };
    for line in text.lines() {
        let Some(arg) = line.trim().strip_prefix("Argument: ") else { continue };
        if !arg.contains("raop.ip") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(arg) else { continue };
        let (Some(ip), Some(port), Some(host)) =
            (v["raop.ip"].as_str(), v["raop.port"].as_u64(), v["raop.hostname"].as_str())
        else {
            continue;
        };
        let Ok(addr) = ip.parse() else { continue };
        let model = v["device.model"].as_str().unwrap_or("").to_string();
        out.insert(format!("raop_sink.{host}.{ip}.{port}"), (addr, port as u16, model, v.clone()));
    }
    out
}


/// pactl tagged as an audio manager: in a Flatpak, WirePlumber only lets
/// "Manager" clients change the default output or move streams.
pub async fn pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl")
        .args(args)
        .env("PULSE_PROP", "media.category=Manager")
        .output()
        .await
        .context("running pactl")?;
    if !out.status.success() {
        bail!("pactl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Make sure PipeWire is discovering AirPlay receivers.
pub async fn ensure_discovery() -> Result<()> {
    let mods = pactl(&["list", "short", "modules"]).await?;
    if !mods.contains("module-raop-discover") {
        log::info!("loading module-raop-discover");
        pactl(&["load-module", "module-raop-discover"]).await?;
    }
    Ok(())
}

/// Makes PipeWire look for AirPlay devices again. Its discovery module asks
/// once and then backs off (up to an hour between queries), so devices it
/// missed, e.g. while the firewall blocked mDNS, can stay missing.
///
/// - `restart`: reload the module if it was loaded through pipewire-pulse
///   (by Airway). This drops its AirPlay sinks for a moment, so only use it
///   when there are none.
/// - Always: browse for AirPlay services ourselves. That makes Avahi send
///   fresh queries, and it hands the answers to PipeWire's browser too.
pub async fn rediscover(restart: bool) {
    if restart {
        let mods = pactl(&["list", "short", "modules"]).await.unwrap_or_default();
        for line in mods.lines() {
            let mut cols = line.split_whitespace();
            let (Some(id), Some("module-raop-discover")) = (cols.next(), cols.next()) else { continue };
            // (Loaded by PipeWire's own config, it's listed as
            // libpipewire-module-raop-discover and can't be unloaded here.)
            if pactl(&["unload-module", id]).await.is_ok() {
                let _ = pactl(&["load-module", "module-raop-discover"]).await;
                log::info!("restarted AirPlay discovery");
            }
        }
    }
    for kind in ["_raop._tcp", "_airplay._tcp"] {
        let _ = crate::avahi::browse(kind, std::time::Duration::from_secs(3)).await;
    }
}

/// Every audio sink as (node name, description). Uses pactl's text output
/// (its JSON mode mangles non-ASCII names) over the PulseAudio socket, which
/// also works from a Flatpak sandbox.
async fn sinks() -> Result<Vec<(String, String)>> {
    Ok(parse_sinks(&pactl(&["list", "sinks"]).await?))
}

fn parse_sinks(text: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut name: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(n) = t.strip_prefix("Name: ") {
            name = Some(n.to_string());
        } else if let Some(d) = t.strip_prefix("Description: ") {
            if let Some(n) = name.take() {
                out.push((n, d.to_string()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_pactl_sinks() {
        let t = "Sink #427\n\tState: SUSPENDED\n\tName: alsa_output.usb\n\tDescription: Logi Dock\n\n\
                 Sink #1964\n\tName: raop_sink.Alexs-Mac.local.192.0.2.8.7000\n\tDescription: Alex’s MacBook\n";
        assert_eq!(
            super::parse_sinks(t),
            vec![
                ("alsa_output.usb".to_string(), "Logi Dock".to_string()),
                ("raop_sink.Alexs-Mac.local.192.0.2.8.7000".to_string(), "Alex’s MacBook".to_string())
            ]
        );
    }
}

/// AirPlay receivers on the network, excluding ourselves.
pub async fn list(own_receiver_name: &str) -> Result<Vec<AirPlaySink>> {
    let mut found: Vec<AirPlaySink> = vec![];
    let details = raop_details().await;
    for (node, label) in sinks().await? {
        if !node.starts_with("raop_sink.") || label == own_receiver_name {
            continue;
        }
        // The same receiver can show up via IPv4 and IPv6; keep one, preferring IPv4.
        let is_v6 = node.matches(':').count() > 1;
        if let Some(existing) = found.iter_mut().find(|s| s.label == label) {
            if !is_v6 && existing.node.matches(':').count() > 1 {
                if let Some((ip, port, model, args)) = details.get(&node) {
                    existing.ip = Some(*ip);
                    existing.port = *port;
                    existing.model = model.clone();
                    existing.args = Some(args.clone());
                }
                existing.node = node;
            }
            continue;
        }
        let (ip, port, model, args) = match details.get(&node) {
            Some((ip, port, model, args)) => (Some(*ip), *port, model.clone(), Some(args.clone())),
            None => (None, 0, String::new(), None),
        };
        found.push(AirPlaySink { node, label, ip, port, model, args });
    }
    found.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
    Ok(found)
}

pub async fn default_sink() -> Option<String> {
    pactl(&["get-default-sink"]).await.ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Sinks Airway routes to (anything that isn't a local output).
pub fn is_airway_sink(name: &str) -> bool {
    name.starts_with("raop_sink.")
        || name.starts_with(crate::raop_password::NODE_PREFIX)
        || name.starts_with(crate::airplay_video::audio::SINK_PREFIX)
        || name == COMBINE_SINK
        || name == crate::cast::stream::CAST_SINK
        || name == crate::airplay_video::capture::MIRROR_SINK
}

/// Waits up to ~3 s for every sink in `names` to exist. PipeWire re-creates
/// RAOP sinks when a speaker reconnects, so a node can briefly disappear.
async fn wait_for(names: &[String]) -> Result<()> {
    for _ in 0..30 {
        let have = sinks().await?;
        let missing: Vec<&String> = names.iter().filter(|n| !have.iter().any(|(h, _)| h == *n)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    bail!("speaker is no longer available")
}

/// Point the default sink at `sink` and move every playing stream there.
async fn route_to(sink: &str) -> Result<()> {
    pactl(&["set-default-sink", sink]).await?;
    let inputs = pactl(&["list", "short", "sink-inputs"]).await.unwrap_or_default();
    for line in inputs.lines() {
        if let Some(id) = line.split_whitespace().next() {
            let _ = pactl(&["move-sink-input", id, sink]).await;
        }
    }
    Ok(())
}

/// Unload every combine-sink we created (including leftovers from a crash).
async fn unload_combine() {
    let Ok(mods) = pactl(&["list", "short", "modules"]).await else { return };
    for line in mods.lines() {
        if line.contains("module-combine-sink") && line.contains(COMBINE_SINK) {
            if let Some(id) = line.split_whitespace().next() {
                let _ = pactl(&["unload-module", id]).await;
            }
        }
    }
}

/// Route desktop audio to `targets` (AirPlay sink node names), or back to
/// `local` when empty.
pub async fn apply(targets: &[String], local: Option<&str>) -> Result<()> {
    match targets {
        [] => {
            let local = match local {
                Some(l) => l.to_string(),
                None => sinks()
                    .await?
                    .into_iter()
                    .map(|(n, _)| n)
                    .find(|n| !is_airway_sink(n))
                    .context("no local audio output found")?,
            };
            route_to(&local).await?;
            unload_combine().await;
            log::info!("audio back on {local}");
        }
        [one] => {
            wait_for(targets).await?;
            route_to(one).await?;
            unload_combine().await;
            log::info!("audio → {one}");
        }
        many => {
            wait_for(targets).await?;
            unload_combine().await;
            let slaves = format!("slaves={}", many.join(","));
            pactl(&[
                "load-module",
                "module-combine-sink",
                &format!("sink_name={COMBINE_SINK}"),
                "sink_properties=device.description=AirPlay-Multiroom",
                &slaves,
            ])
            .await?;
            // Give PipeWire a moment to publish the new node.
            for _ in 0..20 {
                if sinks().await?.iter().any(|(n, _)| n == COMBINE_SINK) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            route_to(COMBINE_SINK).await?;
            log::info!("audio → {} outputs", many.len());
        }
    }
    Ok(())
}

/// The volume (0.0-1.0) in `pactl get-sink-volume` output, from its first
/// channel: "Volume: front-left: 52429 /  80% / -5.81 dB,   front-right: …".
pub fn parse_volume(out: &str) -> Option<f64> {
    let pct = out.split('/').nth(1)?.trim().strip_suffix('%')?;
    Some(pct.trim().parse::<f64>().ok()? / 100.0)
}

#[cfg(test)]
mod volume_tests {
    #[test]
    fn parses_pactl_volume() {
        let out = "Volume: front-left: 52429 /  80% / -5.81 dB,   front-right: 52429 /  80% / -5.81 dB\n        balance 0.00\n";
        assert_eq!(super::parse_volume(out), Some(0.8));
        assert_eq!(super::parse_volume("nonsense"), None);
    }
}
