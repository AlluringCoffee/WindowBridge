# ADR 0006 — S6: KDE input injection into a (ghosted) Linux-origin window

Status: **Accepted (partial).** Measured 2026-11-06 with the user present (evidence `docs/evidence/M1/S6/result.json`, `notes.md`). `fake_input` path measured and accepted; portal + libei delivery (0/20) and the mid-injection KVM test are deferred to M8.
Date: 2026-11-06 · Code: `spikes/kde-probe/src/bin/s6_prep.rs` (binary `s6-prep`), helpers `scripts/fixture.sh`, `kde-probe snap|restore|s7-place`.
Machine: linux-ai — KWin 6.8.2 Wayland, Deskflow client (libei) fed by the Barrier server on PC-Tim.

## Context
`02 §7`: Direction B (Linux-origin → Windows PiP) needs input into a window parked invisibly on linux-ai. Plan of record: park with `Ghost` (opacity 0.01, keepBelow, hidden from taskbar), raise to keepAbove while the remote PiP is hovered, inject at the window's real screen position via (a) xdg-desktop-portal RemoteDesktop + libei, or (b) `org_kde_kwin_fake_input`. S6 must show the injection reaches the ghost, and what happens to the Barrier/Deskflow client when the user re-enters linux-ai mid-injection. If S6 fails, Direction B ships view-only + "click PiP to return the app".

**S5 changed the premise** (ADR 0005): KWin applies window opacity to the screencast, so an opacity-0.01 ghost cannot be captured (captured luma 0.0037 vs 0.419), and a minimized window cannot receive pointer input. The spec's `Ghost` is therefore not viable as written for a window that is *also streamed*. S6 must test input against the parking variants that survive S5 plus new candidates (below), not only the opacity ghost.

## Options (injection paths)
| # | Path | Needs |
|---|---|---|
| A | `org_kde_kwin_fake_input` (v6 advertised on this KWin, to all clients; see ADR 0005 §1): `authenticate`, `pointer_motion_absolute(x,y)`, `button`, `keyboard_key` | no dialog; real cursor moves |
| B | RemoteDesktop portal (version 2, device types 7 = keyboard|pointer|touch) → `ConnectToEIS` → libei (`reis` crate): `PointerAbsolute` + `Button` + `Keyboard` | one consent dialog, then restore token; real cursor moves |
| B' | RemoteDesktop portal `NotifyPointerMotionAbsolute/Button/KeyboardKeycode` directly (no libei) | same consent; needs a ScreenCast stream id for absolute coordinates |

Both A and B move the **real, shared pointer** of the linux-ai session, which is exactly why they were not run unattended.

## Method (what is prepared)
- `s6-prep fake-input --x X --y Y [--key K] [--repeat N --interval-ms M]`: registry bind of `org_kde_kwin_fake_input` (≤ v6), `authenticate("WindowBridge S6 probe", …)`, then N × (absolute move, left press/release, optional key tap), printing a JSON line with `wall_us` after each injection.
- `s6-prep portal --x X --y Y [--key K] [--repeat N --interval-ms M] [--restore-token-file F]`: `ashpd` RemoteDesktop (`select_devices(Keyboard|Pointer, persist ExplicitlyRevoked, restore token)`, `start()` → consent dialog the first time), `connect_to_eis`, `reis` blocking handshake as `Sender`, bind `PointerAbsolute|Button|Keyboard` on `SeatAdded`, on `DeviceResumed` emulate the move + click N times; optional key through the portal's `notify_keyboard_keycode`.
- **Safety gate:** both sub-commands exit with an error unless `WB_S6_USER_PRESENT=1` is in the environment (verified: refuses without it, exit 1). Nothing else in the repo can inject input.
- Fixture side: `wb-testpattern --input-log FILE` records every received input message (type, client coords, buttons, key, chars, timestamp).
- Geometry helpers: `kde-probe snap` prints `frame x/y/w/h` and client rect (`cx,cy,cw,ch`) of a fixture (title bar offset 28 px in S5), `s7-place` / one-shot scripts apply flags; `kde-probe restore` resets a fixture to neutral flags.

## Measured data
Run 2026-11-06 18:20–18:45 (-05:00) on linux-ai, user present; evidence `docs/evidence/M1/S6/` (`result.json`, `notes.md`, `fixture-input.jsonl`, `backstop-input.jsonl`). A second fixture (`wb-s5-fixture-8`, "backstop") sat exactly under the target so a missed click landed in a logged test window, never in the user's apps. Target client centre on screen: (1720, 734).

**Tool bug fixed first:** `s6-prep` bound `org_kde_kwin_fake_input` with version range 1..=6. KWin 6.8.2 advertises v6 but the bundled protocol XML stops at v5, so wayland-client panicked before sending anything (first matrix run: 0/20 everywhere). It now binds 4..=5.

| Test | Result |
|---|---|
| `fake_input`, G0 visible window, clicks | **20/20**; inject→app p50 0.05 ms, max 0.17 ms |
| `fake_input`, G0 key tap (KEY_A) | delivered (key + char records) |
| `fake_input`, G3 minimized | **0/20 to the target; all 20 fell through to the window beneath** (the backstop) |
| `fake_input`, G6 un-minimize then inject (300 ms settle) | **20/20** |
| `fake_input`, G6 un-minimize then inject immediately (no settle delay) | 1/1 |
| `fake_input`, G1 opacity 0.01 (input only; capture unusable per S5) | 20/20 |
| Portal RemoteDesktop consent dialog | works: user allowed, session started; no restore token saved |
| Portal + libei absolute clicks | **0/20** (20 sent, none arrived; cause not diagnosed — suspected coordinate-space handling in the spike) |
| User re-enters linux-ai mid-injection (Deskflow client interaction) | **NOT RUN — deferred to M8 acceptance** |

`fake_input` needed no consent dialog and no desktop-file whitelist on KWin 6.8.2. Variants G2, G4 and G5 of the procedure were not run (result.json records G0, G1, G3, G6 only).

## Test procedure for S6 (run WITH the user present at linux-ai)
Conventions: `P=~/src/windowbridge/spikes/kde-probe`; `PROBE=$P/target/release/kde-probe`; `S6=$P/target/release/s6-prep`; run everything on linux-ai through `ssh linux-ai 'bash -s' <<'EOF' … EOF` with `systemd-run --user --collect --pipe --wait --unit=wb-s6-<name> [--setenv=WB_S6_USER_PRESENT=1] -- <cmd>`. Evidence goes to `~/wb-evidence/S6/<test>/` and is copied to `docs/evidence/M1/S6/`.

**Step 0 — agree with the user, then set the scene.**
1. Tell the user: "For the next minutes your linux-ai mouse pointer will jump to one spot; keep your hand off the mouse except where told. To abort, I will run `systemctl --user stop 'wb-s6-*'`; tell me to stop at any time." Confirm that the cursor is currently on linux-ai (Deskflow client active) and that they are not typing.
2. Record baseline: `pgrep -a deskflow-core`, `systemctl --user list-units 'wb-*'`, and on PC-Tim the Barrier server log tail (`%LOCALAPPDATA%\Barrier\*.log`, if present) → `before.txt`.
3. Start the fixture with an input log (wgpu fixture, 640x360 client):
   `$P/scripts/fixture.sh start 6 --static --barcode --input-log ~/wb-evidence/S6/fixture-input.jsonl` → prints `wb-s5-fixture-6 <pid>`. Read geometry: `$PROBE snap --title wb-s5-fixture-6 --pid <pid>` → frame `(x,y,w,h)` and client `(cx,cy,cw,ch)`. Centre of the client area in screen coordinates: `(cx + cw/2, cy + ch/2)`; call it `(X0, Y0)`. Also place it where the user's desktop is free: `$PROBE s7-place --title … --pid … --out …` puts it at the right edge (its own restore is built in), or move it with a one-shot script.

**Step 1 — control (visible, opaque).** `WB_S6_USER_PRESENT=1 $S6 fake-input --x X0 --y Y0`. Expect: `fixture-input.jsonl` gets a pointer-move/enter, press, release at client coordinates `(cw/2, ch/2) ± 1`, timestamp − `wall_us` of the injection = injection→app latency (record). Repeat 20× (`--repeat 20 --interval-ms 300`) and record success count and latency p50/p99. Then the same with path B: `$S6 portal --x X0 --y Y0 --restore-token-file ~/wb-evidence/S6/rd.token` — **the user clicks "Share/Allow" on the RemoteDesktop dialog**; second run must show no dialog (restore token). Record: both paths work with a visible window? Does the pointer end up at (X0,Y0)? Does the Deskflow client lose its state (`pgrep`, journal)?

**Step 2 — parking variants (one at a time, using the bridge, fixture only).** For each, apply the state with a one-shot script, wait 1 s, inject 20 clicks at `(X0, Y0)` with each path, read the input log, restore (`$PROBE restore --title … --pid …` then re-place), and note whether the window also streams (ADR 0005) in that state:
| State | Script properties | Expected |
|---|---|---|
| G0 visible control | none | clicks arrive |
| G1 spec Ghost | `opacity 0.01, keepBelow, skipTaskbar/Switcher/Pager`, then `keepAbove=true, keepBelow=false` (the "raise on hover" step) | clicks arrive if input hit-testing ignores opacity; capture is dark (ADR 0005) |
| G2 Ghost, no raise | G1 but keepBelow stays | clicks arrive only if nothing covers the fixture; test with and without another window over it (use a second fixture `wb-s5-fixture-8`, never a user window) |
| G3 Minimized | `minimized=true` | expected NO input |
| G4 Edge sliver | `x = −(w−1)` | expected NO input at the window centre (1 px visible: also try a click on the visible column at `(0, Y)`) |
| G5 Cover overlay (new idea) | origin window opaque and on-screen but covered by our own overlay layer-shell surface (empty input region, full window rect, opaque colour/“snapshot”), injected click passes through the overlay to the window below | clicks arrive AND capture stays full fidelity (opacity untouched); cost = a visible patch on the user's desktop |
| G6 un-minimize on hover | `minimized=false` for the duration of the hover (keepAbove), `minimized=true` again on leave | clicks arrive; measure flash duration, input-ready latency and whether capture stays continuous |
Keyboard: for each working state also send one key tap (`--key 30`, KEY_A) and check `chars`/`key` in the log.

**Step 3 — user moves back to linux-ai mid-injection** (the Barrier-client interaction; use the best working state from Step 2, else G0):
1. Start a long injection: `systemd-run --user --collect --pipe --unit=wb-s6-long --setenv=WB_S6_USER_PRESENT=1 -- $S6 fake-input --x X0 --y Y0 --repeat 60 --interval-ms 250 > ~/wb-evidence/S6/long-fake.jsonl` (15 s). Do the same later with the portal path.
2. User starts with the cursor on PC-Tim (Barrier server active), at t≈4 s pushes the cursor across the KVM edge onto linux-ai, moves it in circles for ~4 s, then stops and releases.
3. Collect: (a) fixture input log: do real-user events (their coords differ from `(cw/2,ch/2)`) interleave with the injected ones? (b) does the user's pointer jump back to (X0,Y0) every 250 ms (fight) or only between motion events? (c) is the Deskflow client still connected afterwards, did the Barrier server log a screen switch/disconnect, did the cursor get stuck on linux-ai or PC-Tim? (d) is the injected sequence delayed/dropped while the user is moving? Also test the reverse: injection running while the cursor is on PC-Tim and the user clicks there — does the injected click still hit the ghost?
4. Abort criteria: pointer stuck, KVM stuck, or user says stop → `systemctl --user stop 'wb-s6-*'`, then ask the user to move the mouse across the edge once to resync.

**Step 4 — teardown (always).** `$PROBE restore --title wb-s5-fixture-6 --pid <pid>`; `fixture.sh stop 6` (and 8); remove the restore token file only if the user asks; `systemctl --user list-units 'wb-*'` must be empty; `busctl --user tree org.kde.KWin | grep -i script` must show only `/Scripting`; write `result.json` with one assertion per step (success counts, latency p50/p99, KVM interaction verdict) and decide: path A vs B vs view-only.

**Decision criteria.** Direction B input ships if ≥ 19/20 clicks and keystrokes arrive in at least one parking state that is also streamable (G5 or G6 are the likely candidates after S5) with p99 injection→app latency < 30 ms and no KVM/Deskflow breakage when the user re-enters mid-injection. Otherwise: view-only + click-to-return, documented.

## Decision
1. **Direction-B input strategy = `Minimized` while idle; un-minimize on PiP hover.** On hover the KWin bridge un-minimizes the origin window and sets keepAbove, then input is injected through `org_kde_kwin_fake_input` at the window's real screen position (client-rect math); on hover-leave the window is re-minimized.
2. **NEVER inject while the window is minimized**: the clicks fall through to whatever is beneath (here the backstop; in the product, the user's real windows).
3. **Safety:** both injection paths move the user's real, shared pointer. Stop injecting immediately on real local pointer motion, and show a HUD indicator while injecting.
4. **Portal RemoteDesktop + libei remains the sanctioned path**, to be fixed and measured in M8 (consent works; delivery 0/20 is undiagnosed). `fake_input` is the working path until then.
5. **Known UX cost:** the origin window is visible on linux-ai while the remote PiP is hovered.
6. The opacity ghost stays rejected (ADR 0005): input works through it (20/20) but capture does not.
7. Not decided: behaviour when the user moves back onto linux-ai mid-injection (the stop-on-real-motion rule in item 3 is the design answer; the KVM/Deskflow test is M8 acceptance).

## Consequences
- M8 (Direction B) input work is unblocked on the `fake_input` path (S6 partial, above); the libei fix and the mid-injection KVM test are M8 items. View-only Direction B remains available as the fallback.
- Both injection paths move the user's real pointer; the product must show a HUD indicator while injecting and release immediately on any real pointer motion (design item for `03`).

## Spec changes proposed — applied to `docs/specs` on 2026-11-06 (see the spec diffs; quoted "current text" below is historical)

> **Superseded 2026-11-06:** the measured results above replaced these proposals. `02 §7` (Linux-origin input) and the `04` M1 S6 item were rewritten from the Decision section (Minimized + un-minimize on hover, fake_input path, safety rules); the text below is kept as history.

**1. `02_INPUT_AUTO_DETECTION.md §7`, step 1.** Quote:
> `1. Park with `Ghost` (window stays at its geometry, opacity 0.01, keepBelow, hidden from
>    taskbar/switcher).`

Replace with:
> `1. Park the window in a state that keeps it opaque and committing, because KWin applies window opacity to the screencast (S5, ADR 0005: opacity 0.01 → captured luma 1 % of the original, content lost). Candidates under test in S6: cover overlay (our own click-through layer-shell surface over an opaque window), un-minimise on hover, plain keepBelow behind our PiP. Minimized parking (S5-proven) is used for view-only Direction B.`

**2. `02_INPUT_AUTO_DETECTION.md §7`, step 2.** Quote:
> `2. While the remote PiP has pointer hover, the KWin bridge sets keepAbove on the ghost (still
>    invisible); input goes through the compositor at the window's real screen position:`

Replace with:
> `2. While the remote PiP has pointer hover, the KWin bridge brings the origin window to a state where it can receive pointer input at its real screen position (keepAbove, un-minimised; see step 1), then input goes through the compositor:`

**3. `04_PHASED_EXECUTION_CHECKLIST.md`, S6 item.** Quote:
> `KDE input into a ghosted window via RemoteDesktop + libei and via `fake_input`;`

Replace with:
> `KDE input into the origin window in each S5-surviving parking state (cover overlay, un-minimise on hover, plain keepBelow) via RemoteDesktop + libei and via `fake_input` (procedure and gated binary prepared: ADR 0006; NOT RUN, needs the user);`

## Needs the user (S6)
Everything in the procedure above: the user must be at linux-ai, click the RemoteDesktop consent dialog once, keep hands off the pointer during injections, and perform the mid-injection KVM crossing in Step 3. No sudo is needed; no system `.desktop` file is needed on this KWin (interface advertised, ADR 0005).
