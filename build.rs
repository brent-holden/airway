fn main() {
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
