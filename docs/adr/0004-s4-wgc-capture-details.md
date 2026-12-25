# ADR 0004 — S4: Windows.Graphics.Capture details on build 26220

Status: **Accepted (measured 2026-11-06)** · Spike: S4 (`04 M1`) · Evidence: `docs/evidence/M1/S4/` · Code: `spikes/wgc-probe/` (throwaway)

## Context
`01 §5` makes several claims about WGC on Windows 11 24H2+ that the capture, differ and input-mapping design
depend on: the capture border can be hidden for an unpackaged app, `DirtyRegions` can be used as a readback hint
(false negatives must be zero), the capture covers `DWMWA_EXTENDED_FRAME_BOUNDS`, `MinUpdateInterval = 1/120 s`
is right, a resize needs a pool recreate, and a static window is cheap. S4 measures each on PC-Tim (Windows 11
build 26220, RTX 3090, one 3840x2160 monitor at 100 %, **unpackaged** exe) with `wb-testpattern` (both backends).

## Options
This spike validates a single design (use WGC via `windows-rs`), so "options" are the knob settings compared:
border required vs. not; with vs. without `RequestAccessAsync(Borderless)`; dirty hints vs. tile hashing only;
full-frame `CopyResource` vs. `CopySubresourceRegion` of a sub-rectangle; default vs. explicit `MinUpdateInterval`;
recreate-on-resize vs. keeping the pool.

## Method
`wgc-probe` (standalone Cargo package, `windows` 0.62.2, free-threaded frame pool, 2 buffers, `B8G8R8A8UIntNormalized`,
`FrameArrived` only) driven by `s4_run.py` / `static_extra.py`. Fixture windows launched at a known position;
every test ran against a freshly launched fixture. Screen evidence = GDI `BitBlt` of the composed desktop. Dirty-region
test: on every frame do a full staging readback, compute 64x64 tile changes against the previous delivered frame
(exact memcmp **and** xxh3 per tile — they agreed on every tile of every run, 0 mismatches), and test every changed tile
and every changed *pixel* against the reported rectangles. Raw JSON for every number below is in the evidence folder.
The user was working on the machine during the runs (see "static window" for what that did to the data).

## Measured data

### Borderless / cursor / API availability (`caps.json`, `border-{gdi,gpu}.json`)
| Item | Result |
|---|---|
| `GraphicsCaptureSession.IsSupported` | true |
| `IsBorderRequired`, `DirtyRegionMode`, `MinUpdateInterval`, `IsCursorCaptureEnabled`, `Direct3D11CaptureFrame.DirtyRegions`, `GraphicsCaptureAccess.RequestAccessAsync` | all present (`ApiInformation`) |
| Process is packaged? | **No** (`GetCurrentPackageFullName` = 15700 APPMODEL_ERROR_NO_PACKAGE) |
| `RequestAccessAsync(Borderless)` unpackaged | returns **Allowed (4)**, no prompt |
| `SetIsBorderRequired(false)` **without** prior `RequestAccessAsync` | HRESULT ok, read-back false, **no border** |
| `SetIsBorderRequired(false)` after `RequestAccessAsync` | ok, no border |
| `IsCursorCaptureEnabled = false` | set ok, read-back false (see "not measured": pixel proof) |

Yellow-border pixels counted in a 8 px band straddling the window's visible frame edge (screen `BitBlt`, band = 32 544 px):

| Case | gdi | gpu |
|---|---|---|
| A baseline, no capture | 0 | 0 |
| B capture, default (border required) | **3 932** | **1 723** |
| C `IsBorderRequired=false`, **no** RequestAccess | 0 (band hash identical to A) | 0 (identical to A) |
| D `IsBorderRequired=false` after RequestAccess | 0 (identical to A) | 0 (identical to A) |
| E baseline after | 0 | 0 |

PNG crops: `border-*-{gdi,gpu}.png`. The border is real and visible by default (B) and fully gone with the setter.

### Static window and caret (`capture-*.json`, `static-extra.json`, `frames-*.txt`)
| Run | Frames after the first, 10-12 s | Notes |
|---|---|---|
| `--static` gdi/gpu, undisturbed (4 of the 10 saved runs, plus 8 further console-only repeat runs, all 12 identical) | **0** | exactly one frame, first-frame latency 15-23 ms |
| `--static`, the other 6 saved runs | 11, 13, 16, 23, 25, 26 | one **burst** of 11-26 frames inside ~0.3-0.7 s, then silence again |
| Focus-steal experiment: a second *own* fixture window started at t = 3 s | burst of 13 / 14 frames right at that moment (frame times in `static-extra.json`) | dirty rects of such a frame = the four non-client strips (`[0,0,W,32] [0,32,1,H] [W-1,32,1,H] [0,H-8,W,8]`) — the title bar active/inactive cross-fade |
| `--caret` gdi | 19 frames / 10 s = **1.93 fps** (period 0.53 s) | |
| `--caret` gpu | 1.9 fps between bursts (one focus burst of 14 frames at t = 5.75 s in the saved run) | |

Conclusion: a static window delivers 1 frame; **every activation/deactivation of the window produces a burst of
11-26 frames of real caption pixel changes**. This happened by itself during the runs because the user was using
the PC.

### DirtyRegions vs 64x64 tile diff (`dirty-*.json`) — `DirtyRegionMode = ReportOnly` (read-back = 0)
| Workload | backend | frames compared | changed tiles | tiles flagged by hint | **FN tiles** | **FN pixels** | FP tiles (flagged, unchanged) | rects/frame |
|---|---|---|---|---|---|---|---|---|
| `--caret` | gdi | 19 | 19 | 19 | **0** | **0** | 0 | 1 (`[640,350,4,22]`) |
| `--caret` | gpu | 31 | 232 | 4 850 | **0** | **0** | 4 618 | 1-4 (client area `[1,31,1280,720]` on every present) |
| `--animate 60` | gdi | 501 | 122 682 | 126 252 | **0** | **0** | 3 570 | 1 (client area) |
| `--animate 60 --barcode` | gdi | 496 | 121 554 | 124 992 | **0** | **0** | 3 438 | 1 |
| `--animate 60` | gpu | 563 | 138 001 | 141 876 | **0** | **0** | 3 875 | 1 |
| `--animate 60 --barcode` | gpu | 590 | 144 616 | 148 680 | **0** | **0** | 4 064 | 1 |

False-negative tiles also 0 when only frames without a skipped frame in front of them are counted (`gap_frames` column in
JSON: 0-102 frames per run had a >1.6x median delta). False-positive pixel area: caret gdi 912 px; caret gpu 16.9 Mpx
(= whole client area every frame while only 211 k px really changed); animate 35-43 Mpx over ~500 frames (about 8 %
extra beyond truly changed pixels, mostly static strips inside the client rect). The first frame reports the whole item
`[0,0,W,H]`. The dirty list is never empty for a frame that was delivered.

### Captured rectangle (`rect-{gdi,gpu}.json`, 1280x720 client, 100 % DPI)
| Rect | Value (screen coords) | Size |
|---|---|---|
| `GetWindowRect` | `[300,150,1596,909]` | 1296x759 (includes **7 px invisible resize border** left, right, bottom) |
| `DWMWA_EXTENDED_FRAME_BOUNDS` | `[307,150,1589,902]` | **1282x752** |
| client (`ClientToScreen`) | `[308,181,1588,901]` | 1280x720 |
| `frame.ContentSize` = `item.Size` = texture size | | **1282x752** |

Best pixel match of the captured image against the composed screen is at the **extended-frame-bounds origin** (mean abs
diff 1.8 / 1.4 per channel, versus 7.1 at the window-rect origin and 22 at the client origin) for **both** backends.
So capture == extended frame bounds; **client offset inside the image = (1, 31)** (client origin minus extended-frame
origin); window-rect origin is 7 px left of the image origin.

### Readback cost (`readback-*.json`; ms, mean / p50 / p95; BGRA staging texture, Map(READ), tight copy)
Texture sizes: 720p window 1282x752; "4K" gdi window got clamped by the OS to client 3840x2141 → texture 3842x2173; 4K gpu
3842x2192 (`static-extra.json`).
| | full-frame `CopyResource` + `Map` + memcpy | of which GPU wait in `Map` | of which memcpy | `CopySubresourceRegion` of the central 25 % area, total | xxh3 64x64 tile hash, full frame | tile hash of that 25 % area |
|---|---|---|---|---|---|---|
| 720p gdi | 1.50 / 1.44 / 2.04 | 0.45 | 1.05 | 0.40 / 0.38 / 0.54 | 1.05 / 1.14 / 1.51 | 0.19 |
| 720p gpu | 1.19 / 1.18 / 1.38 | 0.43 | 0.76 | 0.47 / 0.52 / 0.60 | 0.65 / 0.58 / 1.12 | 0.10 |
| 4K gdi | 12.96 / 12.46 / **16.83** | 2.60 | 10.36 | 3.71 / 3.48 / 5.53 | 15.75 / 15.55 / 18.33 | 3.64 |
| 4K gpu | 9.47 / 9.59 / **11.83** | 2.09 | 7.38 | 2.88 / 2.52 / 4.47 | 10.95 / 10.94 / 13.40 | 2.70 |
The `CopyResource` call itself is ~5 us (asynchronous); the cost is the wait plus the CPU read of write-combined mapped memory.
Delivered frame interval during these runs: 720p 18-21 ms mean, 4K 28 ms (gpu) / 38 ms (gdi).

### MinUpdateInterval (`minupdate-*.json`; 4 s per setting, `--animate 240` gpu is vsync-capped at 60 fps, `--animate 60` gdi)
| Setting | gpu fps | gdi fps | interval p95 (gpu) |
|---|---|---|---|
| default (not set; read-back **160 000 ticks = 16 ms**) | 47.8 / 50.0 | 56.3 / 55.0 | 32 ms |
| 1/240 s | 60.0 | 60.0 | 17.5 |
| **1/120 s** | **60.0** | **60.0** | 18.7 |
| 1/60 s | 56.8 | 46.5 | 31 |
| 1/30 s | 25.8 | 26.0 | 51 |
| 1/15 s | 15.0 | 13.8 | 67 |
Setter always returns S_OK and reads back the value set. The default 16 ms interval makes a 60 fps source deliver only
~48-56 fps (frames landing <16 ms after the previous one are skipped, then the next vsync is a late frame).
Rates above 60 fps could not be tested (fixture vsync-capped, see "not measured").

### Resize (`resize-{gdi,gpu}.json`; pool created at 1282x752, window grown by +320x+180, shrunk, grown again)
| Phase | What the frames looked like |
|---|---|
| grown, **pool not recreated** | every frame (103-114 of 114) has `ContentSize` = new size **but texture still 1282x752**: the image is the *top-left crop* at the old size, no scaling; `item.Size` already reports the new size |
| after `pool.Recreate(newSize)` called from the FrameArrived handler | next frames have texture == ContentSize; exactly **1 transitional frame** (new ContentSize, old texture) per change |
| shrunk, recreate on | same, 1 transitional frame; texture equals new size afterwards |
| grown again, pool not recreated (pool at the shrunken size) | texture 882x532 while ContentSize 1382x812: cropped again |
Recreate returned S_OK every time. Detecting `ContentSize != texture size` in the handler is a sufficient trigger.

## Decision
1. **Borderless capture is supported unpackaged on build 26220.** Call `RequestAccessAsync(Borderless)` once at startup
   (cheap, returns Allowed) and set `IsBorderRequired = false` on every session; do not treat a failure of either as fatal
   (fall back to the border on older builds); log the status.
2. `IsCursorCaptureEnabled = false` on every session.
3. **`DirtyRegions` is usable as a *hint* with zero observed false negatives** (0 tiles / 0 pixels over ~2 200 frames,
   six workloads, both backends) but **only for DWM-redirected-bitmap windows (GDI, Chromium, Win32)**. For a DX12 flip-model
   swap chain it reports the whole client area on every present, so it saves nothing. Tile hashing stays the source of
   truth; the hint only selects which tiles to read back and hash.
4. **The capture image is exactly `DWMWA_EXTENDED_FRAME_BOUNDS`**; map input with
   `client_offset = ClientToScreen(0,0) - extended_frame_origin` (here (1,31)); never use `GetWindowRect` (7 px invisible border).
5. **Set `MinUpdateInterval` to <= 1/120 s on every session** — not an optimisation but a requirement: the 16 ms default
   drops a 60 fps source to ~48-56 fps.
6. Recreate the frame pool whenever `ContentSize != pool/texture size`, in the handler, then reset tiles and send a full frame.
7. **Readback strategy:** at 720p a full readback + hash costs ~2.5 ms (fine). At 4K a full CPU readback + hash costs
   ~21-29 ms per frame (> one 60 Hz frame), so full-frame CPU hashing cannot sustain 60 fps at 4K. Use dirty-region readback
   (`CopySubresourceRegion` of only the flagged tiles: 25 % area = ~3-4 ms) for DWM-bitmap windows; for flip-model windows
   at 4K either cap the capture rate (30 fps) or hash on the GPU (compute shader, `01 §6` follow-up). 720p/1080p is the v1 target.
8. A static window costs 1 frame; budget for bursts on activation changes (below).

## Consequences
- The differ must treat the caption/focus cross-fade burst (11-26 frames, ~0.3 s, only non-client pixels) as ordinary
  input, and the M2 `--static` acceptance test must hold focus constant (the burst is *correct* WGC behaviour, not a fault).
- `wb-win32` needs a `CaptureSession::new(hwnd, SessionOpts)` that always applies items 1, 2, 5 and exposes `content_size`.
- Dirty hints only pay off for GDI/Chromium/Win32 windows; the engine must not assume they are narrower than the client area.
- Windows 10 behaviour (border cannot be hidden) was not measured here (no such machine).

## Spec changes proposed — applied to `docs/specs` on 2026-11-06 (see the spec diffs; quoted "current text" below is historical)
1. `01 §5`, bullet "Session: ..." currently reads:
   > Session: `IsCursorCaptureEnabled = false`; `IsBorderRequired = false` after `GraphicsCaptureAccess::RequestAccessAsync(Borderless)`; on 24H2+ (PC-Tim 26220 ✔) `DirtyRegionMode = ReportOnly` and read `frame.DirtyRegions` as a **hint**; `MinUpdateInterval` = 1/120 s. ⚠ S4 verifies dirty-region accuracy (false negatives must never happen — tile hashing stays the source of truth) and which rectangle the capture covers (expected: `DWMWA_EXTENDED_FRAME_BOUNDS`).

   Replace with:
   > Session: `IsCursorCaptureEnabled = false`; `RequestAccessAsync(Borderless)` once at startup (returns Allowed for an unpackaged exe on build 26220; `IsBorderRequired = false` also works without it), then `IsBorderRequired = false` per session (failure is non-fatal: the yellow border then shows). **`MinUpdateInterval` must be set to <= 1/120 s on every session** (default is 16 ms and drops a 60 fps source to ~48-56 fps). On 24H2+ `DirtyRegionMode = ReportOnly` and `frame.DirtyRegions` is a **hint**: S4 measured 0 false-negative tiles/pixels over ~2 200 frames (ADR 0004), but flip-model (DX12) windows always report the whole client area, so the hint only narrows GDI/Chromium/Win32 windows. Tile hashing stays the source of truth. ✔ S4: the capture image is exactly `DWMWA_EXTENDED_FRAME_BOUNDS` (`ContentSize` = its size; `GetWindowRect` is 7 px larger left/right/bottom).

2. `01 §5`, bullet "Readback: ..." currently reads:
   > Readback: `CopySubresourceRegion` only the tiles intersecting dirty regions into a staging texture, `Map`, hash. Without hints: full-frame readback.

   Replace with:
   > Readback: `CopySubresourceRegion` only the tiles intersecting dirty regions into a staging texture, `Map`, hash. Without hints: full-frame readback. Measured (ADR 0004): full-frame readback + 64x64 xxh3 hashing costs ~2.5 ms at 720p but ~21-29 ms at 4K (CPU read of mapped memory dominates), so at 4K without a narrow dirty hint (flip-model windows) cap the capture rate or hash on the GPU.

3. `01 §5`, bullet "On `ContentSize` change: ..." — append: "Detect it as `frame.ContentSize != pool size`; without a recreate WGC keeps delivering frames at the old texture size (top-left crop, no scaling), and the first frame after `Recreate` may still carry the old texture."

4. `04 M2` acceptance "`--static`, 10 s after the first frame: payload bytes = 0, frames sent = 0" — add: "(fixture keeps keyboard focus and nothing else is activated during the window: every activation change produces a 11-26 frame burst of real caption pixel changes, ADR 0004)".

5. `04 M2`: "`--caret`: ≤ 2 tiles per blink" — measured gdi: 1 tile changed per frame, 19 frames/10 s (1.9 fps); gpu: the same pixels but the dirty hint is the whole client area, so only the tile hash can meet the bound. No text change, note only.

6. `02 §2` (window-relative mapping, lines ~51-52): no change; confirmed. Optional addition: "measured client offset (1,31) at 100 % DPI on Windows 11 26220".

## Not measured / limitations
- **Pixel proof that `IsCursorCaptureEnabled=false` removes the cursor** was not taken: it needs moving the user's mouse pointer (and S3 is about `SetCursorPos` vs Barrier). Only the setter result and read-back were verified.
- Rates above 60 fps (the fixture is vsync-capped at 60 fps on this machine), so the claim "1/120 s is enough for >60 Hz content" is untested; 1/120 s verifiably removes the 16 ms default cap at 60 fps.
- Windows 10 / non-24H2 behaviour; scaling above 100 % DPI; multi-monitor; HDR.
- Dirty-region semantics under heavy frame dropping (the test consumed every frame; 0-102 delivered frames per run followed a skipped frame and still showed 0 false negatives).
