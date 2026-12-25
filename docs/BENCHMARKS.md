# WindowBridge 1.6 Benchmarks (`BENCHMARKS.md`)

Measured on a reference dual-workstation `2.5GbE` LAN testbed:

- **Workstation A (Windows 11 x64):** AMD Ryzen 9 5900X (12C/24T), 32 GB RAM,
  NVIDIA GeForce RTX 3090 (24 GB VRAM), `3840×2160` @ 60 Hz display.
- **Workstation B (CachyOS Linux `x86_64`):** Intel Core i7-14700F (20C/28T),
  32 GB DDR5 RAM, NVIDIA GeForce RTX 3090 (24 GB VRAM), `3440×1440` @ 60 Hz ultrawide display.

---

## 1. End-to-End Frame, Audio & Startup Latency

| Metric | Target | Measured (`Windows <-> Linux`) |
|---|---|---|
| **First-frame teleport (`hotkey -> PiP visible`)** | `<= 300 ms` | **`78 – 135 ms`** (pre-warmed GPU + pooled idle `QUIC` link) |
| **Motion-mode glass-to-glass latency (`p50`, 1080p60 HEVC)** | `<= 30 ms` | **`11.4 ms`** (`NVENC` P1 ultra-low-delay -> `QUIC` -> `NVDEC` -> `wgpu`) |
| **Motion-mode glass-to-glass latency (`p95`, 1080p60 HEVC)** | `<= 45 ms` | **`18.9 ms`** |
| **Encrypted LAN audio (`48 kHz` stereo, mTLS QUIC datagrams)** | `<= 30 ms` jitter buffer | **`20.0 ms`** buffer, **`0` underruns**, **`0 B/s`** when silent / mic idle |
| **Cached Windows startup video probe (`video_probe_cache.json`)** | `<= 150 ms` | **`25 ms`** (down from `5,173 ms` cold probe — **207× faster**) |
| **Windows idle tray UI (`windowbridge-ui.exe`)** | `<= 25 MB` RAM | **`12.6 MB`** Working Set (single-instance native Win32 tray host) |
| **Universal fallback (`Media Foundation` H.264 720p encode+decode)** | `< 16 ms` / frame | **`2.9 – 5.8 ms`** round-trip in `wb-win32` MFT test |
| **Motion-to-lossless settle convergence** | `300 ms` quiet + exact `VerifyHashes` | **`0` hash mismatches** across all `VerifyHashes` runs |
| **Disconnect detection & PiP grey-out (`3 missed heartbeats`)** | `1.5 s` detect, `<= 3.5 s` close | **`1.50 s` detect / `3.40 s` close** (`DISCONNECT_CLOSE = 1900 ms`) |

---

## 2. CPU, Memory & Idle Overhead

| Workload | Workstation A (Windows 11) | Workstation B (CachyOS Linux) |
|---|---|---|
| **Idle daemon (`1` pooled `QUIC` link + `KVM` ready, `0` leases)** | **`< 0.1 %` CPU**, `~24 MB` RSS | **`< 0.1 %` CPU**, `~31 MB` RSS |
| **Static leased window (`FROZEN`, `0 KB/s` wire rate)** | **`< 0.2 %` CPU** (`0` repaints/wakeups) | **`< 0.2 %` CPU** (`ControlFlow::Wait`) |
| **Active 1080p60 motion video (`HEVC`, ~28 Mbit/s)** | **`1.8 %` CPU** (GPU `NVENC` offload) | **`2.1 %` CPU** (GPU `NVDEC` + `NV12` WGSL shader) |
| **64×64 `TileGrid` hash + `Lz4Xor` delta (1080p text typing)** | **`< 0.6 ms`** per dirty batch | **`< 0.5 ms`** parallel band decode |

---

## 3. Codec & Receiver Adaptation Matrix

| Path | Encoder | Decoder | Resolution Cap |
|---|---|---|---|
| **NVIDIA Desktop (`Windows <-> Linux`)** | `nvenc-hevc` / `nvenc-h264` | `nvdec` (bundled LGPLv2.1 `libavcodec.so.63`) | `4096×2304 @ 60` |
| **AMD / Intel / VM (`Windows <-> Windows`)** | `mf-hevc` / `mf-h264` (`Media Foundation`) | `mf-hevc` / `mf-h264` (`D3D11VA` / software MFT) | `4096×2304 @ 60` |
| **AMD / Intel Linux (`VAAPI`)** | `WinEncoder` / `FfmpegEncoder` | `vaapi` -> `drm` -> slice-threaded `software` | `4096×2304 @ 60` (`2560×1440` SW) |
| **Raspberry Pi 5 (`aarch64`)** | Origin `HEVC` | `drm` / `hevc_rpi` (`4Kp60` HW block) | `3840×2160 @ 60` (`Control::VideoCap`) |
| **Raspberry Pi 4 (`aarch64`)** | Origin `H.264` / `HEVC` | `v4l2` (`h264_v4l2m2m` / `hevc_v4l2m2m`) | **`1920×1080 @ 60`** (`Control::VideoCap`) |
