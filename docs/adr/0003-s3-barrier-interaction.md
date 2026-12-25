# ADR 0003 — S3: Barrier server interaction (edge drag, injected click, SetCursorPos)

Status: **Accepted (a, c measured; b partially — baseline only)** — run 2026-11-06 with the user · Spike: S3 (`04 M1`) · Evidence: `docs/evidence/M1/S3/` · Code: `spikes/drag-recorder/` (throwaway)

## Context
PC-Tim (Windows 11 26220, one 3840x2160 monitor at 100 %) runs the **Barrier 2.4.0 server in elevated mode**. linux-ai is configured to the **left** of PC-Tim, so the KVM edge is PC-Tim's left edge, **X = 0**. linux-ai runs a Deskflow client. `01 §8` defines the Windows edge trigger (MOVESIZESTART/END hook + 125 Hz `GetCursorPos` sampler + intent rules) and says the rules "are tuned from" S3; `02 §6` says `MicroWarp` (save cursor -> `SetCursorPos` -> `SendInput` click -> restore) may be unusable on a Barrier server because Barrier's low-level hooks may see injected clicks and forward them. S3 answers three questions:

- **(a)** The user drags a window by its title bar, left button held, into X = 0. Does Barrier switch screens? Where does PC-Tim's cursor go (Barrier typically warps it to screen centre)? Is a left-button-up synthesised, and is it flagged `LLMHF_INJECTED`? When does `EVENT_SYSTEM_MOVESIZEEND` fire and where is the cursor then? How close to X = 0 does the cursor get before the switch?
- **(b)** While the user's cursor is on linux-ai (Barrier forwarding input), `SetCursorPos(fixture)` + `SendInput` left click + restore on PC-Tim: does the PC-Tim fixture receive the click, and/or does Barrier forward it to linux-ai?
- **(c)** Does a bare `SetCursorPos` on PC-Tim (no click) while the user is on linux-ai disturb Barrier (cursor jump on linux-ai, screen switch)?

The decisions these drive: the edge-trigger intent rules in `01 §8` (rule 1 "END inside zone" versus rule 2 "ARMED dwell, END within 600 ms"), and whether `MicroWarp` is allowed on KVM-server machines (`02 §6`).

Prior expectations (unverified, listed so the run can confirm or refute them, not to be relied on): Synergy-family servers generally refuse to leave the screen while a mouse button is held ("locked to screen"), which would mean no switch during a drag and the cursor pinned at X = 0; if so rule 1 alone works. Barrier's own synthesised input is injected, so it should carry `LLMHF_INJECTED`.

## The tool: `spikes/drag-recorder`
Standalone Cargo package (own empty `[workspace]`, `windows` 0.62.2). Build:
```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
cargo build --release --manifest-path E:\AI\windowbridge\spikes\drag-recorder\Cargo.toml
# exe: E:\AI\windowbridge\spikes\drag-recorder\target\release\drag-recorder.exe
```
| Subcommand | What it does |
|---|---|
| `record --seconds N --out FILE.jsonl` | Dedicated thread with a message loop: `SetWinEventHook(MOVESIZESTART..MOVESIZEEND, OUTOFCONTEXT)`, `EVENT_SYSTEM_FOREGROUND` hook, `WH_MOUSE_LL`. The LL callback only copies the `MSLLHOOKSTRUCT` and a QPC timestamp into a bounded channel (`try_send`, drops are counted) and calls `CallNextHookEx`. Logs every button down/up (flags `injected`, `lower_il_injected`, point), moves decimated to <= 250/s (a move is always logged if it jumps > 100 px or flips the injected flag). A sampler thread logs `GetCursorPos` at 125 Hz only between MOVESIZESTART and END plus 1 s after END. Logs START/END with hwnd, class, pid, window rect, cursor. Every line has `t_us` (QPC in microseconds) and `wall_us` (Unix microseconds). The first line (`meta`) says whether the recorder is elevated and which hooks installed. At exit it prints per-drag summaries (also appended to the file) with: start/end time, min cursor X (any source, and before END), cursor at END, `left_up_seen`/`left_up_injected`/time of the left-up relative to END, largest single-sample jump (warp detection, also largest LL-move jump), injected-event counts, window rect at START/END. |
| `click-test --hwnd H --x X --y Y [--restore] [--settle-ms N] [--hold-ms N]` | `GetCursorPos` -> `SetCursorPos(target)` -> `SendInput(left down)`, sleep `hold-ms` (default 20), `SendInput(left up)` -> `SetCursorPos(saved)` only if `--restore`. Prints one JSON line with read-backs and timings. **Gated**: refuses unless `WB_S3_USER_PRESENT=1`. Extra safety: refuses if `WindowFromPoint(x,y)` is not inside the named hwnd, so it can never click someone else's window. |
| `warp-test --x X --y Y --times N --interval-ms M` | N times: `SetCursorPos(target)`, read back, `SetCursorPos(saved)`, read back, sleep. Prints one JSON line per iteration. **Gated** the same way. |

Self-test (no user input touched): `cargo clippy --all-targets -- -D warnings` clean; 3 unit tests (summary/warp/injected-up logic on synthetic events, move decimation, post-END tail finalisation) pass; `click-test` and `warp-test` exit 2 with a refusal when `WB_S3_USER_PRESENT` is unset or `0`; `record --seconds 5` while a fixture window was moved by `SetWindowPos` installed and removed all three hooks cleanly, wrote the file (meta line, moves, trailer) and printed an empty summary list (no MOVESIZE events are produced by `SetWindowPos`).

### What the tool cannot observe (read before interpreting results)
1. **Elevated Barrier vs a non-elevated recorder.** The recorder runs at medium integrity. Barrier's server is elevated and uses its own `WH_MOUSE_LL` hook to capture local input and swallow it while the cursor is on a remote screen. Consequences: (i) low-level hook procs are called newest-first, so the recorder (started after Barrier) sees events **before** Barrier can swallow them; never restart Barrier during the run, because a restart would put Barrier's hook in front of ours. (ii) Whether a medium-IL LL hook receives input that is destined for, or injected by, a higher-IL process is something this spike must confirm rather than assume. Control **A0** checks that the hook sees ordinary user input and that `ll_moves` and `samples` agree; if the LL stream goes silent while `samples` keeps moving, the recorder is blind and the elevated rerun in step A5 is required (the user must click the UAC prompt; the agent never self-elevates). (iii) `LLMHF_LOWER_IL_INJECTED` is only set for events injected by a lower-IL process, so events synthesised by the elevated Barrier will show `injected=true, lower_il_injected=false`.
2. **Ground truth that does not depend on hooks:** the 125 Hz `GetCursorPos` sampler, the MOVESIZE WinEvents (out-of-process hook, the same mechanism the product uses) and the fixture's own `--input-log` (what the window actually received). A result is only trusted when it is supported by at least one of these.
3. **Event-time slop.** WinEvent callbacks are queued to the hook thread's message loop, so `movesize_end.t_us` and its `cursor` lag the true END by a few ms. The sampler period is 8 ms (125 Hz) and can miss a fast sweep through the zone; the LL move stream (full rate) fills that gap when it is visible.
4. **Barrier's own cursor handling is invisible.** Barrier hides the PC-Tim cursor and parks it somewhere while the user is on linux-ai; `GetCursorPos` reports where it is parked, but we cannot see Barrier's internal state. Screen-switch is therefore established by the user's observation plus (for (b)/(c)) the linux-side fixture log, not by the tool.
5. **linux-ai side** is not seen by the Windows tool at all. For (b)/(c) a linux fixture with `--input-log` is required (below). Clock offset between machines is unknown (a few ms to tens of ms with NTP); compare ordering and counts, not absolute microseconds.
6. `GetCursorPos` can report the pre-warp position if Barrier warps with a driver-level or relative mechanism (`relativeMouseMoves`); the config is therefore copied read-only into the evidence (step P2).

## Procedure
Run by the coordinating session with the user present. Safety rails (`06 §5`): only fixtures started below are touched; Barrier, Deskflow and their configs are never modified, stopped or restarted. All commands are PowerShell on PC-Tim unless marked linux. Total user time: about 25 minutes.

### P. Preparation (no user action except P5)
```powershell
$env:PATH   = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$ROOT       = 'E:\AI\windowbridge'
$REC        = "$ROOT\spikes\drag-recorder\target\release\drag-recorder.exe"
$FIXTURE    = "$ROOT\target\release\wb-testpattern.exe"
$RUN        = "$ROOT\docs\evidence\M1\S3\run-$(Get-Date -Format yyyyMMdd-HHmmss)"
New-Item -ItemType Directory -Force $RUN | Out-Null
cargo build --release --manifest-path "$ROOT\spikes\drag-recorder\Cargo.toml"

# P1. Barrier state, read-only. Record PIDs so teardown can prove they are unchanged.
Get-Process barriers, barrier, barrierd -ErrorAction SilentlyContinue | Select-Object Id, Name, SessionId, StartTime |
  Tee-Object -FilePath "$RUN\barrier-pids-before.txt" | Format-Table
# P2. Copy (do not edit) the Barrier server config for interpretation: look at switchDelay, switchDoubleTap,
#     relativeMouseMoves, lockCursorToScreen, switchCorners, and the left/right neighbour lines.
Get-ChildItem "$env:APPDATA\Barrier", "$env:ProgramData\Barrier" -Filter *.conf -ErrorAction SilentlyContinue |
  ForEach-Object { Copy-Item $_.FullName "$RUN\barrier-config-$($_.Name)" }
# P3. Drag fixture (title bar at y ~ 500..531, window x 600..1880).
$fxA = Start-Process $FIXTURE -ArgumentList '--backend','gdi','--static','--input-log',"$RUN\fixtureA-input.jsonl",'--title','wb-s3-drag','--pos','600,500' `
         -PassThru -RedirectStandardOutput "$RUN\fixtureA.out"
Start-Sleep 2; $HA = [int64]((Get-Content "$RUN\fixtureA.out" | Select-Object -First 1 | ConvertFrom-Json).hwnd)
# P4. Click/warp fixture on the right half (client centre ~ x 3040, y 880); read the exact rect.
$fxB = Start-Process $FIXTURE -ArgumentList '--backend','gdi','--static','--input-log',"$RUN\fixtureB-input.jsonl",'--title','wb-s3-click','--pos','2400,500' `
         -PassThru -RedirectStandardOutput "$RUN\fixtureB.out"
Start-Sleep 2; $HB = [int64]((Get-Content "$RUN\fixtureB.out" | Select-Object -First 1 | ConvertFrom-Json).hwnd)
Add-Type -Namespace W -Name U -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool GetWindowRect(System.IntPtr h, out RECT r);
[StructLayout(LayoutKind.Sequential)] public struct RECT { public int l,t,r,b; }
'@
$r = New-Object W.U+RECT; [W.U]::GetWindowRect([IntPtr]$HB, [ref]$r) | Out-Null
$CX = [int](($r.l + $r.r)/2); $CY = [int](($r.t + $r.b)/2); "fixtureB hwnd=$HB click point=($CX,$CY)"
```
**P5 (user).** Confirm both fixture windows are visible and that Barrier is running normally; the user moves the cursor to linux-ai and back once so the coordinating session knows it works. Ask the user to keep the left button idle except where told.

### A. Question (a): drag into X = 0

Helper to summarise a recording (used after every run):
```powershell
function Show-S3 ($f) {
  Get-Content $f | Where-Object { $_ -like '*"ev":"summary"*' } | ConvertFrom-Json |
    Select-Object drag, min_cursor_x, min_cursor_x_before_end, cursor_at_end, left_up_seen, left_up_injected,
      @{n='lu_ms_vs_end';e={$_.left_up.ms_rel_end}}, max_sample_jump_px, max_ll_move_jump_px, injected_mouse_moves,
      duration_ms, window_rect_at_end | Format-Table -AutoSize
  Get-Content $f -Tail 1
}
```
Each recording is started by the coordinating session, then the user is told "go". `record` exits by itself; when it has exited, run `Show-S3`.

**A0 control (hook sanity, no edge).** The user drags the fixture's title bar from (700,512) to about (1500,900) and back, twice, staying away from the screen edges. Records `a0-control.jsonl`.
```powershell
& $REC record --seconds 40 --out "$RUN\a0-control.jsonl" | Out-File "$RUN\a0-control.summary.json" -Encoding utf8; Show-S3 "$RUN\a0-control.jsonl"
```
Pass if: 2 summaries; `ll_moves` and `samples` both present in the trailer counters; `injected_mouse_moves` is 0 or near 0; `left_up_seen` true with `left_up_injected` false. If the LL stream is missing, go to A5.

**A1 slow drags (5).** User action: "Grab the fixture's title bar at its left end (about x = 700, y = 512). Move the mouse **slowly and steadily** (about 2 s from start to edge) to the left and keep going past the edge as if you wanted to push the window onto the Linux screen. Keep the left button held until the window stops moving or the cursor jumps; then release wherever it stops. Tell me (say out loud) what you saw: did the cursor appear on the Linux machine? did the window keep following or get stuck? Then bring the cursor back to PC-Tim (move it back across, or tell me if you cannot), drag the window back to the right and repeat. Five times." Between drags the user says "done" so the coordinating session writes the observation into `$RUN\notes.md` (cursor on Linux yes/no, window followed yes/no, any dialog or flash).
```powershell
& $REC record --seconds 150 --out "$RUN\a1-slow.jsonl" | Out-File "$RUN\a1-slow.summary.json" -Encoding utf8; Show-S3 "$RUN\a1-slow.jsonl"
```
**A2 fast drags (5).** Same, but a **fast flick** (about 0.3 s from start to edge), left button held through the flick and release afterwards. `a2-fast.jsonl` (same command, seconds 150).

**A3 short of the edge (2).** "Drag steadily to the left and **stop about 20 px short of the edge** (just before the cursor would touch it), wait one second, release. Then drag back." The 20 px is judged by eye; the recording provides the real number. `a3-short20.jsonl` (seconds 60). Optionally repeat at ~45 px (outside the default zone) and ~8 px (inside).

**A4 release-in-zone variant (2).** Slow drag all the way into X = 0, then **release the button immediately when the cursor stops at the edge**, without moving after that. `a4-release-at-edge.jsonl` (seconds 60).

**A5 only if A0 failed or the LL stream looked blind.** Repeat A0 and one A1 drag with the recorder elevated (the user approves the UAC prompt): `Start-Process $REC -Verb RunAs -ArgumentList 'record','--seconds','60','--out',"$RUN\a5-elevated.jsonl"`. Note that an elevated process cannot be redirected by `Start-Process`, so read the summary from the end of the file (`Get-Content -Tail 8`).

**What to record for (a)** (per drag, from the summaries plus the timeline around END: select lines of the JSONL with `t_us` within +-300 ms of `movesize_end`):
- `min_cursor_x_before_end` and the minimum seen by each source (LL move, sampler, START/END): how close to 0 the cursor gets, and whether the fast drags skip the [2,35] zone entirely;
- `max_sample_jump_px` / `max_sample_jump` (from, to, ms since START): was there a warp, where did the cursor go (screen centre 1920,1080?), and **how long the cursor had been inside X <= 35 before the jump** (dwell available to rule 2: take the sampler lines before the jump);
- `cursor_at_end` and `movesize_end` time versus the jump and versus the left-up (`lu_ms_vs_end`);
- `left_up_seen`, `left_up_injected` (is the up synthesised and by whom), whether any `injected` moves appear (Barrier's own warp), and `left_up_count` (a second, real up after the synthesised one?);
- `window_rect_at_end` (did the window follow the cursor, or stay put while the cursor was warped);
- the `foreground` events (does foreground change when Barrier switches?);
- user observation: screen switched yes/no, window state afterwards.

**Decisions driven by (a)**
| Observation | Consequence for `01 §8` |
|---|---|
| No warp (`max_sample_jump_px` small), cursor reaches X <= 2, END fires with cursor in the zone | Rule 1 (END in zone) is sufficient and is the primary trigger. Keep rule 2 (ARMED) only as a convenience. Zone [2,35] confirmed if slow and fast drags both end with `cursor_at_end.x <= 35`; otherwise widen or lower the start (e.g. X >= 0). |
| No switch while the button is held, but the fast flicks end at X > 35 because the cursor stops earlier or the user releases late | Rule 1 for slow drags only; add an "edge approach" rule (cursor velocity toward the edge then END within N ms) or widen the zone; record numbers. |
| Switch while held: cursor warped away (e.g. to centre) and END fires **after** the warp | Rule 2 is mandatory (ARMED on dwell, END within 600 ms teleports wherever the cursor is). Check the available dwell: if time-in-zone before the jump is >= 120 ms for slow **and** fast drags, keep 120 ms; if fast drags give less, lower the dwell to the measured minimum minus margin (do not go below ~40 ms) or additionally arm on "jump from inside the zone". Check END latency after the jump: if END comes later than 600 ms, lengthen that window to cover the maximum measured plus 200 ms. |
| Switch while held and a synthesised up is injected before END | Rule 2 with the injected up used as an additional signal (an injected left-up shortly after a jump out of the zone means "Barrier took the cursor": arm immediately). |
| 20 px-short drags (A3) end with `cursor_at_end.x` near 20, no warp, no switch | Rule 4 / zone width: the strip must not teleport at 20 px short (the default zone starts at X <= 35, so A3 at 20 px sits **inside** the default zone: if the user intends 20 px as "short", the zone should be narrowed or the dwell/END rule must be the discriminator; report the numbers and decide the zone width from A3/A4 together). |
| LL stream blind (A0 fails) while samples and WinEvents work | The product trigger uses WinEvent + `GetCursorPos` only (it does not depend on an LL hook), so this is acceptable; record it and keep LL out of the product. If the sampler also misses the warp, drop to a 250 Hz sampler. |
| The window rect at END is far from the cursor (the window did not follow the warp) | The teleport must use the START/arming cursor Y (`y_ratio`, `01 §8`), never the END cursor. |

### B. Question (b): injected click while the user is on linux-ai

**B0 linux fixture (needs no sudo).** On linux-ai the fixture must be a Linux build of `wb-testpattern --backend gpu` (build in `~/src/windowbridge` per `06 §2` if the binary is not there). Start it in the graphical session and read its log afterwards:
```powershell
ssh linux-ai 'bash -s' @'
set -e
cd ~/src/windowbridge && test -x target/release/wb-testpattern || cargo build --release -p wb-testkit
rm -f /tmp/wb-s3-linux-input.jsonl
systemd-run --user --collect --unit=wb-s3-fixture -- \
  ~/src/windowbridge/target/release/wb-testpattern --backend gpu --static \
  --input-log /tmp/wb-s3-linux-input.jsonl --title wb-s3-linux
'@
```
(Adjust the package name to the actual `wb-testkit` crate. Wayland does not let us place the window, so ask the user to see where it appeared, and to drag it somewhere easy to hit.)

**B1 baseline, user on PC-Tim.** The user's cursor is on PC-Tim (not on the fixture). Run one click-test to prove the tool delivers a click to the local fixture when Barrier is not forwarding (this moves the user's cursor, and the user knows):
```powershell
$env:WB_S3_USER_PRESENT = '1'
$job = Start-Process $REC -ArgumentList 'record','--seconds','25','--out',"$RUN\b1-baseline.jsonl" -PassThru -RedirectStandardOutput "$RUN\b1.summary.json" -NoNewWindow
Start-Sleep 3
& $REC click-test --hwnd $HB --x $CX --y $CY --restore | Tee-Object "$RUN\b1-baseline.click.json"
$job.WaitForExit()
```
Check `fixtureB-input.jsonl` has the left down/up at the expected client coordinates and the cursor returned (`cursor_after_restore` equals `saved_cursor`).

**B2 the real test, user on linux-ai.** User action: "Move the mouse across the left edge so the cursor is on the Linux screen and **rest it on top of the `wb-s3-linux` window**. Then take your hand off the mouse and do not touch the keyboard until I say so." Before the first click, learn where Barrier parks PC-Tim's cursor (read-only):
```powershell
Add-Type -AssemblyName System.Windows.Forms
$p = [System.Windows.Forms.Cursor]::Position; "PC-Tim cursor while user is on linux-ai: $($p.X),$($p.Y)" | Tee-Object "$RUN\b2-parked-cursor.txt"
```
Then 5 clicks, 3 s apart, with the recorder running (the recorder shows whether the injected click reached the LL hook and what Barrier did with the cursor):
```powershell
$env:WB_S3_USER_PRESENT = '1'
$job = Start-Process $REC -ArgumentList 'record','--seconds','45','--out',"$RUN\b2-linux-active.jsonl" -PassThru -RedirectStandardOutput "$RUN\b2.summary.json" -NoNewWindow
Start-Sleep 3
1..5 | ForEach-Object { & $REC click-test --hwnd $HB --x $CX --y $CY --restore | Tee-Object "$RUN\b2-click-$_.json" -Append; Start-Sleep 3 }
$job.WaitForExit()
```
Afterwards ask the user: "Did the Linux cursor move or jump? Did the screen switch back to PC-Tim at any time? Did anything get clicked on Linux?" and fetch the linux log:
```powershell
ssh linux-ai 'cat /tmp/wb-s3-linux-input.jsonl' | Out-File "$RUN\b2-linux-input.jsonl" -Encoding utf8
Get-Content "$RUN\fixtureB-input.jsonl" | Select-String 'down|up|button' | Out-File "$RUN\b2-fixtureB-clicks.txt"
```
Also take an **idle baseline** on linux for the same duration (user on linux-ai, nothing injected, 15 s) and save its input log count, so mouse-motion events from the user's resting hand are not mistaken for forwarded movement.

**What to record for (b):** per click, `click-test` JSON (read-backs and timings, does `SetCursorPos` read back the target, does the restore read back the parked position); whether `fixtureB-input.jsonl` received down+up (yes/no, count, any extra); whether the linux log received any button event or motion burst during the click window (count versus the idle baseline); the recorder's `injected` down/up and moves around each click (proves our own hook saw them) and any extra injected moves (Barrier reacting); the user's observation (cursor jump on linux-ai, screen switch, stray click).

**Decisions driven by (b)**
| Observation | Consequence for `MicroWarp` (`02 §6`) |
|---|---|
| Fixture got the click locally; **nothing** reached linux-ai (no buttons, no motion burst above idle); user saw no disturbance; no switch | MicroWarp is technically allowed on KVM-server machines, still off by default and opt-in per app (the visible cursor flash on the real screen is a UX cost, record it). |
| Click reached linux-ai (forwarded), and/or cursor jumped on linux-ai, and/or screen switched | MicroWarp is **disabled** whenever a Barrier/Synergy server is detected (`02 §1` auto-detection); only message-based injection and ViewOnly remain there. |
| Fixture did **not** get the click (blocked) with or without disturbance | MicroWarp disabled on KVM-server machines; record whether the cause is Barrier (swallowed in its hook) or `SendInput` blocked by UIPI/elevation. |
| Any difference between B1 (user on PC-Tim) and B2 | The detection must key on "Barrier holds the cursor" (cursor parked), not just on "Barrier running"; record the parked position for use as the detector (`02 §1`). |

### C. Question (c): bare SetCursorPos while the user is on linux-ai
Same posture as B2 (user's cursor resting on the Linux fixture, hands off). **C1** (target away from the edge, inside the fixture):
```powershell
$env:WB_S3_USER_PRESENT = '1'
$job = Start-Process $REC -ArgumentList 'record','--seconds','40','--out',"$RUN\c1-warp.jsonl" -PassThru -RedirectStandardOutput "$RUN\c1.summary.json" -NoNewWindow
Start-Sleep 3
& $REC warp-test --x $CX --y $CY --times 10 --interval-ms 500 | Tee-Object "$RUN\c1-warp.json"
$job.WaitForExit()
ssh linux-ai 'cat /tmp/wb-s3-linux-input.jsonl' | Out-File "$RUN\c1-linux-input.jsonl" -Encoding utf8
```
**C2** only if C1 was clean, and only after warning the user that the screen may switch back: target X = 5 (near the KVM edge, where Barrier's edge detection lives):
```powershell
& $REC warp-test --x 5 --y 1080 --times 3 --interval-ms 1500 | Tee-Object "$RUN\c2-warp-edge.json"
```
**What to record for (c):** per iteration `target_ok` and `restore_ok` (does `GetCursorPos` agree), timings; the recorder's injected moves (are warps visible to LL hooks and flagged injected); the linux input log (motion events during the warps versus the idle baseline from B2); the user's observation (linux cursor jump, flicker, screen switch, cursor "stuck"). If the user is switched back to PC-Tim by C2, note it and have the user move back to linux-ai or continue on PC-Tim.

**Decisions driven by (c)**
| Observation | Consequence |
|---|---|
| No disturbance for C1 and C2 | A bare `SetCursorPos` is safe on a KVM server; the agent may warp the cursor for non-click needs (e.g. hover), and the MicroWarp decision rests on (b) alone. |
| C1 clean, C2 switches the screen or moves the linux cursor | Never warp inside the KVM edge zone (X <= 35 on that edge); other warps are allowed. |
| C1 disturbs | No `SetCursorPos` at all on a Barrier server while Barrier holds the cursor; message-based injection only (this also closes MicroWarp). |

### Teardown (always, even after a failed run)
```powershell
Remove-Item Env:WB_S3_USER_PRESENT -ErrorAction SilentlyContinue
Get-Process drag-recorder -ErrorAction SilentlyContinue | Stop-Process -Force      # only our recorder; hooks are removed on process exit
Stop-Process -Id $fxA.Id, $fxB.Id -ErrorAction SilentlyContinue                    # only the fixtures started above
ssh linux-ai 'systemctl --user stop wb-s3-fixture; rm -f /tmp/wb-s3-linux-input.jsonl'
# Barrier untouched: same PIDs as in P1
Get-Process barriers, barrier, barrierd -ErrorAction SilentlyContinue | Select-Object Id, Name, StartTime |
  Tee-Object "$RUN\barrier-pids-after.txt"
Compare-Object (Get-Content "$RUN\barrier-pids-before.txt") (Get-Content "$RUN\barrier-pids-after.txt")
```
Then ask the user to confirm the cursor and keyboard are back on PC-Tim and responding, and that the Linux screen shows no stray window from us. Write `result.json` and `notes.md` into `$RUN` (and copy to `docs/evidence/M1/S3/` as the stable name, `06 §7`); failing or inconclusive runs are kept. Nothing from this procedure modifies Barrier, Deskflow, their configs or any window other than the two fixtures.

## Measured data
Run folder: `docs/evidence/M1/S3/run-20261106-181047/` (raw JSONL, per-drag summaries, `analysis-zone35.txt`, Barrier PIDs before/after,
read-only copy of the Barrier config). Analysis script: `spikes/drag-recorder/analyze_s3.py`.
Procedure deviation: A0–A4 were recorded as **one** user-paced session (`a-drags.jsonl`, committed gzipped as `a-drags.jsonl.gz` together with `fixtureA-input.jsonl.gz`; early-stop file
added to the recorder) instead of separate timed recordings; drags are identified by order and edge contact.

### (a) Window drags into PC-Tim's left (KVM) edge — 23 drags, 12 reached the edge
| Observation | Result |
|---|---|
| Cursor x when EVENT_SYSTEM_MOVESIZEEND fires (edge drags) | **0 in all 12** via GetCursorPos (LL hook raw points go to −3…−23); never warped yet |
| Order of events | cursor hits x ≤ 0 → Barrier switches to linux-ai → (7/12) Barrier injects a left-up (`LLMHF_INJECTED`) **1–8 ms before END** → END fires with cursor still at the edge → cursor is warped/parked to (1920,1080) afterwards |
| Edge drags with no left-up seen at all | 5/12 (END still fired; the real release happened on linux-ai) |
| Time from entering x ≤ 35 to touching x = 0 | 2.4–53 ms (fast flicks cross the 35 px zone in a few ms) |
| Does Barrier switch screens with the left button held? | **Yes** (left button is exempt from Barrier's lock-to-screen) |
| "Stop ~20 px short" drag | ended at x = 18, real release, no switch |
| Hook health | LL, MOVESIZE and foreground hooks all installed unelevated and saw user input; 0 dropped events |

### (b) Injected click on PC-Tim
- **Baseline (user's cursor on PC-Tim):** SetCursorPos + SendInput click + restore delivered **1 down + 1 up to the PC-Tim
  fixture**; 0 clicks on the linux-ai catcher; total 27 ms (20 ms deliberate down→up hold); recorder saw both events
  flagged `injected`.
- **User on linux-ai: NOT MEASURED.** The armed trigger (fire after the cursor is parked at (1920,1080) for 2 s) never
  fired while the user rested on linux-ai, although the catcher logged their visit. Barrier's parked position while
  idle on the remote screen evidently isn't a stable exact (1920,1080). Not pursued further (decision unaffected).

### (b-move) Injected relative mouse moves, user on linux-ai — measured 2026-11-08 (M7 follow-up)
Run folder: `docs/evidence/M7/s3b-move/run-20261108-160500/`; tool: `drag-recorder move-test` (gated; topmost
no-activate magenta sink window under the parked cursor, Raw Input sink, 5 cycles of 3 x +4 then 3 x -4 px
`SendInput(MOUSEEVENTF_MOVE)`, 40 ms apart); armed by the linux fixture log (pointer resting in it for 2 s).
- **Barrier forwards injected relative moves to linux-ai.** First cycle (before the user's hand moved): the linux
  fixture logged exactly 6 pointer motions 41 ms apart, x 651→653→656→659→657→654→651 (+/-3 px per injected 4 px),
  i.e. the linux pointer followed the injection and returned. Later cycles are mixed with the user's own movement
  (from ~0.8 s on), so only cycle 0 is used.
- **The injected moves still reach Raw Input on PC-Tim**: 30/30 `WM_INPUT` with `hDevice` = 0 in the sink
  (`RIDEV_INPUTSINK`), while the PC-Tim cursor never left Barrier's park (1920,1080): Barrier's LL hook eats the move
  and forwards it. Physical moves while the user is on linux-ai also reach Raw Input (200 records), with the cursor
  likewise parked (every `WM_MOUSEMOVE` the sink got was at the park point): evidently an LL hook that eats an
  event does not stop its raw input. The next test confirms this directly.
- Local baseline (user back on PC-Tim): 30/30 raw, cursor moved and was restored. Barrier PIDs unchanged.
- **Consequence:** a "game mouse mode" that just `SendInput`s relative moves on a Barrier server would drag the user's
  linux-ai pointer along (feedback loop with the viewer). Candidate fix to measure next: our own `WH_MOUSE_LL` hook,
  installed after Barrier's (so called first), eats only our own marked injected moves; raw input should still see
  them and Barrier never would. Only works for games that read Raw Input (not cursor-delta mouse-look).

### (b-swallow) Same, with our own LL hook eating our marked moves — 2026-11-08
Run folder: `docs/evidence/M7/s3b-swallow/run-20261108-161155/`; `move-test --self-swallow` (moves carry
`dwExtraInfo` 0x57424D56; a WH_MOUSE_LL hook installed by the test, after Barrier's, returns 1 for exactly those).
- Our hook ate 30/30; **Raw Input still delivered 30/30** (`ulExtraInformation` = the mark, +4/-4 pattern intact).
- **linux-ai pointer: 0 motion** from 6.7 s before the first injection to the end of the run (run 1: it followed).
- **Confound:** PC-Tim's cursor was not in Barrier's centre park this time (≈3177,410) and was being moved by
  unmarked injected input from another source (`hDevice` 0, `extra` 0, +13 px steps every ~13 ms, from 1.75 s
  before our first move). Unknown origin (not this tool). Repeat once with the cursor confirmed parked before
  treating the result as final.

### (c) SetCursorPos while the user was on linux-ai
- 5/5 warp-and-restore cycles: saved (1920,1080) — Barrier's centre park — target reached and restored exactly,
  0.02 ms per call; no screen switch reported by the user.

### Safety
Barrier PIDs identical before/after (24632 barrier, 5340 barrierd, 13408 barriers); config only copied, never edited.

## Decision
1. **Edge trigger (`01 §8`): rule 1 is the primary and sufficient trigger** — "MOVESIZEEND with GetCursorPos x ≤ zone
   width (default 35) on a KVM-mapped edge → teleport". The zone **must include x = 0** (spec said [2, 35]; every edge
   drag ended at exactly 0). An `LLMHF_INJECTED` left-up within 10 ms before END is a corroborating signal only.
2. **Rule 2 (ARMED after 120 ms dwell) must not be required** — fast drags spend 2–53 ms in the zone before Barrier
   takes the cursor. Keep ARMED purely as visual feedback.
3. `y_ratio` comes from the cursor Y when the cursor first enters the zone (END-time Y is fine too: no warp before END).
4. **MicroWarp stays disabled on machines running the KVM server** (`02 §6`) — (b) with the user remote is unmeasured;
   revisit in M5 when the fallback tiers are built. SetCursorPos itself is harmless to Barrier (c).
5. UX consequence: Barrier moves the user to linux-ai during the same drag, so the PiP should appear on linux-ai at the
   moment the cursor arrives — a natural "the window followed me" feel. No KVM configuration change needed.

## Spec changes proposed — applied to `docs/specs` on 2026-11-06 (see the spec diffs; quoted "current text" below is historical)
- `01 §8` rule 1: zone "X ∈ [2, 35]" → "x ≤ 35 (including 0)"; rule 2: "ARMED … END within 600 ms teleports" →
  "ARMED is visual feedback only; teleport is decided by rule 1 at END".
- `02 §6`: add the (b)/(c) results above; MicroWarp off on KVM-server machines until measured.
- `04 M1 S3`: mark done with the (b) gap noted.
