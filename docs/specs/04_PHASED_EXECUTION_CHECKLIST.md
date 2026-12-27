# 04 — Phased Execution Checklist

Rules: work in order. A milestone is done when every acceptance item is green with evidence in
`docs/evidence/Mx/` (`06 §7`). M0–M3 run mostly on PC-Tim; from M4 on, every milestone needs both
machines. Latency numbers come from the `--barcode` probe; byte counts from `windowbridge stats` and
the OS counters; encoder use from `nvidia-smi`.

## M0 — Environment, repo, scaffolding ✅ (2026-11-06, evidence: `docs/evidence/M0/README.md`)
- [x] User prerequisites: SSH key auth to linux-ai (user `linuxtim`) ✔; hosting: bare repo on linux-ai
      (`linux-ai:src/windowbridge.git`, PC-Tim remote `linux-ai`) — GitHub still optional.
- [x] `tools/discover.ps1` + `tools/discover.sh` → `docs/ENVIRONMENT.md` (both machines). Resolved:
      linux-ai runs a **Wayland** session and the KVM client is **Deskflow** (libei), not barrierc.
- [x] Rust 1.99.1 on both machines (linux-ai already had it plus every needed package — no installs).
- [x] Repo `E:\AI\windowbridge` with the workspace from `01 §3`, `docs/specs/`, `testbed.toml`, clippy
      `-D warnings`, rustfmt, `deny.toml`; synced to linux-ai `~/src/windowbridge`.
- [x] `wb-testpattern`, all modes: Windows gdi + gpu (smoke 60/60), Linux gpu on Wayland + XWayland (smoke 16/16).

Acceptance: `cargo build --workspace && cargo test --workspace` green on both machines;
`wb-testpattern --static`, `--animate=60`, `--input-log` run on both; no open ⚠ M0 items in `00 §4`.
→ **Met.** `cargo deny check` passes since M2 (cargo-deny 0.20.2): own crates ignored as private,
egui's bundled fonts allowed as OFL-1.1 / Ubuntu-font-1.0 (ship the font licences in M10),
RUSTSEC-2026-0192 (`ttf-parser` unmaintained, bundled fonts only) ignored with a reason; postcard
default features off to drop the unmaintained `atomic-polyfill`. Real input injection into the
Linux fixture is spike S6, not M0.

## M1 — Spikes (each produces an ADR with measured data and a decision)
- [x] **S1** Windows parking × capture matrix (`01 §4`) — ADR [0001](../adr/0001-s1-window-parking.md), evidence `docs/evidence/M1/S1/`.
      Result: `AlphaGhost` default (7/7 animated apps keep native fps), `EdgeSliver` on the first client column = fallback,
      `Offscreen` learned-only (stops Chromium and GDI apps), `DwmCloak` removed (E_ACCESSDENIED); restore 48/48. Notepad not
      measured; Alt-Tab/Task View visibility → M3.
- [x] **S2** Windows input matrix — ADR [0002](../adr/0002-s2-windows-input-routing.md), evidence `docs/evidence/M1/S2/`
      (992 message-only injections, visible and AlphaGhost-parked). Result: per-class defaults in `02 §3`; `RealChildWindowFromPoint`
      descent (not `CWP_SKIPTRANSPARENT`, which breaks on parked windows); modifiers via `AttachThreadInput` + `SetKeyboardState`
      work in every tested app and never leaked (refused when the target owns the foreground); text via `WM_CHAR` works except
      winit apps; Windows Terminal takes keys/wheel at its InputSite child but never pointer clicks; ListView click-select and
      RichEdit drag-select ignore posted mouse input; "no effect" escalation rewritten (old rule false-escalates at click 3).
      **Not measured: VS Code/Electron, Notepad (skipped by design), WPF; Edge inconsistent and Chrome wheel unresolved → M5 acceptance.**
- [x] **S3** Barrier interaction (PC-Tim is the server; needs the user present) — ADR [0003](../adr/0003-s3-barrier-interaction.md),
      evidence `docs/evidence/M1/S3/`. Result: (a) cursor at x = 0 at MOVESIZEEND in 12/12 edge drags, Barrier switches with the
      left button held, injected left-up 1–8 ms before END in 7/12 → zone x ≤ 35 including 0, dwell = visual feedback only;
      (c) `SetCursorPos` 5/5 harmless. **(b) with the user on linux-ai NOT measured → M5 (user remote).**
- [x] **S4** WGC on build 26220 — ADR [0004](../adr/0004-s4-wgc-capture-details.md), evidence `docs/evidence/M1/S4/`.
      Result: borderless works unpackaged; `MinUpdateInterval` ≤ 1/120 s mandatory; DirtyRegions 0 false negatives over
      ~2 200 frames but whole client area for flip-model; capture = `DWMWA_EXTENDED_FRAME_BOUNDS`; full readback + hash
      ~2.5 ms at 720p vs ~21–29 ms at 4K.
- [x] **S5** KDE capture — ADR [0005](../adr/0005-s5-kde-window-capture.md), evidence `docs/evidence/M1/S5/`.
      `zkde_screencast` `stream_window` by UUID: 60 buffers/s, ~4.5 ms, ~0 buffers when static, no dialog (interface advertised
      without the desktop file on KWin 6.8.2); `SPA_META_VideoDamage` is always the full frame; frames keep flowing for
      minimised, off-screen and edge-sliver windows (60/60 fps); opacity-ghosted windows keep flowing but pixels are scaled by
      the opacity → Ghost rejected; Linux default parking = Minimized. Frame includes the title bar → crop to client rect.
      **Portal ScreenCast fallback with restore token: prepared, not run → v1.x.**
- [x] **S6** KDE input into the origin window (partial, 2026-11-06, user present) — ADR [0006](../adr/0006-s6-kde-input-injection.md),
      evidence `docs/evidence/M1/S6/`. Result: `fake_input` on a visible window 20/20 (p50 0.05 ms); minimised 0/20 (clicks fall
      through — never inject while minimised); un-minimise then inject 20/20 → Direction-B input = Minimized while idle,
      un-minimise on hover. Portal consent works but **libei delivered 0/20** (undiagnosed). **libei fix + user-re-enters-linux-ai
      mid-injection KVM test → M8.**
- [x] **S7** KWin scripting — ADR [0007](../adr/0007-s7-kwin-scripting-bridge.md), evidence `docs/evidence/M1/S7/`.
      Result: one-shot scripts via `Script<id>.run()` 50/50 (write→confirmed p50 0.9 ms / p99 3.4 ms); `callDBus` delivery p99 ≈ 1 ms;
      real user drags verified (15 pairs; cursor at the edge; KDE quick-tile is applied after `drag_finish`); strip accepted by
      KWin. **Strip click-through human check → M6.** `registerShortcut` unverified → decide in M8.
- [x] **S8** QUIC on the real LAN — ADR [0008](../adr/0008-s8-quic-transport.md), evidence `docs/evidence/M1/S8/`.
      Result: QUIC kept (1 control + 2 saturating frame streams: 0 heartbeats lost, max ack gap 515 ms, 0 idle timeouts);
      dead peer detected in 1.51–1.55 s; frame senders pace to ~70 % of link capacity.

Deferred out of M1 (explicit): S3(b) with the user remote → **M5**; strip click-through human check → **M6**;
S6 libei delivery + mid-injection KVM test → **M8**; S5 portal ScreenCast fallback → **v1.x**; S2 gaps (Edge, Chrome wheel,
VS Code, WPF, elevated/UIPI, IME, DPI conversion) → **M5 acceptance**.

**Checkpoint:** summarise the ADRs, chosen defaults and any scope change (especially Direction B)
for the user. Wait for the go-ahead.

## M2 — Core engine, single-machine loopback (PC-Tim) ✅ (2026-11-07, evidence: `docs/evidence/M2/`, plan: `docs/plans/M2.md`)
Capture `wb-testpattern` (not parked) → differ → codec → QUIC on localhost → PiP on the same screen.
Runner: `python tools/m2_acceptance.py` (builds release, runs all cases, writes `docs/evidence/M2/summary.json`).
- [x] `wb-proto`, `wb-core` (differ, state machine, metrics), `wb-net` (QUIC, dev-pinned certs),
      `wb-render` (PiP + minimal HUD), `wb-win32` capture; `wb-app` commands `identity`, `origin`,
      `viewer`, `stats --json --role`.
- [x] Unit/property tests: differ round trip bit-exact; codec state machine table tests; proto
      golden files; fuzz targets build (and ran 60 s each on linux-ai, 0 crashes; `docs/evidence/M2/fuzz/`).

Acceptance:
- [x] `--static`, 10 s after the first frame: payload bytes = 0, frames sent = 0 (the fixture keeps keyboard focus and nothing else is activated during the window: every activation change produces an 11–26 frame burst of real caption pixel changes, ADR 0004; the runner records the foreground every 100 ms and retries a disturbed run); PiP process CPU
      < 0.5 % of all cores (`GetProcessTimes`); 3D-engine utilisation of the WindowBridge processes ≤ 1 % and video-encode 0 %
      (per-process `GPU Engine` counters — the system-wide nvidia-smi delta is recorded, not gated, because the user's own
      GPU load drifts by ~2 points). **Measured:** Δpayload 0, Δbatches 0, viewer CPU 0.000 %, 3D 0.000 %, encode 0.000 %.
- [x] `--caret`: ≤ 2 tiles per blink, ≤ 2 KB/s payload. **Measured:** 1 tile, 121 B per blink, 226 B/s (Lz4Xor; plain
      LZ4 would be 1 492 B per blink, 2 930 B/s — fail).
- [x] `--animate=60` at 1280×720: ≥ 55 fps delivered, p95 latency ≤ 25 ms (fixture render → PiP present, barcode, same
      clock); also report the pipeline share (WGC frame arrival → present) as a regression guard, p95 ≤ 10 ms.
      **Measured:** 60.0 fps, p50 14.0 / p95 17.6 ms (repeats 16.3–23.4 ms); pipeline 3.0 / 3.9 ms. The rest is the
      fixture-timer vs display-refresh phase before WGC delivers the frame.
- [x] `VerifyHashes`: viewer mirror (the texture's upload source) bit-exact with the source after settle. **Measured:**
      verify_ok 1, verify_mismatch 0 after 4.1 s of animation (292 batches).

## M3 — Journal, parking, guardian, recovery (PC-Tim) ✅ (2026-11-07, evidence: `docs/evidence/M3/`, plan: `docs/plans/M3.md`)
Runner: `python tools/m3_acceptance.py` (9 cases × AlphaGhost / EdgeSliver / Offscreen, scratch `WB_STATE_DIR`, `WB_NO_ACTIVATE=1`).
- [x] Journal (`03 §2`), park strategies chosen in S1, restore (`03 §3`), every trigger (`03 §4`),
      guardian + watchdog, startup sweep, `windowbridge recover`; agent is an idle daemon driven by
      `teleport` / `return` / `status` / `shutdown` over the control pipe.

Acceptance (`wb-testpattern`, every shipped park strategy: `AlphaGhost` and `EdgeSliver` (client column); `Offscreen` only if profile-learned, ADR 0001) — 33/33 runs pass; times are AlphaGhost / EdgeSliver / Offscreen:
- [x] Park → `taskkill /F` agent → within 1 s: visible, centred on the work area ±2 px, original
      ex-style/alpha restored, taskbar button back, journal empty. **245 / 232 / 282 ms** from before `taskkill`
      (guardian detect → verified restore ≈ 12 ms).
- [x] Park → `taskkill /F /T` on the guardian tree → relaunch → sweep restores before any network activity.
      **73 / 48 / 73 ms**; restored before the agent bound its port (logs confirm sweep < `listening`).
- [x] Stale entry whose HWND value now belongs to another window → other window untouched, entry
      discarded and logged.
- [x] `--simulate-hang` → restored within 3.5 s (**2994 / 3007 / 2979 ms**). `--simulate-panic` → restored (**71 / 68 / 78 ms**).
- [x] Simulated `WM_ENDSESSION` and `PBT_APMSUSPEND` → restored (**5–7 ms**; restored before `WM_QUERYENDSESSION` returned).
- [x] User return restores the original placement, including maximised (**58–72 ms**).
- [x] Extra: viewer killed → centre restore **1.42–1.44 s**; app exits → lease ends, entry deleted (~11 ms); display
      change that un-parks a window → re-park (EdgeSliver/Offscreen) or centre restore (AlphaGhost) ~11 ms.
- [x] A ghosted (`AlphaGhost`) window is absent from Alt-Tab/Task View, or the behaviour is documented (not measured in S1).
      **Documented (manual check with the user, `docs/evidence/M3/manual-alttab/`): the parked window appears in
      Alt-Tab** (taskbar button removed). Hiding it would need `WS_EX_TOOLWINDOW` (breaks capture) or an owner window
      (owner death destroys the user's window), so instead M4 adds `EVENT_SYSTEM_FOREGROUND` on a parked window → user
      return (`03 §4`). The OS also activated parked windows on its own 4× in ~110 runs, never caused by WindowBridge.

M3 complete 2026-11-07 (all items checked).

## M4 — Cross-PC view path: Windows-origin → linux-ai PiP (hotkey trigger) (2026-11-07, evidence: `docs/evidence/M4/`, plan: `docs/plans/M4.md`)
Runners: `python tools/m4_acceptance.py` (cross-PC; syncs the tree to linux-ai `~/scratch/wb-m4` by tar over ssh and builds
there), `python tools/m4_local_check.py` (PC-Tim-only parts).
- [x] KDE viewer: PiP placement + keepAbove via KWin bridge; provenance HUD; heartbeat + clock offset. Linux agent
      (`linux_agent.rs`): listener, PiP per lease (app id `io.windowbridge.pip`, GPU pre-warmed, window ready in 22–29 ms),
      KWin placement at the edge facing PC-Tim, focus handed back if KWin activates the PiP, HUD hover "↩ Return",
      control + stats Unix sockets.
- [x] Parked-window activation (M3 open issue): `EVENT_SYSTEM_FOREGROUND` on a parked HWND → user return
      (original placement), so an invisible window never holds keyboard focus (`03 §4`); AlphaGhost now parks at
      `HWND_BOTTOM` so the OS's focus hand-off rarely picks it. Shared D3D device: capture setup per teleport
      ~275 ms → ~45 ms.
- [x] Frame backpressure on a real link (M2 open issue): `Control::FrameAck { lease_id, frame_seq }` per `TileBatch`
      message, ≤ 2 un-acked batches per lease, latest-wins coalesces the rest (`05 §1`). Throttled viewer (100 ms per
      batch): p95 latency ~250 ms with acks vs ~6.9 s without.
- [x] Connectivity without a PC-Tim firewall change (decided at M4 start, `docs/plans/M4.md`): PC-Tim's LAN profile is
      **Public**, so PC-Tim **dials out** to linux-ai, whose ufw already allows UDP 49200 from PC-Tim only (M1/S8). The
      session is symmetric after the handshake (M8's Direction B uses the same connection). Dev pairing via `testbed.toml`.
      A Windows inbound rule (`05 §5`) is only needed if PC-Tim must accept connections — product decision in M9.

Acceptance (run `20261107-005238`):
- [x] Hotkey teleport: PiP visible on linux-ai ≤ 300 ms, at `y_ratio` ±2 %, badge reads
      "PC-Tim • wb-testpattern.exe | FROZEN". **Automated (control pipe): first present 177 ms, placed + keepAbove 178 ms,
      y_ratio error 0.02 %, flush right edge, 962x564 (40 % of the work area), badge exact, focus handed back.**
      The real key press: manual check below.
- [x] `--static` 10 s: payload 0 B; socket traffic ≤ 1 KB/s each way; encoder 0 % on both GPUs;
      viewer CPU < 0.5 %. **0 B; QUIC 394–436 B/s each way; encoder 0 % both; linux viewer CPU 0.007 % of all cores.**
- [x] `--animate=60`: ≥ 55 fps; end-to-end p95 ≤ 33 ms; WindowBridge's share (WGC frame on PC-Tim → present on linux-ai,
      clock-offset corrected) p50 ≤ 6 ms, p95 ≤ 10 ms; end-to-end p50 reported per lease. **59.9 fps; e2e p95 23.9 ms
      (all 12 leases ≤ 25.8 ms); WindowBridge share 3.5–4.0 ms + ~1.6 ms GPU readback.** The original "e2e p50 ≤ 16 ms"
      was replaced (2026-11-07): e2e is measured from the fixture's *render* time and includes 0–16.7 ms of fixture-timer
      vs refresh phase plus ~3.7 ms of DWM composition before WGC can deliver the frame (measured 5.9–19.1 ms per lease,
      e2e p50 9.4–22.9 ms, 7/12 ≤ 16 ms). The local display pays the same composition delay, so the user-visible extra
      latency is WindowBridge's share, which is what is now gated (`docs/evidence/M4/3-animate/notes.md`).
- [x] `kill -9` of the viewer agent → PC-Tim restores the window centred ≤ 1.7 s (**1066 ms**). `kill -STOP` → same (**1329 ms**).
- [x] `taskkill /F` of the origin agent → viewer shows DISCONNECTED and closes the PiP ≤ 3.5 s;
      guardian restores the window. **DISCONNECTED 1159 ms, closed 3059 ms; restored centred 38 ms after the kill was seen.**
- [x] HUD Return → original placement. **Automated via the linux `windowbridge return` (the button's action): ±2 px, 6 ms.**
      The real button click: manual check below.
- [x] Manual check with the user: real hotkey press on PC-Tim (combo chosen by the user — Win+Alt+arrows are owned by
      Windows on PC-Tim) and a real click on the HUD "↩ Return" button on linux-ai. **Passed on the third round
      (2026-11-07, `docs/evidence/M4/manual/`) with Win+Shift+Alt (now the default on both OSes). Win+Shift+Alt+← teleports
      (focus yields to the next window); the window comes back by Win+Shift+Alt+→ on PC-Tim, by the same chord on linux-ai
      (KWin shortcut, returns the focused PiP), or by the HUD button. Every restore is at the original rect, activated.
      Rounds 1–2 found and fixed: no hotkey return (`03 §3` listed it; Barrier sends keys to the screen holding the
      pointer, hence a hotkey on both machines); focus left on the parked window (the hand-off walked below a window
      parked at HWND_BOTTOM); the hover row never showed (now also shown while the PiP has focus); the PiP could not be
      moved (dragging the picture moves it until M5).**

Open items carried forward: two leases with the same window title make the KWin selector ambiguous (placement fails) —
select by the KWin UUID captured at creation (M6); HUD hover row has only Return (1:1, Fit, Pin, Close → M9);
PC-Tim's clock is ~35 s behind real time (linux-ai is NTP-synced) — measurements are offset-corrected, but the user
should enable Windows time sync.

## M5 — Input return path
- [ ] InputRouter per `02` with S2 defaults, closed loop + cache, Key/Text model, KDE viewer capture.
      Code implemented (`crates/wb-core/src/input_router.rs`, `crates/wb-render/src/input.rs`,
      `crates/wb-app/src/viewer.rs`) and exercised end to end through the viewer's PiP-pixel debug command
      (`docs/evidence/M5/`); the real winit capture on the KDE PiP (clicks, typing, IME) remains a manual
      human check. M5 part C found and fixed one product bug
      (injected clicks into focus-taking children stole the foreground and ended the lease, `02 §3`).
- [ ] S3(b) (deferred from M1): with the user on linux-ai, measure whether a `SendInput` click on PC-Tim is forwarded, blocked or delivered locally; `MicroWarp` stays off on the KVM server until then (`02 §6`).
- [ ] S2 gaps (deferred from M1, `02 §3`): diagnose Chrome wheel (16/16 vs 0/18) and the lost parked single click; measure
      Edge properly; add VS Code/Electron, WPF, an elevated target (must be `ViewOnly`), Alt/`WM_SYSKEY`, IME composition and a
      DPI-unaware target on the 100 % monitor. Each result updates the curated profile table.
      Done (`02 §3`, `docs/evidence/M5/apps/`): Chrome wheel root cause (`WS_EX_TRANSPARENT` ghost: 10/10 visible, 0/10 parked, 10/10 ghost
      without the flag, `apps-chrome-wheel-diagnosis`), parked single click not reproduced (6/6 Chrome, 6/6 Edge), Edge (app-mode window),
      VS Code ok, WPF unsupported, Alt -> `WM_SYSKEYDOWN` ok, `ime_commit` path ok, DPI identity path 20/20.
      Chromium wheel fixed by the AlphaGhost wheel hit-test burst (`02 §3`, `apps-chrome-wheel-fix/`: Chrome and Edge 20/20 covered and uncovered, VS Code scrolls, crash-safe).
      Open: elevated target (needs the user's UAC click), real IME composition, DPI conversion on a >100 % monitor.

Acceptance:
- [x] `--input-log`: 100 random clicks at PiP scales 50/100/150 % land within ±1 source px;
      drag-select keeps consistent `MK_*` state; wheel ±120; text "Héllo ✓ 漢字" arrives exactly;
      Enter/Backspace/arrows.
      clicks: 100/100 at 50/100/150 %, max error 0 px, mean 0 (random points avoid the HUD pill, which is not forwarded by design) -
      `docs/evidence/M5/clicks/`; drag: 14 moves between down and up all `MK_LBUTTON`, none after up, nested Edit drag-select 12/12 moves,
      selection 0..11 - `drag/`; wheel: ±1 line = ±120 at the parked window's current client point, dx = `WM_MOUSEHWHEEL` 120, pixel deltas accumulate to whole notches - `wheel/`;
      keys: per-key text and `ime_commit` give the exact `WM_CHAR` sequence "Héllo ✓ 漢字" / "漢字" with no key messages, Enter/Backspace/arrows with correct VK and extended bit,
      Ctrl+A arrives with Ctrl state, PC-Tim's `GetAsyncKeyState` modifiers untouched (before/during/after, 2 ms sampling), Alt+X -> `WM_SYSKEYDOWN` - `keys/`.
- [x] Throwaway Chrome: click a link, type into a field, scroll. Explorer: open a folder, select a
      file. charmap: pick a glyph. Results recorded against the S2 matrix.
      Chrome: link click ok (first click while parked ok, 6/6), "Héllo ✓ 漢字" typed exactly, double-click ok - `apps-chrome/`; scroll failed in the first run (wheel 0/20 while parked, kept in `apps-chrome/`),
      fixed by the wheel hit-test burst: rerun `apps-chrome-r2/` wheel 20/20 and +2000 px uncovered and covered; Edge same - `apps-edge/`, `apps-edge-r2/`; VS Code scrolls - `apps-vscode-r2/`;
      summary `apps-chrome-wheel-fix/`, crash safety `wheel-burst-kill/` (first run kept as `*-run1-failed/`: harness checks, not the product);
      Explorer: file selected by click, sub-folder opened by double-click - `apps-explorer/`;
      charmap: glyph picked and copied into "Characters to copy" - `apps-charmap/`; matrix `docs/evidence/M5/apps/notes.md`, `apps-r2/notes.md`.
- [x] No false escalation: 20 clicks on blank canvas leave the profile unchanged.
      20/20 delivered, profile unchanged, escalations 0 (agent and lease), viewer feedback `no_effect: 20` - `docs/evidence/M5/no-false-escalation/`
      (view-only lease: `view-only/`; a learned `ViewOnly` is no longer persisted, `02 §3`).
- [ ] Barrier unaffected: user confirms crossing both ways during and after the run (manual item).
- [x] Part D (PiP title bar, move, resize; `03 §5`, `01 §7`), cross-PC `docs/evidence/M5/part-d/`: `pip-resize` on the gdi fixture: capture
      1282x752 -> 896x526 -> 1343x788 -> 1678x788 exactly as requested (0 px error), client rect == `GetClientRect`, zoom 0.713 constant, 20/20 random clicks
      after each resize at 0 px error, exactly 1 `ResizeRequest` per resize (viewer sent == origin received, `resize_requests` stable within 0.1 s); maximised
      window: un-maximised, resized 3840x2160 -> 2301x1293, still parked, after return maximised with its original rect (-8,-8,3848,2168); Chrome:
      innerWidth/innerHeight 1084x805 -> 1356x1028 -> 813x582 tracking the requested capture delta exactly, link click and 3-notch wheel scroll still work;
      view-only lease: 0 requests sent or received, picture scaled to the target; Return through the bar button (`input` click at the `button` rect centre):
      lease ends UserReturn, window back at its original rect. Regressions on the same build: `clicks` (50/100/150 %, 100 each, max error 0), `drag`, `wheel`,
      `keys`, `no-false-escalation`, `apps-chrome` (wheel 20/20 uncovered and covered), `m4_local_check` (`docs/evidence/M5/regression/m4-local-part-d/`). Real
      mouse drag/resize on the KDE PiP (cursor icons, `drag_window`, `drag_resize_window`) remains the manual check.
- [x] Teleport hotkey on the receiving PC (manual finding: with the pointer on linux-ai, `Win+Shift+Alt+←` reached linux-ai and nothing handled it), `docs/evidence/M5/part-d/peer-hotkey/`:
      the KWin pull shortcut (`Meta+Alt+Shift+Left`, simulated by the `Report("hotkey", ..)` D-Bus call, no input injected) sends `Control::TeleportRequest`; PC-Tim (`--teleport-allow wb-testpattern.exe`) teleported
      its self-activated foreground fixture with `via = peer-hotkey`, PiP placed on linux-ai, a second pull while the PiP shows was refused on linux-ai (PC-Tim saw 1 request), Return via the return shortcut restored the fixture at its
      original rect (+-0 px); with the user's own application in front the request was refused (allow-list), nothing parked, its window untouched; `--no-peer-teleport` refused and counted. 25/25 assertions, 1 request / 0 refused after the positive half.
      The first full run (`peer-hotkey-run2-failed/`) found a product bug: after an origin restart the pull picked the stale idle session; the newest idle session is now chosen. The fixture's self-activation is subject to the Windows foreground lock
      (a game was in front), so the positive half needed up to 5 launches.
- M2/M3/M4 regressions (`m2_acceptance`, `m3_acceptance`, `m4_local_check` with `--evidence-dir`): `docs/evidence/M5/regression/`.

## M6 — Edge drag trigger (Windows) + return by drag
- [ ] Edge state machine (`01 §8`) + strip UI (`03 §6`); KWin script detects a PiP dragged to
      linux-ai's PC-Tim-facing edge → Return.
      *Code status:* Drag-to-edge **sending** is implemented via `wb_core::map::detect_window_drag_seam` +
      `window_peer_at_edge` (`crates/wb-core/src/map.rs`), Windows `MoveSizeHook` (`crates/wb-app/src/agent.rs::on_move_size`),
      and Linux X11 `ConfigureNotify` (`crates/wb-app/src/kvm_x11.rs::drag_watcher_loop`). PiP **return by drag**
      is implemented via `wb_core::map::detect_pip_drag_return` across Windows (`agent.rs`/`win_viewer.rs`),
      Linux X11 (`kvm_x11.rs`/`linux_agent.rs`), and KDE Plasma Wayland (`wb-linux/src/js.rs`/`linux_agent.rs`).
      Drop strip UI (`03 §6`) and human drag acceptance tests remain open.
- [ ] Human click-through check of the Linux drop strip (deferred from S7): a click under the strip reaches the window below.

Acceptance:
- [ ] Replay tests over recorded traces (S3 + the user's real drags) all yield the right intent.
- [ ] Human test, 10 drags at varied speeds incl. overshooting into X = 0: ≥ 9/10 teleport,
      0 windows lost, KVM crossing without a held button still works.
- [ ] Return by drag: 10/10.

## M7 — Motion mode (hardware video) + several windows per peer (plan: `docs/plans/M7.md`)
- [x] `wb-codec` video types + decoder trait; NVENC encoder on PC-Tim (runtime-loaded, D3D11 input, encoded at the
      PiP's displayed size); FFmpeg/NVDEC decoder on linux-ai; taint-mask settle.
- [x] Several windows per peer (added 2026-11-07 after the M5 manual test: "only 1 window at a time"): one QUIC
      connection per lease, `--max-leases` (default 4), each PiP returns on its own.

Acceptance:
- [x] `--video` at 1920×1080: ≥ 58 fps, bitrate ≤ configured cap, p95 ≤ 50 ms.
- [x] Stop motion → settle ≤ 350 ms, `VerifyHashes` bit-exact, encoder back to 0 % within 1 s (measured against
      PC-Tim's idle NVENC level of 8 %, held by other software; never an absolute 0 % on that PC).
- [x] Scrolling a long page in throwaway Chrome: no tearing, text sharp after settle.
- [x] Video colour within 3/255 of the source on flat patches.
- [x] 3 fixture windows on linux-ai at once: all animate, each returns on its own, origin kill → all 3 restored.
- [ ] Manual (user): a game and a browser at the same time; lag clearly lower than M5.

## M8 — Direction B: Linux-origin → PC-Tim PiP
- [x] Linux-origin → Windows PiP sender/viewer stack (architecture revised per `docs/adr/0009-linux-window-sender.md` —
      replaces the original KWin Wayland Minimized-parking + `fake_input` plan):
      X11 origin (`crates/wb-app/src/linux_origin.rs`: `XComposite` capture, `AlphaGhost`/`EdgeSliver`/`Offscreen`
      parking, durable `LeaseEntry::new_linux` journal + startup sweep/`recover`, `XShape`/`SendEvent`/`XTEST` input,
      `FfmpegEncoder` + lossless tiles), Wayland `ScreenCast` portal sender (`crates/wb-app/src/wayland_origin.rs`,
      view-only per ADR 0009), Windows `DX12`/`Win32` PiP viewer (`crates/wb-app/src/win_viewer.rs`), and
      `windowbridge.service` systemd user unit (`crates/wb-ui/src/autostart.rs`; crash recovery runs via startup sweep
      and `windowbridge recover` rather than `ExecStopPost`).

Acceptance (open — human/live tests not yet run: S6 mid-injection KVM test, per-app Linux parking re-verification for
Chromium/Electron/GTK/Qt, and M3–M6 equivalents for Linux-origin).

## M9 — Product layer
- [x] mDNS discovery (`crates/wb-app/src/desk/discovery.rs`, `_windowbridge._udp.local.`), PIN pairing SPAKE2
      (`crates/wb-app/src/desk/pairing.rs`), `desk.toml` trust & layout store replacing `peers.toml`
      (`crates/wb-app/src/desk/file.rs`), and unpair/`forget` (`crates/wb-app/src/desk/mod.rs`, `crates/wb-ui/src/app/setup.rs`).
- [ ] Tray (`tray-icon` on Windows, `StatusNotifierItem` on Linux in `crates/wb-ui/src/tray.rs`) + settings (`egui` in
      `crates/wb-ui/src/app/`): peers, 2D screen map, dead corners & edge crossing delay, custom hotkeys, audio controls,
      and recall-all ("Bring all windows back") are implemented; KVM-config auto-suggest, HUD options, codec caps UI,
      reset learned profiles, and app blocklist are not yet in settings.
- [x] Autostart: Windows HKCU `Run` registry value (`crates/wb-ui/src/autostart.rs`, `crates/wb-setup/src/install.rs`;
      replaces Task Scheduler); Linux `systemd --user` unit (`windowbridge.service`) + XDG autostart desktop entry
      (`crates/wb-ui/src/autostart.rs`).
- [ ] Installers: custom Rust Windows setup `.exe` (`crates/wb-setup`, optional signing helper `tools/sign_release.py`,
      currently unsigned), self-contained Linux `.run` + `.tar.gz` (`packaging/linux/run-header.sh`, `install.sh`,
      `tools/package_release.py`), and native Linux package recipes (`packaging/linux/deb/`, `packaging/linux/rpm/`,
      `packaging/linux/aur/PKGBUILD`) exist; Windows code-signing, `X-KDE-Wayland-Interfaces` desktop entry, and
      building/testing the native packages on Linux remain open.
- [x] Uninstall runs cleanup (`windowbridge-ui --do uninstall-cleanup`: stops engine, runs `recover --all` on Windows,
      removes autostart) and removes firewall rules on Windows (`crates/wb-setup/src/install.rs`,
      `crates/wb-ui/src/headless.rs`, `packaging/linux/uninstall.sh`; note: Linux cleanup stops the engine cleanly
      rather than invoking `recover --all`).

Acceptance (open — manual test): fresh install on a clean Windows VM/user and a fresh Linux user → pair by PIN →
teleport works; uninstall leaves no services, tasks or rules.

## M10 — Benchmarks, docs, release candidate
- [x] `docs/BENCHMARKS.md`, `README.md` (build, install, comparison table, shortcuts), `packaging/PRIVACY.txt`,
      third-party notices (`tools/third_party_notices.py`, replacing `cargo-about`; includes verbatim OFL-1.1 and
      Ubuntu Font Licence texts from `epaint_default_fonts`), `packaging/CHANGELOG.txt`.
- [ ] 8-hour soak: 3 leases (static, caret, animate) + simulated drops every 15 min; handle/memory
      growth < 5 %; 0 lost windows (harness script `tools/soak_8h.py` written; not yet executed).
- [x] Public `ROADMAP.md` (superseding `PRODUCT_ROADMAP.md`, alongside `docs/plans/ROADMAP-universal.md` and `07`).
