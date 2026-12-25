//! Windows side: WGC capture and window discovery (`01 §5`, ADR 0004).
//!
//! The pure helpers in [`dirty`] build everywhere; everything that touches Win32/WinRT is
//! `cfg(windows)`, so the crate is an (almost) empty lib on Linux.
//!
//! DPI: window geometry (`client_offset`, frame sizes) is only in physical pixels when the calling
//! process is per-monitor DPI aware; the application should call [`set_dpi_aware`] early.

pub mod dirty;
pub mod geom;

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
pub mod clipboard;
#[cfg(windows)]
pub mod hooks;
#[cfg(windows)]
pub mod input;
#[cfg(windows)]
pub mod kvm_capture;
#[cfg(windows)]
pub mod kvm_inject;
#[cfg(windows)]
pub mod mf;
#[cfg(windows)]
pub mod nvdec;
#[cfg(windows)]
pub mod nvenc;
#[cfg(windows)]
pub mod park;
#[cfg(windows)]
mod window;

#[cfg(windows)]
pub use capture::{
    Capture, CaptureFlush, CapturedFrame, ENCODER_IDLE, MOTION_READBACK_INTERVAL, VideoDecision,
    VideoSink, release_shared_gpu, warm_up_gpu,
};
#[cfg(windows)]
pub use window::{WindowInfo, computer_dns_name, find_window, set_dpi_aware, window_info};
