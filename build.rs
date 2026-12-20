fn main() {
    // Local builds say "-dev" in their version, so they're easy to tell from
    // a release (About, `airway --version`, logs). The release builds (RPM
    // spec, Flatpak manifest, packaging/build-deb.sh) set AIRWAY_RELEASE=1.
    let version = env!("CARGO_PKG_VERSION");
    let release = std::env::var("AIRWAY_RELEASE").is_ok_and(|v| v == "1");
    println!("cargo:rustc-env=AIRWAY_VERSION={version}{}", if release { "" } else { "-dev" });
    println!("cargo:rerun-if-env-changed=AIRWAY_RELEASE");
    let mut b = cc::Build::new();
    b.file("native/fairplay.c")
        .file("native/fairplay_v2/fairplay_v2.c")
        .include("native")
        .warnings(false)
        .opt_level(2);
    for f in ["hand_garble.c", "modified_md5.c", "omg_hax.c", "playfair.c", "sap_hash.c"] {
        b.file(format!("native/playfair/{f}"));
    }
    b.compile("airwayfp");
    println!("cargo:rustc-link-lib=crypto");
    println!("cargo:rerun-if-changed=native");
}
