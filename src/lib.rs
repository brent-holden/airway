/// Airway's version: the Cargo version, with "-dev" for a local build (not
/// built by the release packaging, which sets AIRWAY_RELEASE=1).
pub const VERSION: &str = env!("AIRWAY_VERSION");

pub mod airplay_video;
pub mod audio_out;
pub mod avahi;
pub mod cast;
pub mod app_window;
pub mod config;
pub mod desktop;
pub mod dlna;
pub mod diagnose;
pub mod help_window;
pub mod icons;
pub mod logging;
pub mod net;
pub mod raop_password;
pub mod raop_probe;
pub mod receiver;
pub mod tray;
pub mod video;

#[cfg(test)]
mod tests {
    /// A local build says "-dev"; a release build (AIRWAY_RELEASE=1, as the
    /// RPM, Flatpak and .deb builds set) shows the plain version.
    #[test]
    fn version_marks_local_builds() {
        let pkg = env!("CARGO_PKG_VERSION");
        if option_env!("AIRWAY_RELEASE") == Some("1") {
            assert_eq!(super::VERSION, pkg);
        } else {
            assert_eq!(super::VERSION, format!("{pkg}-dev"));
        }
    }
}
