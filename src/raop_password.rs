//! AirPlay speakers that require a password. PipeWire's RAOP sink supports
//! `raop.password`, but the sinks raop-discover creates never get one, and
//! pipewire-pulse can't load the module directly. So for each such speaker
//! Airway keeps a `pw-cli` process that loads `libpipewire-module-raop-sink`
//! (with the discovered arguments plus the password) into itself; the sink
//! lives as long as that process.

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

pub const NODE_PREFIX: &str = "airway_raop.";

/// Saved passwords, keyed by the speaker's RAOP name (e.g.
/// "924C1308EE85@Basement", stable across IP changes). Stored in a file
/// readable only by the user.
pub struct Passwords {
    path: PathBuf,
    map: HashMap<String, String>,
}

impl Passwords {
    pub fn load() -> Self {
        let path = crate::config::config_dir().join("airplay-passwords.json");
        let map = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Self { path, map }
    }

    pub fn get(&self, raop_name: &str) -> Option<&str> {
        self.map.get(raop_name).map(String::as_str)
    }

    pub fn set(&mut self, raop_name: &str, password: Option<String>) {
        match password {
            Some(p) => self.map.insert(raop_name.to_string(), p),
            None => self.map.remove(raop_name),
        };
        let _ = std::fs::create_dir_all(crate::config::config_dir());
        let json = serde_json::to_string_pretty(&self.map).unwrap_or_default();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&self.path);
            if let Ok(mut f) = f {
                use std::io::Write;
                let _ = f.write_all(json.as_bytes());
            }
        }
    }
}

/// The RAOP name ("MAC@Name") from discovered module arguments.
pub fn raop_name(args: &Value) -> Option<String> {
    args["raop.name"].as_str().map(str::to_string)
}

fn node_name(args: &Value) -> String {
    let host = args["raop.hostname"].as_str().unwrap_or("speaker");
    let clean: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect();
    format!("{NODE_PREFIX}{clean}")
}

/// SPA-JSON string literal.
fn q(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub struct PasswordSink {
    pub node: String,
    child: Child,
}

impl PasswordSink {
    /// Starts the sink and waits until its node appears.
    pub async fn start(args: &Value, label: &str, password: &str) -> Result<Self> {
        let node = node_name(args);
        let mut props = vec![];
        if let Some(obj) = args.as_object() {
            for (k, v) in obj {
                if k == "raop.password" || k.starts_with("node.") {
                    continue;
                }
                let val = match v {
                    Value::String(s) => q(s),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => continue,
                };
                props.push(format!("{k} = {val}"));
            }
        }
        props.push(format!("raop.password = {}", q(password)));
        props.push(format!("node.name = {}", q(&node)));
        props.push(format!("node.description = {}", q(label)));
        let cmd = format!("load-module libpipewire-module-raop-sink {{ {} }}\n", props.join(" "));

        let mut child = Command::new("pw-cli")
            // Full access from a Flatpak sandbox (WirePlumber "Manager" clients).
            .env("PIPEWIRE_PROPS", "{ media.category = Manager }")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting pw-cli (install pipewire-utils)")?;
        // Keep stdin open: pw-cli exits (and the sink disappears) on EOF.
        let mut stdin = child.stdin.take().context("pw-cli stdin")?;
        stdin.write_all(cmd.as_bytes()).await?;
        tokio::spawn(async move {
            let _keep = stdin;
            std::future::pending::<()>().await
        });
        for _ in 0..30 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if let Ok(Some(_)) = child.try_wait() {
                anyhow::bail!("pw-cli exited while creating the AirPlay sink");
            }
            let sinks = crate::audio_out::pactl(&["list", "short", "sinks"]).await.unwrap_or_default();
            if sinks.lines().any(|l| l.split_whitespace().nth(1) == Some(node.as_str())) {
                log::info!("password-protected AirPlay sink ready: {label}");
                return Ok(Self { node, child });
            }
        }
        anyhow::bail!("the password-protected AirPlay sink didn't appear")
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}
