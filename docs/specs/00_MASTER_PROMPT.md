# WindowBridge — Harness Directive (v2)

> Entry point for the autonomous build harness. This suite supersedes the Gemini drafts in the
> project root (`gemini-code-*.md`, `Full discussion Plan.md`), which are kept only as history.
> `../PLAN_REVIEW.md` explains what changed and why.

## 1. Mission
Build **WindowBridge**: the user drags any window to the edge of one computer's screen and it
continues on the other computer as a floating, interactive PiP window, while the app keeps
running on the origin machine. Non-negotiables:

1. **Freeze-Frame idle.** A static window costs **0 frame-payload bytes** on the wire and **0 %
   hardware-encoder use** on both machines. Control traffic (heartbeats) is allowed: **≤ 1 KB/s total**.
2. **Zero lost windows.** Whatever happens (peer crash, LAN drop, `taskkill /F`, `kill -9`, panic,
   hang, logoff, sleep, power loss), every parked window ends up restored and visible on the
   origin's primary monitor.
3. **KVM coexistence.** Never fight Barrier / Input Leap / Deskflow for the screen edge or the
   cursor. No virtual display drivers, no virtual screens at X < 0.
4. **Provenance.** Every PiP shows which machine and which process it comes from.
5. **Commercial quality from day one.** Structured, tested, authenticated + encrypted, packageable.
   No hostnames, IPs or screen sizes hardcoded in product code (testbed values live in `testbed.toml`).

## 2. Read order (all in `specs/`)
| File | Content |
|---|---|
| `01_SYSTEM_ARCHITECTURE.md` | processes, crates, parking, capture, Freeze-Frame codec state machine, PiP renderer, edge trigger |
| `02_INPUT_AUTO_DETECTION.md` | InputRouter profiles, coordinate mapping, closed-loop escalation, keyboard model, Linux input |
| `03_FAILSAFE_AND_OVERLAY_UX.md` | lease journal, guardian, every recovery trigger, restore semantics, HUD badge, drop strip |
| `05_WIRE_PROTOCOL_AND_SECURITY.md` | QUIC transport, messages, versioning, pairing, threat model |
| `06_HARNESS_OPERATIONS.md` | driving both PCs, session/env gotchas, safety rails, test fixtures, evidence rules |
| `04_PHASED_EXECUTION_CHECKLIST.md` | milestones M0–M10 with measurable acceptance tests — read last, then execute |
| `07_PRODUCT_AND_GO_TO_MARKET.md` | positioning, scope, pricing, packaging, legal — guides decisions, not code |

## 3. Operating rules
1. **Evidence or it didn't happen.** A milestone is done only when its acceptance evidence
   (result JSON, metrics, logs, screenshots, ADRs) is committed under `docs/evidence/Mx/` and the
   checklist item links to it. Never report "working" from code inspection or a single eyeball run.
   (The earlier attempt was declared "fully implemented and active" and did not work.)
2. **Spikes before structure.** Statements marked **⚠ SPIKE** are hypotheses. Run the spike, write an
   ADR (`docs/adr/NNNN-title.md`: context, options, measured data, decision), then build. If a spike
   contradicts a spec, fix the spec in the same commit and reference the ADR.
3. **One planned human checkpoint:** after M1 (spikes), summarise ADRs and scope changes for the
   user and wait for a go-ahead. Otherwise stop and ask only for the cases in `06 §6`.
4. **Safety rails in `06 §5` are hard rules** — above all: never stop, restart or reconfigure Barrier,
   the GoXLR audio bridge, the SSHFS mounts or KWin; park only fixture windows; every test teardown
   runs `windowbridge recover --all`.
5. **No silent scope cuts.** If something can't meet its acceptance bar, record it in the ADR /
   checklist as red with data, and raise it at the next checkpoint.

## 4. Testbed (development only)
| | PC-Tim | linux-ai |
|---|---|---|
| OS | Windows 11 25H2, build 26220 | CachyOS (kernel 7.3), KDE Plasma 6.8.2 / KWin 6.8.2, **Wayland** session ✔ |
| Display | 3840×2160, 100 % scale, single primary monitor | 3440×1440 @ 180 Hz ultrawide (DP-2), scale 1 |
| GPU | RTX 3090 | RTX 3090 |
| LAN | 192.168.50.238; Realtek 2.5GbE **linked at 1 Gbps**; Windows network profile **Public**; ping to linux-ai ~1 ms | 192.168.50.45 (`enp5s0`, 1 Gbps); also tailscale0, docker0 |
| KVM role | **Barrier 2.4.0 server** (`barriers.exe`, elevated mode, Barrier encryption off); config `%LOCALAPPDATA%\Barrier\pc-tim-server.sgc` | **Deskflow client** (`deskflow-core client`, libei-based Wayland input) connected to the Barrier server |
| Layout | linux-ai is physically LEFT: PC-Tim left edge (X = 0) ↔ linux-ai right edge (X = 3439) — confirmed by Barrier's `links` section | |
| Toolchain | MSVC Build Tools 2022 ✔, git ✔, Python 3.12 ✔, nvidia-smi ✔, Rust 1.99.1 ✔ (M0) | Rust 1.99.1 ✔, clang 23, base-devel, libei 1.6, PipeWire 1.6, xdg-desktop-portal-kde ✔; plasma-wayland-protocols missing (not needed yet) |
| Access | harness runs locally on PC-Tim, in the user's session | SSH as **`linuxtim`** (not `timot`) with PC-Tim's key; `Host linux-ai` alias in PC-Tim's `~/.ssh/config`; passwordless sudo exists but the harness must ask before using it |

## 5. Scope for v1
- **Direction A (primary): Windows-origin → Linux PiP**, fully interactive.
- **Direction B: Linux-origin → Windows PiP**, built in M8. S6 passed (ADR 0006): input reaches the
  origin window via `org_kde_kwin_fake_input` by un-minimizing it while its PiP is hovered (it is
  briefly visible on linux-ai then); the sanctioned portal + libei path still has to be fixed in M8.
- Out of scope for v1: audio forwarding (GoXLR bridge covers it), clipboard (KVM covers it),
  UI for > 2 peers (protocol supports it), macOS, GNOME (portal fallback keeps it possible).

## 6. Start
Begin with **M0** in `04_PHASED_EXECUTION_CHECKLIST.md`. Never start Mx+1 while Mx is red.
