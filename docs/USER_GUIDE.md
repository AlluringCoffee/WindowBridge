# WindowBridge 1.7 User Guide

WindowBridge is an open-source (`MIT OR Apache-2.0`) tool that turns up to **8 computers** (Windows 10/11, any modern x86-64 Linux desktop, and
Raspberry Pi 4/5 on ARM64) into one seamless desk:

- **Send any window** from one screen to another as a live, interactive picture-in-picture (`PiP`)
  window — pixel-exact when still, low-latency hardware video (`NVENC` / `Media Foundation` /
  `NVDEC` / `VAAPI` / `DRM` / `V4L2`) while moving, switching back to bit-exact lossless tiles the
  instant motion settles.
- **Two-way mouse, keyboard & clipboard (`KVM`)**: move any physical mouse across your 2D screen map
  to control neighbouring computers (including L-shaped, T-shaped, and 2×2 multi-hop desks), with
  relative mouse deltas for 3D camera movement, lossless PNG + text clipboard sync, and private-clipboard filtering for password managers.
- **Encrypted bidirectional LAN audio**: stream desktop audio from Linux to Windows speakers (native WASAPI Event-Driven + fractional ASRC) and share your Windows microphone to Linux on-demand (`0 B/s` when silent or not recording) over the same mTLS 1.3 QUIC link.
- **Zero accounts, zero cloud, zero telemetry**: discovery stays on your LAN (`mDNS`), pairing uses
  a 6-digit PIN (`SPAKE2`), and every packet runs over mutually-pinned TLS 1.3 `QUIC` (`UDP 49200`).

---

## 1. Supported Systems

| Platform | Window Receiver (`Viewer`) | Window Sender (`Origin`) | Mouse/Keyboard (`KVM`) | Video Codecs |
|---|---|---|---|---|
| **Windows 10 / 11 (x64)** | Yes (`DX12` + `Win32` topmost cascading `PiP`) | Yes (`WGC` + crash-safe guardian & journal) | Controller & Target (`WH_MOUSE_LL` + `SendInput`) | `NVENC` HEVC/H.264, `Media Foundation` D3D11VA/MFT fallback |
| **Linux X11 (`XFCE`, `Cinnamon`, `MATE`, `i3`, `KDE/GNOME Xorg`)** | Yes (`Vulkan`/`GL` + `RandR`/`EWMH` placement) | Yes (`XComposite` + `XShape` ghost parking + journal) | Controller & Target (`XGrabPointer` + `XTEST`) | Bundled LGPLv2.1 FFmpeg 9.1 (`NVDEC` -> `VAAPI` -> `DRM` -> software) |
| **Linux Wayland (`KDE Plasma 6`, `Sway`, `Hyprland`, `COSMIC`, `GNOME`)** | Yes (`KWin` script placement on KDE; standard surface fallback elsewhere) | Stated Wayland limits (see §6) | Target via `RemoteDesktop` portal + `libei` (`Klipper` / `wl-clipboard`) | Bundled LGPLv2.1 FFmpeg 9.1 (`NVDEC` -> `VAAPI` -> `DRM` -> software) |
| **Raspberry Pi 4 / Pi 5 (`aarch64`, Pi OS Bookworm `labwc`)** | Yes (`1080p60` auto-cap on Pi 4, `4Kp60` HEVC on Pi 5) | X11 apps only | Target & X11 Controller | `DRM` (`rpi-hevc-dec`) + `V4L2 M2M` (`h264_v4l2m2m` / `hevc_v4l2m2m`) |

---

## 2. Installation (No Root / No Admin Required)

### Windows 10 / 11
1. Run `WindowBridge-Setup-1.7.0-x64.exe`.
2. It installs under `%LOCALAPPDATA%\Programs\WindowBridge`, creates Start Menu and *Installed Apps*
   entries, and offers a one-time UAC prompt to open inbound `UDP 49200` in Windows Firewall.

### Linux (`x86_64` & `aarch64`)
1. Run `sh WindowBridge-1.7.0-x86_64.run` (or `sh WindowBridge-1.7.0-aarch64.run` on ARM64 Linux —
   note that ARM64 `.run` bundles are built in CI, while physical Raspberry Pi 4/5 hardware soak
   verification remains on the `v1.x` roadmap). Native `.deb`, `.rpm`, and AUR `PKGBUILD` recipes
   are also provided under `packaging/linux/`.
2. No `sudo` or system FFmpeg packages are required: the self-contained bundle installs into
   `~/.local/share/WindowBridge` (including its own LGPLv2.1 `libavcodec` + `libavutil` in `lib/`),
   links `windowbridge` and `windowbridge-ui` into `~/.local/bin`, registers the desktop launcher
   and `StatusNotifierItem` system tray icon, and configures the `systemd --user` autostart unit.
3. If `ufw` or `firewalld` is active, open `49200/udp` on your LAN (shown with a copyable command
   in **Check my setup**).

---

## 3. First-Time Pairing & the 2D Screen Map

1. Open **WindowBridge** on each computer. The first-run wizard discovers nearby computers on your
   LAN automatically.
2. Click **Show a PIN** on one computer and **Type a PIN** on the other to pair them. Repeat for up
   to 8 computers.
3. Open **Setup → 2D Screen Map**:
   - Drag monitor rectangles to match how your physical screens sit on your desk (side-by-side,
     stacked, L-shaped, or 2×2). Monitors snap cleanly to adjacent edges; edits replicate to every
     paired computer within ~1 second.
   - Click **Identify screens** to flash each computer's slot number (`1..8`) and name on its own
     display.
   - Adjust **Dead corners (px)** (prevents accidental crossings when aiming for a close/start
     button) and **Edge push delay (ms)** to taste.
   - Toggle per-computer switches (**Accept remote mouse/keyboard**, **Accept incoming windows**,
     **Share clipboard text**).

---

## 4. Sending & Returning Windows

- **Drag to Edge (Windows & Linux X11):** Drag any non-maximised window by its title bar across the
  monitor edge facing another computer on your 2D screen map and release it. WindowBridge detects
  the seam crossing, restores the window's clean pre-drag coordinates before parking (so Return puts
  it back fully on-screen), and teleports it to the neighbour on that edge. Maximised windows,
  window-snap resizes, and small edge nudges are ignored so normal window management stays intact.
  To send a teleported window back home, drag its picture-in-picture window back across the monitor
  edge facing its home computer (supported on Windows, Linux X11, and KDE Plasma Wayland).
  *(On Linux X11, set `WB_NO_DRAG_TELEPORT=1` to disable the drag watcher if you prefer hotkeys only.)*
- **Directional Hotkeys:** Focus any window and press `Win+Shift+Alt+Left/Right/Up/Down` to send it
  to the neighbour in that direction. Press the opposite arrow (or click `↩ Return` in the PiP's
  hover bar) to bring it right back to its exact original placement.
- **Slot Hotkeys:** Press `Win+Shift+Alt+1..8` to send the active window directly to computer `1..8`
  anywhere on the map (`1` returns windows home).
- **Control Panel:** Open **Send a window**, pick any listed app, and click **Send**.
- **Emergency Panic (`Win+Shift+Alt+Backspace`):** Immediately returns every teleported window and
  releases every held mouse button and key across all paired computers.

---

## 5. Customising Keyboard Shortcuts

Open **Setup → All keyboard shortcuts**:
- Click **Record** next to any action (`Send window`, `Bring window back`, `Bring all back`,
  `Jump pointer to computer 1..8`, `Jump pointer home`, `Lock cursor to screen` for games,
  `Pause sharing`, `Send clipboard now`, `Next/Previous computer`, `Show map`, `Panic`), press your
  desired key combination, and click **Save**.
- Live conflict detection highlights any duplicate bindings immediately before saving.

---

## 6. Stated Platform Limits

1. **Windows UAC / Secure Desktop:** Because WindowBridge installs per-user without a `SYSTEM`
   service, Windows Secure Desktop (`UAC` elevation prompts and `Ctrl+Alt+Del` lock screens) cannot
   receive synthetic `SendInput` events; use the local keyboard when a UAC prompt appears.
2. **Elevated Windows Apps (`UIPI`):** Windows apps running as Administrator can still be viewed,
   and are badged `VIEW-ONLY (elevated)` in the PiP title bar because Windows `UIPI` blocks
   non-elevated input posting.
3. **Wayland Window Sender (`ADR 0009`):** Wayland security policy forbids unprivileged background
   window capture and per-window input injection. Full background window sending (`AlphaGhost`
   parking + synthetic input) on Linux requires an **X11 session** (such as `XFCE`, `Cinnamon`,
   `MATE`, `i3`, or `KDE/GNOME on Xorg`). On native Wayland, `ScreenCast` requires the desktop's
   interactive picker per window, and `GNOME Wayland` is strictly view-only.

---

## 7. Recovery & Troubleshooting

- **Check my setup:** Runs built-in diagnostics on your network interfaces, firewall rules, display
  session (`Wayland` / `X11`), portal permissions, and GPU encoders/decoders.
- **Automatic Crash Recovery:** Every parked window is recorded in a durable JSON lease journal
  (`%LOCALAPPDATA%\WindowBridge\leases` on Windows, `~/.local/state/windowbridge/leases` on Linux)
  *before* the window is hidden. On Windows, the lightweight `guardian` supervisor restores windows
  within ~1 second if the engine ever crashes; on both OSes, running `windowbridge recover --all`
  (or clicking **Recover windows** on the **Help** tab) restores any parked windows immediately.
