# WindowBridge — Landing Page Copy (`WEBSITE.md`)

## Hero

**One desk. Up to eight computers. Zero cloud.**

Push any window across your monitors — Windows to Linux, Windows to Windows, Linux to Windows, or
onto a Raspberry Pi screen — as an interactive, pixel-exact picture-in-picture window, with built-in
two-way mouse, keyboard, and clipboard sharing.

- **Download for Windows 10/11 (x64):** `WindowBridge-Setup-1.7.0-x64.exe`
- **Download for Linux (x86_64):** `WindowBridge-1.7.0-x86_64.run` (plus `.deb`, `.rpm`, and AUR recipes)
- **Raspberry Pi / ARM64 (`aarch64`):** `WindowBridge-1.7.0-aarch64.run` *(CI-built; physical Raspberry Pi 4/5 hardware soak verification is on the `v1.x` roadmap).*

---

## Why WindowBridge?

### 1. Send a single window — not your whole desktop
Keep Discord, a reference browser, a terminal, or a live build monitor pinned in the corner of your
other PC's screen while the app continues running natively on its home machine. Click, scroll,
resize, and type right inside the picture; press one shortcut to bring it back.

### 2. Pixel-sharp text *and* 60 fps hardware video
Ordinary remote-desktop streams blur text with video compression. WindowBridge sends static and
lightly-changing UI as **lossless 64×64 LZ4 delta tiles**, switches automatically to **low-latency
hardware HEVC / H.264 video** (`NVENC`, `Media Foundation`, `NVDEC`, `VAAPI`, `DRM`, `V4L2`) during
fast motion, and snaps back to bit-exact lossless pixels within 300 ms once motion stops.

### 3. Multi-computer 2D map, two-way KVM & hotkeys
Arrange up to **8 computers** on a visual 2D monitor map (horizontal, vertical, L-shaped, or 2×2).
Whichever physical mouse moves owns the cursor; clipboard text syncs across the group while
ignoring private password-manager copies; customisable hotkeys (`Win+Shift+Alt+1..8`,
`Ctrl+Alt+1..8`, `Panic`) put every screen one chord away.

### 4. Built so your windows can never get lost
Before hiding any local window, WindowBridge writes a durable crash-recovery journal entry to disk.
If the network drops, a computer sleeps, or a process crashes, windows automatically return to their
original screen coordinates.

### 5. Strictly private — zero accounts, zero telemetry
No sign-up, no relay servers, no analytics, and no automatic background HTTP requests. Pairing uses
a 6-digit PIN (`SPAKE2`) over local `mDNS`, and every frame and keystroke travels peer-to-peer over
mutually-pinned TLS 1.3 `QUIC`.

---

## Honest Platform Notes

- **No administrator / root required to install:** installs into your user profile on both Windows
  and Linux, with self-contained LGPLv2.1 video decoding libraries bundled inside the Linux package.
- **Windows UAC prompts:** Windows Secure Desktop (`UAC`) requires the local keyboard unless run as
  a system service.
- **Linux Wayland:** Full Linux *receiver* support works on KDE Plasma Wayland, X11 (`XFCE`,
  `Cinnamon`, `MATE`, `i3`), `wlroots`/`labwc`, and GNOME. Sending windows *from* Linux works with
  full background parking and input on **X11 sessions**; Wayland security rules restrict background
  window capture and synthetic input (`ADR 0009`).
