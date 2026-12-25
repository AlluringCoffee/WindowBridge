# 02 — Input Routing & Auto-Detection (`InputRouter`)

## 1. Constraints that shape everything
- **PC-Tim runs the Barrier server.** While the user works on linux-ai, Barrier holds PC-Tim's
  cursor (typically warped to screen centre, hidden) and its low-level hooks capture and forward
  local input. Moving PC-Tim's cursor or injecting real input there may be observed or forwarded by
  Barrier → the default is **message-based injection that never touches the global cursor**.
- **linux-ai is the KVM client — Deskflow, using libei for Wayland input.** While the user is on
  PC-Tim its cursor is idle, and Deskflow re-positions it on re-entry. S6 (ADR 0006) measured global
  injection there (`org_kde_kwin_fake_input`, `§7`); the effect of the user moving back mid-injection
  is still open (M8).
- **UIPI:** an unelevated agent cannot post input to elevated windows → those are `ViewOnly`.
  The agent never self-elevates.

## 2. Event model
The viewer's PiP captures pointer and keyboard, maps pointer positions to **source capture pixels**
(`§4`), and sends `Input` messages (`05 §3`). Keyboard carries physical and logical information
separately so layouts and OS conventions can differ:
- `Key { hid_usage, pressed, mods, repeat }` — non-text keys and shortcuts. Viewer derives the HID
  usage from winit's physical `KeyCode`; origin converts HID → scan code (Windows) / evdev (Linux).
- `Text { utf8 }` — committed text (IME output, dead keys, layout-specific characters).

Windows origin keyboard rules:
- Non-text keys → `WM_KEYDOWN`/`WM_KEYUP` (`WM_SYSKEY*` with Alt) with a correct `lParam`
  (scan code, extended bit, repeat count, previous-state and transition bits).
- Text → `WM_CHAR` per UTF-16 unit (surrogate pairs in order). The printable key's `WM_KEYDOWN` is
  **not** posted: the target's `TranslateMessage` would generate a second, wrongly-cased `WM_CHAR`
  (S2, ADR 0002: `Hhélllloo`). Verified for GDI, Edit, RichEdit, Chromium and Windows Terminal (InputSite
  child), including `Héllo ✓ 漢字 😀`. winit-based apps (including the WindowBridge viewer itself) ignore
  `WM_CHAR` without a preceding key event: text into them is unsupported (`VK_PACKET`, `WM_UNICHAR` and
  `WM_IME_CHAR` posts also fail; a `VK_PACKET` post killed the console child in Windows Terminal — never post it).
- Modifiers: apps read them with `GetKeyState`, which posted messages don't change, so Ctrl+A
  arrives as "a" (S2: confirmed in every tested app; posting `WM_KEYDOWN VK_CONTROL` does not help). Default:
  on a sacrificial worker thread `AttachThreadInput(worker, target_thread)`, `GetKeyboardState`, set the
  modifier bits (generic and L/R variants), `SetKeyboardState`, post the key messages, hold ≥ 40 ms,
  restore the saved state, detach (50 ms ready-timeout, because AttachThreadInput to a hung thread can
  hang the caller; ~0.4 ms attach, ~60 ms total). **Never when the target thread owns the foreground
  window** (shared input queue → it would change the user's real key state). S2: worked in GDI, winit,
  Edit, RichEdit, Explorer, Chromium and Windows Terminal; no Ctrl/Shift/Alt/Win change in
  `GetAsyncKeyState` over 992 injections, and a second process saw clean modifiers 262/262 times. It
  does not emulate mouse-button state (ListView/RichEdit still ignore posted drags, `§3`).

## 3. Windows fingerprinting → initial profile
`classify(hwnd)` runs at teleport time (< 1 ms): `GetClassNameW`, `GWL_STYLE`/`GWL_EXSTYLE`,
`EnumChildWindows` (visible children + their classes), `QueryFullProcessImageNameW`,
`GetWindowDpiAwarenessContext`, token elevation of the target (access denied ⇒ treat as elevated).

| Profile | Signature | Route |
|---|---|---|
| `SingleCanvas` | class `Chrome_WidgetWin_1` (Chromium/Electron), `SDL_app`, `UnrealWindow`, `Godot_Engine`, `UnityWndClass`, or ≤ 1 visible child | post to the render child if present (`Chrome_RenderWidgetHostHWND`, `Intermediate D3D Window`), else to the top-level; client coordinates |
| `NestedWin32` | ≥ 2 visible classic child controls (`Button`, `Edit`, `SysListView32`, `SysTreeView32`, `ComboBox`, `DirectUIHWND`, …) | for each pointer event descend with `RealChildWindowFromPoint` (repeat until it returns the same window) to the leaf — **not** `ChildWindowFromPointEx(… CWP_SKIPTRANSPARENT)`: a parked AlphaGhost window is `WS_EX_TRANSPARENT` and that flag makes the descent return the parent (S2); `MapWindowPoints(root, leaf)`; post to the leaf. Keyboard → `GetGUIThreadInfo().hwndFocus` (activation messages changed nothing in S2). Known gaps: `SysListView32` click-select and RichEdit drag-select ignore posted mouse input (keyboard navigation works). Explorer's `DirectUIHWND` items view uses this route. Never call `SetForegroundWindow` while routing input (it would yank focus on the origin while the user works on the other machine) |
| `XamlHosted` | `WS_EX_NOREDIRECTIONBITMAP`, or class `ApplicationFrameWindow`, `CASCADIA_HOSTING_WINDOW_CLASS`, `WinUIDesktopWin32WindowClass`, `HwndWrapper[*]` (WPF), or an `InputSite` / `DesktopWindowXamlSource` child | keyboard and wheel → the `Windows.UI.Input.InputSite.WindowClass` descendant (found by class; `RealChildWindowFromPoint` returns only the content bridge); the top-level ignores keys. Pointer clicks/drags never reached Windows Terminal (S2) → pointer is `ViewOnly` for Terminal. Explorer matches this signature only through its XAML address bar: route it as `NestedWin32`. WPF not measured |
| `ViewOnly` | elevated target, capture-protected, blocklisted, secure desktop | no injection; HUD shows the reason |

Evaluate the class column first (Chromium's `Chrome_WidgetWin_1` has `WS_EX_NOREDIRECTIONBITMAP` but is
`SingleCanvas`), then the `XamlHosted` signature, then the child-count rules. Classification cost in S2:
0.1-0.35 ms.

Measured per-class defaults (S2, ADR 0002; re-measured end to end through the viewer in M5, `docs/evidence/M5/apps/notes.md`)
- these seed the curated profile table (`§5`):

| App class | Mouse | Keyboard / text | Modifiers | M5 result (PiP debug `input` -> agent -> parked window) |
|---|---|---|---|---|
| Classic Win32 / GDI (charmap, Edit/RichEdit, `wb-testpattern --nested`) | `RealChildWindowFromPoint` descent to the leaf | `hwndFocus`; `WM_CHAR` | attach (`§2`) | charmap: glyph click + Select -> "Characters to copy" got the glyph; nested Edit: typed text arrived, drag-select kept `MK_LBUTTON` on 12/12 moves and selected 0..11 |
| Explorer (DirectUI hybrid) | same descent (leaf `DirectUIHWND`) | `hwndFocus` | attach | click selected the file (read back through `Shell.Application`), double-click opened the sub-folder (title); profile `NestedWin32` |
| Chromium (Chrome, **Edge**, VS Code / Electron) | top-level for click, double-click; **visible** `Chrome_RenderWidgetHostHWND` for drag-select (the first match can be a hidden 1x1 child); page origin = render child's client origin | `WM_CHAR` to top-level or render child; Ctrl chords via attach (VS Code Ctrl+S saved the file) | attach | click link 6/6 (first click while parked delivered), double-click, "Héllo ✓ 漢字" exact in Chrome and Edge, VS Code click + type + Ctrl+S ok. **Wheel 20/20** (+2000 px, 100 px per notch) in Chrome and Edge, uncovered and covered by another window; VS Code editor scrolls (marker 26 lines after 10 notches) - through the AlphaGhost wheel hit-test burst (below); profile `SingleCanvas` (`Chrome_WidgetWin_1`), wheel `TopLevel` |
| XAML / Windows Terminal | `ViewOnly` for clicks; wheel -> InputSite | InputSite child | attach | Terminal: S2 |
| WPF (`HwndWrapper[...]`, PowerShell-hosted test window) | `XamlHosted` profile, but no `InputSite` child exists: posted clicks are delivered and have **no effect** (Button, TextBox); the closed loop escalated mouse `InputSite` -> `Descent` after 3 no-effect clicks, still no effect | text/keys: no effect | attach | **unsupported** with posted messages (park fell back to `EdgeSliver`) |
| winit / GPU single canvas | top-level | keys work; **text unsupported** | attach | S2 |
| DPI-unaware GDI (`--dpi-unaware`, 100 % monitor) | top-level | - | - | 20/20 clicks within +-1 px (identity path only) |

Resolved in M5 (the former "Open after S2"; evidence `docs/evidence/M5/`):
- **Chrome wheel 16/16 vs 0/18: root cause found and fixed (`apps-chrome-wheel-fix/`).** Chromium/Electron drop a `WM_MOUSEWHEEL` whose screen point does not resolve (`WindowFromPoint`) to their own window; it is neither handled nor re-routed. `WindowFromPoint` skips `WS_EX_TRANSPARENT` windows, which is what an AlphaGhost is, and the ghost sits at `HWND_BOTTOM`, so other windows usually cover the point. Diagnosis (`apps-chrome-wheel-diagnosis`, own throwaway Chrome, posted directly): visible 10/10, ghost-style 0/10 (also to the render child, also with an off-screen lParam), layered alpha 1 without `WS_EX_TRANSPARENT` 10/10. S2's 16/16 was a visible window, 0/18 a parked one. A second effect shows up once the ghost is covered: Chromium's native occlusion tracker hides the render child (`Chrome_RenderWidgetHostHWND`) and drops input, and re-evaluates only on events that a Z-order change, show/hide or a 1 px nudge do not produce (measured: covered + topmost + hit-testable = 0/20; a minimise/restore without activation = 10/10).
  **Fix (M5 follow-up, `01 §4` AlphaGhost hit-test burst):** for AlphaGhost leases whose top-level class is `Chrome_WidgetWin_*` (Chrome, Edge, VS Code and other Electron apps), the first wheel of a burst calls `park::ghost_hit_test_begin` (clear `WS_EX_TRANSPARENT`, `HWND_TOPMOST` without activation, and - only if the render child is hidden and the window is not maximised - minimise/restore without activation); `ghost_hit_test_end` runs 150 ms after the last wheel and on lease end/return/shutdown/worker exit before the restore. Every other lease, strategy and event type is untouched (gdi fixture wheel: 0 bursts). A wheel point outside the virtual screen skips the burst. Not handled: a maximised window that is covered (no occlusion wake-up), a hung target thread (burst refused, wheel posted as before).
  **Measured** (Chrome and Edge, throwaway profiles, local test page, 20 notches): uncovered 20/20 JS wheel events and +2000 px; covered by one of our own windows at the same rect 20/20 and +2000 px (both browsers); during the burst `WindowFromPoint` is the render child/ghost (~68 % of 4 ms samples, the rest are the start-up gap before the first wheel), 300 ms after the last wheel the ghost is `WS_EX_TRANSPARENT` again, not topmost, and `WindowFromPoint` is not it; VS Code: marker typed at the editor middle moves 26 lines after 10 notches; `kill -9` of the agent in the middle of a burst (test hook `WB_TEST_WHEEL_BURST_ANY`, testpattern fixture): the guardian restores the window (visible, on screen, original ex-style, not topmost, no journal entry; crash restore centres it as in M3).
  **Trade-off:** during a burst the ghost is hit-testable and on top, so a real click on PC-Tim at that spot within about 150 ms of a remote scroll lands in the invisible window.
- **Lost parked single click:** not reproduced. First click on a freshly parked Chrome/Edge page 1/1 and 6/6 over six single clicks 1.2 s apart (the injector posts `WM_MOUSEMOVE` first; the viewer always sends a move before a button).
- **Edge:** measured properly in an app-mode window (a normal window in a fresh profile opens a promo tab next to the test page and keeps it active): same as Chrome, wheel excepted.
- **VS Code (Electron):** `SingleCanvas`, mouse/wheel `TopLevel`, key/text `Focus`; click + type + Ctrl+S ok. **WPF:** unsupported (above). **Alt / `WM_SYSKEY`:** Alt+X reaches a GDI window as `WM_SYSKEYDOWN`/`WM_SYSKEYUP` with Alt state. **IME:** the `ime_commit` path ("漢字") arrives as the exact `WM_CHAR` pair; real composition (candidate window) is not measurable without a live IME. **DPI:** identity path only (monitor at 100 %); the unaware/system-aware conversion stays covered by unit tests. **Elevated target (`ViewOnly`):** not run - needs the user's UAC click.
- **Real input steals the foreground (found and fixed in M5).** A posted click makes focus-taking children (Button, Edit, ListView, ...) call `SetFocus`, which activated the parked window and, when the user is idle on this PC (foreground lock timeout expired: exactly when they work on the other machine), really took the foreground; M4's activation watcher read that as a user return and ended the lease on the first click into any nested control (charmap, Explorer, Edit would all have failed). `Agent::on_foreground` now keeps the lease when the activation follows an injected event within 1.5 s; the window keeps the foreground while the input flows (a deactivation would cancel an Edit's mouse capture mid-drag) and the input worker hands the foreground back to the window that had it once the input pauses for 700 ms (`hooks::set_foreground`, fallback `activate_next_window`); `fg_returned` is in `status`.
- **Learned profiles persist across leases per (exe path, class):** every `wb-testpattern` mode shares one key, so a nested-Edit run that succeeded made the next blank-canvas run "accepted before" and 20 blank clicks escalated Descent -> ... -> `ViewOnly`, which was then cached. Per the rule in `§5` (accepted before + 3 no-effect clicks); the M5 harness restarts the agent per case. Fixed after part C: `ProfileCache::record` never persists a profile with a learned `ViewOnly` route (it counts the failure on an existing entry and keeps its working profile), so a give-up holds for that lease only (test `cache_never_persists_a_learned_view_only_route`). Still open: one key per (exe, class) means a blank-canvas lease of an app can escalate from a profile learned on a different window of the same app.

Test-target notes: Win11 Notepad is XAML-hosted (not classic); Explorer is hybrid (XAML command
bar + `DirectUIHWND` items view). Classic-Win32 test targets are `charmap.exe` and
`wb-testpattern --nested`. Profile names above are final — the drafts used three different schemes.

## 4. Coordinate mapping (where most input bugs will live)
```text
viewer PiP pixel (px, py)
 → source capture pixel      sx = px · cap_w / pip_w,  sy = py · cap_h / pip_h
 → window-relative           capture covers DWMWA_EXTENDED_FRAME_BOUNDS (S4, ADR 0004;
                             client origin at (1, 31) on PC-Tim, confirmed again in S2)
 → client                    subtract (ClientToScreen(0,0) − extended_frame_origin)
 → DPI                       DPI-unaware / system-aware target on a different-DPI monitor:
                             PhysicalToLogicalPointForPerMonitorDPI
 → leaf (NestedWin32)        MapWindowPoints(root, leaf)
```
- Non-client points (title bar) are not forwarded; that area drags the PiP. HUD `[✕ Close app]`
  sends `WM_CLOSE` (after confirmation).
- `WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL` `lParam` is in **screen** coordinates — compute it from the
  parked window's *current* position. 120 units per notch; pass high-resolution deltas through.
- `WM_MOUSEMOVE` `wParam` carries `MK_*` button state: keep per-lease button state so drags
  (text selection, scrollbars) are consistent.
- Synthesize `WM_LBUTTONDBLCLK` (down, up, **dblclk**, up) only for leaf classes with `CS_DBLCLKS`
  (`GetClassInfoEx`; GDI, Edit and DirectUI honour it) when two downs fall within
  `GetDoubleClickTime()` and the double-click rectangle. Otherwise post down/up/down/up (winit and
  Chromium need this; Chromium derives `dblclick` itself).
- On pointer leaving the PiP, post `WM_MOUSELEAVE` (apps using `TrackMouseEvent` wait for it).
- Apps that re-arm `TrackMouseEvent` receive one system-generated `WM_MOUSELEAVE` per posted
  `WM_MOUSEMOVE` (S2: 60/60 at 0-33 ms gaps; rate limiting doesn't change the ratio). Post moves only
  while the pointer is inside the PiP and moving, ≤ 60 Hz.

## 5. Closed-loop verification & learning cache
After an injected click (down + up) watch **80 ms** for an effect (the drafts' 40 ms is shorter than
one capture → diff round on a 60 Hz app): dirty tiles within 48 px of the click, a focus/caret change
(`GetGUIThreadInfo`), or a new popup/menu window of the target process.
- No effect is not proof of failure. S2 (ADR 0002): 20/20 blank-canvas clicks showed "no effect"
  (the old "3 clicks at 3 points" rule escalated at click 3), and on an animated window every click
  showed an "effect" (20/20, 6-46 ms later). So: escalate only when the posted-to leaf is a known
  interactive class (or the app accepted this input kind before) **and** 3 such clicks at ≥ 3 points
  within 10 s produced no effect; never use dirty tiles as the signal on a continuously animating
  window. Observed click → dirty-tile latency 7-39 ms (Chrome p50 12 ms, GDI p50 30 ms): 80 ms stays.
  A repeated press of the same button can show no visual change — a working click can read as "no effect".
- Ladder (per input kind): class default (`§3` table) → the other route of the same family
  (descent ↔ top-level ↔ render child) → `XamlHosted` InputSite routing → `MicroWarp` (only if the
  user enabled it for this app, `§6`) → `ViewOnly` with HUD hint "this app ignores remote input".
- Cache `app_profiles.json`, keyed by (exe path, top-level class):
  `{input_profile: {mouse, wheel, key, text, modifier}, park_strategy, verified_at, agent_version,
  successes, failures}`, schema-versioned. Profiles are per input kind because one app can differ
  (Terminal: wheel = InputSite, mouse = ViewOnly).
  Tray offers "Reset learned profiles". Ship a curated default table (Chrome, Edge, VS Code,
  Discord, Explorer, Terminal, Office, …) built from S1/S2 results.

## 6. `MicroWarp` (real input) — off by default, measured in S3 (ADR 0003)
The drafts' "< 1 ms save cursor → SetCursorPos → SendInput → restore" omits two facts:
1. `SendInput` hits whatever window is under the point, so the parked window must first be
   un-parked under the cursor (visible flash, z-order churn).
2. On the Barrier **server** machine, Barrier's low-level hooks may see injected clicks and forward
   them to the active remote screen.
S3 results (ADR 0003):
- (b) Injected click on PC-Tim. Baseline with the user's cursor on PC-Tim: `SetCursorPos` + `SendInput` click + restore delivered 1 down + 1 up to the PC-Tim fixture, 0 to linux-ai, 27 ms total (20 ms deliberate hold); the recorder saw both events flagged `injected`. **With the user on linux-ai: NOT MEASURED** (the armed trigger never fired while the user rested there), so whether Barrier forwards, blocks or delivers injected input then is unknown.
- (c) `SetCursorPos` while the user was on linux-ai: 5/5 warp-and-restore cycles reached the target and restored exactly (0.02 ms per call); no screen switch reported by the user. `SetCursorPos` itself is harmless to Barrier.

Decision: `MicroWarp` stays disabled on machines running the KVM server until (b) is measured with the user remote (M5, when the fallback tiers are built); it is offered only as a per-app opt-in elsewhere.

## 7. Linux-origin input — measured in S6 (ADR 0006, partial)
Wayland has no PostMessage equivalent. Measured on KWin 6.8.2 (S6 with the user present, ADR 0006; capture constraints from S5, ADR 0005):
1. **Idle parking = `Minimized`** (+ skipTaskbar/skipSwitcher/skipPager; it keeps streaming at full rate, `01 §4`). The opacity ghost is rejected: KWin applies window opacity to the screencast. A minimised window **cannot receive injected pointer input** — S6: 0/20 clicks reached it, all 20 fell through to the window beneath — so **never inject while the window is minimised**.
2. **While the remote PiP has pointer hover**, the KWin bridge un-minimises the origin window and sets keepAbove, then input goes through the compositor at the window's real screen position (client-rect math: the frame includes the server-side title bar). Measured: un-minimise then inject 20/20 (300 ms settle) and 1/1 with no settle delay. Injection path: `org_kde_kwin_fake_input` (absolute pointer + keys), a restricted interface (desktop-file whitelist on KWin versions that enforce it) but advertised to every client on 6.8.2, no dialog; visible window 20/20 clicks, inject→app p50 0.05 ms (max 0.17 ms), a key tap delivered. Bind version ≤ 5: KWin advertises v6 but the bundled protocol XML stops at v5, and binding v6 panicked (the `s6-prep` bug, fixed in the spike).
3. On hover-leave: re-minimise.
4. **Safety, mandatory:** fake_input and libei move the user's real, shared pointer on linux-ai. Stop injecting immediately on real local pointer motion, and show a HUD indicator while injecting. Known UX cost: the window is visible on linux-ai while it is hovered.
5. **Sanctioned path to fix in M8:** xdg-desktop-portal RemoteDesktop + libei (`reis` crate). The consent dialog works (session started, but no restore token was saved), yet libei delivered **0/20** clicks (cause undiagnosed; coordinate-space handling in the spike is suspected). Until it is fixed and measured, `fake_input` is the working path.
6. For the record: with opacity 0.01, fake_input delivered 20/20, but that state is unusable because capture is lost.
7. **Not yet measured:** the user moving back onto linux-ai mid-injection (effect on the Deskflow client) — deferred to M8 acceptance.

linux-ai is the KVM client (Deskflow), so moving its cursor while the user is on PC-Tim should be harmless (not yet verified, see 7). XWayland windows are handled the same way (XWayland's XTest can't move the real pointer; not measured in S6).
If injection proves unusable for an app: Linux-origin windows ship view-only + "click PiP to return the app", documented.

## 8. Linux viewer input capture (for Windows-origin PiPs)
The PiP is a normal Wayland window; winit delivers pointer and keyboard while it has focus (a click
activates it). Shortcuts KWin/Plasma consume globally (Meta+…) are not forwarded — documented.
