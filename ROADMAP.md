# WindowBridge Public Roadmap

WindowBridge is an open-source (`MIT OR Apache-2.0`) multi-PC window teleportation, software KVM,
rich clipboard, and encrypted LAN audio tool written in Rust.

This roadmap describes what is shipped (`v1.7.0` and `v1.6.0`), what is planned next, and the architectural
commitments that will not change. Items without a release tag are directional plans, not guaranteed
delivery dates.

---

## Shipped in v1.7.0

- **Drag-to-Return PiP & 2D Edge-Tile Reliability:**
  - Dragging a teleported picture-in-picture window back across the monitor edge facing its home
    computer returns the window smoothly to its original placement (Windows, Linux X11, and KDE
    Plasma Wayland), across all 4 2D map directions (`Left`, `Right`, `Top`, `Bottom`).
  - Handles Windows 11 Aero Snap and XFCE `xfwm4` edge-tile snapping during drag-to-edge and
    drag-to-return while restoring clean pre-drag coordinates.
- **Linux X11 Drag-to-Edge & Lease Safety:**
  - Resolves real client windows under reparenting X11 window managers (`_NET_CLIENT_LIST` /
    `WM_STATE` / `_NET_WM_PID` descent) and passes exact X11 window IDs so multi-window apps
    always teleport the dragged window.
  - Guards concurrent duplicate teleports, rolls back lease journals only after unpark succeeds,
    and gracefully unparks outbound X11 leases on `SIGTERM`/`SIGINT`/shutdown.
- **Native Linux Distribution Packages & Hardened Multi-Arch CI:**
  - `.deb`, `.rpm`, and AUR `PKGBUILD` recipes shipping full SPDX/third-party notices, desktop
    integration, and optional bundled LGPLv2.1 FFmpeg 9.1 support.
  - SHA-pinned GitHub Actions CI (`cargo-deny` audit) and draft release pipelines for Windows x64,
    Linux `x86_64`, and Linux `aarch64` with source-built LGPLv2.1 FFmpeg 9.1 and `environment: release`
    draft gating.
- **Isolated 8-Hour Reliability Soak Testing:**
  - Automated multi-window soak harness (`tools/soak_8h.py`) isolated via `WB_INSTANCE` IPC/D-Bus,
    `WB_IDENTITY_DIR`, and ephemeral UDP ports, exercising static, caret, and animated workloads
    with periodic simulated LAN drops and strict `< 5%` memory/handle growth budgets.

---

## Shipped in v1.6.0

- **Per-window teleportation (`Windows <-> Linux` and `Windows <-> Windows`):**
  - Lossless 64×64 `LZ4`/`LZ4-XOR` delta tiles when still (`0 B/s` wire rate, `0 MiB` idle VRAM).
  - Automatic low-latency hardware video during motion (`NVENC` / `Media Foundation` / `NVDEC` /
    `VAAPI` / `DRM` / `V4L2`, including 4:4:4 HEVC chroma), settling back to bit-exact lossless
    tiles within ~300 ms.
  - Crash-safe durable lease journal and Windows `guardian` supervisor (`0` orphaned windows).
  - Drag-to-edge window sending on Windows and Linux X11, plus directional and slot hotkeys.
- **2D Multi-PC Software KVM & Clipboard (up to 8 computers):**
  - Visual 2D screen map editor with snapping, dead corners, and crossing delay.
  - Two-way mouse, keyboard, relative 3D camera deltas, and text + lossless PNG clipboard sync with
    password-manager privacy filtering.
  - Customisable keyboard shortcuts with live conflict detection and a global emergency panic key.
- **Encrypted Bidirectional LAN Audio:**
  - 48 kHz stereo desktop audio (`Linux -> Windows` via native WASAPI Event-Driven + fractional
    ASRC) and on-demand Windows microphone sharing (`0 B/s` when silent or not recording) over the
    same mTLS 1.3 QUIC connection.
- **Zero-Config LAN Setup & Installers:**
  - Pure-Rust LAN `mDNS` discovery (`_windowbridge._udp.local.`), 6-digit `SPAKE2` PIN pairing,
    pinned Ed25519 certificates, first-run wizard, built-in **Check my setup** diagnostics, system
    tray icon, and per-user installers for Windows x64 (`.exe`) and Linux `x86_64` (`.run`/`.tar.gz`).

---

## Medium-Term (v1.x)

- **Prebuilt Raspberry Pi 4 / Pi 5 (`aarch64`) Releases:** Hardware-verified ARM64 `.run` bundles
  with `DRM` / `V4L2` hardware decode (`1080p60` on Pi 4, `4Kp60` HEVC on Pi 5).
- **Code-Signed Windows Installers:** Eliminate Windows SmartScreen warnings via Authenticode
  signing (Azure Trusted Signing or OV/EV certificate).
- **Control Panel & Settings Polish:**
  - Per-app compatibility blocklist and one-click "Reset learned input profiles".
  - Optional HUD customization (1:1, Fit, Pin, Close controls) and configurable video bitrate/codec
    caps in Setup.
  - One-click import of monitor layouts from existing Barrier / Input Leap / Deskflow configs.
  - One-click "Copy debug report" diagnostics bundle (sanitised: no window pixels, titles, or keys).
- **Broader Linux Wayland Coverage:**
  - Improve `wlroots` (Sway, Hyprland, `labwc`, COSMIC) and GNOME Wayland ergonomics within each
    compositor's security model, plus clean VM test-matrix verification across Ubuntu, Debian,
    Fedora, Arch/CachyOS, and Linux Mint.
- **Full M5/M6/M8 Human Acceptance & Hardware Matrix:** Complete remaining real-hardware manual
  checks (real IME composition, high-DPI mixed-scale monitors, elevated/UIPI targets, Linux-origin
  per-app matrix).

---

## Longer-Term Exploration

- **macOS Support:** Investigate `ScreenCaptureKit` per-window capture and Accessibility / CGEvent
  input for macOS origins and viewers.
- **Per-Window Audio Routing:** Route audio for an individual teleported window using OS process
  loopback APIs (e.g., Windows WASAPI process loopback / PipeWire per-stream routing).
- **Touch & Pen Input:** Forward stylus pressure/tilt and multi-touch gestures through PiP windows.
- **Scroll-Aware Compression:** Detect vertical/horizontal scroll offsets before tile differencing
  to reduce bandwidth on software-only links.

---

## Standing Commitments (Non-Goals)

- **Zero Cloud, Zero Accounts, Zero Telemetry:** WindowBridge will never require sign-in, phone
  home, route frames through relay servers, or collect analytics.
- **No Unrecoverable Window Loss:** Every window-parking path writes a crash-recovery journal first
  and provides automatic and manual (`windowbridge recover --all`) restoration.
- **License Hygiene:** Core crates remain `MIT OR Apache-2.0`; bundled Linux FFmpeg libraries remain
  strictly LGPLv2.1 dynamically loaded (`--disable-gpl`, no GPL encoders).
