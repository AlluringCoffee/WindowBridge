//! Embeds the payload whose path is in `WB_SETUP_PAYLOAD` (set by tools/package_release.py).
//! Without it an empty payload is embedded and the program reports a development build, so the
//! workspace always builds. On Windows/MSVC the application manifest is embedded too
//! (asInvoker: no UAC prompt for the installer itself; common controls v6; per-monitor DPI).

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=WB_SETUP_PAYLOAD");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=app.manifest");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("payload.bin");
    match env::var_os("WB_SETUP_PAYLOAD").filter(|v| !v.is_empty()) {
        Some(p) => {
            println!("cargo:rerun-if-changed={}", PathBuf::from(&p).display());
            fs::copy(&p, &out).unwrap_or_else(|e| {
                panic!(
                    "cannot read WB_SETUP_PAYLOAD {}: {e}",
                    PathBuf::from(&p).display()
                )
            });
        }
        None => fs::write(&out, b"").expect("write empty payload"),
    }
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let tenv = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" && tenv == "msvc" {
        let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"))
            .join("app.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}
