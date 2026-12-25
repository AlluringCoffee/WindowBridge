# ADR 0005 — S5: KDE window capture (zkde_screencast `stream_window`) and parking

Status: **Measured, decided** (portal fallback prepared, not run: needs the user)
Date: 2026-11-06 · Spike code: `spikes/kde-probe` (throwaway) · Evidence: `docs/evidence/M1/S5/` (`result.json`, raw CSV, `analysis.json`)
Machine: linux-ai — CachyOS, KDE Plasma / KWin 6.8.2, Wayland, DP-2 3440x1440 scale 1, RTX 3090, PipeWire 1.6.

## Context
`01 §5` (Linux) prescribes KWin's restricted `zkde_screencast_unstable_v1.stream_window(uuid, hidden)` as the primary capture path, gated by a
`.desktop` file with `X-KDE-Wayland-Interfaces`. `01 §4` prescribes parking Linux-origin windows with `Ghost` (opacity 0.01, keepBelow, skip*),
with `Minimized` and `EdgeSliver` as conditional alternatives. S5 had to establish: is the interface available to us (user-local desktop file?),
what stream we get (rate, format, size, damage), and which parking variants keep the origin rendering **and** keep the capture usable.

## Options
| # | Option | Notes |
|---|---|---|
| A | `zkde_screencast_unstable_v1.stream_window` + pipewire-rs SHM consumer | no dialog, window addressed by KWin UUID |
| B | xdg-desktop-portal ScreenCast (`ashpd`, `SourceType::Window`, restore token) | picker on first use; fallback for other desktops |
| P1..P8 | parking variants: opacity 0.01 (+keepBelow+skip*), minimized, 1 px left-edge sliver, fully off-screen, keepBelow+skip* only, minimized+skip*, opacity 0.05, opacity 0.2, other virtual desktop | other virtual desktop not measurable (see below) |

## Method
- Fixture: `wb-testpattern --backend gpu --size 640x360 --barcode` (`--animate 60` | `--static` | `--caret`), launched with a unique `--title wb-s5-fixture-<n>` via `systemd-run --user`.
- `kde-probe` (Rust, wayland-client + wayland-protocols-plasma + pipewire 0.9): dumps the registry, gets the fixture's `internalId` through a generated KWin script (selects by exact caption **and** pid), binds `zkde_screencast_unstable_v1` (v4 bound, server offers v6), calls `stream_window(uuid, pointer=hidden)`, waits for `created(node)`, connects a PipeWire input stream with an SHM-only `EnumFormat` (BGRx/BGRA/RGBx/RGBA, no modifier) and requests `SPA_META_Header`, `SPA_META_VideoDamage` (16 rects) and `SPA_META_VideoCrop`.
- Every buffer is recorded (CLOCK_REALTIME at the `process` callback, header seq/pts, chunk size/flags, damage rects, crop, mean luma/alpha over a 1/16 pixel grid) and the fixture barcode (frame counter + render timestamp, layout from `crates/wb-testkit/src/barcode.rs`) is decoded from the pixels.
- Ghosting (`s5-ghost`): one process holds the stream and, through one-shot KWin scripts, applies each variant for 5 s with 2.5–3 s restore phases between; metrics use the window from t_applied+0.5 s to phase end (4.5 s). Fixture CPU from `/proc/<pid>/stat` ticks. After each phase an independent read-only script reads the state back. Final restore compared with the state captured before the run (geometry, all flags, opacity, desktop).
- Registry dumped with `kde-probe globals` and `wayland-info`, via `systemd-run --user` and via plain SSH with manual env, with and without `~/.local/share/applications/io.windowbridge.kdeprobe.desktop` (`Exec=` absolute probe path, `X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input`, `kbuildsycoca6` run). The desktop file was removed afterwards.

## Measured data

### 1. Interface availability
| Client | `zkde_screencast_unstable_v1` | `org_kde_kwin_fake_input` | `zwlr_layer_shell_v1` |
|---|---|---|---|
| `wayland-info` (no desktop file), systemd-run | v6 | v6 | v5 |
| `wayland-info`, plain SSH + env | v6 | v6 | v5 |
| `kde-probe` without desktop file | v6 | v6 | v5 |
| `kde-probe` with user-local desktop file | v6 | v6 | v5 |

The two registry dumps are byte-identical (68 globals each). **On this KWin 6.8.2 session the "restricted" globals are advertised to every client, with or without the desktop file** — the desktop-file whitelist could not be shown to have any effect here. Cause not identified: I could not read `kwin_wayland`'s environment (permission denied), no `KWIN_WAYLAND_NO_PERMISSION_CHECKS` is set in the user manager or in the usual config locations, and the strings `X-KDE-Wayland-Interfaces` / `KWIN_WAYLAND_NO_PERMISSION_CHECKS` do not occur (ASCII or UTF-16) in `/usr/bin/kwin_wayland` or `libkwin.so.6.8.2`, so the mechanism may have changed in 6.8 or lives elsewhere. Consequence: the whitelist is **untested**, not proven absent; stock KWin builds before this change enforce it.

### 2. Stream properties (`--animate 60`, 6 s, `animate-basic/`)
| Property | Measured |
|---|---|
| Acquisition | `stream_window` → `created(node=117)` immediately; **no dialog** |
| Negotiated format | `BGRx`, framerate `0/1` (variable, buffer only when the window commits) |
| Frame size | **640x388 = KWin frame geometry** (client area 640x360 + 28 px server-side title bar). Barcode found 28 px below the top edge. `SPA_META_VideoCrop` is **not** delivered (0/362). |
| Memory | `SPA_DATA_MemFd` (type 2), stride 2560, chunk 993 280 B, no DMA-BUF seen |
| Buffers | 362 in 6.0 s = **60.3 /s**, all with content, none flagged corrupted |
| Pixels | real: decoded barcode on 362/362 buffers, counters 547…908 strictly consecutive (362 distinct, 0 gaps); screenshot `animate-basic/frame-00060-viewed.png` |
| Render→consumer latency (barcode timestamp → `process` callback) | min 3.5 ms, p50 4.5 ms, p90 5.0 ms, p99 10.3 ms, max 12.1 ms (includes fixture's own timestamp-to-present delay) |
| `SPA_META_Header` | present; `seq` increments, `pts` ns |
| `SPA_META_VideoDamage` | present on 100 % of buffers (5688/5688 over all runs) but **always exactly one rect = whole frame (0,0,640,388)**, even for the `--caret` fixture whose real change is 2x20 px |

### 3. Idle behaviour
| Fixture | Window | Buffers |
|---|---|---|
| `--static` | 15 s (`static-15s/`) | **1** (initial frame only) |
| `--static` | 8 s (`static/`) | 5: 1 initial + a burst of 4 at t=6.1 s unrelated to any probe action (focus/decoration repaint on a live desktop; not reproduced in the 15 s run) |
| `--caret` (2x20 px toggling every 530 ms) | 8 s | 18 (≈ 2.25/s, matches toggle rate + initial) |

→ Freeze-Frame premise holds: a static window yields ~0 buffers after the first; capture cost tracks real change.

### 4. Parking variants while streaming an `--animate 60` fixture (window = 4.5 s per phase)
Buffers/s, barcode-decodable buffers, mean luma of the captured frame (baseline ≈ 0.415), fixture CPU. All phases: fixture's own frame counter advanced at 60.0 fps across the phase (301 renders per 5.02 s) → **the origin kept rendering in every variant**.

| Variant (applied by KWin script) | Read-back state | Buffers/s | Barcode decoded | Luma | Fixture CPU % |
|---|---|---|---|---|---|
| baseline (x2) | – | 60.0 | 270/270 | 0.419 / 0.415 | 8.4 / 7.8 |
| **P1 opacity 0.01 + keepBelow + skipTaskbar/Switcher/Pager** (spec `Ghost`) | opacity 0.01, keepBelow, skipTaskbar | 60.0 | **0/270** | **0.0037** | 7.6 |
| P7 opacity 0.05 | opacity 0.05 | 60.0 | **0/270** | 0.021 | 8.0 |
| P8 opacity 0.2 | opacity 0.2 | 60.0 | **0/270** | 0.083 | 7.2 |
| **P2 minimized** | minimized=true | 60.0 | 270/270 | 0.423 | 6.6 |
| P6 minimized + skipTaskbar/Switcher/Pager | minimized, skipTaskbar | 60.0 | 270/270 | 0.416 | 7.2 |
| **P3 1 px left-edge sliver** (x = −(w−1) = −639) | x=−639 | 60.0 | 270/270 | 0.428 | 6.4 |
| P4 fully off-screen (x = −(w+200) = −840) | x=−840 | 60.0 | 270/270 | 0.415 | 7.8 |
| P5 keepBelow + skip* (no opacity) | keepBelow, skipTaskbar | 60.0 | 270/270 | 0.419 | 7.8 |
| P9 other virtual desktop | **not measured**: linux-ai has exactly 1 virtual desktop, the write was a no-op; creating a desktop would change user config | – | – | – | – |

Reading: the captured pixels are **multiplied by the window's compositor opacity** (luma ratio 0.0037/0.419 = 0.009, 0.021/0.415 = 0.05, 0.083/0.415 = 0.2): at 0.01 opacity 8-bit data collapses to 0–3 levels, so the `Ghost` of `01 §4` destroys the capture. Alpha channel stays 1.0 (BGRx is premultiplied to black). Every other variant — including **minimized** and **fully off-screen** — keeps full-rate, bit-valid capture. (Caveat: all runs had an active screencast consumer; I did not measure whether KWin still delivers frame callbacks to a minimized window *without* a consumer. The fixture is a wgpu/winit client; Chromium/Electron/GTK apps were not tested.)

### 5. Restore correctness
After both ghost runs the fixture was restored with values captured before the run; compared field by field (x, y, w, h, keepAbove, keepBelow, skipTaskbar, skipSwitcher, skipPager, minimized, desktops, opacity within 1e-3): **identical** in both runs. At the end of the whole spike the fixture was read back neutral (`S5/final-state/fixture-1-final-state.json`: opacity 1, no keep*/skip*, not minimized) and then stopped; no wb unit/process remains, `busctl tree org.kde.KWin` shows no leftover script.

## Decision
1. **Capture primary = `zkde_screencast_unstable_v1.stream_window` (A), accepted.** 60 buffers/s at 60 fps content, ~4.5 ms median render→consumer, SHM `BGRx`, MemFd, no dialog, ~0 buffers when static. Bind v1..=4 is enough (server offers 6).
2. **`Ghost` as specified (opacity 0.01) is rejected.** Linux parking default becomes **`Minimized` + skipTaskbar/skipSwitcher/skipPager** (measured: 60 fps, pixels intact, restore exact). `Offscreen` (fully outside the output) and `EdgeSliver` are equally valid fallbacks on KWin. They differ from Windows only because KWin keeps committing/capturing hidden windows while a stream is attached — re-verify per app class (Chromium/Electron/GTK/Qt) in M8.
3. **Do not use `SPA_META_VideoDamage` as a dirty hint on KWin** (always full frame). Tile hashing is authoritative as `01 §6` already says; treat the meta as present-but-uninformative.
4. **Source rect = frame geometry including the server-side title bar** (640x388 for a 640x360 client). The PiP must crop to the client rect using `clientGeometry − frameGeometry` from the KWin bridge (here (0,28)); no VideoCrop meta is sent.
5. Keep the packaging desktop file (`X-KDE-Wayland-Interfaces=…`) because other KWin versions enforce it, but the runtime must not assume it: probe the registry, and if `zkde_screencast_unstable_v1` is absent fall back to the portal (B).
6. Portal fallback (B): code written (`kde-probe portal-capture`, gated by `WB_S5_PORTAL_USER_PRESENT=1`), compiled, **not run**.

## Consequences
- Direction B (Linux-origin) can park with Minimized and still stream at full rate, but the opacity-based ghost that `02 §7` relies on for **input** is gone: a minimized window cannot receive injected pointer events, and an opacity-ghost cannot be captured. S6 must therefore be re-scoped (see ADR 0006 "Spec changes").
- Frame size ≠ client size on Linux (SSD): lease geometry, `y_ratio` and hit-testing must use client-rect math.
- Portal availability on this machine (property reads only, no dialog): ScreenCast version 6, source types 7 (monitor|window|virtual), cursor modes 7; RemoteDesktop version 2, device types 7.

## Spec changes proposed — applied to `docs/specs` on 2026-11-06 (see the spec diffs; quoted "current text" below is historical)

**1. `01_SYSTEM_ARCHITECTURE.md §4`, first paragraph.** Quote:
> `Minimised windows stop rendering (Windows DWM, Wayland frame callbacks), so minimising is not parking.`

Replace with:
> `Minimised windows stop rendering on Windows (DWM), so minimising is not parking there. On KDE/KWin 6.8 (S5, ADR 0005) a minimised window keeps rendering and a window screencast of it keeps delivering full-rate, bit-valid frames, so Minimized is the default Linux parking strategy.`

**2. `01_SYSTEM_ARCHITECTURE.md §4`, "Linux candidates (via KWin bridge, ⚠ S5)".** Quote the three bullets (`Ghost`, `Minimized`, `EdgeSliver`) and replace with:
> `Linux strategies (S5 measured on KWin 6.8.2, ADR 0005). All of them keep the origin rendering at full rate while a screencast stream is attached:`
> `- Minimized (default) — minimized=true plus skipTaskbar/skipSwitcher/skipPager. Capture stays 60 fps and pixel-exact.`
> `- Offscreen — move fully outside the output. Same capture result; KWin does not throttle (unlike Windows/Chromium). Per-app re-verification in M8.`
> `- EdgeSliver — 1 px on linux-ai's left edge (x = −(w−1)); same result.`
> `- Ghost (opacity < 1) is REJECTED for capture: KWin applies the window opacity to the screencast, so at opacity 0.01 the captured luma is 1 % of the original and the content is lost (S5). Never lower opacity on a window that is being captured.`

**3. `01_SYSTEM_ARCHITECTURE.md §5`, "Linux — KDE Plasma 6 (⚠ S5)".** Quote:
> `It is a **restricted** interface: KWin grants it only to executables whose installed `.desktop` file declares `X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1` (`packaging/linux`).`

Replace with:
> `It is a restricted interface on KWin versions that enforce the `.desktop` whitelist (`X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1`, shipped by `packaging/linux`); on the testbed's KWin 6.8.2 it is advertised to every client (v6) with or without that file. Always probe the registry at runtime and fall back to the portal when it is absent. Measured: `BGRx` SHM (MemFd), variable framerate, 60 buffers/s for 60 fps content, ~4.5 ms median render→consumer, 1 buffer for a static window. The frame is the KWin **frame geometry** (server-side title bar included, no `SPA_META_VideoCrop`); crop to the client rect using the bridge's client/frame geometry.`

Quote:
> `- Use `SPA_META_VideoDamage` as the dirty hint when present; tile hashing remains authoritative.`

Replace with:
> `- `SPA_META_VideoDamage` is present on KWin 6.8.2 but always reports the whole frame (S5, 5688/5688 buffers, including a 2x20 px caret change): ignore it as a hint on KWin; tile hashing is the only dirty source. Keep honouring it for other compositors only after a per-compositor precision check.`

**4. `04_PHASED_EXECUTION_CHECKLIST.md`, S5 item.** Quote:
> `frames keep flowing for ghosted (opacity 0.01, keepBelow) and minimised windows;`

Replace with:
> `frames keep flowing for minimised, off-screen and edge-sliver windows (DONE, 60/60 fps); opacity-ghosted windows keep flowing but the pixels are scaled by the opacity and unusable (DONE, rejected). Evidence: docs/evidence/M1/S5/, ADR 0005. Portal fallback with restore token: prepared, needs the user.`

## Needs the user (S5)
1. **Portal fallback test (dialog on linux-ai).** Start a fixture (`spikes/kde-probe/scripts/fixture.sh start 9 --animate 60 --barcode`), then run
   ```
   systemd-run --user --collect --pipe --wait --setenv=WB_S5_PORTAL_USER_PRESENT=1 --      ~/src/windowbridge/spikes/kde-probe/target/release/kde-probe portal-capture --secs 8      --out ~/wb-evidence/S5/portal --restore-token-file ~/wb-evidence/S5/portal.token
   ```
   The user clicks **Share** on the picker and selects the `wb-s5-fixture-9` window. Run it a second time: no dialog should appear (restore token). Record buffers/s and whether the window must be un-minimised for the portal stream.
2. (Optional) A stock/other KWin where the whitelist is enforced, to verify the desktop-file mechanism (not possible on this session, interface is advertised unconditionally; do not use sudo for this).
3. No sudo is required for anything in S5.
