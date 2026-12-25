//! WindowBridge installer. Windows: a per-user installer/uninstaller carrying the program files
//! as an embedded payload (see `payload.rs`). Other platforms: a stub, so the workspace builds
//! everywhere. The logic (paths, registry values, install/uninstall) is platform independent and
//! tested through the `System` trait; only `win.rs`, `gui.rs` and `app.rs` are Windows code.

#![cfg_attr(windows, windows_subsystem = "windows")]
#![cfg_attr(not(windows), allow(dead_code))]

mod args;
mod install;
mod payload;
mod plan;
mod system;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod gui;
#[cfg(windows)]
mod win;

/// Embedded payload (empty in a development build, see build.rs).
pub static PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(windows)]
fn main() {
    std::process::exit(app::run());
}

#[cfg(not(windows))]
fn main() {
    eprintln!("windowbridge-setup is the Windows installer; on Linux use the .run file.");
    std::process::exit(1);
}
