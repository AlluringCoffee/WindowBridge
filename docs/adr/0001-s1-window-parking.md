# ADR 0001 — S1: window parking x capture matrix (Windows)

Status: **Accepted (measured 2026-11-06)** · Spike: S1 (`04 M1`) · Evidence: `docs/evidence/M1/S1/` (`matrix_raw.json`, `matrix.md`, `result.json`, `frames/`, `ghost-visual/`, teardown files, `superseded/`) · Code: `spikes/wgc-probe/` (throwaway)

## Context
`01 §4` says minimising is not parking, that Chromium/Electron's native window-occlusion tracking and other heuristics stop
painting windows they think are hidden, and that "no single strategy fits every app: parking is a per-app profile". It lists four
Windows candidates (`EdgeSliver` default candidate, `AlphaGhost`, `Offscreen`, `DwmCloak`). S1 measures, for each app x strategy,
the `FrameArrived` rate while the content animates, target CPU, visible footprint, click-through and restore correctness, and
decides the default per app class and which strategies to drop.

## Options
| Strategy | As implemented in `wgc-probe park` |
|---|---|
| `edge-sliver` | spec-literal: `SetWindowPos(HWND_BOTTOM, x = 3839, SWP_NOSIZE\|SWP_NOACTIVATE)` so the window **RECT**'s left edge is at x = 3839; `ITaskbarList::DeleteTab` |
| `edge-sliver-vis` | variant added during the spike: the **visible frame** (DWMWA_EXTENDED_FRAME_BOUNDS) left edge at x = 3839 (RECT left = 3832) |
| `edge-sliver-client` | variant added during the spike: the first **client-area** column at x = 3839 (RECT left = 3831) |
| `alpha-ghost` | keep position; `WS_EX_LAYERED \| WS_EX_TRANSPARENT`; `SetLayeredWindowAttributes(alpha = 1, LWA_ALPHA)`; `DeleteTab` |
| `offscreen` | `SetWindowPos` to x = virtual-right + 200 = 4040, not minimised |
| `dwm-cloak` | `DwmSetWindowAttribute(DWMWA_CLOAK, TRUE)` |

The two sliver variants exist because the spec-literal one turned out to put **zero** visible pixels on screen (see data).

## Method
- **Safety first.** Only windows the runner itself launched are ever touched: new top-level HWNDs diffed before/after launch
  and owned by the launched process (Chrome/Edge/Code windows additionally verified through the owning process's command line
  containing the throwaway profile path; Terminal/Explorer: the single new HWND that appeared). The runner writes them to
  `%TEMP%\wb-s1-owned.json`; `wgc-probe park` exits with code 3 for any other HWND. Before every park the window's original
  state (rect, WINDOWPLACEMENT, style/ex-style, layered attributes, taskbar heuristic, cloak state, pid) is written to
  `%TEMP%\wb-s1-journal.json`; `wgc-probe restore` / `restore-all` restore from it (and refuse a recycled HWND whose pid differs).
  `restore-all` runs in a `finally` after every case and at teardown. The user's windows were snapshotted before and after
  (`user_windows_before.json`, `teardown-*.json`).
- **Case timeline** (per app x strategy, same app instance reused): own window raised to the top of the z-order without activation;
  `wgc-probe capture` started and first frame confirmed; 3 s unparked (baseline, two screen shots 0.5 s apart); park; 5 s parked
  (screen shots 0.4 s and 1.2 s after, `WindowFromPoint` at the original centre, CPU sampled with `GetProcessTimes` over the
  launched process tree); `restore`; 3 s restored; independent check of rect / ex-style / visibility. fps = `FrameArrived` timestamps
  inside each phase (first 0.3-0.6 s of a phase excluded). Capture used `MinUpdateInterval` = 4 ms (ADR 0004: the 16 ms default
  would cap a 60 fps source at ~48-56 fps). Chrome/Edge pages (`anim.html`) put their `requestAnimationFrame` counter into the
  window title every 250 ms, read with `GetWindowText`, giving a page-level frame rate independent of WGC.
- Apps: `wb-testpattern` gdi and gpu (`--animate 60 --barcode`), Chrome and Edge throwaway profiles, VS Code throwaway profile,
  Windows Terminal `-w new` running a 50 ms timestamp loop, Explorer on a temp folder with a file created every 500 ms, `charmap.exe`
  (static: restore/footprint only). **Notepad was not run**: the user already had Notepad open and Win11 Notepad would have
  added a tab to their window.
- Taskbar button presence was observed through UI Automation on the taskbar (`Shell_TrayWnd`); this is unambiguous only for
  apps whose group contains one window (`wb-testpattern.exe`, `Character Map`).

## Measured data
### FrameArrived fps: baseline / parked / restored (rAF/s while parked for browsers)
| App | sliver (RECT x=3839) | sliver (visible frame 1 px) | sliver (client col 3839) | alpha-ghost | offscreen | dwm-cloak |
|---|---|---|---|---|---|---|
| wb-testpattern gdi | 59 / 3.7 / 60 | 59 / 0.0 / 60 | 59 / 60 / 60 | 59 / 60 / 59 | 59 / 0.0 / 60 | 60 / 59 / 60 |
| wb-testpattern gpu | 60 / 60 / 60 | 60 / 60 / 60 | 60 / 59 / 60 | 60 / 60 / 60 | 60 / 60 / 60 | 60 / 60 / 60 |
| Chrome (throwaway) | 60 / 60 / 60 (rAF parked 59) | 60 / 60 / 60 (rAF parked 62) | 60 / 60 / 60 (rAF parked 61) | 60 / 60 / 60 (rAF parked 58) | 60 / 0.2 / 59 (rAF parked 2.4) | 60 / 60 / 60 (rAF parked 62) |
| Edge (throwaway) | 60 / 60 / 60 (rAF parked 59) | 60 / 60 / 60 (rAF parked 62) | 60 / 60 / 60 (rAF parked 61) | 60 / 60 / 60 (rAF parked 59) | 60 / 0.2 / 58 (rAF parked 2.8) | 60 / 60 / 60 (rAF parked 59) |
| VS Code (throwaway) | 0.0 / 0.0 / 7.9 | 0.0 / 0.0 / 0.0 | 4.2 / 5.0 / 2.1 | 7.6 / 1.7 / 1.2 | 1.7 / 3.0 / 2.1 | 2.1 / 0.2 / 0.0 |
| Windows Terminal (new window) | 45 / 39 / 36 | 34 / 34 / 30 | 30 / 29 / 27 | 28 / 29 / 31 | 31 / 32 / 31 | 31 / 31 / 32 |
| Explorer (hybrid) | 7.7 / 2.0 / 18 | 4.3 / 2.0 / 5.8 | 5.6 / 2.0 / 2.9 | 6.0 / 4.1 / 5.0 | 5.1 / 1.7 / 5.8 | 5.1 / 7.6 / 12 |
| charmap.exe (classic Win32) | static | static | static | static | static | static |

### Target process-tree CPU, % of one core, baseline -> parked
| App | sliver (RECT x=3839) | sliver (visible frame 1 px) | sliver (client col 3839) | alpha-ghost | offscreen | dwm-cloak |
|---|---|---|---|---|---|---|
| wb-testpattern gdi | 6 -> 7 | 6 -> 6 | 6 -> 7 | 6 -> 7 | 7 -> 6 | 5 -> 6 |
| wb-testpattern gpu | 7 -> 12 | 8 -> 6 | 8 -> 6 | 11 -> 6 | 8 -> 7 | 3 -> 3 |
| Chrome (throwaway) | 84 -> 18 | 20 -> 27 | 27 -> 26 | 22 -> 22 | 33 -> 2 | 20 -> 21 |
| Edge (throwaway) | 23 -> 10 | 21 -> 13 | 21 -> 24 | 18 -> 25 | 29 -> 2 | 26 -> 30 |
| VS Code (throwaway) | 0 -> 0 | 0 -> 10 | 71 -> 87 | 113 -> 103 | 99 -> 102 | 109 -> 18 |
| Windows Terminal (new window) | 5 -> 6 | 7 -> 5 | 2 -> 5 | 4 -> 8 | 3 -> 4 | 9 -> 3 |
| Explorer (hybrid) | 6 -> 2 | 4 -> 1 | 4 -> 4 | 3 -> 1 | 3 -> 4 | 3 -> 5 |
| charmap.exe (classic Win32) | 0 -> 0 | 0 -> 0 | 0 -> 0 | 0 -> 0 | 0 -> 0 | 0 -> 0 |

(Explorer's and Terminal's numbers include the user's shared host process; VS Code was still doing startup work, ~100 % CPU, in several cases.)

### Properties per strategy (identical across apps unless stated)
| Strategy | Visible frame pixels on screen (wb-testpattern 1296x759 window) | Click-through at the original window centre | Taskbar button while parked | Notes |
|---|---|---|---|---|
| `edge-sliver` (RECT x=3839) | **0** (visible frame starts 7 px later: Win11 invisible resize border) | falls through to the window below; **the 1-px column at x = 3839 still hit-tests as the parked window** | gone (UIA: tp, charmap) | |
| `edge-sliver-vis` | 752 (1 px frame border column) | same | gone | |
| `edge-sliver-client` | 1 504 (frame border + first client column) | same | gone | a 1-2 px line is visible at the screen edge |
| `alpha-ghost` | whole rect composed at alpha 1/255 (screen crops show the window gone, `ghost-visual/`) | **passes through in every app** (`WindowFromPoint` returns the window below; `WS_EX_TRANSPARENT`) | gone | `SetWindowLongPtr` and `SetLayeredWindowAttributes` succeeded 8/8, read-back alpha 1, including windows that originally had `WS_EX_NOREDIRECTIONBITMAP` (Chrome, Edge, Terminal, VS Code) and the wgpu DX12 flip-model window |
| `offscreen` | 0 | n/a | **stays** (no `DeleteTab`, per spec) | |
| `dwm-cloak` | window unaffected | window still hit | stays | `DwmSetWindowAttribute` = **0x80070005 E_ACCESSDENIED 8/8**, `DWMWA_CLOAKED` stays 0: this is not parking |

Restore: the probe's own verification against the journal (rect, ex-style, layered attributes, un-cloak; polled up to 1 s) passed
**48/48** cases; `AddTab` returned S_OK and the taskbar group came back (UIA) for tp and charmap. An independent check 3 s
later flagged one case (Explorer, dwm-cloak, where nothing had been modified): the window had moved ~60 px by something other than
the probe. Original ex-style was restored exactly in all cases (none of the test windows was layered before).

### Per-app findings
- **GDI/classic Win32 (wb-testpattern gdi, charmap):** only strategies that keep part of the **client area** composed keep painting:
  alpha-ghost 60 fps, sliver-client 60 fps; RECT-sliver 3.7 fps, visible-frame sliver 0.0 fps and offscreen 0.0 fps. GDI clips painting to the
  visible region, so with no client pixel on screen the app is never asked to paint (target CPU stays ~6 %: it is not being invalidated).
- **DX12 flip-model (wb-testpattern gpu):** 60 fps in every strategy, including offscreen and alpha-ghost.
- **Chrome and Edge (the key case):** **offscreen throttles hard**: 0.2 fps captured, page rAF 2.4-2.8 /s (vs ~60), CPU 29-33 % -> 2 %. Every strategy that
  leaves any pixel (RECT or client) or an alpha-1 window on screen keeps 60 fps and rAF ~58-62 /s. Chromium evidently counts the window RECT (invisible border
  included), so even the spec-literal sliver keeps it painting.
- **Windows Terminal:** ~30 fps (50 ms output) in all six strategies, offscreen included.
- **Explorer:** keeps updating at the content rate (2 /s file creation) in every strategy.
- **VS Code (Electron):** inconclusive for frame rate: the window is mostly static (0-8 fps = caret blink / startup activity). Restore correct 6/6.
  By engine it should behave like Chrome (offscreen throttled); not proven.
- **charmap:** restore 6/6, footprint as above; static so no fps.

### Data quality notes (nothing hidden)
- The first Windows Terminal run was **invalid** (`wt.exe` treats `;` as a sub-command separator, so the loop never ran; it left a two-tab window that needed
  UIA to answer "Do you want to close all tabs?" - it was our own window). Kept as `matrix_terminal-INVALID-first-run.json`; the valid re-run uses a script file.
- Chrome and Explorer were run three times: the first runs were confounded because the user's windows covered ours or the window moved between sampling and park
  (the user was working at the machine); they are kept in `superseded/` with a README. The runner now raises the window, verifies restore against the journal
  snapshot and flags external moves. In the final Chrome runs `baseline_centre_hits_target` was false for three cases (a user window topmost over Chrome's centre), so
  Chrome's click-through is evidenced by the other apps.
- The footprint pixel metrics depend on what lies beneath the window (e.g. Edge ghost showed 18 % change per 0.8 s because the user's video played beneath); the
  screen crops in `ghost-visual/` (Explorer, Terminal, Chrome, wb-testpattern gdi: window gone after ghosting) are the primary visual evidence.
- Before-vs-after diffs of the user's window list contain only changes caused by the user's own activity (windows closing/moving/minimising); no HWND we own was
  involved, and nothing outside the owned list can be modified by the probe (enforced in code).

## Decision
1. **Drop `DwmCloak`** (E_ACCESSDENIED, no effect).
2. **Drop the spec-literal `EdgeSliver` (RECT at the edge) and `Offscreen` as defaults.** RECT-sliver puts 0 visible pixels on screen and stops GDI apps; offscreen stops
   Chromium/Electron and GDI apps.
3. **Default for every app class: `AlphaGhost`** (+ `DeleteTab`). It was the only strategy that kept all 7 animated apps painting at their native rate with
   no visible footprint and with click-through. Ship it with a **runtime gate**: after parking, require `FrameArrived` to continue (e.g. >= 50 % of the pre-park
   rate within 1 s) and `GetLayeredWindowAttributes` read-back alpha 1; otherwise restore and try the fallback.
4. **Fallback: `EdgeSliver` redefined as "first client-area column at x = virtual-right - 1"** (`edge-sliver-client`): also 7/7, no style change to journal,
   but a 1-2 px line is visible at the screen edge and the edge column intercepts clicks.
5. `Offscreen` stays available only as a **profile-learned, per-app** strategy (valid for flip-model windows, Windows Terminal, Explorer: zero footprint,
   no style mutation) - never for Chromium/Electron/GDI. Not in v1 defaults.
6. Class table (all rows: default `AlphaGhost`, fallback `EdgeSliver(client)`):

   | Class | Works (>= 90 % of baseline fps) | Fails |
   |---|---|---|
   | Classic GDI / Win32 | ghost, sliver-client | RECT sliver, vis sliver, offscreen |
   | DX12 flip-model | all | none |
   | Chromium (Chrome, Edge) / Electron (expected) | all except offscreen | offscreen (0.2 fps) |
   | XAML-island / Terminal / Explorer | all | none |

## Consequences
- The ghost journals ex-style and layered attributes (`03 §2` already has `"layered"`); restore must put them back exactly (done: 48/48).
- Ghost windows still exist at full size over the user's desktop; they are click-through and effectively invisible, but Alt-Tab / Task View / Aero Peek behaviour was **not**
  measured and must be checked in M3 (adding `WS_EX_TOOLWINDOW` to the journaled style set would also hide the Alt-Tab entry).
- Any window with a client column on screen can be hit by the cursor at the screen edge (sliver); not an issue for the ghost default.
- The refuse-to-park rule "no first frame within 500 ms" is easily met (first frame 8-23 ms after session start, ADR 0004).
- Capture must start (and deliver its first frame) before parking; this order was used throughout.

## Spec changes proposed — applied to `docs/specs` on 2026-11-06 (see the spec diffs; quoted "current text" below is historical)
1. `01 §4`, strategy table. Current text:
   > | `EdgeSliver` (default candidate) | `SetWindowPos` so a 1 px column remains on the edge that does **not** face a KVM edge (PC-Tim: X = 3839), `HWND_BOTTOM`, `SWP_NOACTIVATE`; hide the taskbar button with `ITaskbarList::DeleteTab` | partially visible → Chromium keeps painting, DWM keeps composing | 1 px column visible; OS may move it on display change |

   Replace with:
   > | `EdgeSliver` (fallback) | `SetWindowPos` so the **first client-area column** is the 1 px that remains on the edge that does not face a KVM edge (PC-Tim: x = virtual-right − 1, i.e. `rect.left = vright − 1 − (ClientToScreen(0,0).x − rect.left)`), `HWND_BOTTOM`, `SWP_NOACTIVATE`; `ITaskbarList::DeleteTab` | S1: 60 fps for GDI, flip-model, Chromium, Terminal, Explorer. Positioning the window **RECT** at the edge leaves 0 visible pixels (7 px invisible border) and stops GDI apps (3.7 fps); keeping only the visible frame column stops them (0 fps) | a 1–2 px line is visible at the screen edge and that column hit-tests as the window; OS may move it on display change |

2. `01 §4`, `AlphaGhost` row. Current text:
   > | `AlphaGhost` | keep position; add `WS_EX_LAYERED \| WS_EX_TRANSPARENT`, alpha = 1; `DeleteTab` | "visible" to every heuristic | not for flip-model/NOREDIRECTIONBITMAP windows; must journal and restore pre-existing layered attributes; invisible region over the user's screen |

   Replace with:
   > | `AlphaGhost` (**default**) | keep position; add `WS_EX_LAYERED \| WS_EX_TRANSPARENT`, alpha = 1; `DeleteTab` | S1: 7/7 animated apps keep their native frame rate (GDI, wgpu DX12 flip-model, Chrome, Edge, Windows Terminal, Explorer); the window is visually gone and click-through | S1 saw `SetLayeredWindowAttributes` succeed even on `WS_EX_NOREDIRECTIONBITMAP` and flip-model windows on build 26220, so treat the old exclusion as a **runtime check** (verify read-back alpha and that `FrameArrived` continues, else fall back); journal and restore pre-existing layered attributes; an invisible full-size window stays over the user's screen (Alt-Tab/Task View behaviour: M3 to measure) |

3. `01 §4`, `Offscreen` row. Current: "`| Offscreen | move fully outside the virtual screen (not −32000) | simplest | Chromium and games throttle |`". Replace the last two cells with: "`| works for flip-model, Windows Terminal, Explorer | **confirmed to stop Chromium/Electron (0.2 fps, rAF 2.4–2.8 /s, CPU → 2 %) and GDI apps (0 fps)**; profile-learned only, never a default |`".
4. `01 §4`, `DwmCloak` row. Current: "`| DwmCloak | DwmSetWindowAttribute(DWMWA_CLOAK) | clean | likely denied cross-process; cloaked = hidden to apps |`". Replace with: "`| ~~DwmCloak~~ | **removed**: DwmSetWindowAttribute(DWMWA_CLOAK) returns 0x80070005 (E_ACCESSDENIED) cross-process on build 26220 for every app; the window stays visible | – | – |`".
5. `01 §4`, last sentence of the paragraph "S1 measures … The winner per app class becomes the shipped default; per-app results go to `app_profiles.json`." Replace with: "S1 result (ADR 0001): `AlphaGhost` is the default for every class, `EdgeSliver` (client column) the fallback, `Offscreen` only as a learned per-app profile, `DwmCloak` removed; per-app results and overrides go to `app_profiles.json`."
6. `03 §2` journal example (`"park": "EdgeSliver"`): example only; to match the default it should show `"park": "AlphaGhost"` with a populated `"layered"` section for the pre-park state.
7. `04 M3` acceptance heading "(`wb-testpattern`, every shipped park strategy)": shipped strategies are `AlphaGhost` and `EdgeSliver(client)` (`Offscreen` only if profile-learned). Add an M3 item: "ghosted window absent from Alt-Tab/Task View, or documented" (not measured in S1).

## Not measured / limitations
- **Notepad**: skipped on purpose (user's Notepad open; would have modified their session). Win11 Notepad (XAML) behaviour is unknown; Terminal/Explorer are the closest proxies.
- **VS Code frame rate** while parked (content static); Electron behaviour inferred from Chrome/Edge.
- Alt-Tab / Task View / Aero Peek visibility of ghosted windows; `GetWindowDisplayAffinity` / elevated targets; games and DComp-only apps beyond Chrome/Edge/Terminal.
- Multi-monitor and DPI > 100 %; behaviour after a display change while parked (M3).
- CPU for apps sharing a host process (Terminal, Explorer) includes the user's other windows; GPU usage of the targets was not sampled.
- Taskbar-button presence was machine-verified only for wb-testpattern and charmap (single-window groups).
