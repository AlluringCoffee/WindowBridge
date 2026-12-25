//! Wire messages, framing and versioning. No OS dependencies; fuzzed.
//!
//! Spec: `docs/specs/05_WIRE_PROTOCOL_AND_SECURITY.md` section 2-3. Framing is `u32 LE length || postcard
//! body`, at most [`MAX_MSG`] bytes per message.

pub mod audio;
pub mod frame;
pub mod framing;
pub mod msg;

pub use frame::{BPP, FrameMut, FrameRef, Rect, TILE, tile_grid, tile_rect};
pub use framing::{Decoded, Decoder, FrameError, MAX_MSG, Result, encode};
pub use msg::*;

/// Wire protocol major version. A mismatch is fatal (`Incompatible`).
pub const PROTO_MAJOR: u16 = 1;
/// Wire protocol minor version. Minor differences are negotiated by capabilities.
pub const PROTO_MINOR: u16 = 4;
