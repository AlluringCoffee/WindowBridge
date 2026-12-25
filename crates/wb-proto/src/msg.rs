//! Message types of protocol v1 (`05 §2-§3`). Enum variant order is wire format: only append.

use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

macro_rules! flags_serde {
    ($ty:ident, $bits:ty) => {
        impl Serialize for $ty {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                self.bits().serialize(s)
            }
        }
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                // Unknown bits from a newer minor version are dropped.
                Ok(Self::from_bits_truncate(<$bits>::deserialize(d)?))
            }
        }
    };
}

bitflags::bitflags! {
    /// Feature set advertised in [`Hello`]; serialised as a `u32`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Capabilities: u32 {
        const LZ4_TILES = 1 << 0;
        const VIDEO_HEVC = 1 << 1;
        const VIDEO_H264 = 1 << 2;
        const INPUT_POINTER = 1 << 3;
        const INPUT_KEYS = 1 << 4;
        const INPUT_TEXT = 1 << 5;
        const ORIGIN = 1 << 6;
        const VIEWER = 1 << 7;
        const MUX_LEASES = 1 << 8;
        const CLIPBOARD_IMAGE = 1 << 9;
        const IDLE_CONSERVE = 1 << 10;
        const VIDEO_HEVC_444 = 1 << 11;
        const AUDIO_BRIDGE = 1 << 12;
    }
}
flags_serde!(Capabilities, u32);

bitflags::bitflags! {
    /// Flags of [`Control::WindowSpawn`]; serialised as a `u32`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct SpawnFlags: u32 {
        const VIEW_ONLY = 1 << 0;
        /// Keys with a HID usage are sent as real key down/up events (never as text), so games
        /// and full-canvas apps see held keys.
        const RAW_KEYS = 1 << 1;
    }
}
flags_serde!(SpawnFlags, u32);

bitflags::bitflags! {
    /// Keyboard modifiers; serialised as a `u8`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Mods: u8 {
        const SHIFT = 1 << 0;
        const CTRL = 1 << 1;
        const ALT = 1 << 2;
        const META = 1 << 3;
    }
}
flags_serde!(Mods, u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ViewOnlyReason {
    /// Target runs elevated; UIPI blocks posted input (`02 §1`).
    Elevated,
    /// Capture-protected (`WDA_EXCLUDEFROMCAPTURE`, DRM).
    Protected,
    /// User or built-in blocklist (`05 §5`).
    Blocklisted,
    /// Every profile failed: "this app ignores remote input" (`02 §5`).
    IgnoresInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EndReason {
    UserReturn,
    ViewerClosed,
    AppExited,
    Error(u16),
    Shutdown,
}

/// Input routing profile that was escalated to (`02 §3`, `§5`, `§6`). Names are final (`02 §3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Profile {
    SingleCanvas,
    NestedWin32,
    XamlHosted,
    MicroWarp,
    ViewOnly,
}

/// Why an input event was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Why {
    NoLease,
    ViewOnly,
    OutOfBounds,
    RateLimited,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InjectOutcome {
    Delivered,
    NoEffect,
    Escalated(Profile),
    Rejected(Why),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    Hevc,
    H264,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TileCodec {
    Raw,
    Lz4,
    /// LZ4 of (new tile XOR the receiver's current mirror tile), same tight-row layout as Raw;
    /// valid because a lease's tiles arrive in order on one reliable stream.
    Lz4Xor,
}

/// Pointer coordinates are source-capture pixels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    PointerMove {
        x: u32,
        y: u32,
        buttons: u8,
    },
    PointerButton {
        x: u32,
        y: u32,
        button: Button,
        pressed: bool,
        click_count: u8,
    },
    Wheel {
        x: u32,
        y: u32,
        dx_v120: i32,
        dy_v120: i32,
    },
    PointerLeave,
    Key {
        hid_usage: u16,
        pressed: bool,
        mods: Mods,
        repeat: bool,
    },
    Text {
        utf8: String,
    },
    /// Relative pointer delta (proto 1.4: locked/captured game cursor in PiP).
    PointerRelative {
        dx: i32,
        dy: i32,
        buttons: u8,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub proto_major: u16,
    pub proto_minor: u16,
    pub app_version: String,
    pub device_id: String,
    pub device_name: String,
    pub os: Os,
    pub capabilities: Capabilities,
}

/// Counter map (name, value); v1 keeps it a plain list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub counters: Vec<(String, u64)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Control {
    Hello(Hello),
    Heartbeat {
        seq: u32,
        sent_us: u64,
    },
    HeartbeatAck {
        seq: u32,
        echo_sent_us: u64,
        recv_us: u64,
    },
    WindowSpawn {
        lease_id: u64,
        origin_name: String,
        origin_os: Os,
        process_name: String,
        title: String,
        width: u32,
        height: u32,
        y_ratio: f32,
        edge: Edge,
        flags: SpawnFlags,
    },
    WindowMeta {
        lease_id: u64,
        title: Option<String>,
        view_only_reason: Option<ViewOnlyReason>,
    },
    LeaseEnd {
        lease_id: u64,
        reason: EndReason,
    },
    Input {
        lease_id: u64,
        seq: u32,
        ev: InputEvent,
    },
    InputFeedback {
        lease_id: u64,
        seq: u32,
        outcome: InjectOutcome,
    },
    /// Test/debug builds only.
    VerifyHashes {
        lease_id: u64,
        frame_seq: u64,
        tile_hashes: Vec<u64>,
    },
    Stats(Stats),
    /// Viewer -> origin after it applied every part of batch `frame_seq` of a lease (M4,
    /// application-level backpressure: a completed QUIC write only means "buffered").
    /// Appended last: variant order is wire format.
    FrameAck {
        lease_id: u64,
        frame_seq: u64,
    },
    /// Origin -> viewer at lease start and whenever it changes (M5): the source window's client
    /// area inside the capture, in source-capture pixels. Pointer input outside it is not
    /// forwarded; the band above it (the source title bar) is the PiP's drag handle (`01 §7`).
    /// Appended last: variant order is wire format.
    WindowGeometry {
        lease_id: u64,
        client_x: u32,
        client_y: u32,
        client_w: u32,
        client_h: u32,
    },
    /// Viewer -> origin while the user resizes the PiP (M5 part D): the desired capture size of
    /// the source window in source-capture pixels (the PiP keeps its zoom; the real window
    /// reflows). Latest wins; the origin may clamp or refuse (then the viewer scales the picture).
    /// Appended last: variant order is wire format.
    ResizeRequest {
        lease_id: u64,
        width: u32,
        height: u32,
    },
    /// Viewer -> origin: the user pressed the teleport hotkey on the viewer PC: teleport your
    /// current foreground window to me (M5 part D). The origin applies its own allow-list,
    /// blocklist and protected-window rules, refuses a peer that already shows a lease and
    /// rate-limits requests. Appended last: variant order is wire format.
    TeleportRequest,
    /// Viewer -> origin at lease start and whenever it changes (M7, debounced 200 ms): the
    /// physical size of the PiP's picture. The origin encodes motion video at
    /// `fit_video_size(capture, view)` (never upscaled) and clamps silly values. Latest wins.
    /// Appended last: variant order is wire format.
    ViewSize {
        lease_id: u64,
        width: u32,
        height: u32,
    },
    /// Viewer -> origin (M7): the video decoder failed or joined mid-stream; the next encoded
    /// frame should be an IDR. The viewer sends at most one per second; the origin rate-limits
    /// too. Appended last: variant order is wire format.
    KeyframeRequest {
        lease_id: u64,
    },
    /// Linux -> Windows (proto 1.1, software KVM): "I can inject input; my desktop is
    /// `width` x `height` logical pixels (bounding box of the outputs, origin 0,0); `absolute`:
    /// an absolute pointer is available". `width == 0` withdraws it (session closed). Sent once
    /// the input devices are usable and again whenever that changes. Peers that never send it
    /// (older builds) never receive [`Control::Kvm`]. Appended last: variant order is wire format.
    KvmReady {
        width: u32,
        height: u32,
        absolute: bool,
    },
    /// Windows -> Linux (proto 1.1, software KVM): one event of the mouse and keyboard that are
    /// currently shared with the peer. Only sent after the peer's [`Control::KvmReady`] with
    /// `width > 0`. Appended last: variant order is wire format.
    Kvm(KvmEvent),
    /// Either direction (proto 1.2, shared clipboard, text only): the sender's clipboard text
    /// changed. Only sent to a peer whose `Hello.proto_minor` is at least
    /// [`CLIPBOARD_MINOR`], and only while both sides run the software KVM with clipboard
    /// sharing on. `seq` counts the sender's messages. Appended last: variant order is wire
    /// format.
    Clipboard {
        seq: u32,
        text: String,
    },
    /// Either direction (proto 1.3, desk mode): "you are now on my `side`" — the sender's user
    /// placed the receiver there. The receiver stores the mirror (the sender is on its opposite
    /// side; `None` stays `None`) for the member it authenticated on this connection. Only sent
    /// to a peer whose `Hello.proto_minor` is at least [`DESK_MINOR`]. Appended last: variant
    /// order is wire format.
    DeskPlacement {
        side: Placement,
    },
    /// Either direction (proto 1.4, 2D desk map): full 2D screen layout and per-machine sharing
    /// switches. Higher `rev` wins so edits replicate deterministically across up to 8 computers.
    /// Appended last: variant order is wire format.
    DeskMap {
        rev: u64,
        nodes: Vec<DeskNodeWire>,
    },
    /// Either direction (proto 1.4): flash this computer's name/slot banner on its own screen
    /// ("Identify" button in the map editor). Appended last: variant order is wire format.
    Identify {
        label: String,
    },
    /// Either direction (proto 1.4): emergency panic hotkey — return every window and release
    /// every held key/button across all connected computers. Appended last: variant order is wire
    /// format.
    Panic,
    /// Viewer -> origin (proto 1.4, Phase 5 ARM/Pi): receiver's maximum decoded video dimensions
    /// and frame rate (e.g. `1920x1080 @ 60` on Raspberry Pi 4). Appended last: variant order is
    /// wire format.
    VideoCap {
        max_width: u32,
        max_height: u32,
        max_fps: u16,
    },
    /// Either direction (v1.2, shared clipboard, lossless PNG image): the sender's clipboard
    /// image changed. Only sent to a peer whose `Hello.capabilities` contains
    /// [`Capabilities::CLIPBOARD_IMAGE`], and only while both sides run the software KVM with
    /// clipboard sharing on. `png` is a valid PNG byte stream (`<= 8 MiB`). Appended last:
    /// variant order is wire format.
    ClipboardImage {
        seq: u32,
        png: Bytes,
    },
    /// Linux -> Windows (v1.5, encrypted audio bridge): tells the Windows peer whether any Linux
    /// application is actively recording from the virtual microphone, so Windows only captures and
    /// transmits mic audio on demand. Appended last: variant order is wire format.
    AudioDemand {
        mic_active: bool,
    },
}

/// First protocol minor version that understands [`Control::Clipboard`].
pub const CLIPBOARD_MINOR: u16 = 2;

/// First protocol minor version that understands [`Control::DeskPlacement`].
pub const DESK_MINOR: u16 = 3;

/// First protocol minor version that understands [`Control::DeskMap`], [`Control::Identify`],
/// [`Control::Panic`], [`Control::VideoCap`] and [`InputEvent::PointerRelative`].
pub const MAP_MINOR: u16 = 4;

/// One node in a replicated 2D screen map ([`Control::DeskMap`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskNodeWire {
    pub device_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub accept_input: bool,
    pub accept_windows: bool,
    pub share_clipboard: bool,
}

/// Where a computer sits relative to another (desk mode, [`Control::DeskPlacement`]). Variant
/// order is wire format: only append (a 2D map comes later as a new variant/message).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Placement {
    None,
    Left,
    Right,
}

/// One event of the shared mouse and keyboard ([`Control::Kvm`]). `x`/`y` are the virtual cursor
/// in the receiving desktop's logical pixels, tracked by the sending side. Wheel values use the
/// Windows convention: positive `dy_v120` scrolls up (away from the user), positive `dx_v120`
/// scrolls right; 120 = one notch. Variant order is wire format: only append.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KvmEvent {
    /// The cursor enters the receiving desktop at `x`,`y`.
    Enter {
        x: i32,
        y: i32,
    },
    /// The cursor left: release every key and button still down, stop emulating.
    Leave,
    Motion {
        dx: i32,
        dy: i32,
        x: i32,
        y: i32,
    },
    Button {
        button: Button,
        pressed: bool,
    },
    Wheel {
        dx_v120: i32,
        dy_v120: i32,
    },
    /// USB HID usage, keyboard page 0x07.
    Key {
        hid_usage: u16,
        pressed: bool,
    },
}

/// One 64x64 (edge-clipped) tile. Raw data = BGRA tight rows of the tile's real size; Lz4Xor data
/// is relative to the receiver's current mirror tile (see [`TileCodec::Lz4Xor`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tile {
    pub tx: u16,
    pub ty: u16,
    pub codec: TileCodec,
    pub data: Bytes,
}

/// A tile batch may be split across several messages with the same `frame_seq` (each <= 8 MiB).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Frame {
    TileBatch {
        frame_seq: u64,
        capture_us: u64,
        width: u32,
        height: u32,
        tiles: Vec<Tile>,
        settle: bool,
    },
    Video {
        frame_seq: u64,
        capture_us: u64,
        codec: VideoCodec,
        keyframe: bool,
        data: Bytes,
    },
    Resize {
        width: u32,
        height: u32,
    },
}
