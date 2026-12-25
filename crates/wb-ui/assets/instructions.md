# How WindowBridge works

WindowBridge connects up to **8 Windows and Linux computers** (including Raspberry Pi 4 and Pi 5) into one shared desk. Send any window to another computer's screen as a live **picture-in-picture** (`PiP`) window that you can click, type into, scroll and resize while the real app keeps running on its home machine, and optionally share your mouse, keyboard and clipboard across all screens.

## What you need

- **Windows 10 or 11 (64-bit)**, **Linux (`x86_64`)**, or **Raspberry Pi OS Bookworm (`aarch64`)** on each computer.
- Any graphics card works: NVIDIA (`NVENC` / `NVDEC`), AMD and Intel (`Media Foundation` on Windows, `VAAPI` / `DRM` on Linux), Raspberry Pi (`V4L2` / `DRM`), or lossless tile fallback when no hardware video codec is available. On Linux, pure-LGPLv2.1 FFmpeg 9.1 decoding libraries are bundled automatically inside `lib/`.
- All computers connected to the **same local network**, allowing incoming **UDP port 49200** in their firewall.

## First-time setup and the 2D screen map

1. Open **WindowBridge** on each computer.
2. The first-run guide discovers nearby computers automatically. Give each computer a name, press **Show a PIN** on one, and enter that 6-digit PIN under **Type a PIN** on the other.
3. Open **Setup** to arrange your monitors in the **2D Screen Map**: drag monitor boxes so their touching edges match your physical desk (side-by-side, vertical, L-shaped, or 2x2) and press **Save**. Map edits replicate to every paired computer within a second.
4. Click **Identify screens** to flash each computer's slot number (`1..8`) and name on its display.
5. If anything is blocked, open **Check my setup** for plain-English network, firewall and graphics checks.

## Sending and returning windows

- **Directional hotkeys:** click the window you want to send and press `Win+Shift+Alt+Left`, `Right`, `Up` or `Down` toward the target computer.
- **Number hotkeys:** press `Win+Shift+Alt+1..8` to send the active window directly to computer `1..8` (`1` brings windows home).
- **Send a window tab:** pick an open application from the list on Windows or Linux X11 and press **Send**.
- **Bringing windows back:** click **Return** in the picture-in-picture's top bar, click **Return** or **Return all** on the **Home** tab, press the opposite arrow hotkey, or press **Panic** (`Win+Shift+Alt+Backspace`) to return every window and release all keys on every computer at once.

## Using the picture-in-picture

- Click, scroll, drag edges to resize, and type normally. Still content is pixel-exact; moving content streams as smooth hardware video and settles back to lossless pixels automatically.
- Games and full-canvas apps receive real key down/up events (`W/A/S/D`, `Ctrl+C`) and relative mouse deltas when the cursor is captured.

## Two-way mouse, keyboard and clipboard sharing

1. Turn off other edge-sharing tools (Barrier, Deskflow, Input Leap, Synergy) first, or let WindowBridge auto-pause while they are connected.
2. Open **Setup**, enable **Mouse and keyboard** sharing (and per-computer switches: accept input, accept windows, share clipboard text), adjust **Dead corners** and **Crossing push delay** if desired, then press **Save**, **Stop** and **Start**.
3. Move any physical mouse across a shared screen edge on your 2D map (including multi-hop L-shaped layouts) to control the neighbouring computer, or jump directly with `Ctrl+Alt+1..8`.
4. Press `Win+Shift+Alt+End` to jump the pointer home, or toggle **Lock cursor to this screen** while playing full-screen games.
5. Plain text copied to the clipboard syncs across the group; private password-manager copies are never read or sent.

## Customising keyboard shortcuts

- Open **Setup** and scroll to **All keyboard shortcuts**.
- Click **Record** next to any action, press your new key combination, check that no conflict warning is shown, and press **Save**.

## Stated platform limits

- **Windows UAC / Secure Desktop:** Windows elevation prompts and lock screens require the local keyboard because WindowBridge installs per-user without a privileged system service. Elevated Windows apps are shown with a `VIEW-ONLY` badge.
- **Linux Wayland window sending:** Linux receives windows on both Wayland and X11, and sends windows with full background parking and input on **X11 sessions** (`XFCE`, `Cinnamon`, `MATE`, `i3`, `Xorg`). Wayland forbids unprivileged background window capture and background per-window input (`GNOME Wayland` is view-only).

## Recovery and troubleshooting

- Every sent window is saved in a crash-recovery lease journal before it is hidden. Stopping WindowBridge—or the automatic guardian after a crash—restores windows to their original screen placement. You can also press **Recover windows** on the **Help** tab at any time.
- **Not connecting:** run **Check my setup** first to verify `UDP 49200` firewall rules on both computers.
- **Choppy motion:** prefer wired Ethernet (`1GbE` / `2.5GbE`) or lower the maximum video Mbit/s on the **Setup** page.
