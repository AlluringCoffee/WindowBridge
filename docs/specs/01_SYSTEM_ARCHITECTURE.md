# 01 — System Architecture & Freeze-Frame Engine

## 1. Vocabulary
- **Origin** — machine where the app process runs. **Viewer** — machine showing the PiP.
- **Lease** — one teleported window. On the wire it is a random `lease_id: u64`. Native handles
  (HWND, KWin window UUID) never leave the origin.
- **Parking** — hiding the origin window from the user while it keeps rendering.
- **Edge strip** — the in-bounds drop zone on the screen edge that faces a given peer.
- All coordinates are **physical pixels** unless stated otherwise (the process is Per-Monitor-V2 DPI aware).

## 2. Processes — one binary `windowbridge`, several roles
| Role | What it does | If it dies |
|---|---|---|
| `windowbridge guardian` | Tiny supervisor: launches the agent, waits on its process handle and a watchdog tick, runs journal recovery on abnormal exit or hang, restarts the agent with backoff. No network, no capture, no GUI. On Linux a systemd user unit plays this role (`Restart=on-failure`, `ExecStopPost=windowbridge recover --all`). | startup sweep covers the rest (agent re-spawning the guardian: M4+) |
| `windowbridge agent` | Discovery/transport, edge trigger, capture, parking, input injection, PiP rendering, tray. Idle until told to teleport (control pipe `\\.\pipe\windowbridge-control`): a guardian restart never re-parks anything. | guardian restores all parked windows within 1 s (M3: ~12 ms detect → verified restore) |
| `windowbridge teleport` / `return` / `status` / `shutdown` | Control-pipe clients for the agent (dev/test; later the tray, hotkey and edge trigger use the same path). | — |
| `windowbridge recover [--all \| --lease ID]` | One-shot recovery from the journal. Used by guardian, systemd, tests, users. | — |
| `windowbridge stats --json` | Reads live agent metrics over local IPC (named pipe / UNIX socket). Used by tests. | — |
| `wb-testpattern` | Test fixture app (`06 §4`). Never shipped. | — |

## 3. Workspace
```text
windowbridge/                       # git repo at E:\AI\windowbridge (see 06 §1)
├── Cargo.toml                      # workspace, shared lints, release profile
├── crates/
│   ├── wb-proto/    # wire messages, framing, versioning — no OS deps, fuzzed
│   ├── wb-core/     # tile differ, codec state machine, lease model + journal, session/heartbeat
│   │                #   state machine, metrics, platform traits — OS-agnostic, heavily unit-tested
│   ├── wb-net/      # QUIC (quinn + rustls), pairing (SPAKE2), mDNS discovery
│   ├── wb-codec/    # LZ4 tiles; VideoEncoder/VideoDecoder traits + FFmpeg backend
│   ├── wb-render/   # winit + wgpu PiP renderer, egui HUD — shared by both OSes
│   ├── wb-win32/    # WinEventHook edge trigger, WGC capture, parking, InputRouter, restore
│   ├── wb-linux/    # KWin bridge (D-Bus + generated scripts), screencast capture (PipeWire),
│   │                #   Minimized parking, input (libei / fake_input), layer-shell drop strip
│   ├── wb-app/      # the `windowbridge` binary: CLI, guardian, agent wiring, tray, settings
│   └── wb-testkit/  # wb-testpattern fixture + probes for acceptance tests
├── kwin/windowbridge-edge/         # KWin script package (metadata.json, contents/code/main.js)
├── packaging/{windows,linux}/      # installers; linux .desktop declares X-KDE-Wayland-Interfaces
├── tools/                          # discover.ps1/.sh, test runners
└── docs/{specs,adr,evidence}/ ENVIRONMENT.md BENCHMARKS.md
```
Crate names are `wb-*` everywhere (the drafts mixed `wb-*` and `windowbridge-*`).
UI stack is decided: winit + wgpu + egui, `tray-icon` for the tray. No Tauri/webview.

Platform traits in `wb-core` (sketch — refine in M2):
```rust
trait WindowHost {                                   // origin side
    fn describe(&self, w: NativeWindow) -> Result<WindowInfo>;   // title, exe, pid, rect, dpi,
                                                                  // protected?, elevated?
    fn park(&self, w: NativeWindow, s: ParkStrategy) -> Result<ParkToken>; // journal entry already durable
    fn unpark(&self, t: &ParkToken, mode: RestoreMode) -> Result<()>;
    fn capture(&self, w: NativeWindow, sink: FrameSink) -> Result<CaptureHandle>; // push-based
    fn inject(&self, lease: &Lease, ev: &InputEvent) -> Result<InjectOutcome>;
}
trait EdgeTrigger { /* emits TeleportIntent { window, edge, y_ratio } */ }
trait PipHost     { /* create/update/close PiP windows, keep-above, placement */ }
```

## 4. Parking (origin side) — measured in S1 (ADR 0001, Windows) and S5 (ADR 0005, Linux)
Minimised windows stop rendering on Windows (DWM), so minimising is not parking there. On KDE/KWin 6.8 (S5, ADR 0005) a minimised window keeps rendering and a window screencast of it keeps delivering full-rate, bit-valid frames, so Minimized is the default Linux parking strategy. Apps also throttle when they *think* they are hidden: **Chromium/Electron's native
window-occlusion tracking** treats fully off-screen or fully covered windows as hidden and stops
painting. Flip-model and `WS_EX_NOREDIRECTIONBITMAP` (DirectComposition) windows don't support
`WS_EX_LAYERED` (S1: on build 26220 `SetLayeredWindowAttributes` nonetheless succeeded on them, so this is a runtime check, not a static exclusion). So no single strategy fits every app: **parking is a per-app profile**, measured
and learned exactly like input profiles (`02 §5`).

Windows candidates (`ParkStrategy`):
| Strategy | How | Expected | Risks |
|---|---|---|---|
| `EdgeSliver` (fallback) | `SetWindowPos` so the **first client-area column** is the 1 px that remains on the edge that does not face a KVM edge (PC-Tim: x = virtual-right − 1, i.e. `rect.left = vright − 1 − (ClientToScreen(0,0).x − rect.left)`), `HWND_BOTTOM`, `SWP_NOACTIVATE`; `ITaskbarList::DeleteTab` | S1: 60 fps for GDI, flip-model, Chromium, Terminal, Explorer. Positioning the window **RECT** at the edge leaves 0 visible pixels (7 px invisible border) and stops GDI apps (3.7 fps); keeping only the visible frame column stops them (0 fps) | a 1–2 px line is visible at the screen edge and that column hit-tests as the window; OS may move it on display change |
| `AlphaGhost` (**default**) | keep position; add `WS_EX_LAYERED \| WS_EX_TRANSPARENT`, alpha = 1; `DeleteTab` | S1: 7/7 animated apps keep their native frame rate (GDI, wgpu DX12 flip-model, Chrome, Edge, Windows Terminal, Explorer); the window is visually gone and click-through | S1 saw `SetLayeredWindowAttributes` succeed even on `WS_EX_NOREDIRECTIONBITMAP` and flip-model windows on build 26220, so treat the old exclusion as a **runtime check** (verify read-back alpha and that `FrameArrived` continues, else fall back); journal and restore pre-existing layered attributes; an invisible full-size window stays over the user's screen; it **is listed in Alt-Tab** (M3 manual check; taskbar button removed) — selecting it is a user return (`03 §4`, M4); hiding it via `WS_EX_TOOLWINDOW` or an owner window is rejected (breaks capture / owner death destroys the window) |
| `Offscreen` | move fully outside the virtual screen (not −32000) | works for flip-model, Windows Terminal, Explorer | **confirmed to stop Chromium/Electron (0.2 fps, rAF 2.4–2.8 /s, CPU → 2 %) and GDI apps (0 fps)**; profile-learned only, never a default |
| ~~DwmCloak~~ | **removed**: DwmSetWindowAttribute(DWMWA_CLOAK) returns 0x80070005 (E_ACCESSDENIED) cross-process on build 26220 for every app; the window stays visible | – | – |

S1 measured, for every app × strategy: `FrameArrived` rate while the content animates at 60 fps,
target CPU/GPU, visible footprint, click-through behaviour, restore correctness. Apps:
`wb-testpattern` (`--backend gpu`, a DX12 flip-model swap chain, and `--backend gdi`), Chrome and an Electron app (throwaway
profiles), Windows Terminal, Win11 Notepad (XAML-hosted), Explorer (hybrid), charmap (classic Win32).
**AlphaGhost wheel hit-test burst (M5).** Chromium/Electron (`Chrome_WidgetWin_*`: Chrome, Edge, VS Code, ...) handle a posted `WM_MOUSEWHEEL` only if `WindowFromPoint(lParam)` is their own window or a descendant, and they also stop rendering/handling input while their window-occlusion tracker finds the window covered. A ghost is `WS_EX_TRANSPARENT` (skipped by hit-testing) at `HWND_BOTTOM` (usually covered), so wheels were dropped (0/20). For AlphaGhost leases of a Chromium-family window, on the first wheel of a burst the input worker calls `park::ghost_hit_test_begin`: clears `WS_EX_TRANSPARENT` (layered, alpha 1 stay), raises the window `HWND_TOPMOST` without activation, and - only if the render child is hidden (occluded) and the window is not maximised - does a minimise/restore without activation, which makes Chromium re-evaluate occlusion (hide/show and a 1 px nudge did not). `ghost_hit_test_end` runs 150 ms after the last wheel and on lease end/return/shutdown/worker exit before the restore: `WS_EX_TRANSPARENT` back, `HWND_NOTOPMOST`, `HWND_BOTTOM`. `verify_parked` accepts a ghost in a burst; `restore` also clears a topmost flag left by a crash, so M3 journal restore and `recover` still work after `kill -9` mid-burst. **Trade-off:** for those ~150 ms (plus the burst) the ghost is hit-testable and on top, so a real click on PC-Tim at that spot within about 150 ms of a remote scroll lands in the invisible window. Other classes, other strategies and non-wheel events are unaffected (`wheel_hit_test_bursts` in `status`).

**Resize of a parked window (M5 Part D).** Resizing the PiP on the viewer resizes the *real* window so the app reflows: the viewer sends `Control::ResizeRequest { lease_id, width, height }` (desired capture size, source px). `park::resize_parked` makes the **capture** (DWM extended frame bounds, what WGC captures) that size, ±1 px: window size = requested + (`GetWindowRect` size − frame size), because `GetWindowRect` includes the invisible resize borders. The request is clamped to `160x120 ..= work area of the monitor the window is on`; an app's own min/max track size can still win (`resize applied` logs old → new → clamped). The call is `SetWindowPos(NOMOVE | NOZORDER | NOACTIVATE | NOOWNERZORDER)` — synchronous, so it runs on the lease's input worker (never the network task), latest request wins, at most one per 30 ms (`wb_core::resize::ResizeSlot`). Per strategy: **AlphaGhost** (default) — a maximised window is first un-maximised with `SetWindowPlacement(SW_SHOWNOACTIVATE)` to its normal rect (position is irrelevant for a ghost; `WS_EX_LAYERED|WS_EX_TRANSPARENT`, alpha 1 and z-order are untouched, so `verify_parked` stays true; the journal still holds the ORIGINAL placement, so return re-maximises); **EdgeSliver / Offscreen** — resized in place, then moved back to the strategy's parking position (a resize moves the sliver column / offscreen gap), but a *maximised* window is refused (un-maximising would put it on screen). Refused with a reason, nothing changed: hung target (`IsHungAppWindow`), minimised, view-only lease (elevated, protected, blocklisted: UIPI blocks it), lease ending. Resizes are self-inflicted and must not end the lease: `NOACTIVATE` raises no foreground event; after an un-maximise the lease's "own injection" window (1.5 s) also covers the foreground watcher; `verify_parked`, display-change re-park and the wheel hit-test burst only look at style/alpha/parked geometry, which a resize keeps. The capture path then emits `Frame::Resize` and a complete batch, and the geometry poll sends the new `WindowGeometry`. `status` shows `resize_requests`, `resize_applied`, `resize_refused`, `last_resize_refusal` (agent total and per lease).

S1 result (ADR 0001): `AlphaGhost` is the default for every class, `EdgeSliver` (client column) the fallback, `Offscreen` only as a learned per-app profile, `DwmCloak` removed; per-app results and overrides go to `app_profiles.json`. Not measured in S1: Win11 Notepad (XAML), Alt-Tab/Task View visibility of ghosted windows (→ M3).

**Refuse to park** (toast, window untouched) when: the window is capture-protected
(`GetWindowDisplayAffinity` ≠ `WDA_NONE`), capture yields no first frame within 500 ms of the capture
session starting (device setup, ~250–300 ms on PC-Tim, is logged separately; first frame ~20 ms), the target
is elevated and the agent isn't, it's the shell/desktop/taskbar, or it's blocklisted (`05 §5`).
Order matters: capture starts and the first frame arrives **before** the window is parked.

Linux strategies (S5 measured on KWin 6.8.2, ADR 0005). All of them keep the origin rendering at full rate while a screencast stream is attached:
- Minimized (default) — minimized=true plus skipTaskbar/skipSwitcher/skipPager. Capture stays 60 fps and pixel-exact.
- Offscreen — move fully outside the output. Same capture result; KWin does not throttle (unlike Windows/Chromium). Per-app re-verification in M8.
- EdgeSliver — 1 px on linux-ai's left edge (x = −(w−1)); same result.
- Ghost (opacity < 1) is REJECTED for capture: KWin applies the window opacity to the screencast, so at opacity 0.01 the captured luma is 1 % of the original and the content is lost (S5). Never lower opacity on a window that is being captured.

## 5. Capture
### Windows — Windows.Graphics.Capture via `windows-rs`
- `IGraphicsCaptureItemInterop::CreateForWindow(hwnd)` → `Direct3D11CaptureFramePool::CreateFreeThreaded`
  (`B8G8R8A8UIntNormalized`, 2 buffers). Event-driven `FrameArrived` only — no polling loop.
- Session: `IsCursorCaptureEnabled = false`; `RequestAccessAsync(Borderless)` once at startup (returns Allowed for an unpackaged exe on build 26220; `IsBorderRequired = false` also works without it), then `IsBorderRequired = false` per session (failure is non-fatal: the yellow border then shows). **`MinUpdateInterval` must be set to <= 1/120 s on every session** (default is 16 ms and drops a 60 fps source to ~48-56 fps). On 24H2+ `DirtyRegionMode = ReportOnly` and `frame.DirtyRegions` is a **hint**: S4 measured 0 false-negative tiles/pixels over ~2 200 frames (ADR 0004), but flip-model (DX12) windows always report the whole client area, so the hint only narrows GDI/Chromium/Win32 windows. Tile hashing stays the source of truth. ✔ S4: the capture image is exactly `DWMWA_EXTENDED_FRAME_BOUNDS` (`ContentSize` = its size; `GetWindowRect` is 7 px larger left/right/bottom).
- Readback: `CopySubresourceRegion` only the tiles intersecting dirty regions into a staging texture, `Map`, hash. Without hints: full-frame readback. Measured (ADR 0004): full-frame readback + 64x64 xxh3 hashing costs ~2.5 ms at 720p but ~21-29 ms at 4K (CPU read of mapped memory dominates), so at 4K without a narrow dirty hint (flip-model windows) cap the capture rate or hash on the GPU.
- On `ContentSize` change: recreate the frame pool, reset the tile grid, send a full frame. Detect it as `frame.ContentSize != pool size`; without a recreate WGC keeps delivering frames at the old texture size (top-left crop, no scaling), and the first frame after `Recreate` may still carry the old texture.
- `GraphicsCaptureItem.Closed` is delivered through the message queue of the thread that created the capture: create
  captures on a thread that pumps Win32 messages (M2: without it, a closed fixture was never reported).
- The `windows-capture` crate is a useful reference but may not expose the 24H2 APIs; use
  `windows-rs` directly.

### Linux — KDE Plasma 6 (measured in S5, ADR 0005)
- Preferred: KWin's `zkde_screencast_unstable_v1.stream_window(window_uuid, pointer = hidden)` →
  PipeWire node → `pipewire-rs` consumer (SHM BGRx first, DMA-BUF later). No picker dialog; targets
  the window by the UUID our KWin script reports. It is a restricted interface on KWin versions that enforce the `.desktop` whitelist (`X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1`, shipped by `packaging/linux`); on the testbed's KWin 6.8.2 it is advertised to every client (v6) with or without that file. Always probe the registry at runtime and fall back to the portal when it is absent. Measured: `BGRx` SHM (MemFd), variable framerate, 60 buffers/s for 60 fps content, ~4.5 ms median render→consumer, 1 buffer for a static window. The frame is the KWin **frame geometry** (server-side title bar included, no `SPA_META_VideoCrop`); crop to the client rect using the bridge's client/frame geometry. Lease geometry (`WindowSpawn` width/height), `y_ratio` and hit-testing use client-rect math, not frame geometry.
- Fallback (GNOME, Flatpak, other compositors): xdg-desktop-portal ScreenCast via `ashpd`,
  `SourceType::Window`, `persist_mode = 2` restore tokens. First use shows a picker — fallback only. Prepared in S5 but not run (needs the user; deferred to v1.x).
- `SPA_META_VideoDamage` is present on KWin 6.8.2 but always reports the whole frame (S5, 5688/5688 buffers, including a 2x20 px caret change): ignore it as a hint on KWin; tile hashing is the only dirty source. Keep honouring it for other compositors only after a per-compositor precision check.
- If M0 shows linux-ai actually runs Plasma **X11**: use XComposite + XDamage capture instead and
  record the change in an ADR.

## 6. Freeze-Frame pipeline (`wb-core`, OS-agnostic)
**Stage 1 — event-driven capture** (above). No frames in → no work.

**Stage 2 — 64×64 tile differ.**
- Grid of 64×64 tiles (edge tiles partial). Hash each candidate tile with `xxh3_64`, streamed over
  its 64 row slices (stride-aware). Compare with the stored grid.
- Output: `DirtySet` (bitset) + changed fraction. **0 tiles changed → drop the frame, send 0 bytes.**

**Stage 3 — per-lease codec state machine.**
```text
            any change                     >30 % changed for 3 consecutive frames,
 FROZEN ─────────────────▶ DELTA ──────── or tile bytes over budget ─────────▶ MOTION
   ▲                         │ ≤30 %: send dirty tiles, LZ4, lossless            │ send video frames (lossy),
   │      no change          │                                                   │ mark touched tiles TAINTED
   └─────────────────────────┘◀──── SETTLE: no change for 300 ms ◀───────────────┘
                                      resend every TAINTED tile losslessly, clear taint
```
- Thresholds (30 %, 3 frames, 300 ms, byte budget) live in `CodecTuning` config. The drafts
  disagreed (25 %/500 ms vs 30 %/300 ms); 30 %/3/300 ms is the default.
- **Taint mask:** after motion only tiles last sent lossy are re-sent losslessly → bit-exact
  convergence, checked by the `VerifyHashes` debug message (`05 §3`) in tests.
- **Send dirty tiles, not a bounding box.** Two changes in opposite corners must not ship the whole window.
- **Latest-wins backpressure:** never queue frames. While the stream is busy, OR new dirty tiles into
  a pending set; when it frees, send the newest pixels for that set. Latency cannot accumulate.
- Until M7, MOTION = LZ4 / LZ4-XOR-delta tiles (`05 §3`) + latest-wins (fine on a fast LAN for small windows; log bandwidth). M2 loopback at 1280×720 / 60 fps: pipeline (WGC frame → PiP present) p50 3.0 ms, p95 3.9 ms with parallel hashing, encoding and decoding in 64-row bands.
- M7 video backend: `VideoEncoder`/`VideoDecoder` traits (`wb_codec::video`); origin = NVENC (`wb-win32::nvenc`, driver API loaded at runtime), viewer = FFmpeg (`wb-codec::ffmpeg`, Linux, NVDEC with software fallback).
  Media Foundation / VA-API / AMF backends later for vendor neutrality. RTX 3090 (Ampere) has no
  AV1 *encode*, so HEVC/H.264. Plan and decisions: `docs/plans/M7.md`.
- **M7 origin path (as built).** The state machine above is unchanged (FROZEN/DELTA/MOTION, same thresholds) and still decides MOTION. With video negotiated (`05 §2`) `CodecTuning.motion_lossy = true`; in MOTION the WGC callback encodes **every** frame on the GPU before any CPU work (NVENC on the shared D3D11 capture device: copy → VideoProcessor scale + BGRA→NV12 → NVENC; synchronous, ~2-4 ms at 1080p) and queues the access unit; the per-lease sender writes queued video ahead of tiles.
  - *Backpressure.* The capture skips encoding a frame (counter `video_skipped_backpressure`) while written-unacked batches + queued AUs ≥ `MAX_UNACKED` (2). An encoded AU is never dropped.
  - *Size and rate.* Encoded size = `fit_video_size(capture, last ViewSize)` (never larger than the capture, even dimensions) clamped into NVENC limits; bitrate = `default_bitrate` (0.3 bit/px/frame at 60 fps, 8 Mbit/s … `--video-max-mbps`). Stream: HEVC Main / H.264 High, 8-bit 4:2:0, no B-frames, infinite GOP, IDR at each motion episode start, on size change, after encoder errors and on (rate-limited) `KeyframeRequest`; VUI BT.709 limited range; CBR, one-frame VBV.
  - *Encoder lifetime.* One per lease, opened lazily at the first MOTION frame, released after 30 s without motion and at lease end (NVENC sessions are machine-wide).
  - *CPU side in MOTION.* Every frame is also copied (GPU only) into a 2-deep staging ring; only every 66 ms (≤ 15 Hz) the previous copy is mapped, hashed and diffed, so stillness is still detected. When no frame arrived for 50 ms the newest copy is mapped (**quiet flush**), because WGC sends nothing once a window stops changing. The machine uses frame arrival times.
  - *SETTLE* (300 ms without change). The timer flushes the newest copy and decides the settle inside the capture's frame lock (no frame can slip in between); video goes off; one batch resends losslessly exactly every tile whose newest pixels differ from what the viewer's mirror holds (the sender keeps the mirror image it sent), so `VerifyHashes` matches. It is written after every queued AU of the episode and is always sent, even empty. Tiles still pending from DELTA when MOTION starts are dropped (the settle covers them). `TileBatch.settle` is set on the last part of a split settle batch only.
  - *Fallback.* Encoder `Unavailable` (no session, size out of limits) or 3 consecutive errors → this episode uses lossless tiles (an immediate exact settle batch switches the viewer back to its mirror); retried next episode; logged once per lease, counter `video_fallbacks`.
- Scroll detection (row-hash shift matching, as in Xpra) is a v1.x optimisation; until then
  scrolling trips MOTION and settles losslessly.

## 7. Viewer — PiP renderer (`wb-render`)
- winit + wgpu. One texture per lease at source size; tile batches upload per tile with
  `queue.write_texture`; video frames upload from the decoder (zero-copy later).
- `ControlFlow::Wait`: redraw only on new data, resize or hover change. **A frozen PiP costs ~0
  CPU/GPU** — part of the Freeze-Frame promise and tested in M2/M4.
- Window = title bar (28 logical px x scale, `03 §5`) + picture; the picture never loses a pixel to the bar.
- Default size: the whole window (bar + picture) fits inside 40 % of the viewer's **work-area** height (KDE: `clientArea(MaximizeArea)`), the picture keeps the source aspect,
  never upscaled beyond 1:1; `[1:1]` toggles native pixels. Placement: centre at `y_ratio` × output height, clamped to
  the work area, against the work-area edge facing the origin (M4: 1282x752 source → 962x564 at linux-ai's right edge).
- Windows viewer: borderless `WS_EX_TOPMOST` window. KDE viewer: xdg-toplevel with
  `app_id = io.windowbridge.pip.lease_<16 hex lease id>` (per lease since M7 W4); keep-above and position applied through the KWin bridge
  (Wayland clients can't position themselves). The KWin identity guard selects (our pid, the lease's app id, caption prefix), so PiPs with equal captions never collide; the shortcuts script's hotkey report also carries `desktopFileName`.
  A new PiP whose placement overlaps an existing one cascades by one title-bar height (+28, +28 logical px) per position already taken, clamped to the work area (up/left when pinned at the bottom). Focus hand-back never goes to a PiP that closed meanwhile.
- **Several windows per peer (M7 W4, no wire change).** One QUIC connection carries exactly one lease. The Windows agent keeps a **dial pool** per dialled address (`--connect`, `--connect-testbed`): one idle (lease-free) connection stays ready; when a teleport takes it the next is dialled at once while the peer (per `Hello.device_id`) shows fewer than `--max-leases` leases (default 4, 1..16; `1` = M5 behaviour; ignored on Linux). The viewer closes a connection after its lease ended (never reused; the agent closes it itself after 3 s otherwise); the pool closes surplus idle ones (at most one idle per peer). Failed dials back off 0.5 s doubling to 5 s (reset by a completed handshake or a lost connection). A teleport to a connected peer without an idle connection waits up to 2.5 s for the next one. Accepted (inbound, loopback M2 viewer) connections are not pooled.
- **Video (M7).** `frame_reader` decodes `Frame::Video` on its own task (decoder opened lazily on the first keyframe: NVDEC via FFmpeg, software fallback), acks it (`FrameAck`) and stores the newest picture. The PiP has an NV12 path (R8 Y + RG8 CbCr textures; BT.709 limited/full in a WGSL shader with the same maths as `wb_codec::video::nv12_to_rgb`; linear filtering) drawn into the same letterboxed picture rect. Video is shown from the first decoded picture until the settle batch's last part is applied, then the mirror texture in the same present (tiles received during video update the hidden mirror); a `Frame::Resize` also switches to the mirror. Decode errors never panic: the viewer sends `KeyframeRequest` (≤ 1/s) and keeps the last picture. The viewer sends `ViewSize` (picture size in physical px) at lease start and on change, debounced 200 ms. Pointer mapping stays in source pixels. The barcode latency probe also reads video pictures (luma plane, thresholded, resampled to capture resolution), so `latency_us_p50/p95` cover video.
- The title bar is rendered with egui-wgpu; its text updates <= 2 Hz and only when a value changes (a ticking
  HUD would break idle).
- The source title-bar region inside the PiP is a drag handle too; only client-area input is forwarded
  (`02 §4`). The viewer classifies every **window** pixel (`wb-render::input`), in this order: `Resize(zone)`
  (6 px edges / 16 px corners around the whole window -> `drag_resize_window`), `ReturnButton`, `Bar` (the rest of
  the title bar -> `drag_window()`), `DragHandle` (inside the capture, above the client rect reported by
  `Control::WindowGeometry` -> `drag_window()`), `Client` (mapped to a source pixel and forwarded), `Outside`
  (letterbox bars and non-client borders: ignored). The letterbox math uses the picture rect below the bar.
  Until `WindowGeometry` arrives the whole capture counts as client. A view-only lease forwards nothing and
  keeps drag-anywhere in the picture. A press inside the client area is grabbed: moves and the release keep
  flowing (clamped to the capture) until all buttons are up.
- **Resize (M5 part D).** The user resizes the PiP like any window. The viewer keeps the **zoom constant**
  (zoom = picture size / source size at resize start, letterbox scale) and asks the origin to resize the real
  window: desired capture size = round(new picture size / zoom), sent as `Control::ResizeRequest { lease_id,
  width, height }` at most every 50 ms during the drag plus a final one 150 ms after the last resize event
  (none if unchanged; none for view-only leases). The old texture is letterboxed until `Frame::Resize` arrives,
  then reallocated. An incoming `Frame::Resize` never resizes the PiP window during a user resize or within 1 s
  of one (no feedback loop); otherwise the M4 refit applies. If the origin refuses (no `Frame::Resize` within about
  1 s) the picture just keeps scaling to the new window size; the viewer never retries. View-only leases resize as
  a picture scale only. Origin rules: `docs/plans/M5.md` part D.

## 8. Edge trigger
### Windows (`wb-win32`) — measured in S3 (ADR 0003)
- `SetWinEventHook(EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND, …, WINEVENT_OUTOFCONTEXT)`
  on a dedicated thread with a message loop. No global hooks while idle.
- On START (top-level, non-tool window): show the strip on every edge mapped to a peer, sample the
  cursor at 125 Hz with `GetCursorPos` until END.
- Intent rules (a pure state machine, unit-tested by replaying recorded cursor traces):
  1. END with the cursor inside the zone (default x ≤ 35 on the KVM edge, **including x = 0**) → teleport. This is the primary and sufficient trigger.
  2. Cursor dwelled ≥ 120 ms in the zone → strip shows **ARMED**. ARMED is visual feedback only; teleport is decided by rule 1 at END (fast drags spend only 2.4–53 ms in the zone before Barrier takes the cursor, so a dwell requirement would fail).
  3. Hotkey `<mods>+←/→` teleports the foreground window toward the peer on that side. `<mods>` is a setting
     (`--hotkey`); the default is `Win+Shift+Alt` on both OSes (`Meta+Shift+Alt` on KDE): `Win+Alt+arrows` is owned by Windows on PC-Tim
     (`RegisterHotKey` → `ERROR_HOTKEY_ALREADY_REGISTERED`, M4) and `Meta+Alt+arrows` is KWin's "switch to window left/right";
     other free combinations on PC-Tim: `Ctrl+Alt`, `Win+Ctrl+Alt`. The arrow is the direction the window travels: toward a peer =
     teleport, toward the origin = return. Barrier sends keys to whichever screen has the pointer, so both agents register hotkeys and the arrows work
     wherever the pointer is (Windows: `RegisterHotKey`; Linux: a persistent KWin script `windowbridge-shortcuts` with `registerShortcut`). Registration failure is a warning, not fatal.
     On linux-ai the script registers, per peer side of `[layout]`, `WindowBridgeReturnRight` (`Meta+Alt+Shift+Right`: return the PiP) and the pull shortcut
     `WindowBridgeTeleportLeft` (`Meta+Alt+Shift+Left`: the arrow from the origin toward linux-ai); both are persistent entries in `~/.config/kglobalshortcutsrc`
     (the script is unloaded when the agent stops). The pull shortcut sends `Control::TeleportRequest` to the connected origin peer on that side; the Windows agent
     then acts as if the user pressed `<mods>+←` on PC-Tim (`via = peer-hotkey`: same `--teleport-allow`, blocklist, protected/elevated and shell/desktop rules, same focus hand-off).
     Not connected: warning, `last_hotkey` outcome `no peer`. Since M7 W4 the pull always asks the origin (via its newest idle session, else its newest session; the viewer forwards `TeleportRequest` during a lease too) and the origin applies `--max-leases` (default 4; refusal `peer "<name>" already shows N teleported window(s) (--max-leases N); return one first`, `status.max_leases_refused`). Teleporting an already-teleported window is a no-op (`status.already_teleported`, outcome `noop`). Return: `<mods>` toward the origin returns the NEWEST lease on that peer (again: the next); the linux return shortcut returns the focused PiP (by per-lease app id, not caption) else the newest; each PiP's Return button returns its own lease. With peers on both sides the arrows
     collide and only the return shortcuts are registered. `--no-hotkey` skips the KWin registration only; `--no-peer-teleport` (Windows agent) refuses every `TeleportRequest`.
     Dev builds pass `--teleport-allow <exe>` so only test fixtures can be teleported.
  4. Cursor leaves the zone by > 60 px, or Esc → disarm.
- `y_ratio` = cursor Y when the cursor first enters the zone ÷ screen height (END-time Y is equivalent: the cursor is not warped before END).
- Zone width, dwell and edge↔peer mapping are settings (product: auto-suggested from the KVM's
  config, `07 §4`).
- Measured in S3 (ADR 0003; 23 window drags, 12 reached the edge): the cursor is at **x = 0** at `MOVESIZEEND` in 12/12 edge drags (read with `GetCursorPos`; never warped before END). Barrier **switches screens with the left button held**. In 7/12 it injects a left-up (`LLMHF_INJECTED`) 1–8 ms before END — a corroborating signal only (absent in 5/12; END still fired). The cursor is warped/parked to the screen centre after END. The rules above are tuned from that data.

### Linux (KWin script + `wb-linux`) — measured in S7 (ADR 0007)
- KWin script `windowbridge-edge` (Plasma 6 API): on `workspace.windowAdded` connect each normal
  window's `interactiveMoveResizeStarted` / `interactiveMoveResizeFinished`; during the move read
  `workspace.cursorPos` on `frameGeometryChanged`; report start/arm/finish with `callDBus("io.windowbridge.Agent", "/io/windowbridge/Agent", "io.windowbridge.Agent", "Report", kind, jsonString)` — string-typed arguments only (S7). Measured delivery of `frameGeometryChanged` reports to the agent: p50 0.44 ms, p99 1.1 ms (±1 ms clock resolution), 100/100 delivered, also under a 100-event burst. The signals `interactiveMoveResizeStarted/Finished/Stepped`, `frameGeometryChanged`, `workspace.cursorPos` exist on KWin 6.8.2, and real drags were verified in a user run (15 drag_start/drag_finish pairs, 22,166 geometry events while moving, delivery p50 0.09 ms, p99 0.77 ms, max 1.33 ms; `docs/evidence/M1/S7/user-drag/notes.md`).
  KWin scripts can't open sockets — D-Bus is the channel (the drafts said UNIX socket).
- **Drop semantics (S7 user run).** `drag_finish` reports the cursor at the screen edge (x = 3439 on the right edge, 0 on the left) and the pre-snap geometry. KDE's quick-tile/snap (e.g. a 1720x1410 half-screen) is applied **after** `interactiveMoveResizeFinished`, so the agent receives the edge drop first and, when it teleports, must **undo the snap** (restore the pre-snap geometry reported with the drop). With the button held the cursor stops at the edge (x = 3439) and does not cross to PC-Tim: Deskflow does not cross mid-drag on linux-ai, so there is no mid-drag KVM warp to handle on this side (contrast the Windows rules above).
- Agent → KWin actions (place PiP, keepAbove, park/unpark, restore geometry): generate a small script, `org.kde.kwin.Scripting.loadScript(path, name)` → `Script<id>.run()` on `/Scripting/Script<id>` (never `Scripting.start()`, which would start other loaded scripts) → wait for the script's `Report` → `unloadScript(name)` (S7: 50/50 reliable, write→confirmed 0.9 ms p50 / 3.4 ms p99). Scripts must select windows by UUID or exact caption+pid (every script repeats this identity guard: a script that mis-selects can affect the user's real windows). All `callDBus` arguments are strings (JSON payloads); JS numbers have ambiguous D-Bus types.
- Hotkey fallback `Meta+Alt+←/→`: registered by the same KWin script with `registerShortcut`,
  teleports `workspace.activeWindow` toward the peer on that side. (S7: `registerShortcut` exists but creates a persistent shortcut entry in the user's KDE config and was not exercised; decide in M8 between this and the portal GlobalShortcuts API, and tell the user about the config entry if it is used.)
- Drop strip: wlr-layer-shell overlay surface (KWin supports it) anchored to the KVM edge, empty
  input region, mapped only during a drag. S7: KWin 6.8.2 accepts it (zwlr_layer_shell_v1 v5; 25x0 anchored right|top|bottom, exclusive zone −1, keyboard interactivity none): configure arrives in 0.3 ms with the full output height, and it is listed by `workspace.windowList()` (class of the creating binary, not the layer namespace) at the output edge — so find it by geometry, and exclude it from drag-detection scripts (e.g. `w.frameGeometry.width == strip_width`). The human click-through check is deferred to M6 (the user run dragged rather than clicked; only the protocol-level empty input region is confirmed).
- Zone: the pixels inside the edge facing the peer, **including the edge pixel** (testbed: right edge, x ∈ [3405, 3439]; a held-button drag stops at x = 3439, S7), computed from output geometry, never hardcoded.
