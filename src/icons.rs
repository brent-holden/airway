//! Custom tray icons, embedded in the binary and written out at startup so
//! the tray host (GNOME's AppIndicator extension, KDE, ...) can load them by
//! name. They are fill-only "-symbolic" SVGs, so the panel recolors them.
//! Names carry the app-id prefix so Flatpak exports them to the host theme.

use std::path::PathBuf;

pub const IDLE: &str = "io.github.brent_holden.Airway-idle-symbolic";
pub const AUDIO: &str = "io.github.brent_holden.Airway-audio-symbolic";
pub const MIRRORING: &str = "io.github.brent_holden.Airway-mirroring-symbolic";
pub const AIRPLAY: &str = "io.github.brent_holden.Airway-airplay-symbolic";
pub const CHROMECAST: &str = "io.github.brent_holden.Airway-chromecast-symbolic";

const ICONS: &[(&str, &str)] = &[
    (IDLE, include_str!("../data/icons/io.github.brent_holden.Airway-idle-symbolic.svg")),
    (AUDIO, include_str!("../data/icons/io.github.brent_holden.Airway-audio-symbolic.svg")),
    (MIRRORING, include_str!("../data/icons/io.github.brent_holden.Airway-mirroring-symbolic.svg")),
    (AIRPLAY, include_str!("../data/icons/io.github.brent_holden.Airway-airplay-symbolic.svg")),
    (CHROMECAST, include_str!("../data/icons/io.github.brent_holden.Airway-chromecast-symbolic.svg")),
];

/// Flat directory handed to the tray host as IconThemePath.
pub fn theme_path() -> PathBuf {
    crate::config::data_dir().join("icons")
}

/// Writes the icons to our IconThemePath and to the user's hicolor theme
/// (some hosts ignore IconThemePath and only search the icon theme).
pub fn install() {
    let hicolor = dirs::data_dir().unwrap_or_default().join("icons/hicolor/scalable/status");
    // Packaged installs ship the icons system-wide already.
    let system = std::path::Path::new("/usr/share/icons/hicolor/scalable/status").join(format!("{IDLE}.svg")).exists();
    let dirs: Vec<PathBuf> = if system { vec![theme_path()] } else { vec![theme_path(), hicolor] };
    for dir in dirs {
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        for (name, svg) in ICONS {
            let p = dir.join(format!("{name}.svg"));
            if std::fs::read_to_string(&p).ok().as_deref() != Some(svg) {
                if let Err(e) = std::fs::write(&p, svg) {
                    log::warn!("writing {}: {e}", p.display());
                }
            }
        }
    }
}

/// Coloured glyphs for active destinations (PNG, sent as dbusmenu icon-data
/// because symbolic icons are always drawn in the menu's text colour).
pub const AIRPLAY_ACTIVE_PNG: &[u8] = include_bytes!("../data/icons/active/airway-airplay-active.png");
pub const CHROMECAST_ACTIVE_PNG: &[u8] = include_bytes!("../data/icons/active/airway-chromecast-active.png");
