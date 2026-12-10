// Embeds assets/songsider.ico into the exe as icon resource 1 (the icon
// Explorer, Start and the tray show). Uses windres from a MinGW install on
// PATH; if it is missing the build still succeeds, just without an icon.
use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/songsider.rc");
    println!("cargo:rerun-if-changed=assets/songsider.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap_or_default()).join("songsider_res.o");
    let ok = Command::new("windres")
        .args(["--include-dir", "assets", "-O", "coff", "-i", "assets/songsider.rc", "-o"])
        .arg(&out)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        println!("cargo:rustc-link-arg-bins={}", out.display());
    } else {
        println!("cargo:warning=windres not found or failed: building without an embedded icon");
    }
}
