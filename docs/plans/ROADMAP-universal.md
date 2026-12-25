# WindowBridge — Universal Roadmap (any PC, any mix, up to 8 machines)

Status: plan, approved order by owner 2026-11-09. Nothing in this document is built yet unless
marked **(exists)**.

## 1. Goal

A person with no technical background installs one file on each computer, the computers find each
other, they type a PIN once, drag the screens into place on a map, and from then on:

- one mouse, keyboard and clipboard work across every computer (up to 8), and
- any window on a Windows PC can be sent to any other computer's screen and used there.

It must work on a freshly installed Windows 10/11 PC and on a freshly installed Linux PC of any
mainstream distribution and desktop, with nothing to look up or install by hand.

### What "any" honestly means

| Capability | Windows | Linux x86-64 (any desktop) | Raspberry Pi 4/5 |
|---|---|---|---|
| Share mouse / keyboard / clipboard (send and receive) | yes | yes | yes |
| Show a window sent from another PC | yes | yes | yes |
| Send its own windows to another PC | yes **(exists)** | Phase 6, limited (see §8) | no (too slow to encode) |

KDE Plasma cannot be shipped inside an application: it is the whole desktop. The answer in this
plan is the reverse: WindowBridge stops needing KDE. It carries its own pieces and talks to
whatever desktop it finds (§5).

## 2. Where we are (2026-11-09)

Exists and live-tested on PC-Tim + linux-ai: window teleport Windows → KDE Linux with hardware
video, input back to the window, game keys, mouse/keyboard sharing Windows → Linux, shared text
clipboard, auto-pause, control panel, binary-only archives.

Gaps this roadmap closes: manual IP + fingerprint pairing; one peer in the UI; left/right layout
only; two hotkeys; KDE-only Linux; NVIDIA-only video on Windows; system FFmpeg 9 required on
Linux; no installer, no signing; Linux cannot control Windows; no Windows viewer outside loopback.

## 3. Architecture changes that everything else depends on

1. **Roles per machine, not per product.** Every install has the same four services and enables
   the ones its OS supports: *controller* (its mouse/keyboard can leave), *target* (accepts
   input), *origin* (sends windows), *viewer* (shows windows). Advertised in `Hello` capabilities.
2. **Mesh, controller-centric.** Every paired machine keeps one QUIC connection to every other
   (8 machines = 28 links, trivial on a LAN). The machine whose physical mouse is in use owns a
   virtual cursor on the shared map and sends input **directly** to whichever machine the cursor
   is on. Crossing from B to C is a switch of destination on the controller; B never relays.
3. **One shared "desk" document.** Group id, member list (name, device id, certificate
   fingerprint, screens with size and scale), 2D positions, hotkey table, per-machine options.
   Versioned; an edit on any machine is signed by that member and replicated to all; highest
   version wins, ties by device id. Replaces the testbed TOML and `[layout] left_of`.
4. **Desktop abstraction on Linux** (`wb-desktop` trait with back ends, §5). All KDE-specific
   calls (`wb-linux::bridge`, `eis`, `klipper`, KGlobalAccel shortcuts) move behind it.
5. **Codec negotiation.** Origin and viewer agree on the best codec both have; software fallback
   always exists so video never depends on a GPU brand (§6).
6. **Protocol versioning rule** stays: append-only variants, minor bump, gate on peer minor.

## 4. Phase 1 — Dummy-proof setup  (maps to old M9 "product layer")

**Outcome:** two fresh PCs, one download each, working in under three minutes with no IP
addresses, fingerprints or terminal.

Build:
- **Discovery:** mDNS/DNS-SD service `_windowbridge._udp` (pure-Rust responder, no Avahi/Bonjour
  dependency). Fallback when multicast is blocked: "Add by address" field.
- **PIN pairing:** machine A shows a 6-digit PIN; typed on machine B; a PAKE (SPAKE2) over the
  QUIC link proves both sides know it and exchanges certificate fingerprints. Three wrong tries
  locks pairing for a minute. Result is stored in the trust store; pairing is never automatic.
- **Trust store + desk document** (§3.3) replace hand-edited config. Remove/forget a computer.
- **First-run wizard** in the control panel: name this computer → find others → PIN → place on
  the map → choose what to share → done. Every later page works without the wizard.
- **Doctor:** a built-in checker that runs at first start and from Help: firewall port, graphics
  driver, video decoder/encoder, input permission, clipboard access, other mouse-sharing
  programs. Each finding has a plain sentence and, where possible, a "Fix it" button.
- **Windows installer:** signed setup `.exe` (per-user install, optional all-users), Start-menu
  entry, start-at-login, firewall rule for the UDP port (the one admin prompt), uninstaller that
  removes everything, in-place upgrade. Engine runs as the user, never as a service.
- **Linux installer:** one self-contained file `WindowBridge-x86_64.run` (and `-aarch64.run`):
  unpacks to `~/.local/share/WindowBridge`, adds the menu entry and autostart, and carries its
  own libraries (§5.1). No package manager. One optional admin prompt (polkit) only when the
  Doctor needs to open a firewall port or grant input access. `.deb`/`.rpm`/AUR can follow.
- **Updates:** "Check for updates" button reading a signed version file from a URL the owner
  controls. Off until the owner has a download site.
- **Tray icon** on both platforms: status, pause sharing, bring everything back, open panel.

Acceptance: a person who has never seen the program pairs a clean Windows VM and a clean Linux
VM following only on-screen text; uninstall leaves no files, registry values or firewall rules.

Owner decisions needed: code-signing route (Azure Trusted Signing, roughly $10/month, or an OV
certificate, roughly $200–400/year); download/update host; product name check.

## 5. Phase 2 — Linux on any distro and desktop ("our own system")

Pulled ahead of multi-PC polish because every later phase needs it and it removes the KDE and
FFmpeg prerequisites.

### 5.1 Self-contained bundle
- Ship our own FFmpeg libraries (LGPL build: H.264/HEVC/AV1 decode, VAAPI + NVDEC + V4L2 hardware
  paths, no GPL parts), libei, xkbcommon and everything else not guaranteed on a base install.
  Built against an old glibc (manylinux-style container) so one file runs on Ubuntu 22.04+,
  Debian 12+, Fedora 39+, Arch, openSUSE, Mint, Pop!_OS, Raspberry Pi OS Bookworm.
- Only assumed from the system: a graphical session, glibc, and the GPU's own OpenGL/Vulkan
  driver (always present on a desktop install). No GPU: software rendering still works.
- This resolves the WTFPL/FFmpeg licence question: we ship a known LGPL build with its notices.

### 5.2 Desktop back ends (picked automatically, best first)

| Need | KDE Wayland | GNOME Wayland | wlroots (Sway, Hyprland, labwc/Pi OS, COSMIC) | Any X11 desktop | Last resort |
|---|---|---|---|---|---|
| Place window picture exactly, keep on top | KWin scripting **(exists)** | bundled Shell extension, else ordinary window | layer-shell overlay | override-redirect / EWMH | ordinary window the user drags |
| Receive mouse/keyboard | portal + libei **(exists)** | portal + libei | virtual-pointer / virtual-keyboard protocols | XTest | uinput (one admin prompt) |
| Capture mouse/keyboard to send elsewhere | InputCapture portal | InputCapture portal | uinput/evdev grab (one admin prompt) | XInput2 grab | evdev grab |
| Clipboard | data-control protocol (replaces Klipper) | Shell extension, else sync on focus | data-control protocol | X selections | manual "send clipboard" hotkey |
| Global hotkeys | KGlobalAccel **(exists)** | GlobalShortcuts portal / extension | evdev listener | XGrabKey | evdev listener |

- The "ordinary window" fallback means the worst case on an unknown desktop is still a working,
  usable picture window; it just is not auto-positioned.
- GNOME honesty: a Shell extension on Wayland only loads after the user logs out and in once.
  The wizard says so in one sentence and works in fallback mode until then.
- uinput/evdev paths need membership of the `input` group or a udev rule: the Doctor offers one
  polkit prompt and explains why. Never silent.

### 5.3 Video on every machine (§3.5)
- Decode: NVDEC → VAAPI (Intel/AMD) → V4L2 (Pi) → software. Probe at start **(probe exists)**.
- Encode on Windows: NVENC **(exists)** → AMD AMF → Intel Quick Sync → Media Foundation →
  software H.264 (OpenH264, BSD). Lossless tiles for still content stay as they are.

Acceptance (VM matrix, automated where the harness allows): Ubuntu LTS (GNOME Wayland), Fedora
(GNOME), Fedora KDE, Linux Mint (Cinnamon X11), Arch + Sway, Pop!_OS COSMIC, Debian 12 (X11).
On each: install from the single file with no other step, pair, receive a window, be controlled,
copy text both ways. Result table recorded per distro; any "fallback mode" is named, not hidden.

## 6. Phase 3 — Many computers, the map, and hotkeys

**Outcome:** up to 8 machines behave like one desk.

- **Map editor** in the control panel: every screen of every computer is a rectangle; drag to
  arrange in two dimensions, snap to edges, gaps and offsets allowed, multi-monitor machines
  shown as they really are. Works like display settings. Saved to the desk document and
  replicated. "Identify" flashes each computer's name on its own screen.
- **Routing:** from the map, the engine derives which edge segment leads to which screen. Dead
  corners optional. A crossing needs a small push (configurable delay or double-tap) so the
  pointer does not leave by accident.
- **Any machine can be the controller:** whichever physical mouse moved last owns the pointer;
  two people using two machines at once simply do not cross into a machine in local use.
- **Clipboard:** one group clipboard; newest copy wins; private marks respected.
- **Hotkey system:** a table of *chord → action (+ target)*, editable in the panel, with
  conflict detection and a "press the keys" recorder. Actions:
  send window to computer N / to the left, right, up, down; bring this window back; bring
  everything back; jump pointer to computer N; jump pointer home; lock pointer to this screen
  (toggle, for games); pause all sharing; send clipboard now; next/previous computer;
  show the map; panic key (return every window and release every key, on all machines).
  Defaults: `Win+Shift+Alt+Arrow` send, `Win+Shift+Alt+1…8` send to computer N,
  `Ctrl+Alt+1…8` jump pointer, `Win+Shift+Alt+End` come home, `Win+Shift+Alt+Backspace` panic.
- **Limits and safety:** per-machine switches (accept input: yes/no; accept windows: yes/no;
  share clipboard: yes/no); a machine in a full-screen game never gives up the pointer
  **(exists)**; auto-pause for other mouse-sharing programs **(exists)**; modifier and button
  state is released on every hand-over and on link loss **(exists for two machines)**.
- **Scale targets:** 8 machines, 28 links, 4 windows per machine; idle cost under 1 % CPU.

Acceptance: 4 real or virtual machines in an L-shaped map; pointer and clipboard reach all four;
window sent from A to D by number hotkey; unplugging any one machine never strands the pointer
or a window on another; map edit on one machine appears on the others within 2 seconds.

## 7. Phase 4 — Windows → Windows

- Windows viewer: picture window placed and kept on top with Win32 (the renderer already runs on
  Windows in loopback **(exists)**); hardware decode via D3D11VA with software fallback.
- Windows as input target and controller for another Windows PC (hooks + `SendInput`; secure
  desktop/UAC prompts cannot be controlled without a service and are shown as "use the local
  keyboard" — stated limit).
- Acceptance: needs a second Windows PC or VM with GPU passthrough. Same test list as M4/M5/M7.

## 8. Phase 5 — Raspberry Pi and other ARM screens

- aarch64 build of the bundle; Pi OS Bookworm (labwc, wlroots back end from Phase 2).
- Viewer + input target + controller + clipboard. Not an origin.
- Hardware decode: Pi 5 HEVC, Pi 4 H.264/HEVC through V4L2; origin picks a codec and size the
  Pi can decode (cap 1080p60 on Pi 4). Measured, not assumed.
- Acceptance: a Pi 5 and a Pi 4 on the owner's network, each as the fourth screen of a desk.

## 9. Phase 6 — Linux as a sender (old M8), with stated limits

Wayland does not let one program capture and drive another program's window in the background.
What is achievable:
- Capture a chosen window through the ScreenCast portal (the desktop shows its own picker once
  per window; cannot be skipped).
- Keep the window usable by moving it to a WindowBridge-created virtual screen where the back
  end allows it (KDE, wlroots, X11), and direct input there. On GNOME: view-only.
- X11 sessions: full support (XComposite capture + XTest), closest to the Windows behaviour.
- A spike with measurements and an ADR comes first; the phase is cut to what the spike proves.

## 10. Phase 7 — Release

Benchmarks, written user guide, website text, signed installers for Windows, x86-64 Linux and
ARM Linux, licence review by a lawyer, privacy note update, crash-report opt-in decision,
version 1.0 tag. (Old M10.)

## 11. Cross-cutting rules

- Every phase: plan doc → build → automated checks on Windows and Linux → live test with the
  owner present → evidence folder → commit only when the owner says so.
- Standing safety rules stay in force (no passwords, sudo only with consent, no killing by
  name, no logging of typed text, titles or clipboard, owner present for any live input test).
- Each phase ends with rebuilt, verified, binary-only packages.
- Old machines keep working: a newer build talks to an older one at the older one's level.

## 12. Test equipment needed

| For | Needed | Have |
|---|---|---|
| Phases 1–3 | Clean Windows VM; Linux VMs listed in §5 (free) | PC-Tim can host VMs if virtualisation is on |
| Phase 3 | 4 machines (2 real + 2 VMs is enough) | PC-Tim, linux-ai |
| Phase 4 | Second Windows PC, or a VM with a GPU | not yet |
| Phase 5 | Raspberry Pi 5 and Pi 4 with screens | not yet |

VMs cannot show hardware video or real GPU behaviour, so each phase still needs one real-hardware
pass before it is called done.

## 13. Biggest risks

1. **GNOME on Wayland** restricts placement and clipboard most; plan assumes extension + fallback.
2. **Input capture on wlroots** needs a privileged path; one admin prompt is unavoidable there.
3. **Code signing** costs money and takes days to set up; unsigned builds scare users.
4. **Linux as a sender** may end up X11-only plus limited Wayland; decided by the spike.
5. **Scale of the work:** Phases 1–3 are the product; 4–6 are reach. Stop points are after 1, 3.

## 14. Order of execution

1. Phase 1 — dummy-proof setup (discovery, PIN, installers, wizard, doctor)
2. Phase 2 — any Linux (bundle, desktop back ends, universal video)
3. Phase 3 — many computers, map, hotkeys
4. Phase 4 — Windows → Windows
5. Phase 5 — Raspberry Pi
6. Phase 6 — Linux as a sender
7. Phase 7 — release

Phase 2 sits before the multi-PC work, one step earlier than first discussed, because the
"fresh Linux, no prerequisites" requirement and the Pi both depend on it, and because friends
testing Phase 1 will mostly not be on KDE.
