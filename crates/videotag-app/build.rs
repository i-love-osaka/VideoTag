// Build-time preset detection: the neutral artwork set is
// delivered separately; the editor only offers a preset set
// whose files exist under assets/presets/ at build time.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_neutral_presets)");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/presets");
    if dir.join("neutral-poster.jpg").exists() && dir.join("neutral-fanart.jpg").exists() {
        println!("cargo:rustc-cfg=has_neutral_presets");
    }
    println!("cargo:rerun-if-changed=assets/presets");
}
