//! Golden wire files: one per message variant with fixed values. `WB_UPDATE_GOLDEN=1` rewrites them.

use bytes::Bytes;
use std::path::PathBuf;
use wb_proto::*;

fn hello() -> Hello {
    Hello {
        proto_major: PROTO_MAJOR,
        proto_minor: PROTO_MINOR,
        app_version: "0.1.0".into(),
        device_id: "dev-0123".into(),
        device_name: "PC-Tim".into(),
        os: Os::Windows,
        capabilities: Capabilities::LZ4_TILES | Capabilities::ORIGIN | Capabilities::VIEWER,
    }
}

fn controls() -> Vec<(&'static str, Control)> {
    let ev = |name, ev| {
        (
            name,
            Control::Input {
                lease_id: 7,
                seq: 3,
                ev,
            },
        )
    };
    vec![
        ("control_hello", Control::Hello(hello())),
        (
            "control_heartbeat",
            Control::Heartbeat {
                seq: 1,
                sent_us: 1_000_000,
            },
        ),
        (
            "control_heartbeat_ack",
            Control::HeartbeatAck {
                seq: 1,
                echo_sent_us: 1_000_000,
                recv_us: 1_000_250,
            },
        ),
        (
            "control_window_spawn",
            Control::WindowSpawn {
                lease_id: 0xDEAD_BEEF_0102_0304,
                origin_name: "PC-Tim".into(),
                origin_os: Os::Windows,
                process_name: "notepad.exe".into(),
                title: "Untitled - Notepad".into(),
                width: 1280,
                height: 720,
                y_ratio: 0.5,
                edge: Edge::Right,
                flags: SpawnFlags::VIEW_ONLY,
            },
        ),
        (
            "control_window_meta",
            Control::WindowMeta {
                lease_id: 7,
                title: Some("New title".into()),
                view_only_reason: Some(ViewOnlyReason::Elevated),
            },
        ),
        (
            "control_lease_end",
            Control::LeaseEnd {
                lease_id: 7,
                reason: EndReason::Error(42),
            },
        ),
        ev(
            "control_input_pointer_move",
            InputEvent::PointerMove {
                x: 10,
                y: 20,
                buttons: 1,
            },
        ),
        ev(
            "control_input_pointer_button",
            InputEvent::PointerButton {
                x: 10,
                y: 20,
                button: Button::Right,
                pressed: true,
                click_count: 2,
            },
        ),
        ev(
            "control_input_wheel",
            InputEvent::Wheel {
                x: 5,
                y: 6,
                dx_v120: -120,
                dy_v120: 240,
            },
        ),
        ev("control_input_pointer_leave", InputEvent::PointerLeave),
        ev(
            "control_input_key",
            InputEvent::Key {
                hid_usage: 0x04,
                pressed: true,
                mods: Mods::CTRL | Mods::SHIFT,
                repeat: false,
            },
        ),
        ev(
            "control_input_text",
            InputEvent::Text {
                utf8: "h\u{e9}llo".into(),
            },
        ),
        (
            "control_input_feedback",
            Control::InputFeedback {
                lease_id: 7,
                seq: 3,
                outcome: InjectOutcome::Escalated(Profile::NestedWin32),
            },
        ),
        (
            "control_input_feedback_rejected",
            Control::InputFeedback {
                lease_id: 7,
                seq: 4,
                outcome: InjectOutcome::Rejected(Why::RateLimited),
            },
        ),
        (
            "control_verify_hashes",
            Control::VerifyHashes {
                lease_id: 7,
                frame_seq: 99,
                tile_hashes: vec![1, u64::MAX, 0x0123_4567_89AB_CDEF],
            },
        ),
        (
            "control_stats",
            Control::Stats(Stats {
                counters: vec![("tiles_sent".into(), 12), ("payload_bytes".into(), 3456)],
            }),
        ),
        (
            "control_frame_ack",
            Control::FrameAck {
                lease_id: 0xDEAD_BEEF_0102_0304,
                frame_seq: 4242,
            },
        ),
        (
            "control_window_geometry",
            Control::WindowGeometry {
                lease_id: 0xDEAD_BEEF_0102_0304,
                client_x: 1,
                client_y: 31,
                client_w: 1280,
                client_h: 720,
            },
        ),
        (
            "control_resize_request",
            Control::ResizeRequest {
                lease_id: 0xDEAD_BEEF_0102_0304,
                width: 1600,
                height: 900,
            },
        ),
        ("control_teleport_request", Control::TeleportRequest),
        (
            "control_view_size",
            Control::ViewSize {
                lease_id: 0xDEAD_BEEF_0102_0304,
                width: 1584,
                height: 1078,
            },
        ),
        (
            "control_keyframe_request",
            Control::KeyframeRequest {
                lease_id: 0xDEAD_BEEF_0102_0304,
            },
        ),
        (
            "control_kvm_ready",
            Control::KvmReady {
                width: 5120,
                height: 1440,
                absolute: true,
            },
        ),
        (
            "control_kvm_enter",
            Control::Kvm(KvmEvent::Enter { x: 5118, y: 720 }),
        ),
        ("control_kvm_leave", Control::Kvm(KvmEvent::Leave)),
        (
            "control_kvm_motion",
            Control::Kvm(KvmEvent::Motion {
                dx: -3,
                dy: 7,
                x: 100,
                y: 200,
            }),
        ),
        (
            "control_kvm_button",
            Control::Kvm(KvmEvent::Button {
                button: Button::Right,
                pressed: true,
            }),
        ),
        (
            "control_kvm_wheel",
            Control::Kvm(KvmEvent::Wheel {
                dx_v120: 0,
                dy_v120: -120,
            }),
        ),
        (
            "control_kvm_key",
            Control::Kvm(KvmEvent::Key {
                hid_usage: 0x4D,
                pressed: false,
            }),
        ),
        (
            "control_clipboard",
            Control::Clipboard {
                seq: 4,
                text: "copied text".into(),
            },
        ),
        (
            "control_desk_placement",
            Control::DeskPlacement {
                side: Placement::Left,
            },
        ),
        ev(
            "control_input_pointer_relative",
            InputEvent::PointerRelative {
                dx: -12,
                dy: 8,
                buttons: 1,
            },
        ),
        (
            "control_desk_map",
            Control::DeskMap {
                rev: 42,
                nodes: vec![
                    DeskNodeWire {
                        device_id: "0123456789abcdef".into(),
                        x: 0,
                        y: 0,
                        width: 3840,
                        height: 2160,
                        accept_input: true,
                        accept_windows: true,
                        share_clipboard: true,
                    },
                    DeskNodeWire {
                        device_id: "fedcba9876543210".into(),
                        x: -3440,
                        y: 0,
                        width: 3440,
                        height: 1440,
                        accept_input: true,
                        accept_windows: true,
                        share_clipboard: true,
                    },
                ],
            },
        ),
        (
            "control_identify",
            Control::Identify {
                label: "1: PC-Tim".into(),
            },
        ),
        ("control_panic", Control::Panic),
        (
            "control_video_cap",
            Control::VideoCap {
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
            },
        ),
    ]
}

fn frames() -> Vec<(&'static str, Frame)> {
    vec![
        (
            "frame_tile_batch",
            Frame::TileBatch {
                frame_seq: 5,
                capture_us: 123_456,
                width: 130,
                height: 70,
                tiles: vec![
                    Tile {
                        tx: 0,
                        ty: 0,
                        codec: TileCodec::Raw,
                        data: Bytes::from_static(&[1, 2, 3, 4]),
                    },
                    Tile {
                        tx: 2,
                        ty: 1,
                        codec: TileCodec::Lz4,
                        data: Bytes::from_static(&[9, 8, 7]),
                    },
                ],
                settle: true,
            },
        ),
        (
            "frame_tile_batch_xor",
            Frame::TileBatch {
                frame_seq: 8,
                capture_us: 222_222,
                width: 130,
                height: 70,
                tiles: vec![
                    Tile {
                        tx: 1,
                        ty: 0,
                        codec: TileCodec::Raw,
                        data: Bytes::from_static(&[5, 6, 7, 8]),
                    },
                    Tile {
                        tx: 0,
                        ty: 0,
                        codec: TileCodec::Lz4Xor,
                        data: Bytes::from_static(&[0x1F, 0, 0x01, 0, 0x20]),
                    },
                ],
                settle: false,
            },
        ),
        (
            "frame_video",
            Frame::Video {
                frame_seq: 6,
                capture_us: 654_321,
                codec: VideoCodec::Hevc,
                keyframe: true,
                data: Bytes::from_static(&[0, 0, 0, 1, 0x40]),
            },
        ),
        (
            "frame_resize",
            Frame::Resize {
                width: 1920,
                height: 1080,
            },
        ),
    ]
}

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
}

fn check(name: &str, bytes: &[u8]) {
    let path = golden_dir().join(format!("{name}.bin"));
    if std::env::var_os("WB_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        return;
    }
    let want = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("missing golden {path:?}: {e} (WB_UPDATE_GOLDEN=1)"));
    assert_eq!(
        want, bytes,
        "golden mismatch for {name}; wire format changed?"
    );
}

#[test]
fn control_golden() {
    for (name, msg) in controls() {
        let bytes = encode(&msg).unwrap();
        check(name, &bytes);
        let mut d = Decoder::<Control>::new();
        d.push(&bytes);
        assert_eq!(d.next().unwrap().unwrap(), Decoded::Msg(msg), "{name}");
    }
}

#[test]
fn frame_golden() {
    for (name, msg) in frames() {
        let bytes = encode(&msg).unwrap();
        check(name, &bytes);
        let mut d = Decoder::<Frame>::new();
        d.push(&bytes);
        assert_eq!(d.next().unwrap().unwrap(), Decoded::Msg(msg), "{name}");
    }
}

#[test]
fn capabilities_are_u32_on_the_wire() {
    let bytes = postcard::to_stdvec(&(Capabilities::LZ4_TILES | Capabilities::VIEWER)).unwrap();
    assert_eq!(bytes, vec![0x81, 0x01]); // varint(129)
}

#[test]
fn clipboard_image_round_trips_without_changing_golden() {
    let msg = Control::ClipboardImage {
        seq: 7,
        png: Bytes::from_static(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3]),
    };
    let bytes = encode(&msg).unwrap();
    let mut d = Decoder::<Control>::new();
    d.push(&bytes);
    assert_eq!(d.next().unwrap().unwrap(), Decoded::Msg(msg));
    assert_eq!(Capabilities::CLIPBOARD_IMAGE.bits(), 1 << 9);
}
