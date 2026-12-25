//! Linux side: KWin bridge (D-Bus + generated scripts). Empty on other platforms.
//!
//! Later M-parts add PipeWire capture, ghost parking, input injection and the drop strip here.
#![cfg(target_os = "linux")]

mod bridge;
pub mod eis;
mod js;
pub mod klipper;
mod types;

pub use bridge::{AGENT_NAME, AGENT_PATH, KwinBridge, SCRIPT_TIMEOUT, SHORTCUTS_PLUGIN};
pub use js::{Shortcut, key_sequence};
pub use types::{
    AgentEvent, MappedPlacement, OutputInfo, PlacedWindow, Rect, WindowRef, WindowSelector,
};

#[doc(hidden)]
pub mod testing {
    //! Exposed for unit tests / the integration test only.
    pub use crate::js::{sanitize_plugin_name, wrap_script, wrap_script_deferred};
}
