//! Tile differ, codec state machine (Freeze-Frame), latest-wins pending set and metrics.
//! OS-agnostic; no I/O, no timers of its own (time is always passed in).

pub mod ack;
pub mod clipboard;
pub mod clock;
pub mod codec;
pub mod differ;
pub mod dirty;
pub mod hotkeys;
pub mod input_router;
pub mod journal;
pub mod kvm;
pub mod kvm_peers;
pub mod map;
pub mod metrics;
pub mod pending;
pub mod resize;

pub use ack::AckWindow;
pub use clock::ClockOffset;
pub use codec::{Action, CodecMachine, CodecState, CodecTuning};
pub use differ::{TileGrid, tile_hash};
pub use dirty::DirtySet;
pub use metrics::Metrics;
pub use pending::PendingSet;
