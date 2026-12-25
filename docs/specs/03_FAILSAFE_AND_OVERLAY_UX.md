# 03 — Fail-Safe Recovery, Provenance HUD & Drop-Strip UX

## 1. Invariant
For every parked window a durable journal entry exists **before** the first mutation and is deleted
only **after** a verified restore. Every exit path ends in restore. Restore is idempotent.

## 2. Lease journal
- Location: Windows `%LOCALAPPDATA%\WindowBridge\leases\`; Linux `$XDG_STATE_HOME/windowbridge/leases/`.
- One JSON file per lease (`<lease_id>.json`), written atomically: temp file → flush/fsync →
  rename (`MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` on Windows). One file per lease avoids rewriting a shared file concurrently.
  Unreadable files are moved aside to `*.corrupt` (never silently deleted). Dev/test override: `WB_STATE_DIR`
  (the journal is `<WB_STATE_DIR>/leases`).
- Exactly one agent and one guardian per journal directory (named mutex keyed by the state directory); a second
  instance exits before its sweep — otherwise its sweep would restore the live agent's parked windows.
- Restores run on a worker thread per entry with a ~2 s timeout: `SetWindowPos` on a hung target app blocks, and
  one hung app must not delay the others or the guardian.

Windows entry:
```json
{ "schema": 1, "lease_id": "9f3c2a71d0e4b815", "created": "2026-11-06T10:15:02Z",
  "peer_device_id": "…", "peer_name": "linux-ai",
  "hwnd": 132948, "pid": 8812, "process_start_filetime": 133950000000000000,
  "exe": "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
  "class": "Chrome_WidgetWin_1", "title_at_park": "…",
  "placement": { "show_cmd": 1, "normal_rect": [100, 80, 1380, 800] },
  "rect": [100, 80, 1280, 720], "ex_style": 872415,
  "layered": { "alpha": 255, "color_key": null, "flags": 2 },
  "park": "AlphaGhost", "taskbar_tab_deleted": true }
```
(`ex_style` and `layered` are the pre-park values; `layered` holds `{alpha, color_key, flags}` if the window was already layered — as in the example, where `ex_style` includes `WS_EX_LAYERED` — and is `null` otherwise. `AlphaGhost` is the default park strategy, `01 §4`.)

Linux entry: `kwin_uuid, pid, resource_class, caption, frame_geometry, opacity, keep_above,
keep_below, skip_taskbar, skip_switcher, skip_pager, minimized, park`.

**Identity check before any restore** (HWNDs and PIDs are reused): `IsWindow(hwnd)` ∧ owning PID ==
`pid` ∧ that process's start time == `process_start_filetime` ∧ class == `class`. Any mismatch → the
original window is gone: delete the entry, log it, never touch the other window.
Linux: KWin UUID lookup ∧ pid match.

## 3. Restore semantics
| Trigger | Restore to |
|---|---|
| User: HUD `[↩ Return]`, PiP dragged to the return edge, hotkey (works on both machines: Barrier sends keys to whichever screen has the pointer, so PC-Tim and linux-ai each register it; the arrow is the direction the window travels, so `<mods>+←` and `<mods>+→` both work wherever the pointer is: on linux-ai the arrow toward the origin returns the PiP, the arrow away from it sends `TeleportRequest` and the origin teleports its foreground window, `05 §3`) | original placement (incl. maximised) if it overlaps a current monitor's work area by ≥ 50 %, else centre |
| Failure: heartbeat timeout, connection loss, PiP closed unexpectedly, agent crash/hang, startup sweep, sleep/logoff/shutdown, display change that strands the window | **centre of the primary monitor's work area** (the user's requirement) |

Centre (physical px):
```text
wa  = work area of the primary monitor   (Windows: MONITORINFO.rcWork of MonitorFromPoint(0,0,PRIMARY);
                                           KDE: workspace.clientArea(MaximizeArea, primary output, desktop))
w'  = min(w, 0.9·wa.w);  h' = min(h, 0.9·wa.h)     # windows larger than the screen get shrunk to be reachable
x   = wa.left + (wa.w − w') / 2;  y = wa.top + (wa.h − h') / 2
```
Windows restore sequence: restore `ex_style` and layered attributes exactly as journaled →
`ITaskbarList::AddTab` if deleted → `SetWindowPlacement` / `SetWindowPos(HWND_TOP, x, y, w', h',
SWP_SHOWWINDOW | SWP_FRAMECHANGED)` → verify `GetWindowRect` within ±2 px and `IsWindowVisible` →
try `SetForegroundWindow`; if the foreground lock refuses, `FlashWindowEx` (don't fight it) → delete
the journal entry → toast "Recovered N windows from <peer> (<reason>)".
Linux: one generated KWin script restores geometry, opacity and flags, then activates the window.

The drafts' test expected `(1920 − W/2, 1080 − H/2)`, which ignores the taskbar. Tests assert the
work-area centre ±2 px.

## 4. Every trigger
| Event | Detected by | Action |
|---|---|---|
| 3 missed heartbeats (1.5 s) | session state machine | recover all leases of that peer |
| QUIC connection closed / idle timeout (1.5 s) | `wb-net` (QUIC idle timeout, 1.5 s after the last received packet; measured detection 1.50-1.55 s with 250 ms keep-alives, ADR 0008). QUIC restarts its idle timer on our own later sends, so with no frames flowing (a parked, static window) detection drifts to ~1.7 s; the agent therefore also ends the session when no control message arrived for 1.5 s (a deadline, not polling) — M3: 1.42–1.44 s | same |
| Peer sends `LeaseEnd { reason }` | protocol | restore per reason |
| Agent panic | `std::panic::set_hook` → recover → `TerminateProcess(self, 101)` (no unwinding, no WER dialog; the guardian sees an abnormal exit) | — |
| Parked window activated by the user or OS (Alt-Tab — an AlphaGhost window **is listed in Alt-Tab**, M3 manual check; Task View; the OS activating the next window) | `EVENT_SYSTEM_FOREGROUND` hook on parked HWNDs (M4) | treat as user return (original placement) — an invisible window must never hold keyboard focus; Alt-Tab becomes a natural "bring it back" path. Events at or before the park finished, and events for a window no longer foreground when handled, are ignored. AlphaGhost parks at `HWND_BOTTOM` so the OS's focus hand-off (after the user closes/minimises a window) rarely picks the parked window; after a hotkey teleport the agent hands focus to the next normal window. The return hotkey (the arrow toward the origin) works on both machines: Barrier sends keys to whichever screen has the pointer, so the Linux agent registers it too (KWin script) |
| Ctrl+C / console close | `SetConsoleCtrlHandler` | recover |
| Logoff / shutdown | hidden top-level window: `WM_QUERYENDSESSION` / `WM_ENDSESSION` (GUI processes don't reliably get console logoff events) | recover synchronously before returning |
| Sleep | `WM_POWERBROADCAST` / `PBT_APMSUSPEND` | recover all (the link won't survive sleep) |
| Display / DPI change | `WM_DISPLAYCHANGE`, `WM_DPICHANGED` | re-validate parked positions; re-park or recover |
| Agent killed (`taskkill /F`, OOM) | guardian: process handle signalled without clean-exit flag | guardian recovers, restarts agent (backoff 1 s, 5 s, 30 s); after 3 restarts within 60 s the next failure is recovered, logged as an error (tray notification later) and the guardian exits non-zero |
| Agent hung | guardian: watchdog tick in shared memory (every 250 ms) stale for 3 s | kill agent → recover → restart |
| Guardian + agent killed, power loss | startup sweep — the first thing both `guardian` and `agent` do | recover or discard (identity check) |
| Linux SIGTERM / SIGINT / SIGHUP | `signal-hook` | recover |
| Linux SIGKILL / crash | systemd user unit: `ExecStopPost=windowbridge recover --all`, `Restart=on-failure` | recover |
| Linux sleep | logind `PrepareForSleep(true)` | recover all |

Windows timers tick at ~15.6 ms; a 500 ms heartbeat may arrive every 500-510 ms. Count missed heartbeats against elapsed `Instant` time, not ticks.

`taskkill /F` is `TerminateProcess`: no handler or panic hook in the victim runs. Only an
out-of-process guardian (or the next start) can recover — the drafts relied on in-process hooks alone.

Viewer side on disconnect: freeze the PiP, grey it out, badge `DISCONNECTED`, close 1.9 s after detection
(detection is 1.5 s after the last packet, which can arrive just before the origin dies; 2.0 s sat exactly on the
3.5 s bound of `04 M4` — measured 3485 ms once; with 1.9 s: 3059 ms). The origin has already recovered the window.
v1 has no auto-resume; the user re-teleports.

## 5. PiP title bar (provenance HUD)
M5 part D: the PiP window is **title bar + picture**. The bar is a slim strip (28 logical px x the output
scale factor) *above* the picture, dark and semi-opaque, always shown, drawn with egui. It never covers a
source pixel. It replaces the earlier floating pill and the hover row.
`[ chrome.exe · from PC-Tim  [VIEW-ONLY (elevated)]      [ ↩ Return to PC-Tim ]      LIVE 60 fps · 1.2 MB/s ]`
- Left: provenance `<process> · from <origin>` (truncated with an ellipsis), then the `VIEW-ONLY (reason)`
  badge for view-only leases. Centre: the `↩ Return to <origin>` button (hover and pressed looks; a click ends the
  lease with `LeaseEnd { UserReturn }`, exactly as the old HUD Return did). Right (only if there is room): the
  live state (`FROZEN`, `LIVE 60 fps · 1.2 MB/s`, `MOTION HEVC · 18 Mb/s`, `DISCONNECTED`).
- The rest of the bar is the drag handle: a left press calls `Window::drag_window()`. The source title band
  (`Region::DragHandle`, above the client rect from `WindowGeometry`) stays a drag handle too, and a view-only
  lease keeps drag-from-anywhere in the picture. The bar works for apps that draw their own title bar inside the
  client rect (Chrome).
- **Resize zones** run around the whole PiP, bar included: 6 px edges and 16 px corners (logical px x scale
  factor). They take precedence over everything else (bar, button, picture): a press calls
  `Window::drag_resize_window(direction)` and the cursor shows the matching resize icon. Resize semantics: `01 §7`.
- Redraws only on new frames, hover/press changes, resizes and HUD text changes (<= 2 Hz): an idle PiP costs nothing.
- Closing the PiP window (Alt-F4) still ends the lease (`UserReturn` semantics as before).
- Data from `WindowSpawn` (`05 §3`): origin device name (user-editable; default is the DNS hostname
  with case preserved — `GetComputerNameExW(ComputerNameDnsHostname)` gives "PC-Tim", not
  "PC-TIM"), origin OS, process name, title; plus live stats.
- Colour: per-device accent, defaults Windows `#00F0FF`, Linux `#00FF9D`; always paired with an OS
  glyph and the device name (never colour alone); text contrast ≥ 4.5:1.
- The bar is always shown. The perf OSD (fps, bandwidth, latency) is a separate toggle.
- **Origin-side remote-control indicator** (required by `02 §7`): while the agent injects input into a
  Linux-origin window, show a small click-through pill on the origin screen ("Controlled from PC-Tim",
  layer-shell overlay, empty input region) and stop injecting on the first real local pointer or key
  event. Windows-origin injection is message-based and never moves the cursor, so it needs no indicator.
- PiP window title = "<title> — from PC-Tim", so it is identifiable in the viewer's taskbar/alt-tab.

## 6. Drop strip
- At rest nothing exists: no window on Windows, no mapped layer surface on Linux — nothing to click
  through, nothing to interfere with the KVM.
- On drag start: a 25 px neon strip fades in (120 ms) on each edge mapped to a peer, labelled
  "→ linux-ai". ARMED state brightens and shows a marker at the target Y.
- On teleport: optional ≤ 150 ms shrink-into-strip animation on the origin; PiP fades in on the viewer.
- Settings: zone width, dwell time, colour, animations on/off, edge↔peer mapping.
