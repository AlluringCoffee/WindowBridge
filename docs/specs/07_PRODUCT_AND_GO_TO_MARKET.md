# 07 — Product & Go-to-Market

## 1. Positioning
"Drag a window to your other computer. It keeps running where it is — and costs nothing while it's still."
For people who already run two PCs side by side with a software KVM: streamers (gaming + streaming
PC), developers (Windows + Linux boxes), creators and traders with a second machine.

## 2. Landscape — why the gap exists
| Category | Examples | What's missing |
|---|---|---|
| Software KVM | Barrier, Input Leap, Deskflow, Mouse Without Borders, ShareMouse, Logitech Flow | moves input, not windows |
| Full-desktop streaming | Moonlight/Sunshine, Parsec, RDP, VNC | whole desktop; extending needs virtual displays; encodes continuously |
| Per-window remoting | FreeRDP RemoteApp/WinApps, Xpra, Waypipe | session/protocol setup; no drag-across; not symmetric across OSes; not KVM-aware |
| View-only window sharing | OBS + Teleport/NDI | no input; manual setup |

Differentiators: KVM-native edge drag with no virtual display; per-window; Freeze-Frame idle
(0 bytes / 0 % encoder when static); provenance badge + zero-lost-window guarantee; both directions
across Windows and Linux.

## 3. Scope and platform matrix
| | v1.0 | v1.x | later |
|---|---|---|---|
| Windows 11 (origin + viewer) | ✔ (24H2+ gets dirty-region hints) | Windows 10 22H2 (capture border can't be hidden there) | |
| KDE Plasma 6 Wayland (origin + viewer) | ✔ | | |
| GNOME / other Wayland | | portal fallback (picker on first use) | |
| macOS | | | ScreenCaptureKit per-window capture + Accessibility input |
Later features: audio-follows-window (WASAPI process loopback), scroll detection, "reflow" mode
(resize the source to the PiP), multi-peer UI, touch/pen, clipboard for users without a KVM.

## 4. Commercial features worth building early
- **KVM auto-config:** read Barrier / Input Leap / Deskflow screen-link config to map edges to peers
  automatically (the user's `barrier.conf` already knows linux-ai is left of PC-Tim).
- **Diagnostics bundle:** "Copy debug report" — versions, capability probes, last 2 minutes of logs,
  no window content or keystrokes.
- **Compatibility DB:** curated per-app park/input profiles shipped with the app; opt-in anonymous
  "profile worked / failed" counters to improve it.

## 5. Pricing and distribution (hypotheses to validate in beta)
- One-time **$12–15** for 2 devices; **Pro $25** for unlimited own devices. 14-day trial or a free
  view-only tier.
- Channels: **Steam** (Software → Utilities: reach, updates, VAT handled) and **direct** through a
  merchant of record (Paddle, Lemon Squeezy) for license keys and VAT. Steam caveats: background
  daemon and autostart must be opt-in; on Linux the KWin protocol whitelist needs a system-installed
  `.desktop` file, so ship native packages alongside.
- Closed beta: r/homelab, r/linux_gaming, Level1Techs forum, dual-PC streaming communities.
  Beta metrics: sessions with zero recovery events; per-app input success rate; idle bandwidth.

## 6. Legal and compliance checklist
- **Name:** "WindowBridge" is generic and probably already used in software — trademark search
  before buying domains or creating a Steam page; keep two alternates.
- **Codecs:** H.264/HEVC are patent-encumbered; using OS/driver encoders reduces but does not clearly
  remove exposure — get advice before a paid launch. FFmpeg LGPL-only, dynamically linked, with a
  source offer; no x264/x265 (GPL).
- **Licenses:** `cargo deny` allowlist (MIT, Apache-2.0, BSD, ISC, Zlib, MPL-2.0); generated
  third-party notices.
- **Code signing:** Windows binaries signed (Azure Trusted Signing or OV/EV) — unsigned tools that
  capture screens and inject input get flagged by SmartScreen and antivirus.
- **Privacy policy + EULA:** content never leaves the LAN; telemetry opt-in.
- **Anti-cheat and DRM:** refuse protected content and anti-cheat-protected processes (`05 §5`);
  also a store-review talking point.
- **Accessibility:** every action reachable by hotkey; screen-reader labels in settings.
