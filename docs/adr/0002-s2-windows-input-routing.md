# ADR 0002 — S2: Windows message-based input routing matrix

Status: **Accepted (measured 2026-11-06)** · Spike: S2 (`04 M1`) · Evidence: `docs/evidence/M1/S2/` (`matrix_<target>.json` raw per case, `matrix.md` pivot, `classify_*.json`, `timing_*.json`, `cursor_dependence_chrome.json`, `log_*.txt`, `result.json`) · Code: `spikes/input-probe/` (throwaway: `src/main.rs` Rust probe, `s2_*.py` runners, `probe.html` + `probe_server.py`, `conin_probe.py`)

## Context
`02` routes input to a hidden ("parked", AlphaGhost per ADR 0001) window with `PostMessage` only, because Barrier owns PC-Tim's cursor.
The spec predicts: three profiles (`SingleCanvas`, `NestedWin32`, `XamlHosted`), `WM_CHAR` text, modifiers not visible to `GetKeyState`
("Ctrl+C arrives as c"), `AttachThreadInput` + `SetKeyboardState` on a sacrificial thread as a possible fix, wheel lParam in screen
coordinates, synthesised `WM_LBUTTONDBLCLK`, an 80 ms closed loop, and "XamlHosted expected weakest". S2 measures what actually works per app class.

## Options
| Axis | Variants measured |
|---|---|
| Mouse target | `top` (top-level), `render` (`Chrome_RenderWidgetHostHWND`), `descend` (`ChildWindowFromPointEx(SKIPINVISIBLE\|SKIPDISABLED\|SKIPTRANSPARENT)` + `MapWindowPoints`, the spec's NestedWin32 rule), `real` (`RealChildWindowFromPoint` descent), `class:InputSite` (found by class substring) |
| Keyboard target | top-level, `hwndFocus` (`GetGUIThreadInfo`), render child, `Windows.UI.Input.InputSite.WindowClass` child |
| Delivery | `PostMessage` (default), `SendMessageTimeout` (250 ms, ListView only) |
| Text | `WM_CHAR` per UTF-16 unit; `WM_KEYDOWN`+`WM_CHAR`+`WM_KEYUP`; `WM_KEYDOWN` only; `WM_KEYDOWN` with `VK_PACKET`; `WM_UNICHAR`; `WM_IME_CHAR` |
| Modifiers | (none) plain key message; (post) `WM_KEYDOWN/UP` of VK_CONTROL/SHIFT around the key; (attach) `AttachThreadInput(worker, target_thread)` + `SetKeyboardState` on a worker thread with a 50 ms ready-timeout, restored afterwards; (attach+post) both |
| Activation before keys | none; `WM_ACTIVATE(WA_ACTIVE)`+`WM_NCACTIVATE`+`WM_SETFOCUS` posted (never `SetForegroundWindow` on a target) |
| State | visible but not foreground, and AlphaGhost-parked (S1 journal path; `wgc-probe park/restore-all`) |

## Method
- **Safety, enforced in code.** Only windows this spike launched are touched (HWND diff before/after launch + PID; Chrome/Edge additionally verified by the throwaway profile path in the owning process command line; Explorer/Terminal: the single new HWND). Every `steps()` call asserts the HWND is in the owned set. No `SendInput`, `SetCursorPos`, `mouse_event`, `keybd_event`, hooks; no `SetForegroundWindow`/`SetFocus` on a target. (The harness calls `SetForegroundWindow` only on its own `wb-testpattern` "cover" window to push the target out of the foreground.) Notepad skipped. No clipboard keys (Ctrl+A / Ctrl+L / Ctrl+Z / Shift+Arrow only). Parking only via the journal; `restore-all` in `finally`; the journal ended empty.
- **Monitor on every injection** (`input-probe run`): a 0.5 ms poll thread records `GetForegroundWindow` changes, `GetCursorPos` changes (jumps > 40 px), and `GetAsyncKeyState` of Ctrl/Shift/Alt/LWin/LButton. The user was working at the PC during the runs, so changes are classified, not assumed to be ours (see Safety results).
- **Effects**: wb-testpattern `--input-log` (exact coords, `GetKeyState` mods, receiving class) and `WM_GETTEXT`/`EM_GETSEL`/`LVM_*` on our own fixture's controls; Chrome/Edge via `probe.html` + local HTTP server (pointer/click/dblclick/wheel/keydown/input/selectionchange/focus events with values); charmap via `WM_GETTEXT` of its RichEdit and "Selected Character" static, `EM_GETSEL`, `SBM_GETPOS`; Explorer via UI Automation (selected items, scroll percent, selection count), window title (navigation) and `GetGUIThreadInfo`; Windows Terminal via `conin_probe.py` (logs every console input record: key vk/char/control-key-state, mouse cell/buttons/wheel) and UIA `TextPattern` (selection, visible range) in a second terminal with mouse mode off.
- **Closed loop**: `input-probe timing` = WGC capture (S4 settings: borderless, no cursor, 4 ms min interval) + 64x64 xxh3 tile diff; latency = `PostMessage` start -> first frame with a changed tile within 48 px of the click (client offset in image measured as (1, 31) for GDI, matching ADR 0004).
- Matrix run: 992 injections, 6 513 posted/sent messages, 3 `SendMessageTimeout` failures (all the ListView `SendMessage` click, see below). Each case is one scripted sequence; a few have 1-3 repeats because modifier modes are repeated per activation variant, not statistical samples. Machine: PC-Tim, Windows 11 26220, 3840x2160 @100 %, all targets per-monitor-DPI-aware-v2 (`dpi_awareness` = 2, 96 dpi) so no DPI conversion was exercised.

## Measured data

### Classification (`classify_*.json`, < 0.35 ms each)
| Target | class / ex-style | visible children | spec 02 §3 result | notes |
|---|---|---|---|---|
| wb-testpattern gdi | `WbTestPattern` | none | SingleCanvas | |
| wb-testpattern gdi `--nested` | `WbTestPattern` | Button, Edit, SysListView32, SysHeader32, ScrollBar | NestedWin32 | |
| wb-testpattern gpu | winit `Window Class`, `APPWINDOW` | none | SingleCanvas | no `NOREDIRECTIONBITMAP` |
| charmap | `#32770` dialog | CharGridWClass, RICHEDIT50W, Static, Button, ComboBox, ScrollBar, statusbar | NestedWin32 | |
| Explorer | `CabinetWClass` | ShellTabWindowClass > DUIViewWndClassName > **DirectUIHWND** > SHELLDLL_DefView > DirectUIHWND (items); XAML `Microsoft.UI.Content.DesktopChildSiteBridge`/`InputSiteWindowClass` | XamlHosted (triggered only by the InputSite child) | really hybrid; items view is a classic DirectUI leaf |
| Chrome, Edge | `Chrome_WidgetWin_1`, **`NOREDIRECTIONBITMAP`** | `Chrome_RenderWidgetHostHWND` (one visible 1134x805 + two hidden 1x1 ones), `Intermediate D3D Window` | SingleCanvas (class table) | the ex-style alone would say XamlHosted: the table order matters |
| Windows Terminal | `CASCADIA_HOSTING_WINDOW_CLASS`, `NOREDIRECTIONBITMAP` | `DRAG_BAR_WINDOW_CLASS`, `Windows.UI.Composition.DesktopWindowContentBridge` > `Windows.UI.Input.InputSite.WindowClass` | XamlHosted | |

### Matrix (V = visible, not foreground; P = parked AlphaGhost). W works / P partial / F fails. Full per-case data: `matrix.md`
| Target (best profile) | click | double-click | drag-select | wheel | text WM_CHAR (incl. `Héllo ✓ 漢字 😀`) | Enter/Bksp/arrows | modifiers (plain / post / attach) |
|---|---|---|---|---|---|---|---|
| tp gdi, top (V, P) | W, W | W with `WM_LBUTTONDBLCLK` (CS_DBLCLKS); down/up/down/up arrives as two clicks | W (MK_LBUTTON honoured) | W, exact screen lParam, 120/-120/30 | W, surrogate pair intact | W, scan + extended bit exact | F / F / **W** |
| tp gdi `--nested`, `descend` V | Button W, Edit focus W, **ListView select F** | Edit word-select W | Edit W | ListView W (needs leaf) | W into focused Edit | W | Edit: F / F / W (Ctrl+Z undo, Shift+Right) |
| tp gdi `--nested`, `descend` **P** | **F** (descent returns the parent, see Findings 1) | F | F | F | W (hwndFocus kept) | W | as V |
| tp gdi `--nested`, `real` V and P | Button W, Edit W, ListView F (3 variants) | W | W | W | W | W | as V |
| tp gpu (winit), top V, P | W | `WM_LBUTTONDBLCLK` F (no CS_DBLCLKS); two clicks W | W | deltas W, position not observable (winit ignores lParam) | **F** (0 events; packet/unichar/IME variants also F) | W | F / F / **W** |
| charmap, `real`/`descend` V | glyph select W, dblclick->copy box W | W | **RichEdit drag F** (also F with VK_LBUTTON key state) | grid F (scrollbar unmoved) | W into RichEdit | W (grid arrows, Edit editing) | RichEdit: F / F / W (select-all `(0,11)`, Shift+Right `(0,1)`) |
| charmap P | `real` mostly W, `descend` F | `real` W | F | F | W | W | as V |
| Explorer, `real`/`descend` V | W (item select) | W (folder opens) | W (rubber band, 5/5 items) | W (scroll 0 -> 28 %) | W (type-ahead `gam`) | W (Down, Enter navigates, Backspace back) | Ctrl+A W (attach); Shift+Down W (attach); Ctrl+L focus moved to the XAML address bar with attach; plain/post F |
| Explorer, `real` P (separate run) | W | W | W | W | W | W | not measured (harness error; V result stands) |
| Chrome (`top` for mouse) V | W | W (`dblclick`, detail 1,2) | `render` W, `top`/`descend` F | **inconsistent**: 3/3 routes W in an early run and in the 16/16 control; 0 events in 18/18 cases of the final matrix | W (value exactly `Héllo ✓ 漢字 😀` incl. surrogate pair) | W | plain F / post F / **attach W** (page sees `ctrlKey`/`shiftKey`; Ctrl+A/Shift+Right effect, `keydown` 'l' with ctrlKey) |
| Chrome P | `top` F (3/3), dblclick W/P, `render` drag W | W/P | W (`render`) | F (same inconsistency) | W | W | as V |
| Edge V | `top` W; `render` child not found in this window in some cases | W/F mixed | mixed | F | W (top) / mixed | W / mixed | attach W in 2 of 8 cells, otherwise erratic |
| Edge P | F | F | F | F | F (descent route: W) | F (descent route: W) | F (descent route: W) |
| Windows Terminal, `real`/`class:InputSite` V and P | **F** (0 mouse records at the app) | F | F (also UIA selection F) | **W** (scroll-back moves 18 lines; app sees deltas 128 = 120 scaled), also via top-level | **W** (`class:InputSite` only; top-level F) | **W** (InputSite only) | plain F / post F / **attach W** (`LEFT_CTRL` bit set on `^A`, ch 0x01, `Ctrl+Z` 0x1A; Shift bit) |

Edge was run against the same page and code as Chrome but gave inconsistent results (rows above are the aggregate of the final run); Edge shares `Chrome_WidgetWin_1`, so Chrome's profile is the recommendation and Edge is listed as **not reliably measured**.

### Text injection variants (tp gdi / tp gpu, visible; same when parked)
| Mode | gdi (`WM_CHAR` consumer) | gpu (winit) |
|---|---|---|
| `WM_CHAR` per unit | W exact incl. 😀 | **F** (no event) |
| `WM_KEYDOWN` + `WM_CHAR` + `WM_KEYUP` | **doubled/mis-cased**: `Hhélllloo  ✓  漢字  😀` (confirms the spec: TranslateMessage adds a second WM_CHAR) | `Hhlllloo` (partial, ASCII only) |
| `WM_KEYDOWN` + `WM_KEYUP` only (ASCII) | W (`hello`, lowercase: VK has no layout/shift info) | `h` only (winit coalesces) |
| `VK_PACKET` in `WM_KEYDOWN` wParam | F: arrives as `\0` (the Unicode char lives in hidden input data that a posted message does not carry) | F |
| `WM_UNICHAR` | F | F |
| `WM_IME_CHAR` | W | F |
| Terminal: `VK_PACKET` WM_KEYDOWN | killed the console process (`^C` in the child's stderr, twice, `terminal_vkpacket_*`) | — |

### AttachThreadInput + SetKeyboardState
- Mechanics: worker thread attaches to the target's GUI thread (0.3-0.7 ms), `GetKeyboardState` → set the modifier bits (0x80 on VK_CONTROL/VK_LCONTROL etc.) → `SetKeyboardState` → main thread posts the key → 40 ms hold → worker restores the saved state and detaches (total 60-62 ms). The 50 ms ready-timeout never fired.
- **Works** wherever the app reads modifiers through `GetKeyState`/`TranslateMessage`: tp gdi/gpu key log (`mods.ctrl/shift` true), Edit (Ctrl+Z undo; `^Z` WM_CHAR 0x1A generated; Shift+Right selection), RichEdit (select-all, Shift+Right), Explorer (Ctrl+A selects all 17 realised items, Shift+Down extends, Ctrl+L moves focus), Terminal (control-key-state), Chrome/Edge page (`ctrlKey`/`shiftKey`). Without it: `Ctrl+A` is delivered as plain `a` (Edit text became `aalpha beta`, `WM_CHAR` 97 instead of 1) in every app.
- Posting `WM_KEYDOWN VK_CONTROL` only (post) never helps; attach+post equals attach except Explorer where attach+post failed for Ctrl+A/Shift+Down (extra real key messages seem to reset its own tracking).
- **Does not help for mouse state**: `VK_LBUTTON` set through the same mechanism did not make ListView click-select or RichEdit drag-select work (0/6, 0/6) – those controls use the physical button state.
- Safety: 0 changes of Ctrl/Shift/Alt/Win in `GetAsyncKeyState` over all 992 injections (25 async changes, all `LButton` = the user's own mouse). A sentinel window in a separate process (separate input queue) saw clean modifiers after attach tests in 262/262 checks; a plain key posted after every attach test saw clean modifiers (tp gdi/gpu restore checks, 4/4). The attach is **refused by the probe when the target's thread owns the foreground window** (shared queue would put the borrowed Ctrl into the user's real key state); in the first aborted Chrome run (Chrome was foreground) that guard fired.
- Cost: not applicable for sacrificial-thread hangs in these tests (no target was hung).

### Findings that change the spec
1. **`ChildWindowFromPointEx(..., CWP_SKIPTRANSPARENT)` breaks on a parked window.** AlphaGhost sets `WS_EX_TRANSPARENT` on the top-level; with that flag the descent returns the parent itself (chain `['WbTestPattern']` / `['CabinetWClass']`), so clicks go to the top-level and fail (nested fixture P: Button/Edit/drag/wheel F; Explorer P `descend` click F). `RealChildWindowFromPoint` descent (`real`) found the leaf in every parked case and worked identically to visible.
2. **Some controls ignore posted pointer input**: `SysListView32` click-select (0/12 controlled attempts with `descend`/`real`, hold 20-300 ms, `SendMessage`, mouse-activate, VK_LBUTTON key state; the control runs a `DragDetect` loop that swallows the posted `WM_LBUTTONUP`; arrow keys work: select 2 -> 5 after Down x3) and RichEdit drag-select (charmap, 0/12). One ListView success and one "index 13" selection in parked runs coincided with the user's own mouse activity (lbutton events in the monitor) and are treated as noise.
3. **winit/Rust apps (including the WindowBridge viewer itself) drop `WM_CHAR` without a preceding `WM_KEYDOWN`** and lack `CS_DBLCLKS`; text into them is unsupported with the Key/Text rule as written (only ASCII-by-key partially works).
4. **Windows Terminal takes keyboard and wheel at the InputSite child only**; the top-level ignores keys; pointer clicks/drags never reach the console app or the selection logic (also via UIA).
5. **Chrome/Edge**: `NOREDIRECTIONBITMAP` is present, so the profile detection order matters (class table first). Page coordinates = render child client origin (0, 87 in this window), not the top-level client origin; the first matching `Chrome_RenderWidgetHostHWND` child can be a hidden 1x1 window (pick the visible one). Text including surrogate pairs works on top-level or render child.
6. `WM_MOUSELEAVE` storm confirmed (below).

### WM_MOUSELEAVE
Posting `WM_MOUSEMOVE` to a window whose app calls `TrackMouseEvent(TME_LEAVE)` on each move (the fixture does): **exactly one `WM_MOUSELEAVE` per posted move**, 59 µs after it, at every rate (60 moves with 0/5/16/33 ms gaps → 60/60/60/60 leaves; one move → 1 leave; 2 s idle → 0). Rate limiting does not reduce the ratio; only not posting moves does. Chrome did not show a storm (hover enter 1, leave 0 on the render-child route; the top-level route logged no hover at all).

### Closed loop (`timing_*.json`, WGC + 64x64 tile diff, radius 48 px)
| Case | n | effect within 80 ms | latency PostMessage → first changed tile near click |
|---|---|---|---|
| Chrome, click alternating #field/#area (focus ring), V | 12 | 12/12 | p50 12.1 ms, p95 15.2, max 19.1 |
| Chrome same, P | 12 | 12/12 | p50 9.9, p95 10.5, max 15.3 |
| GDI Button press, alternating Button / ScrollBar, V | 12 (6 with a visual effect) | 6/6 effects | 28.6-35.8 ms (p50 30.2) |
| GDI Button, P | 12 (6) | 6/6 | 25.4-39.1 (p50 33.7) |
| GDI Button repeated at the same point | 12 | 2/12 | the pressed/focus visual is shorter than a capture or already drawn: **a working click can look like "no effect"** |
All observed effects landed ≤ 39 ms, so the spec's 80 ms window is right (one 60 Hz capture + diff round); `PostMessage` itself returned in ≤ 11.5 ms (it includes the 10 ms down→up hold).

### False escalation (02 §5)
| Window | 20 clicks on blank canvas, 400 ms apart | no effect within 80 ms | spec rule (3 no-effect clicks at ≥ 3 points within 10 s) |
|---|---|---|---|
| `--static` | 20 | **20/20** | **escalates at click 3** (false) |
| `--caret` (530 ms blink) | 20 | 20/20 near the click (14 saw a changed tile elsewhere) | escalates at click 3 |
| `--animate 60` | 20 | **0/20**: every click "has an effect" 6-46 ms later (animation) | never escalates; detector blind (cannot detect a genuinely dead click) |
A working profile is falsely escalated essentially always on idle apps, and an animated window can never be diagnosed with the dirty-tile signal.

### Safety results
- Foreground changes during 6 of 992 injections: 5 to windows that are not ours (user's other Chrome/Terminal/Discord-class windows, concurrent with the user working); **1 to one of our own fixture windows** (tp nested, `keys: ListView Down x3`, `fg_after` = a `WbTestPattern` window): unexplained; we never called a focus API, but a control's own `SetFocus` inside the target thread, or our cover window, cannot be excluded. No window of the user was ever the target.
- Cursor jumps > 40 px in 11 injections: 4 involving (1920, 1080) = Barrier parking the cursor at the screen centre, the others the user's real movement (smooth traces; `cursor_dependence_chrome.json` shows the cursor sitting at 1920,1080 for the whole control run). No jump to a click position was ever observed; the probe never calls a cursor API.
- Message delivery: 6 510/6 513 succeeded; the 3 failures are `SendMessageTimeout` (250 ms) into the ListView `DragDetect` loop.

## Decision
1. **Per-class defaults and escalation order** (replaces the generic profile ladder):
   | App class | Mouse | Keyboard / text | Modifiers | Notes |
   |---|---|---|---|---|
   | Classic Win32 / GDI (`NestedWin32`: wb-testpattern, charmap, Edit/RichEdit) | **`RealChildWindowFromPoint` descent** to the leaf, `MapWindowPoints` | `hwndFocus` after click; `WM_CHAR` for text | attach+SetKeyboardState | works parked; ListView click-select and RichEdit drag-select are known gaps (keyboard navigation works) |
   | DirectUI / Explorer (hybrid) | same `real` descent (leaf `DirectUIHWND`) | `hwndFocus` (items view) | attach (Ctrl+A, Shift+arrows, Ctrl+L) | clicks, double-click, rubber band, wheel, arrows, Enter, Backspace, type-ahead all W |
   | Chromium (Chrome; Edge unverified) | top-level for click/dbl/wheel/keys; **render child for drag-select** | WM_CHAR on top-level or render child (no activation messages needed) | attach | page origin = visible render child |
   | XAML / Windows Terminal | pointer: **ViewOnly for clicks** (none arrive); wheel via InputSite | **`Windows.UI.Input.InputSite.WindowClass` child** (found by class) | attach | top-level ignores keys |
   | winit / GPU single canvas | top-level; downup instead of `WM_LBUTTONDBLCLK` | keys W; **text unsupported** (WM_CHAR dropped) | attach | |
   Escalation order: class default → the other route of the same family (`real` ↔ top / render child) → XamlHosted InputSite routing → MicroWarp (opt-in) → ViewOnly.
2. **Modifiers: ship `AttachThreadInput` + `SetKeyboardState` on a sacrificial worker** (50 ms ready-timeout, hold ≥ 40 ms after the posts, always restore, always detach), **refusing when the target thread owns the foreground window**. It is the only mode that made any app see Ctrl/Shift; it did not leak into `GetAsyncKeyState` or a second process' queue in these tests. Do not rely on posted VK_CONTROL messages.
3. **Do not escalate on "no effect" alone** (see false-escalation table): escalate only when a click produced no effect AND the posted-to leaf class is a known interactive control or the app previously accepted the same input kind, and never from a dirty-tile signal on an animated window. The 80 ms window stays (≤ 39 ms observed).
4. For `WM_MOUSEMOVE`: post only while the pointer is inside the PiP and moving, ≤ 60 Hz; expect one `WM_MOUSELEAVE` per move for apps that re-arm `TrackMouseEvent`.

## Consequences
- The profile detector must test the class table **before** `WS_EX_NOREDIRECTIONBITMAP` and must find the InputSite child for Terminal (classify cost 0.1-0.35 ms, well under 1 ms).
- `ChildWindowFromPointEx` must not use `CWP_SKIPTRANSPARENT` (or must be replaced by `RealChildWindowFromPoint`) because parked windows are `WS_EX_TRANSPARENT`.
- Terminal pointer interaction and ListView/RichEdit pointer-driven selection need MicroWarp (S3 decides) or are documented unsupported; keyboard fallbacks exist for ListView.
- Text input into winit-based apps (including future WindowBridge-on-WindowBridge) is not possible by messages.
- The learned-profile cache key (exe, class) is sufficient; add an `input_kind` dimension (mouse, wheel, key, text, modifier) because the same app can differ per input kind (Terminal: wheel yes, click no).

## Spec changes proposed — applied to `docs/specs` on 2026-11-06 (see the spec diffs; quoted "current text" below is historical)
1. `02 §2`, modifiers bullet. Current text:
   > - Modifiers: apps read them with `GetKeyState`, which posted messages don't change, so Ctrl+C
   >   arrives as "c". ⚠ S2 tests `AttachThreadInput` + `SetKeyboardState` on a sacrificial worker thread
   >   with a 50 ms timeout (AttachThreadInput to a hung thread can hang the caller). Where it fails,
   >   shortcuts for that app class are documented as unsupported or need `MicroWarp` (`§6`).

   Replace with:
   > - Modifiers: apps read them with `GetKeyState`, which posted messages don't change, so Ctrl+A
   >   arrives as "a" (S2: confirmed in every tested app; posting `WM_KEYDOWN VK_CONTROL` does not help). Default: on a
   >   sacrificial worker thread `AttachThreadInput(worker, target_thread)`, `GetKeyboardState`, set the
   >   modifier bits (generic and L/R variants), `SetKeyboardState`, post the key messages, hold ≥ 40 ms, restore
   >   the saved state, detach (50 ms ready-timeout; ~0.4 ms attach, ~60 ms total). **Never when the target
   >   thread owns the foreground window** (shared queue → would change the user's real key state). S2: worked in GDI,
   >   winit, Edit, RichEdit, Explorer, Chromium and Windows Terminal; no Ctrl/Shift/Alt change in `GetAsyncKeyState`
   >   in 992 injections. It does not emulate mouse-button state (ListView/RichEdit still ignore posted drags).

2. `02 §2`, text rule. Current text:
   > - Text → `WM_CHAR` per UTF-16 unit (surrogate pairs in order). The printable key's `WM_KEYDOWN` is
   >   **not** posted: the target's `TranslateMessage` would generate a second, wrongly-cased `WM_CHAR`.

   Replace with:
   > - Text → `WM_CHAR` per UTF-16 unit (surrogate pairs in order). The printable key's `WM_KEYDOWN` is
   >   **not** posted: the target's `TranslateMessage` would generate a second, wrongly-cased `WM_CHAR` (S2: `Hhélllloo`).
   >   Verified for GDI/Edit/RichEdit/Chromium/Windows Terminal (InputSite child) incl. `Héllo ✓ 漢字 😀`. winit-based apps ignore
   >   `WM_CHAR` without a preceding key event: text into them is unsupported (VK_PACKET, `WM_UNICHAR`, `WM_IME_CHAR` posts also fail).

3. `02 §3`, NestedWin32 route and table order. Current text:
   > | `NestedWin32` | ≥ 2 visible classic child controls (...) | for each pointer event descend with `ChildWindowFromPointEx(CWP_SKIPINVISIBLE \| CWP_SKIPDISABLED \| CWP_SKIPTRANSPARENT)` to the leaf; `MapWindowPoints(root, leaf)`; post to the leaf. Keyboard → `GetGUIThreadInfo().hwndFocus` after `WM_ACTIVATE(WA_ACTIVE)` to the top-level. Never call `SetForegroundWindow` while routing input (...) |

   Replace the route cell with:
   > for each pointer event descend with `RealChildWindowFromPoint` (repeat until it returns the same window; **not** `CWP_SKIPTRANSPARENT`: a parked AlphaGhost window is `WS_EX_TRANSPARENT` and the flag makes the descent return the parent) to the leaf; `MapWindowPoints(root, leaf)`; post to the leaf. Keyboard → `GetGUIThreadInfo().hwndFocus` (no `WM_ACTIVATE` needed in S2; activation messages changed nothing). Known gaps: `SysListView32` click-select and RichEdit drag-select ignore posted mouse input (keyboard navigation works). Never call `SetForegroundWindow` while routing input (...)

   And add under the table: "Evaluate the class column first (Chromium/`Chrome_WidgetWin_1` has `WS_EX_NOREDIRECTIONBITMAP` and is `SingleCanvas`), then the XamlHosted signature."

4. `02 §3`, XamlHosted row, route cell. Current text:
   > post to the input-site child found by `RealChildWindowFromPoint`; WPF → top-level. ⚠ S2: expected weakest tier

   Replace with:
   > keyboard and wheel → the `Windows.UI.Input.InputSite.WindowClass` descendant (found by class; `RealChildWindowFromPoint` returns only the content-bridge); the top-level ignores keys. Pointer clicks/drags do not reach Windows Terminal at all (S2) → pointer is ViewOnly for Terminal; Explorer is DirectUI: use the NestedWin32 route. WPF not measured.

5. `02 §4`, double-click bullet. Current text:
   > - Synthesize `WM_LBUTTONDBLCLK` for classes with `CS_DBLCLKS` when two downs fall within
   >   `GetDoubleClickTime()` and the double-click rectangle.

   Replace with:
   > - Synthesize `WM_LBUTTONDBLCLK` (down, up, **dblclk**, up) only for classes with `CS_DBLCLKS` (check `GetClassInfoEx` of the leaf; GDI/Edit/DirectUI honoured it) when two downs fall within `GetDoubleClickTime()` and the double-click rectangle. Otherwise post down/up/down/up (winit and Chromium: two clicks; Chromium derives `dblclick` itself).

6. `02 §4`, add after the `WM_MOUSELEAVE` bullet: "Apps that re-arm `TrackMouseEvent` receive one system-generated `WM_MOUSELEAVE` per posted `WM_MOUSEMOVE` (S2: 60/60 at 0-33 ms gaps); post moves only while the pointer is in the PiP and moving, ≤ 60 Hz."

7. `02 §5`, escalation rule. Current text:
   > - No effect is not proof of failure — clicking empty space does nothing. Escalate only after
   >   **3 no-effect clicks at ≥ 3 distinct points within 10 s** while the window is otherwise rendering.

   Replace with:
   > - No effect is not proof of failure — clicking empty space does nothing (S2: 20/20 blank-canvas clicks "no effect"; the rule would escalate at click 3) and an animated window shows an "effect" for every click (20/20, 6-46 ms). Do not escalate on no-effect alone: escalate only when the posted-to leaf is a known interactive class (or the app accepted this input kind before) and 3 such clicks at ≥ 3 points produced no effect, and never use dirty tiles as the signal on a continuously animating window. Observed click→dirty-tile latency 7-39 ms (Chrome p50 12 ms, GDI p50 30 ms): 80 ms stays.

8. `02 §5`, learned-profile key. Current text: "Cache `app_profiles.json`, keyed by (exe path, top-level class): `{input_profile, park_strategy, ...}`". Replace `input_profile` with `input_profile: {mouse, wheel, key, text, modifier}` (per input kind, e.g. Terminal: wheel=InputSite, mouse=ViewOnly).

## Not measured / open
- VS Code (Electron): not run (not installed under `Program Files`; spike scope marked optional).
- Edge: run, but results are inconsistent (parked all F; visible mixed) and not diagnosed; Chrome is the Chromium reference.
- Chrome wheel: delivered 16/16 in a controlled run (window under or away from the cursor: no cursor dependence; cursor parked at 1920,1080 by Barrier) and in the first full run, but 0/18 in the final matrix after the click/double-click/drag cases: unresolved ordering effect (suspect leftover selection/capture state). Chrome parked single click lost 3/3 while double-click/text/keys worked.
- Explorer parked modifiers (harness error after the 6th case; visible modifiers measured); Explorer `top` route, WPF, elevated targets (UIPI), Alt/WM_SYSKEY paths, IME composition, per-monitor DPI conversion, and `SendMessage` vs `PostMessage` beyond the ListView were not measured.
- ListView / RichEdit pointer gap: mechanism inferred (DragDetect / physical-button polling), not proven.
- The one foreground change to our own fixture window is unexplained.
- Statistics are small by design (matrix of scripted cases, 12-20 repeats only for timing); GDI Button latency is confounded by the pressed-state visual lasting less than one capture.

## Cleanup (verified)
`restore-all` returned an empty journal at the end of every run and at the end (`journal_remaining: 0`); all fixtures/cover windows, the throwaway Chrome/Edge processes (profile paths removed), the Explorer window + temp folder, the Terminal windows and their `conin_probe` children were closed; no `wb-s2*` window or process remained; `%TEMP%\wb-s2`, `wb-s2-explorer`, `wb-s2-chrome`, `wb-s2-edge` deleted (no safety block). The probe reuses `wb-s1-owned.json` / `wb-s1-journal.json` from the S1 tooling (overwritten with S2's HWNDs; journal left empty). One crash in the middle of the work (a background shell that was killed) left a cover window and an Explorer window of ours, which `cleanup.py` closed by owned-HWND list.
