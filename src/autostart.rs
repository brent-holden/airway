//! The start-at-login entry: writing it, and repairing old ones.

use anyhow::Result;
use std::path::PathBuf;
use crate::{APP_ID, OLD_APP_ID};

pub(crate) fn autostart_path() -> PathBuf {
    autostart_path_for(APP_ID)
}

pub(crate) fn autostart_path_for(app_id: &str) -> PathBuf {
    // In a Flatpak, XDG_CONFIG_HOME points inside the sandbox; autostart
    // entries must go to the host's ~/.config/autostart (granted via
    // --filesystem=xdg-config/autostart:create).
    let base = if airway::net::in_flatpak() {
        dirs::home_dir().unwrap_or_default().join(".config")
    } else {
        dirs::config_dir().unwrap_or_default()
    };
    base.join("autostart").join(format!("{app_id}.desktop"))
}

/// Keeps "start at login" working: moves the entry over from the old app ID,
/// and points it at this copy when the program it launches no longer exists
/// (e.g. a removed ~/.local build or an uninstalled Flatpak).
pub(crate) fn migrate_autostart() {
    let old = autostart_path_for(OLD_APP_ID);
    let had_old = old.exists();
    if had_old {
        let _ = std::fs::remove_file(&old);
    }
    // Only repair an entry whose program is gone; a different install that
    // still exists (e.g. a developer build) is left alone.
    let stale = std::fs::read_to_string(autostart_path()).is_ok_and(|s| autostart_is_stale(&s));
    if had_old || stale {
        if let Err(e) = set_autostart(true) {
            log::warn!("updating the start-at-login entry: {e:#}");
        }
        return;
    }
    // 0.10-0.12 wrote "--background", which would override the "Start in
    // the tray" setting at login; drop it (keeping whatever program it runs).
    if let Ok(entry) = std::fs::read_to_string(autostart_path()) {
        if let Some(fixed) = without_background_flag(&entry) {
            let _ = std::fs::write(autostart_path(), fixed);
            log::info!("start-at-login now follows the \"Start in the tray\" setting");
        }
    }
}

/// The entry with " --background" removed from its Exec line, if it had it.
pub(crate) fn without_background_flag(entry: &str) -> Option<String> {
    let mut changed = false;
    let out: Vec<String> = entry
        .lines()
        .map(|l| match l.strip_prefix("Exec=").and_then(|e| e.strip_suffix(" --background")) {
            Some(exec) => {
                changed = true;
                format!("Exec={exec}")
            }
            None => l.to_string(),
        })
        .collect();
    changed.then(|| out.join("\n") + "\n")
}

/// True if a start-at-login entry launches a program that no longer exists:
/// an absolute path that's gone, or a Flatpak that isn't installed. Never
/// true inside the Flatpak sandbox, which can't see the host's files.
pub(crate) fn autostart_is_stale(entry: &str) -> bool {
    !airway::net::in_flatpak() && entry_launches_missing(entry, &|p| p.exists(), &flatpak_installed)
}

pub(crate) fn entry_launches_missing(entry: &str, exists: &dyn Fn(&std::path::Path) -> bool, flatpak: &dyn Fn(&str) -> bool) -> bool {
    let Some(exec) = entry.lines().find_map(|l| l.strip_prefix("Exec=")) else { return false };
    let words: Vec<&str> = exec.split_whitespace().collect();
    match words.as_slice() {
        ["flatpak", "run", rest @ ..] => rest.iter().find(|w| !w.starts_with('-')).is_some_and(|id| !flatpak(id)),
        [prog, ..] if prog.starts_with('/') => !exists(std::path::Path::new(prog)),
        _ => false,
    }
}

/// Whether a Flatpak app is installed (per-user or system-wide).
pub(crate) fn flatpak_installed(id: &str) -> bool {
    let user = dirs::data_dir().unwrap_or_default().join("flatpak/app").join(id);
    let system = std::path::Path::new("/var/lib/flatpak/app").join(id);
    user.exists() || system.exists()
}

#[cfg(test)]
mod autostart_tests {
    use super::entry_launches_missing as missing;
    use std::path::Path;

    #[test]
    fn drops_the_old_background_flag() {
        let old = "[Desktop Entry]\nExec=flatpak run io.github.brent_holden.Airway --background\nIcon=x\n";
        assert_eq!(
            super::without_background_flag(old).as_deref(),
            Some("[Desktop Entry]\nExec=flatpak run io.github.brent_holden.Airway\nIcon=x\n")
        );
        assert_eq!(super::without_background_flag("[Desktop Entry]\nExec=/usr/bin/airway\n"), None);
    }

    #[test]
    fn stale_only_when_program_missing() {
        let exists = |p: &Path| p == Path::new("/usr/bin/airway");
        let installed = |id: &str| id == "io.github.brent_holden.Airway";
        assert!(missing("[Desktop Entry]\nExec=/home/u/.local/bin/airway\n", &exists, &installed));
        assert!(!missing("[Desktop Entry]\nExec=/usr/bin/airway\n", &exists, &installed));
        assert!(!missing("[Desktop Entry]\nExec=flatpak run io.github.brent_holden.Airway\n", &exists, &installed));
        assert!(missing("[Desktop Entry]\nExec=flatpak run io.github.airway.Airway\n", &exists, &installed));
        assert!(missing("[Desktop Entry]\nExec=flatpak run --branch=master io.github.airway.Airway\n", &exists, &installed));
        assert!(!missing("[Desktop Entry]\nExec=airway\n", &exists, &installed));
        assert!(!missing("[Desktop Entry]\nName=Airway\n", &exists, &installed));
    }
}

/// Command the start-at-login entry runs.
pub(crate) fn autostart_exec() -> String {
    if airway::net::in_flatpak() {
        format!("flatpak run {APP_ID}")
    } else {
        std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "airway".into())
    }
}

pub(crate) fn set_autostart(on: bool) -> Result<()> {
    let p = autostart_path();
    if on {
        let exec = autostart_exec();
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(
            &p,
            format!(
                "[Desktop Entry]\nType=Application\nName=Airway\nComment=AirPlay sender and receiver\n\
                 Exec={exec}\nIcon={APP_ID}\nX-GNOME-Autostart-enabled=true\n"
            ),
        )?;
    } else if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}
