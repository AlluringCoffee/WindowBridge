# 06 — Harness Operations (working on the two machines)

## 1. Repo and sync
- The harness runs on **PC-Tim** inside the user's interactive session, so Windows builds and
  desktop tests run locally in the right session.
- Code repo: **`E:\AI\windowbridge\`** (git). Do not build inside
  `E:\AI\Cross-OS Window Teleportation & Freeze-Frame PiP Engine\` — the `&` and spaces break
  cmd-based build steps (vcvars, some `build.rs`). That folder stays as the planning archive; at M0
  copy `specs/` to `docs/specs/` and treat the copy as the living spec.
- linux-ai builds natively (no cross-compiling: `windows-rs`, PipeWire and Wayland deps make cross
  builds fragile). Sync with git: a private GitHub remote is recommended (sync + CI); fallback is
  using PC-Tim's repo through linux-ai's existing SSHFS mount (`~/pctim_drives/...`) as a git remote
  — clone to a local disk on linux-ai, never build on the SSHFS mount.

## 2. Remote execution on linux-ai
- Access: `ssh linux-ai` (PC-Tim `~/.ssh/config` alias → user **`linuxtim`**, key auth). linux-ai's
  login shell is **fish**: send bash with `ssh linux-ai 'bash -s' <<'EOF' … EOF`, never bash syntax inline.
- Sync: `git push linux-ai main` on PC-Tim (bare repo `~/src/windowbridge.git`), then
  `ssh linux-ai 'git -C ~/src/windowbridge pull'`. Build only in `~/src/windowbridge` (local disk).
  Harness runs of uncommitted work sync the working tree (no `target/`, `.git`, evidence) by tar over ssh (PC-Tim has
  no rsync) to `~/scratch/wb-<milestone>` and build there; `~/src/windowbridge` stays a clean git checkout.
- linux-ai agent sockets: control `$XDG_RUNTIME_DIR/windowbridge-control.sock`, stats
  `$XDG_RUNTIME_DIR/windowbridge-stats-viewer.sock`. Its identity lives in `~/.config/WindowBridge/identity`
  (fingerprint pinned in `testbed.toml`).
- SSH sessions have no graphical environment. Anything touching Wayland, KWin, PipeWire, portals or
  the session bus must run inside the user's graphical session:
  ```bash
  systemd-run --user --collect --unit=wb-<name> --setenv=RUST_LOG=info -- <command>
  journalctl --user -u wb-<name> -f
  ```
  (inherits the environment Plasma imports into the user manager). For quick one-offs:
  `export XDG_RUNTIME_DIR=/run/user/$(id -u) DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus WAYLAND_DISPLAY=$(ls $XDG_RUNTIME_DIR | grep -m1 -E '^wayland-[0-9]+$')`
  (the socket is `wayland-1` on linux-ai, not `wayland-0` — always detect it).
  Sanity check: `qdbus6 org.kde.KWin /KWin supportInformation | head`.
- linux-ai has passwordless sudo, but the harness still asks the user before any sudo command
  (`06 §6`). Collect system packages into one command for the user. Expected
  (CachyOS/Arch — verify names in M0): `base-devel clang pkgconf rustup pipewire libpipewire wayland
  wayland-protocols plasma-wayland-protocols libxkbcommon libei ffmpeg`.

## 3. Windows notes
- Desktop-dependent tests (WGC, WinEventHook, PiP windows) must run in the interactive session —
  fine locally. If ever launched remotely, use a scheduled task with `/IT`
  (`schtasks /create /tn wb-run /tr "<cmd>" /sc once /st 00:00 /it /f` then `schtasks /run /tn wb-run`):
  processes started by sshd can't see the user's windows.
- Toolchain: `winget install Rustlang.Rustup`, then `rustup default stable-x86_64-pc-windows-msvc`
  (MSVC Build Tools 2022 already installed).
- The agent needs an inbound UDP 49200 firewall rule (Private profile, LocalSubnet). Adding it needs
  admin → ask the user (`§6`). linux-ai side: `sudo ufw allow from 192.168.50.238 to any port 49200 proto udp` (applied for M1/S8).

## 4. Test fixtures and probes (`wb-testkit`) — what makes autonomous verification real
`wb-testpattern` — two backends: `--backend gdi` (Windows only: raw Win32 window painted with GDI;
the only backend with `--nested`) and `--backend gpu` (winit + wgpu: DX12 flip-model swap chain on
Windows, Vulkan on Linux; native Wayland, or XWayland by running with `WAYLAND_DISPLAY` empty —
winit 0.30 has no backend-selection variable):
| Flag | Behaviour |
|---|---|
| `--static` | draws once, never repaints |
| `--caret` | a single 2×20 px caret blinking every 530 ms |
| `--animate=N` | N fps moving gradient + frame counter |
| `--video` | full-window noise (worst case for MOTION) |
| `--nested` | (Windows) classic child controls: Button, Edit, ListView, ScrollBar |
| `--patches` | (M7 colour check) overlays 8 flat 100x100 colour patches on every frame, column at x=400, y=60+120·i (black, white, 50 % grey, red, green, blue, (200,120,40), (40,160,200)); combine with `--animate` so the lease is in MOTION |
| `--barcode` | 64-bit frame counter + capture timestamp drawn as black/white blocks in a corner; the viewer probe decodes it from the PiP texture → end-to-end latency using the heartbeat clock offset |
| `--input-log=FILE.jsonl` | logs every input message received (type, client coords, buttons, key, chars, timestamp) |

Probes:
- `windowbridge stats --json --role origin|viewer` (named pipe `\\.\pipe\windowbridge-stats-<role>`, remote clients
  rejected) — frames_arrived, frames_dropped_unchanged, tiles_sent, batches_sent, payload_bytes (framed bytes on the
  frame stream), socket_bytes_tx/rx, codec_state, rtt_us, leases, lease_active; viewer: batches_received,
  tiles_received, frames_presented, first_present_us, barcode_frames, fps, latency_us_p50/p95, verify_ok/mismatch;
  later: input_events, escalations.
- Viewer input debug commands (M5; the Linux agent, or `windowbridge viewer` on Windows — own endpoint:
  `$XDG_RUNTIME_DIR/windowbridge-viewer-control.sock` / `\\.\pipe\windowbridge-viewer-control`). They never touch
  the local desktop: events go only into the PiP's own input mapper and out over the session.
  - `windowbridge input [--lease ID] --json EV` feeds a **PiP-pixel, winit-like** event through the same mapper and
    queue as real winit events (so it tests the letterbox mapping at the real PiP size) and prints
    `{"ok":true,"lease","pip":[w,h],"bar":[x,y,w,h],"picture":[x,y,w,h],"button":[x,y,w,h]|null,"scale_factor","src":[w,h],"client":[x,y,w,h]|null,"view_only","count","events":[…wire events…],"drag","resize":null|"West"|…,"return_click"}`.
    **Coordinates are PiP *window* pixels, title bar included** (since M5 part D: window = bar + picture); the letterbox
    of the source lives inside `picture`, so tests map source pixels with `picture`, and can click the Return button
    (`button` rect centre: `return_click:true`, which ends the lease like the real click).
    `EV`: `{"move":[px,py]}`, `{"button":"left|right|middle|x1|x2","pressed":true,"at":[px,py]}`,
    `{"wheel":[dx,dy],"unit":"line"|"pixel","at":[px,py]}`, `{"key":"KeyA","pressed":true,"text":"a","mods":["ctrl"],"repeat":false}`
    (winit `KeyCode` name, or `"hid":N`; `pressed` defaults to true), `{"ime_commit":"漢字"}`, `{"leave":true}`,
    `{"batch":[EV,…]}`. Any EV may carry `"delay_ms"` (wait before it; the batch replays on the winit thread, one reply at
    the end). `"at"` first moves the pointer there (like a real cursor). Moves obey the real ≤ 60 Hz coalescing, so a
    parked last move may be flushed after the reply. A title-bar press reports `"drag":true` but never starts a
    compositor drag.
  - `windowbridge pip-size [--lease ID] (--scale S | --size WxH)` is a viewer-only zoom: it sizes the PiP *picture* to S ×
    the source size (physical px; window = picture + bar) and never sends `ResizeRequest` (the 50/100/150 % click tests):
    Linux through the KWin bridge (`place`, keeping the right/left dock edge and vertical centre, clamped to the
    work area), Windows by `SetWindowPos` (winit). Replies `{"ok","pip":[w,h],"picture":[w,h],"bar_height","target":[w,h],"src":[w,h],"scale","resize_requests"}` once
    the picture really has that size (3 s timeout → `ok:false` with the actual size).
  - `windowbridge pip-resize [--lease ID] --size WxH` drives the *interactive resize* code path (constant zoom,
    throttled `Control::ResizeRequest`s, final request 150 ms after the last resize event): `WxH` is the new picture
    size in physical px. It replies (same fields as `pip-size`; `resize_requests` counts what was sent) once the picture has
    that size and the final request went out (5 s timeout). Whether the origin followed shows in a later `input` reply
    (`src`, `client`). View-only leases send no request.
  - `windowbridge video-pixels [--lease ID] --points "X,Y;X,Y"` (M7 W5, debug-only, viewer role) answers with the next decoded video picture: `{"ok","video":[w,h],"src":[w,h],"full_range","rgb":[[r,g,b],…]}`; `X,Y` are source (capture) pixels, mapped onto the picture by the capture size, RGB via `wb_codec::video::nv12_to_rgb` (BT.709). It waits up to 30 s for a video frame (so it needs a lease in MOTION), returns pixel values only, no titles. Used by `tools/m7_acceptance.py video-colour` (patch centres vs source, tolerance 3/255).
  - M7 W4 (several windows per peer): Windows agent flag `--max-leases N` (default 4, 1..16; `1` = M5; ignored on Linux); at the cap a teleport is refused (`peer "<name>" already shows N teleported window(s) (--max-leases N); return one first`). Origin `status.leases[i].stats` and `stats --role agent` `lease_stats` are per lease (capture size, codec state, frames, batches, tiles, payload, acks, verify, socket bytes of the lease's own connection); the scalar fields describe the newest live lease. `status.peers` has one entry per connection (`lease`, `retired`, `pooled`); also `max_leases`, `max_leases_refused`, `already_teleported`, `leases_per_peer`; `status.dials[label]` reads `connected: N leased, M idle (max K leases)`. Linux `stats --role viewer` = newest lease plus `leases_live` and `lease_stats` (one per live lease); `status.sessions[i]` gains `app_id` and `stats`, plus top-level `leases_live`.
  - M7 video flags: `windowbridge agent --no-video` (Windows: never encode; Linux: never decode or advertise), `--video-codec hevc|h264` (Windows agent, default `hevc`: preferred codec when the viewer decodes both), `--video-max-mbps N` (Windows agent, default 80, range 8..=1000). Debug env `WB_VIDEO_DECODER=software` forces the Linux software decoder.
  - M7 video stats, origin, per lease (`lease_stats[]` of `stats --json --role agent`, and `status`): `video_backend` (`nvenc-hevc`/`nvenc-h264`; empty = no video for this lease), `video_size` (`WxH`, last encoded), `view_size` (`WxH`, last `ViewSize`), `video_frames`, `video_bytes`, `video_kbps` (over the last completed second of video, kept after motion stops), `video_keyframes`, `video_skipped_backpressure`, `encode_ms_p50`, `encode_ms_p95`, `motion_episodes`, `settles`, `settle_ms_last` (last change seen → settle batch acknowledged by the viewer), `video_fallbacks`, `video_errors`, `keyframe_requests` (received), `keyframes_forced` (honoured). Viewer, per session (`stats --json --role viewer`; the Linux agent's per-lease `lease_stats` in `status`/stats): `decoder_backend` (`nvdec`/`software`), `decode_ms_p50`, `decode_ms_p95`, `video_frames_received`, `video_frames_decoded`, `video_frames_shown`, `video_decode_errors`, `keyframe_requests` (sent), `showing` (`video`/`tiles`); the Linux per-lease summary also carries `latency_us_p50`, `latency_us_p95`, `latency_samples`. Logs never contain window titles.
  - Viewer stats additions: `input_sent{move,button,wheel,leave,key,text,total}`, `input_feedback{<outcome>:n}`
    (`delivered`, `no_effect`, `escalated:<Profile>`, `rejected:<Why>`). Logs never contain key values or text.
- Viewer stats (M4 additions): `badge`, `pip_chrome{pip,bar,picture,button,scale_factor}` (window px), `disconnected_us`, `pip_closed_us`, `pip{geometry, keep_above, stole_focus,
  handed_back, placed_us}`, `placement_target`, `clock_offset_us`, `clock_rtt_us`, `acks_sent`. GPU per process on
  linux-ai: `nvidia-smi pmon -c 1` for the agent pid. Clocks: PC-Tim's wall clock was ~35 s behind real time in M4
  (linux-ai is NTP-synced) — always convert cross-machine timestamps with the session's clock offset, never compare raw.
- GPU per process (Windows): `typeperf "\GPU Engine(pid_<PID>_*engtype_3D)\Utilization Percentage"` (and `_VideoEncode`)
  — what Task Manager shows; use it for WindowBridge's own GPU cost, since the user's load moves nvidia-smi by ±2 points.
- GPU: `nvidia-smi --query-gpu=utilization.gpu,utilization.encoder,utilization.decoder --format=csv,noheader -lms 500`.
- Network (OS view): Windows `Get-NetAdapterStatistics`; Linux `/proc/net/dev`.
- CPU: `Get-Process` / `pidstat 1`.
- Screenshots: testkit helper on Windows; on Linux prefer the probe dumping the PiP texture itself
  (screenshot tools may need portal consent).

## 5. Safety rails (hard rules)
1. Never stop, restart, kill, reconfigure or upgrade: Barrier (`barriers.exe`, `barrier.exe`,
   `barrierd` on PC-Tim; the client on linux-ai), the GoXLR audio bridge, SSHFS mounts,
   KWin/plasmashell (no `kwin_wayland --replace`), display drivers or display layout.
2. No virtual display drivers, dummy outputs, Sunshine or Moonlight — the earlier attempt with them
   failed and was removed; don't reinstall.
3. Park/teleport only `wb-testpattern` windows and app instances the harness launched itself with
   throwaway profiles (e.g. `chrome --user-data-dir=%TEMP%\wb-chrome`). Never the user's own windows
   unless the user says so for that specific test.
4. Every test, pass or fail, ends with `windowbridge recover --all` in a `finally` block, then asserts
   that no journal entries remain and no fixture window is off-screen or transparent.
5. No reboots, logoffs, sleep, adapter disables or firewall changes without asking. Simulate failures
   with our own processes: `kill -STOP` / `kill -9` / `taskkill /F` of the agent, or the agent's debug
   flags `--simulate-drop`, `--simulate-hang`, `--simulate-panic`.
6. Prefer user-local installs (rustup, cargo tools). System packages: ask.
7. Never "clean up" anything the harness didn't create.

## 6. When to stop and ask the user
- sudo/admin needed (pacman, firewall rule, system-wide `.desktop` install).
- A portal consent dialog will appear on linux-ai (ScreenCast / RemoteDesktop) — ask the user to click
  Allow; restore tokens make it one-time.
- Physical drag tests (S3, M6, M8). Scripted `SendInput` drags on the Barrier server would be
  captured or forwarded by Barrier, so these need a human. Give a short checklist, record the result
  and a cursor trace (agent `--record-drag-traces`), and turn traces into replay unit tests.
- The M1 checkpoint (`00 §3`).
- Anything touching the user's real apps, data or settings.

## 7. Evidence layout
```text
docs/evidence/Mx/<test-name>/
  result.json        {test, milestone, commit, machines, started, finished, pass,
                      assertions: [{name, expected, actual, pass}]}
  stats-before.json  stats-after.json  nvidia-smi.csv  net.csv  screenshot-*.png  notes.md
```
Checklist items link to their evidence folder. Failing runs are committed too (`pass: false`) —
never delete inconvenient results.

Regression re-runs of an earlier milestone's harness never write into that milestone's evidence: `tools/m2_acceptance.py`,
`tools/m3_acceptance.py`, `tools/m4_local_check.py` (and `m5_acceptance.py`) take `--evidence-dir DIR`; M5 puts them in
`docs/evidence/M5/regression/<m2|m3|m4-local>/` (`m2_acceptance` needs a directory below the repo root).

M7 W4: `tools/m7_acceptance.py --cases multi-window,regress-m4,regress-m5` (remote dir `~/scratch/wb-m7-multi`, unit `wb-m7-multi-agent`; evidence `docs/evidence/M7/multi-window/`, regressions into `docs/evidence/M7/regression/`). Case `multi-window`: 3 fixtures at the same position teleported at once -> 3 PiPs at distinct (cascaded) positions, all animating; returned individually (Return button, `windowbridge return --lease`, linux return shortcut via the D-Bus `Report` simulation); `--max-leases 2` refuses the 3rd; 3 teleported then the origin agent killed -> the guardian restores all 3. Evidence JSON is scrubbed of titles/captions.
