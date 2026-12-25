# 05 — Wire Protocol & Security

## 1. Transport
- **QUIC** (`quinn`) over UDP, default port 49200 (configurable), TLS 1.3 (`rustls`).
  Why not the drafts' single TCP socket: a multi-MB frame on one TCP stream head-of-line-blocks
  heartbeats and input, which causes false 1.5 s timeouts under load. QUIC gives independent
  streams and built-in encryption.
- Streams:
  - **Control** (bidirectional, opened by the connecting side): Hello, heartbeats, lease lifecycle,
    input, feedback, stats, debug verification.
  - **Frames** (unidirectional, one per lease, origin → viewer): tile batches, video, resize.
  - Frame senders MUST pace output to at most ~70 % of measured link capacity (or bound bytes in flight per lease); a saturated link raises control-stream RTT from ~0.5 ms to 15-40 ms (ADR 0008). A completed QUIC write only means the data is buffered, so the bound uses viewer acknowledgements (`FrameAck`, ≤ 2 un-acked batches per lease; M4), not write completion. Control and input share the QUIC connection with the frame streams; the control stream uses default stream priority.
  - M7 W4 (several windows per peer): each lease has its own QUIC connection (one lease per connection; flow control and frames unchanged) and the dialling agent pools one idle connection per peer (`01 §7`). No new messages; the `--max-leases` cap is enforced at the origin.
- QUIC keep-alive 250 ms, max idle timeout 1.5 s (measured, ADR 0008: a killed peer is detected in 1.51-1.55 s on the LAN, idle or under saturation, and no heartbeat was lost under about 0.9 Gbps of frame traffic). This is a second liveness mechanism but fires at the same ~1.5 s as the 3 x 500 ms heartbeat rule, so either is sufficient to trigger recovery; neither pre-warns the other.
- Encoding: `postcard` (serde) enums, each message length-prefixed (u32 LE). Max message 16 MiB.

## 2. Versioning
`Hello { proto_major, proto_minor, app_version, device_id, device_name, os, capabilities }`,
capabilities = bitflags `{ LZ4_TILES, VIDEO_HEVC, VIDEO_H264, INPUT_POINTER, INPUT_KEYS, INPUT_TEXT, ORIGIN, VIEWER }`.
- Major mismatch → `Incompatible { need }`; the UI says which side to update.
- Minor → features by capability intersection. Unknown message types from a newer minor version are
  skipped (the length prefix makes that possible).
- Minor history: 1.1 `KvmReady`/`Kvm`; 1.2 `Clipboard` (`CLIPBOARD_MINOR`); **1.3 `DeskPlacement`**
  (`DESK_MINOR`, P1 desk mode). A sender gates each on the peer's `Hello.proto_minor`.
- ALPNs on the same UDP port: `windowbridge/1` (sessions, pinned peers only) and, in desk mode only,
  `wb-pair/1` (PIN pairing, §4).

## 3. Messages (protocol v1)
```rust
// Control stream
enum Control {
    Hello(Hello),
    Heartbeat    { seq: u32, sent_us: u64 },                              // every 500 ms, both ways
    HeartbeatAck { seq: u32, echo_sent_us: u64, recv_us: u64 },          // RTT + NTP-style clock offset
    WindowSpawn  { lease_id: u64, origin_name: String, origin_os: Os, process_name: String,
                   title: String, width: u32, height: u32, y_ratio: f32, edge: Edge,
                   flags: SpawnFlags /* VIEW_ONLY, … */ },
    WindowMeta   { lease_id: u64, title: Option<String>, view_only_reason: Option<ViewOnlyReason> },
    LeaseEnd     { lease_id: u64, reason: EndReason /* UserReturn, ViewerClosed, AppExited, Error(u16), Shutdown */ },
    Input        { lease_id: u64, seq: u32, ev: InputEvent },
    InputFeedback{ lease_id: u64, seq: u32, outcome: InjectOutcome /* Delivered, NoEffect, Escalated(Profile), Rejected(Why) */ },
    ResizeRequest{ lease_id: u64, width: u32, height: u32 },                 // M5 Part D: viewer -> origin, desired capture size in source px
    TeleportRequest,                                                         // M5 Part D: viewer -> origin, "teleport your foreground window to me" (unit variant, last)
    VerifyHashes { lease_id: u64, frame_seq: u64, tile_hashes: Vec<u64> },   // test/debug builds only
    Stats(Stats),                                                          // ≤ 1 Hz and only when changed
    // M7, appended last (variant order is wire format):
    ViewSize     { lease_id: u64, width: u32, height: u32 },                 // viewer -> origin, physical px of the PiP picture
    KeyframeRequest { lease_id: u64 },                                       // viewer -> origin, "send an IDR"
}
enum InputEvent {                       // pointer coords are source-capture pixels
    PointerMove   { x: u32, y: u32, buttons: u8 },
    PointerButton { x: u32, y: u32, button: Button, pressed: bool, click_count: u8 },
    Wheel         { x: u32, y: u32, dx_v120: i32, dy_v120: i32 },
    PointerLeave,
    Key           { hid_usage: u16, pressed: bool, mods: Mods, repeat: bool },
    Text          { utf8: String },
}
// Frame stream (one per lease)
enum Frame {
    TileBatch { frame_seq: u64, capture_us: u64, width: u32, height: u32,
                tiles: Vec<Tile /* tx: u16, ty: u16, codec: Raw | Lz4 | Lz4Xor, data: Bytes */>, settle: bool },
    Video     { frame_seq: u64, capture_us: u64, codec: VideoCodec, keyframe: bool, data: Bytes },
    Resize    { width: u32, height: u32 },     // viewer reallocates; next TileBatch is complete
}
```
Tile codecs: `Raw` = BGRA tight rows of the (edge-clipped) tile; `Lz4` = LZ4 of that; `Lz4Xor` = LZ4 of
(new tile XOR the receiver's current tile) — valid because a lease's tiles arrive in order on one
reliable stream, so the viewer's mirror equals the origin's last-sent pixels. The first batch of a
lease and the first batch after a resize are complete and never delta. M2: a blinking caret costs
121 B per blink with `Lz4Xor` vs 1 492 B with `Lz4`. `frame_seq` = per-lease logical batch number (a
batch may be split into several `TileBatch` messages ≤ 8 MiB with the same `frame_seq`); `capture_us`
= origin wall-clock µs at capture. M4 adds `Control::FrameAck { lease_id, frame_seq }` (viewer →
origin after applying a batch) for application-level backpressure, appended as the last `Control` variant.

`ResizeRequest` (M5 Part D, appended after `WindowGeometry`): viewer → origin, sent at most every 50 ms during a PiP resize drag and once at the end; the unit is the **capture** size in source pixels. Origin side: accepted only from the peer that owns the lease (same rule as `Input`; otherwise ignored and counted in `resize_refused`, no reply); **latest wins** (one pending request per lease, applied at most every 30 ms by the lease's worker, never on the network task); clamped to `160x120 ..= work area of the window's monitor`; a maximised window is un-maximised first (AlphaGhost); refused — nothing changed, logged and counted with a reason, no wire reply — for a hung or minimised target, a view-only lease (elevated/protected/blocklisted), or a maximised EdgeSliver/Offscreen window. Success is observable as `Frame::Resize` + a complete batch + a new `WindowGeometry`; the viewer keeps scaling the picture until then. Logs carry counts and sizes only, never titles.

`TeleportRequest` (M5 Part D, appended after `ResizeRequest`, unit variant, golden `control_teleport_request.bin`): viewer → origin, sent once when the user presses the teleport hotkey on the viewer PC (the pull shortcut, `01 §8`): "teleport your current foreground window to me". The origin handles it exactly like its own hotkey pressed with the arrow toward that peer (`via = peer-hotkey`): the peer must be a viewer named in `[layout]` and must not already show a lease; `--teleport-allow`, the blocklist, protected/elevated, capture-protected and shell/desktop refusals all apply; at most 1 request per second per peer (extra requests are refused and counted); `--no-peer-teleport` refuses all. Refusals are logged and counted (`status`: `peer_teleport_requests`, `peer_teleport_refused`, `last_peer_teleport`), with no wire reply (the viewer simply sees no `WindowSpawn`). Logs carry exe name, hwnd and outcome, never titles.

**M7 motion video.** Capabilities: the origin sets `VIDEO_HEVC`/`VIDEO_H264` only for codecs NVENC opened (startup probe) and only without `--no-video`; the viewer only for codecs whose decoder probe opened (Linux FFmpeg/NVDEC, software fallback) and only without `--no-video`; the Windows viewer never sets them. A lease uses video only if both sides advertise a common codec; HEVC is preferred unless the origin runs `--video-codec h264`. `Frame::Video` is unchanged since M2: one Annex-B access unit per message on the lease's frame stream; it shares the lease's `frame_seq` counter with tile batches and is acknowledged with the existing `FrameAck` (one ack per video frame, like a one-part batch; counted in the same `MAX_UNACKED = 2` window). Stream: HEVC Main / H.264 High, 8-bit 4:2:0, no B-frames, infinite GOP, IDR at every motion episode start, on size change, after encoder errors and on `KeyframeRequest`; VUI BT.709 limited range; CBR, one-frame VBV. `TileBatch.settle` is set on the **last** part of a settle batch only (earlier parts of a split batch carry `false`); the viewer switches from video back to its mirror once that part is applied.

`ViewSize` (M7, appended after `TeleportRequest`, golden `control_view_size.bin`): viewer → origin, physical px of the PiP picture, sent at lease start and on change, debounced 200 ms on the viewer. The origin clamps each dimension to 16384; `0` = unknown → encode at capture size. Only the lease's owning connection may send it (others are ignored); latest wins. The encoded size is `fit(capture, view)`, never larger than the capture and clamped into NVENC limits (out of limits → tiles).

`KeyframeRequest` (M7, appended after `ViewSize`, golden `control_keyframe_request.bin`): viewer → origin after a decode error or when the stream joined without a keyframe; the viewer sends at most 1/s. The origin honours at most 1 per 250 ms and ignores it for leases the peer does not own.

`DeskPlacement { side: Placement }` (P1, proto 1.3, appended after `Clipboard`, golden `control_desk_placement.bin`; `Placement` = `None | Left | Right`, variant order is wire format): either direction, desk mode only. Meaning: "you are now on my `side`" — the sender's user placed the receiver there (`windowbridge set-side`). The receiver looks up the member by the certificate fingerprint of the connection it arrived on (never by name), stores the **mirror** (`Left` ↔ `Right`, `None` stays) in its `desk.toml`, applies the one-member-per-side rule and does not echo it back. Only sent to peers whose `Hello.proto_minor >= 3`; older peers skip it (unknown message). Ignored on a connection that is not a paired member's.

Changes vs drafts: random `lease_id` instead of raw HWND (native handles never leave the origin and
ids can't be guessed); per-tile lists instead of one bounding box; text separate from keys;
heartbeat acks with timing for latency measurement; explicit end reasons.

## 4. Pairing & trust
- Each device generates a key pair and self-signed certificate at first run (`rcgen`), stored in the
  user profile with user-only ACLs.
- As built in P1 (desk mode, `agent --config-dir DIR`; details and the CLI contract in
  `docs/plans/P1.md`):
- `device_id` = the first 16 hex digits of the certificate fingerprint (as in `Hello`). Members are
  identified by `device_id` + pinned fingerprint, never by name.
- Discovery: mDNS/DNS-SD `_windowbridge._udp.local.` (`mdns-sd`, pure Rust), port = `quic_port`, TXT
  `id`, `name`, `os`, `pm` (proto `major.minor`), `fp` (full fingerprint). Discovery is not trust: it
  only lists computers and refreshes a member's `last_addr` when `id` AND `fp` match the pinned
  values; an advert with a known `id` but another `fp` is counted (`fingerprint_mismatches`) and
  ignored. If multicast is unavailable, pairing by typed address still works.
- Pairing ALPN `wb-pair/1` on the session port. The host's TLS layer admits an **unpinned** client
  certificate only while a pairing window is open or pairing is locked (so the joiner can be told);
  after the handshake the negotiated ALPN is checked: a `windowbridge/1` connection must still be
  pinned (else closed, code 0x20), a `wb-pair/1` connection outside a window is closed (0x10). The
  joiner accepts any server certificate (TLS 1.3 signature still verified). Both sides capture the
  peer fingerprint from the TLS session.
- Pairing protocol (u32 BE length + JSON, ≤ 8 KiB per message, 10 s per step):
  `Start {v, spake: msg_A, device_id, name, os, quic_port, side}` → `Reply {spake: msg_B,
  device_id, name, os, quic_port, confirm: mac_host}` → `Confirm {confirm: mac_joiner}` → `Done`.
  **SPAKE2** (`spake2` 0.4, Ed25519 group), password = the PIN, identity A = joiner fingerprint,
  identity B = host fingerprint (as captured from TLS). `k = HMAC-SHA256(spake_key, "wb-pair/1 key
  confirmation")`; `mac_role = HMAC-SHA256(k, role || transcript)` with role `host`/`joiner` and
  transcript = `"windowbridge pairing v1"` + length-prefixed (joiner fp, host fp, joiner id, host id,
  side, msg_A, msg_B); compared in constant time. Each side checks the claimed `device_id` equals
  its TLS fingerprint prefix. Nothing is stored before both MACs verify; the host stores the joiner,
  then sends `Done`; the joiner stores the host on `Done`.
- Pairing window: random 6-digit PIN from the OS CSPRNG (rejection sampling), valid 120 s, one
  window and one attempt at a time; an attempt is counted when `Start` arrives; 3 failed attempts
  end the window and lock pairing for 60 s. Every failure closes with code 0x12 (`FAILED`); the
  joiner learns "wrong PIN" only from its own failed MAC check. Other codes: 0x10 not accepting,
  0x11 locked, 0x13 busy, 0 done. The PIN and keys are never logged and are zeroized.
- Trust store: `DIR/desk.toml` (`[[members]]` with `cert_fingerprint`), atomic writes, 0600 on
  Unix. Pairing and forgetting apply live (shared `PinSet`); forgetting closes the member's
  connections (code 0x30).
- After pairing: mutual TLS with pinned fingerprints only. Unpaired connections are closed before
  any application message.
- Dev mode (M2–M8): fingerprints come from `testbed.toml`. Same security model, only the UX is
  skipped. **There is no unauthenticated mode, not even in dev.**

## 5. Threat model
WindowBridge accepts *remote keyboard and mouse input into local apps* — functionally a
remote-control tool. Treat it as one.

| Threat | Control |
|---|---|
| LAN attacker injects input or views windows | mutual TLS + pinned peers; no plaintext mode |
| Paired peer compromised | input accepted only for leases the origin granted to that peer; coordinates clamped to the leased window; ≤ 2000 input events/s; `ResizeRequest` only for own leases, clamped, latest-wins (a flood costs at most one `SetWindowPos` per 30 ms); "recall all" hotkey (`Win+Alt+↓` / `Meta+Alt+↓`) ends every lease and blocks input |
| Paired peer asks for a window (`TeleportRequest`) | takes only the origin's current foreground window, and only after a user key press on the peer; rate-limited to 1/s per peer; at most `--max-leases` (default 4) leases per peer; every allow/block/protected/elevated rule of the local hotkey applies; `--no-peer-teleport` turns it off; refusals counted in `status` |
| Paired peer sends `ViewSize` / `KeyframeRequest` (M7) | `ViewSize`: owner-only, dimensions clamped to 16384, latest wins; cannot make the origin upscale (encoded size = fit(capture, view), never larger than capture, clamped into NVENC limits; out of limits → tiles). `KeyframeRequest`: owner-only, rate-limited, costs at most one IDR per 250 ms |
| Malformed or hostile `Frame::Video` at the viewer (M7) | bounded by the existing message/frame size limit; decoder errors never panic: the viewer asks for a keyframe and keeps the last picture |
| LAN attacker guesses the pairing PIN (P1) | SPAKE2: one online guess per attempt, no offline dictionary attack from a transcript; only while the user shows a PIN (120 s); 3 attempts, then a 60 s lock; one attempt at a time |
| Man in the middle during pairing (P1) | SPAKE2 identities and the confirmation transcript bind both TLS fingerprints as each side saw them; a relay that terminates TLS makes the confirmation fail |
| Spoofed mDNS advert (P1) | discovery never creates trust; a member's address changes only on an advert with its pinned fingerprint, and the TLS pin check still applies when dialling. The fingerprint is public, so a LAN attacker can redirect a member's `last_addr` (denial of service until the real advert is seen again), never impersonate it |
| Sensitive window teleported by accident | refuse capture-protected windows (`WDA_EXCLUDEFROMCAPTURE`, DRM); user blocklist (e.g. password manager) |
| Anti-cheat bans | built-in blocklist of processes protected by common anti-cheat systems (EAC, BattlEye, Vanguard, …) — refused entirely |
| Privilege escalation via the agent | agent runs unelevated; elevated targets are view-only; no DLL injection, no in-process hooks in other apps |
| Network exposure | listen only with ≥ 1 paired peer or during pairing; Windows Firewall rule scoped to the active profile + LocalSubnet (Private preferred; when the LAN is classified Public — as on the testbed — scope to Public + the paired peers' addresses and tell the user); Linux firewalld/ufw rule documented |
| Tampered journal/profiles | user-profile ACLs; identity check before acting on any journal entry |
| Supply chain | `cargo deny` (licenses + advisories) and `cargo audit` in CI, committed `Cargo.lock`, signed release binaries |

Privacy: telemetry off by default; opt-in, aggregate counters only — never pixels, titles or
keystrokes. Logs record input event *types and counts*, never key values or text.

## 6. Fuzzing & protocol tests
- `cargo fuzz` target per decoder (`Control`, `Frame`): 60 s per target in CI, longer nightly.
- Property tests: differ + codec round trip reconstructs bit-exactly on a receiver model.
- Golden files: encoded v1 messages committed under `tests/golden/` so accidental wire changes fail.
