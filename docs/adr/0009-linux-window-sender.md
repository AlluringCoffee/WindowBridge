# ADR 0009: Linux as a Window Sender (Phase 6)

- **Status:** Accepted
- **Date:** 2026-12-03

## Context

`ROADMAP-universal.md §9` defines Phase 6: enabling Linux machines to act as window **senders**
(origins) to Windows and Linux viewers, with honest, stated limits around Wayland's security model.

On Linux, two fundamentally different display architectures exist:

1. **X11 sessions (`XFCE`, `KDE X11`, `GNOME Xorg`, `i3`, `Cinnamon`, `MATE`)**:
   - Top-level windows are enumerated via EWMH `_NET_CLIENT_LIST` on the root window.
   - Off-screen/occluded window pixels are maintained by the X server via `XComposite`
     (`CompositeRedirectWindow(Automatic)` + `CompositeNameWindowPixmap` + `GetImage(ZPixmap)`),
     sustaining 60 fps capture at < 1.5 ms for 1080p windows on modern desktops.
   - Windows can be parked invisibly in place via `_NET_WM_WINDOW_OPACITY` (`0x02000000`, keeping
     compositor damage active) combined with an empty `ShapeInput` region (`XShape`), so local
     clicks pass straight through to windows underneath while remote mouse/wheel/keyboard events
     are delivered directly to the target leaf subwindow via `SendEvent` / `XTEST`.
2. **Wayland sessions (`KDE Plasma Wayland`, `GNOME Wayland`, `wlroots` / `Sway` / `labwc`)**:
   - By design, Wayland forbids an unprivileged client from enumerating, capturing, hiding, or
     synthesising background per-window input into another client's surface.
   - Window capture requires `org.freedesktop.portal.ScreenCast` (`source_type = WINDOW`), which
     always displays the desktop's interactive window picker once per window.
   - Background window input is impossible on GNOME Wayland (`SpawnFlags::VIEW_ONLY`), and on
     KDE / `wlroots` requires placing the window on a dedicated virtual output where portal/libei
     pointer events do not disturb local desktop work.

## Decision

1. **Full X11 Origin (`crates/wb-app/src/linux_origin.rs`)**:
   - Enumerates top-level client windows in both `wb-ui` (`crates/wb-ui/src/sys.rs`, powering the
     **Send a window** tab on Linux X11) and `wb-app`.
   - Never touches our own process's windows or `io.windowbridge.pip` PiP windows (preventing
     mirror loops).
   - Writes a durable `LeaseEntry::new_linux` JSON file to `$XDG_STATE_HOME/windowbridge/leases`
     **before** mutating any X11 window attribute, and runs an identity-checked startup sweep
     (`_NET_WM_PID` + `WM_CLASS`) on every agent start and via `windowbridge recover --all`.
   - Parks via `_NET_WM_WINDOW_OPACITY` + empty `ShapeInput` (`AlphaGhost`) or position move
     (`EdgeSliver` / `Offscreen`), captures via `XComposite` + `TileGrid` 64x64 dirty-tile diffs,
     encodes motion episodes via `FfmpegEncoder` (`nvenc` -> `vaapi` -> `v4l2m2m`) when available
     with automatic fallback to lossless `Lz4Xor` delta tiles, and injects pointer/wheel/key input
     into the translated leaf subwindow.
2. **Wayland ScreenCast Portal Inspection & Stated Limits**:
   - On Wayland sessions where the target is not accessible via X11, the agent probes
     `org.freedesktop.portal.ScreenCast` (`AvailableSourceTypes`) over D-Bus and returns a clear
     actionable diagnostic stating whether window ScreenCast is supported by the compositor and
     noting GNOME's view-only limit.

## Consequences

- Linux X11 sessions (`linux-ai` XFCE4, Ubuntu Xorg, Mint, etc.) achieve full two-way window
  teleportation (`Windows <-> Linux` and `Linux <-> Linux`) with zero left-over lease files on
  normal return or crash recovery.
- Bundled minimal LGPLv2.1 FFmpeg stays tiny (decoder-only) while `FfmpegEncoder` opportunisticly
  uses hardware encoders (`hevc_nvenc`, `h264_nvenc`, `vaapi`, `v4l2m2m`) when system FFmpeg
  provides them and seamlessly falls back to lossless LZ4 tiles otherwise.
