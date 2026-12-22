//! Embeds the app icon in the exe, for Explorer, shortcuts and the taskbar.
//! (The window's own icon is set in src/main.rs.)

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // "Optional": a missing resource compiler (type-checking from Linux)
    // only means no icon; a failing one is still an error.
    embed_resource::compile("assets/app.rc", embed_resource::NONE)
        .manifest_optional()
        .expect("failed to compile assets/app.rc");
}
