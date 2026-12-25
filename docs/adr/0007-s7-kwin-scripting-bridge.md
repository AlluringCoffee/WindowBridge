# ADR 0007 — S7: KWin scripting bridge (drag events, generated one-shot scripts, layer-shell strip, PiP placement)

Status: **Measured, decided**; interactive-drag delivery **needs the user** (implemented, not faked)
Date: 2026-11-06 · Spike code: `spikes/kde-probe` (`src/kwin.rs`, `src/s7.rs`, `src/wl.rs`, `kwin/edge-probe.js`) · Evidence: `docs/evidence/M1/S7/` (`result.json`, `rows.json`, `notes.md`)
Machine: linux-ai — KWin 6.8.2, Wayland, DP-2 3440x1440 scale 1.

## Context
`01 §8` (Linux) assumes a KWin script that reports drag start/finish and the cursor over D-Bus (`callDBus`), and that the agent drives KWin by generating small scripts (`loadScript` → run → unload, as `kdotool` does). `01 §7` assumes keep-above/position of PiP windows through that bridge, and `01 §8` a wlr-layer-shell drop strip with an empty input region. S7 measures latency and reliability of these mechanisms.

## Options
| # | Option |
|---|---|
| A | persistent KWin script with signal handlers + `callDBus` to the daemon (events), generated one-shot scripts for actions (commands) |
| B | `kdotool`-style per-action scripts only (no persistent watcher) |
| C | KWin D-Bus methods without scripting (`org.kde.KWin /KWin`) — has no window-property setters for arbitrary windows, not evaluated further |

## Method
- Probe = Rust (zbus 5 blocking) service **`io.windowbridge.KdeProbe`** at `/io/windowbridge/KdeProbe`, one method `Report(kind: s, payload: s)`; it timestamps on entry (`CLOCK_REALTIME`, µs, same clock as the script's `Date.now()`) and queues events. All JS→daemon traffic is **strings only** (numeric type mapping of `callDBus` is ambiguous), payload = JSON.
- Script loading: write JS to `/run/user/1000/wb-kde-probe/<unique>.js` → `org.kde.kwin.Scripting.loadScript(path, pluginName)` (returns integer id) → `org.kde.kwin.Script.run()` on **`/Scripting/Script<id>`** (Plasma 6 object path) → report → `unloadScript(pluginName)` → `isScriptLoaded` checked afterwards. I deliberately do **not** call `Scripting.start()`: it starts every loaded-but-idle script, including other people's.
- Window selection in every generated script: `workspace.windowList()` filtered by **exact caption AND pid** of a fixture we launched (`wb-s5-fixture-1`). Nothing else is ever written. Passive watcher reports other windows only as `<other>` (no titles).
- Watcher `kwin/edge-probe.js`: hooks `workspace.windowAdded`/`windowRemoved`, each normal window's `interactiveMoveResizeStarted/Finished`, `frameGeometryChanged(old)` (reported for fixtures and during interactive moves, with `workspace.cursorPos`).
- Latency test: watcher loaded; 100 moves of the fixture, each by its own generated one-shot script (x = 100+7i), 30 ms apart; latency = receive timestamp − the watcher's `Date.now()` in the matching `frameGeometryChanged` report. Plus a burst: one script does 100 synchronous `frameGeometry` assignments.
- One-shot test: 50 runs, each sets geometry, keepAbove, opacity, skipTaskbar (alternating values), reads the properties back inside the script and reports them; compared with the request. Timestamps: file write start, `loadScript` return, `run` return, report receipt, `unloadScript` return.
- Placement: `placeRight(yRatio)` script puts the fixture's frame at `x = output.right − width`, `y = output.top + yRatio·(output.height − height)`, `keepAbove = true`; verified by a **separate** read-only script 150 ms later, for yRatio 0, .25, .5, .75, 1.
- Strip: raw `wayland-client` + `wayland-protocols-wlr`: `zwlr_layer_shell_v1` (bound v5), layer `overlay`, namespace `wb-drop-strip-probe`, size 25x0, anchor right|top|bottom, exclusive zone −1, keyboard interactivity none, **empty `wl_region` set with `wl_surface.set_input_region` before the first commit**, ARGB8888 buffer `0x80803300` (premultiplied 50 % orange), held 2 s, then unmapped (null attach) and destroyed. While mapped, a read-only KWin script lists windows of width 25 / namespace `wb-drop-strip` to see how KWin classified it.

## Measured data

### 1. Script → daemon delivery latency (watcher, `latency/`)
Script `Date.now()` has 1 ms resolution, so values are ±1 ms; small negatives are quantisation, not time travel.

| Test | n | min | p50 | p90 | p99 | max | mean |
|---|---|---|---|---|---|---|---|
| `frameGeometryChanged` report, 1 move per script (ms) | 100/100 delivered | −0.14 | 0.44 | 0.95 | 1.09 | 1.10 | 0.45 |
| move statement → signal handler, script-side (ms) | 100 | 0 | 0 | 1 | 1 | 1 | 0.17 |
| burst: 100 synchronous moves, delivery of each report (ms) | 100/100 delivered | −0.36 | 0.37 | 0.74 | 0.89 | 0.93 | 0.31 |

Burst: first report arrived 5.3 ms and the last 14.5 ms after the Rust side started the burst script (includes file write, load, run, and 100 reports). No report lost, none reordered.

### 2. Generated one-shot script (50 runs, `oneshot/`)
| Interval (ms) | min | p50 | p90 | p99 | max | mean |
|---|---|---|---|---|---|---|
| write → `loadScript` returned | 0.25 | 0.28 | 0.50 | 1.39 | 1.39 | 0.35 |
| `loadScript` → `run` returned | 0.54 | 0.58 | 0.91 | 2.00 | 2.00 | 0.67 |
| **write → effect confirmed (report received)** | 0.80 | **0.86** | 1.22 | **3.38** | 3.38 | 1.01 |
| write → `unloadScript` returned | 0.87 | 0.96 | 1.37 | 4.25 | 4.25 | 1.15 |

Reliability: **50/50 confirmed with read-back equal to the request** (x, y, keepAbove, skipTaskbar, opacity), 0 errors/timeouts, 0 scripts still loaded after unload (`isScriptLoaded` false each time; `busctl tree` shows only `/Scripting` at the end). The same technique ran ~80 more times during S5 (each ghost phase = up to 2 scripts) and the S7 latency/placement tests (~110) without a failure. The fixture was restored to its pre-test geometry/flags.

Note: the read-back inside the same script reflects KWin's compositor-side state immediately (geometry set programmatically is applied at once); the independent read-back of the placement test confirms it persists.

### 3. PiP placement + keepAbove (`place/`)
Fixture 640x388 (frame) on 3440x1440: y-ratio 0 → (2800, 0); .25 → (2800, 263); .5 → (2800, 526); .75 → (2800, 789); 1 → (2800, 1052). **5/5** equal to the expected values on independent read-back, keepAbove true. Place → confirmation 2.0–5.9 ms. Restored afterwards.

### 4. Layer-shell drop strip (`strip/`)
- `zwlr_layer_shell_v1` v5 advertised; surface **accepted**: `configure` came back after 0.29 ms with **25 x 1440**; not closed by the compositor during the 2.01 s hold; unmapped and destroyed cleanly.
- KWin's own view mid-hold (read-only script): a window at **x=3415, y=0, w=25, h=1440** (flush right edge), `layer = 9` (highest managed layer; I infer it is the OSD/overlay layer from KWin's layer enum order, not from source), `skipTaskbar = true`, not dock-typed, `keepAbove` false, opacity 1. The surface is listed by `workspace.windowList()` under the probe's resource class (`kde-probe`), **not** under the layer-shell namespace — so a generated script must find the strip by geometry/pid, not by namespace.
- Click-through: the empty input region was set via `wl_surface.set_input_region` before the first commit (protocol-level: the request was sent without error and the compositor kept the surface). There is no read-back of the input region in the protocol; **the human click-through check is still outstanding** (needs the user: see below).

### 5. Watcher API surface and events (`watch/`, `watch-api/`)
On KWin 6.8.2 all of these exist on a normal window: `interactiveMoveResizeStarted`, `interactiveMoveResizeFinished`, `interactiveMoveResizeStepped`, `frameGeometryChanged`, `move`/`resize` (booleans), `workspace.cursorPos`, `workspace.windowAdded`; `registerShortcut` exists (not exercised: it would create a persistent global-shortcut entry in the user's config). Starting/stopping a new fixture produced `window_added` (caption already available at that moment) and `window_removed`, 0.5 ms median delivery. The watcher hooked 5 existing windows without modifying any. `interactiveMoveResizeStarted/Finished` have **not** been observed firing (needs a human dragging a window).

## Decision
1. **Option A is confirmed**: persistent watcher script for events (`callDBus`, strings only), generated one-shot scripts for actions. Delivery < 2 ms p99, round trip ≈ 1 ms p50 / 3.4 ms p99, 0 failures in 50 + 100 + 5 measured runs and ~80 more during S5. Latency is not a design constraint; the 125 Hz cursor sampling of `01 §8` can be driven from `frameGeometryChanged` + `cursorPos` without polling.
2. Run generated scripts with **`/Scripting/Script<id>.run()`**, never `Scripting.start()`.
3. Select our windows by `internalId` (UUID, from the first report) once known; before that by caption+pid. PiP windows will use `app_id = io.windowbridge.pip` (`resourceClass`/`desktopFileName`) — not yet verified in S7 (the fixture was used as the PiP stand-in).
4. The drop strip is feasible as specified (overlay layer-shell surface, 25 px wide, right edge, empty input region) and costs ~0.3 ms to configure; find it in scripts by geometry, not namespace.
5. Hotkeys via `registerShortcut` remain **unverified**; defer to M8 with an explicit "this adds a shortcut entry to the user's KDE config" note, or use the portal GlobalShortcuts API.

## Consequences
- The bridge needs no polling and no sockets; the agent owns the D-Bus name and the script lifetime. Always unload in `Drop`/`finally`; generated script files go to `$XDG_RUNTIME_DIR/windowbridge/`.
- Every script must repeat the window-identity guard (caption+pid or UUID): a script that mis-selects can affect the user's real windows.
- Millisecond `Date.now()` is the script-side clock; cross-machine latency numbers must not rely on sub-ms script timestamps.
- Because `workspace.windowList()` lists the strip under the creating binary's class, drag-detection scripts must exclude it (e.g. by pid or by `w.frameGeometry.width == strip_width`).

## Spec changes proposed — applied to `docs/specs` on 2026-11-06 (see the spec diffs; quoted "current text" below is historical)

**1. `01_SYSTEM_ARCHITECTURE.md §8`, Linux.** Quote:
> `- Agent → KWin actions (place PiP, keepAbove, ghost/unghost, restore geometry): generate a small
>   script, `org.kde.kwin.Scripting.loadScript(path, name)`, run, unload — the technique `kdotool` uses
>   (use it as reference implementation).`

Replace with:
> `- Agent → KWin actions (place PiP, keepAbove, park/unpark, restore geometry): generate a small script, `org.kde.kwin.Scripting.loadScript(path, name)` → `Script<id>.run()` on `/Scripting/Script<id>` (never `Scripting.start()`, which would start other loaded scripts) → wait for the script's `Report` → `unloadScript(name)` (S7: 50/50 reliable, write→confirmed 0.9 ms p50 / 3.4 ms p99). Scripts must select windows by UUID or exact caption+pid. All `callDBus` arguments are strings (JSON payloads); JS numbers have ambiguous D-Bus types.`

**2. `01_SYSTEM_ARCHITECTURE.md §8`, Linux.** Quote:
> `- KWin script `windowbridge-edge` (Plasma 6 API): on `workspace.windowAdded` connect each normal
>   window's `interactiveMoveResizeStarted` / `interactiveMoveResizeFinished`; during the move read
>   `workspace.cursorPos` on `frameGeometryChanged`; report start/arm/finish to the agent with
>   `callDBus("io.windowbridge.Agent", "/io/windowbridge/Agent", "io.windowbridge.Agent", "DragFinished", window.internalId.toString(), x, y)`.`

Replace the `callDBus(...)` sentence with:
> `report start/arm/finish with `callDBus("io.windowbridge.Agent", "/io/windowbridge/Agent", "io.windowbridge.Agent", "Report", kind, jsonString)` — string-typed arguments only (S7). Measured delivery of `frameGeometryChanged` reports to the agent: p50 0.44 ms, p99 1.1 ms (±1 ms clock resolution), 100/100 delivered, also under a 100-event burst. The signals `interactiveMoveResizeStarted/Finished/Stepped`, `frameGeometryChanged`, `workspace.cursorPos` exist on KWin 6.8.2; real drag delivery is verified in M8 (needs a human).`

**3. `01_SYSTEM_ARCHITECTURE.md §8`, Linux "Hotkey fallback".** Quote:
> `- Hotkey fallback `Meta+Alt+←/→`: registered by the same KWin script with `registerShortcut`,`

Append:
> `(S7: `registerShortcut` exists but creates a persistent shortcut entry in the user's KDE config and was not exercised; decide in M8 between this and the portal GlobalShortcuts API.)`

**4. `01_SYSTEM_ARCHITECTURE.md §8`, Linux "Drop strip".** Quote:
> `- Drop strip: wlr-layer-shell overlay surface (KWin supports it) anchored to the KVM edge, empty
>   input region, mapped only during a drag.`

Append:
> `S7: KWin 6.8.2 accepts it (zwlr_layer_shell_v1 v5; 25x0 anchored right|top|bottom, exclusive zone −1, keyboard interactivity none): configure arrives in 0.3 ms with the full output height, it is listed by `workspace.windowList()` (class of the creating binary, not the layer namespace) at the output edge. The human click-through check is still open.`

## Needs the user (S7)
1. **Interactive drag events.** Run on linux-ai (user at the machine):
   ```
   ~/src/windowbridge/spikes/kde-probe/scripts/fixture.sh start 7 --caret --barcode      # prints "wb-s5-fixture-7 <pid>"
   systemd-run --user --collect --pipe --wait -- ~/src/windowbridge/spikes/kde-probe/target/release/kde-probe \
     s7-watch --secs 40 --script ~/src/windowbridge/spikes/kde-probe/kwin/edge-probe.js --out ~/wb-evidence/S7/drag
   ```
   During the 40 s: drag the `wb-s5-fixture-7` title bar with the mouse towards the right screen edge and release; then drag it a second time and release in the middle. Expected output: `drag_start`, many `geom` (with `moving:true` and the cursor), `drag_finish`; record latency of `drag_finish` and what `cursor` is at the right edge (is it < 3440? does Deskflow/Barrier grab it?). Afterwards `fixture.sh stop 7`.
2. **Click-through check of the strip.** Start any fixture, run `kde-probe s7-strip --out ~/wb-evidence/S7/strip2` (it shows the strip for 2 s) while the user clicks on a visible fixture button/window area **under the strip** at the right edge (e.g. the fixture placed against the right edge by `s7-place`). The click must reach the window below; log with `--input-log`.
3. No sudo is required for anything in S7.
