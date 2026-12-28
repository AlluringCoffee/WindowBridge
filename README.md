# WindowBridge

**One desk. Up to eight computers. Zero cloud.**

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20(X11%2FWayland)%20%7C%20Raspberry%20Pi-brightgreen.svg)](#supported-platforms)
[![Release](https://img.shields.io/github/v/release/AlluringCoffee/WindowBridge?label=release)](https://github.com/AlluringCoffee/WindowBridge/releases/latest)
[![Zero Telemetry](https://img.shields.io/badge/privacy-zero%20cloud%20%7C%20zero%20telemetry-success.svg)](packaging/PRIVACY.txt)

**WindowBridge** is an open-source, ultra-low-latency **multi-PC window teleportation, software KVM, clipboard sync, and encrypted LAN audio bridge** written in Rust. Push any individual application window from Windows or Linux onto another computer's monitor as a live, interactive picture-in-picture (`PiP`) window — while sharing one mouse, keyboard, text/image clipboard, and studio-grade audio across up to **8 computers** over **mTLS 1.3 QUIC** (`UDP 49200`).

No accounts. No cloud relays. No telemetry. No root/admin required.

---

## Screenshots

| Control Panel — Home | Send Any Window | 2D Multi-PC Setup |
| :---: | :---: | :---: |
| ![WindowBridge Home](docs/screenshots/home.png) | ![Send a Window](docs/screenshots/send.png) | ![Setup & Computers](docs/screenshots/setup.png) |

---

## Why WindowBridge?

- **Teleport Individual Windows — Not Your Whole Desktop**: Keep Discord, a browser, an IDE, a terminal, or a live dashboard pinned on your second PC's monitor while the app keeps running natively on its home machine. Drag any window across a monitor edge (or press a shortcut) to send it; click, scroll, type, and resize right inside the PiP; drag the PiP back across the edge (or click `↩ Return`) to snap it home.
- **Pixel-Exact Text *and* 60 fps Hardware Video**: Static UI stays **bit-exact lossless** using 64×64 `LZ4` delta tiles (`0 B/s` when idle). The instant motion starts, WindowBridge switches seamlessly to hardware-accelerated **HEVC / H.264 (including 4:4:4 chroma)** (`NVENC`, `Media Foundation`, `NVDEC`, `VAAPI`, `DRM`, `V4L2`) and settles back to bit-exact pixels within `300 ms` once motion stops.
- **Built-in 2D Multi-PC KVM & Rich Clipboard**: Arrange up to **8 computers** on a visual 2D monitor map (horizontal, vertical, L-shaped, or 2×2). Whichever physical mouse moves owns the cursor; text and lossless PNG images sync across the group while automatically ignoring private password-manager copies.
- **Encrypted Bidirectional LAN Audio (`v1.5+`)**: Stream 48 kHz stereo desktop audio from Linux into Windows speakers (native WASAPI Event-Driven + MMCSS `Pro Audio` + smooth ±400 ppm fractional ASRC) and share your Windows microphone to Linux **on-demand** (`0%` idle CPU & `0 B/s` when silent or not recording) over the same mTLS 1.3 QUIC connection.
- **Crash-Safe Window Parking**: Before hiding any local window, WindowBridge writes a durable lease journal to disk. If the network drops, a PC sleeps, or a process crashes, the lightweight `guardian` supervisor restores every parked window automatically.
- **Zero Idle GPU / VRAM Footprint**: Lazily allocates GPU contexts on first teleport and releases them when idle (`0 MiB` idle VRAM, `< 0.1%` idle CPU, `12.6 MB` Windows tray RAM).

---

## Architecture

```mermaid
flowchart LR
    subgraph PC_A["Workstation A (Windows / Linux)"]
        CAP["WGC / XComposite / ScreenCast"]
        ENC["Lossless LZ4 Tiles + NVENC / MF / VAAPI"]
        KVM_A["2D KVM + Text/PNG Clipboard"]
        AUD_A["WASAPI / PipeWire Audio"]
    end

    QUIC["Single Multiplexed mTLS 1.3 QUIC Link (UDP 49200)\nSPAKE2 6-Digit PIN Pairing • Pinned Ed25519 Certs • LAN mDNS"]

    subgraph PC_B["Workstation B (Linux / Windows / Raspberry Pi)"]
        DEC["NVDEC / VAAPI / DRM / V4L2 / SW + Tile Mirror"]
        PIP["Interactive PiP Renderer (wgpu DX12/Vulkan/GL)"]
        KVM_B["libei / XTEST / SendInput + Clipboard"]
        AUD_B["PipeWire / WASAPI Audio (0 B/s Idle)"]
    end

    CAP --> ENC --> QUIC
    KVM_A <--> QUIC
    AUD_A <--> QUIC
    QUIC --> DEC --> PIP
    QUIC <--> KVM_B
    QUIC <--> AUD_B
```

---

## How WindowBridge Compares

| Feature | **WindowBridge** | Barrier / Deskflow / Input Leap | RustDesk / VNC | Parsec / Moonlight |
|---|:---:|:---:|:---:|:---:|
| **Teleport single app window (interactive PiP)** | **Yes** | No | No (full desktop) | No (full desktop) |
| **Bit-exact lossless text + 60 fps HW video** | **Yes (hybrid)** | N/A | Video or slow tiles | Lossy video only |
| **Built-in 2D Multi-PC KVM (up to 8 PCs)** | **Yes** | Yes | No | No |
| **Text + PNG Clipboard (password-manager safe)** | **Yes** | Text only | Yes | No |
| **Encrypted LAN Audio + On-Demand Mic** | **Yes (mTLS QUIC)** | No | Full stream | Full stream |
| **Crash-safe window parking & recovery** | **Yes (journal + guardian)** | N/A | N/A | N/A |
| **Zero cloud / Zero accounts / Zero telemetry** | **Yes (100% LAN)** | Yes | Optional self-host | Account / relay |

---

## Supported Platforms

| Platform | Window Receiver (`Viewer`) | Window Sender (`Origin`) | Two-Way KVM & Clipboard | Encrypted LAN Audio |
|---|---|---|---|---|
| **Windows 10 / 11 (x64)** | Yes (`DX12` + `Win32` PiP, `NVDEC`/`MF`) | Yes (`WGC` + `NVENC`/`MF` + guardian) | Yes (`WH_MOUSE_LL` + `SendInput`) | Yes (Native WASAPI Event-Driven) |
| **Linux X11** (`XFCE`, `Cinnamon`, `MATE`, `i3`, `KDE/GNOME Xorg`) | Yes (`Vulkan`/`GL`, bundled LGPLv2.1 FFmpeg) | Yes (`XComposite` + `MIT-SHM` + `AlphaGhost`) | Yes (`XGrabPointer` + `XTEST`) | Yes (Auto PipeWire/PulseAudio) |
| **Linux Wayland** (`KDE Plasma 6`, `Sway`, `Hyprland`, `COSMIC`, `GNOME`) | Yes (`KWin` placement on KDE; surface fallback elsewhere) | `ScreenCast` portal (see [User Guide](docs/USER_GUIDE.md#6-stated-platform-limits)) | Yes (`RemoteDesktop` portal + `libei`) | Yes (Auto PipeWire/PulseAudio) |
| **Raspberry Pi 4 / 5 (`aarch64`)** | Yes (`DRM`/`V4L2`, `1080p60` Pi 4 / `4Kp60` Pi 5) | X11 apps | Yes | Yes (Auto PipeWire/PulseAudio) |

---

## Quick Start (One-Click Installers)

Download the latest release from [**GitHub Releases**](https://github.com/AlluringCoffee/WindowBridge/releases/latest) (no admin/root required):

- **Windows 10 / 11 (x64)**: Run `WindowBridge-Setup-1.7.0-x64.exe`
- **Linux (`x86_64`)**: Run `sh WindowBridge-1.7.0-x86_64.run` *(self-contained with bundled LGPLv2.1 FFmpeg libraries; native `.deb`, `.rpm`, and AUR `PKGBUILD` recipes are also available in [`packaging/linux/`](packaging/linux/README-packages.md))*
- **Verify Integrity Offline**:
  ```bash
  windowbridge-ui --verify-manifest manifest.json WindowBridge-Setup-1.7.0-x64.exe
  ```

### First-Time Setup (< 2 Minutes)
1. Open **WindowBridge** on both computers — they discover each other automatically over LAN (`mDNS`).
2. Click **Show a PIN** on one computer and enter the 6-digit PIN on the other (`SPAKE2` mutually-authenticated pairing).
3. Drag your monitors into place on **Setup → 2D Screen Map** and click **Identify screens**.
4. Focus any window and press **`Win + Shift + Alt + Left/Right/Up/Down`** (or **`1..8`**) to teleport it!

---

## Verified Real-World Benchmarks

Measured on a dual-workstation `2.5GbE` LAN (Windows 11 + CachyOS Linux, RTX 3090, see [docs/BENCHMARKS.md](docs/BENCHMARKS.md)):

| Metric | Measured Result |
|---|---|
| **First-frame teleport (`hotkey -> PiP visible`)** | **`78 – 135 ms`** |
| **1080p60 HEVC motion glass-to-glass latency (`p50` / `p95`)** | **`11.4 ms` / `18.9 ms`** |
| **720p full-frame lossless tile diff (`wb-core`)** | **`0.406 ms`** |
| **NVENC P1 1080p HEVC encode (`p50` / `p95`)** | **`2.21 ms` / `3.04 ms`** |
| **Encrypted LAN audio (`48 kHz` stereo, mTLS QUIC)** | **`20.0 ms` buffer, `0` underruns, `0 B/s` silent/idle** |
| **Cached Windows startup video probe** | **`25 ms`** (207× faster than 5.2 s cold probe) |
| **Windows idle tray UI memory (`windowbridge-ui.exe`)** | **`12.6 MB` Working Set** (single-instance native tray) |
| **Crash-recovery restore (`panic` / `suspend` / `kill-agent`)** | **`11 – 110 ms`** (`0` orphaned windows across 33/33 M3 tests) |

---

## Default Keyboard Shortcuts

All shortcuts are customizable with live conflict detection in **Setup → All keyboard shortcuts**:

| Shortcut | Action |
|---|---|
| `Win + Shift + Alt + Left / Right / Up / Down` | Send active window to neighbour in that direction (opposite arrow returns) |
| `Win + Shift + Alt + 1..8` | Send active window directly to computer `1..8` |
| `Ctrl + Alt + 1..8` | Jump KVM pointer directly to computer `1..8` |
| `Win + Shift + Alt + End` | Return KVM pointer home |
| `Win + Shift + Alt + L` | Lock / unlock cursor to current screen (for games) |
| `Win + Shift + Alt + Backspace` | **Emergency Panic**: return every window & release all held keys across all PCs |

---

## Building from Source

```bash
git clone https://github.com/AlluringCoffee/WindowBridge.git
cd WindowBridge
cargo build --release --workspace
cargo test --workspace
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for Linux system library prerequisites and optional GPU/GUI hardware test suites.

---

## Documentation, Privacy & License

- **User Guide**: [docs/USER_GUIDE.md](docs/USER_GUIDE.md)
- **Benchmarks**: [docs/BENCHMARKS.md](docs/BENCHMARKS.md)
- **Privacy Guarantee**: [packaging/PRIVACY.txt](packaging/PRIVACY.txt) — zero cloud, zero accounts, zero telemetry
- **Security Policy**: [SECURITY.md](SECURITY.md)
- **License**: Dual-licensed under [**MIT**](LICENSE-MIT) or [**Apache-2.0**](LICENSE-APACHE) at your option. Linux binary bundles dynamically load LGPLv2.1 FFmpeg (`libavcodec`/`libavutil`) per `THIRD-PARTY-NOTICES.txt`.
