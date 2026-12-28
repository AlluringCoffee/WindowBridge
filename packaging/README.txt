WindowBridge 1.7.0
==================

WindowBridge is open-source (MIT OR Apache-2.0) software that connects up to 8
Windows and Linux computers (including Raspberry Pi 4 and Pi 5 on ARM64) into
one desk. Send any window to another computer's screen as a live, interactive
picture-in-picture window (pixel-exact when still, hardware video while moving),
share your mouse, keyboard and text/PNG clipboard across a visual 2D screen map,
and stream encrypted bidirectional LAN audio (speakers + on-demand microphone).

Quick start
-----------
1. Install WindowBridge on each computer (no administrator or root rights needed):

   A. Single-file installer (recommended):
      Windows (x64):      run WindowBridge-Setup-1.7.0-x64.exe
      Linux (x86_64):     sh WindowBridge-1.7.0-x86_64.run
      Linux (ARM64 / Pi): sh WindowBridge-1.7.0-aarch64.run

   B. Portable archive:
      Unzip WindowBridge-1.7.0-windows-x64.zip on Windows, or unpack
      WindowBridge-1.7.0-linux-x86_64.tar.gz on Linux and optionally run
      `sh install.sh` inside the `WindowBridge` folder.

2. Launch "WindowBridge" from your Start menu / application menu on each computer.
3. Follow the short first-run guide: name your computer, pick the other computer,
   click "Show a PIN" on one and enter that 6-digit PIN on the other.
4. Arrange your screens in Setup > 2D Screen Map (drag monitors to match your
   desk and click "Identify screens" to check).
5. Send a window: drag any window past the monitor edge facing another computer
   (Windows & Linux X11), focus any window and press `Win+Shift+Alt+Arrow` (or
   `Win+Shift+Alt+1..8` for computer N), or use the "Send a window" tab. Drag
   the picture-in-picture window back across the home edge, press the opposite
   arrow, or click "Return" on the picture-in-picture bar to bring it home.
   Press `Win+Shift+Alt+Backspace` (Panic) to return everything and release all
   keys immediately.

Requirements
------------
Windows:  Windows 10 or 11 (64-bit). Uses NVENC on NVIDIA GPUs and Windows Media
          Foundation (D3D11VA / software MFT) on AMD, Intel and virtual GPUs.
Linux:    Any modern x86_64 or aarch64 Linux desktop (KDE Plasma 6 Wayland,
          XFCE/Cinnamon/MATE/i3 on X11, Sway/Hyprland/COSMIC/labwc, GNOME).
          Pure-LGPLv2.1 FFmpeg 9.1 video libraries are bundled inside `lib/`.
          Sending windows *from* Linux with background parking and input requires
          an X11 session (`ADR 0009`).
Network:  Computers on the same local network with UDP port 49200 open.

More information
----------------
See INSTRUCTIONS.md in this folder, plus PRIVACY.txt, CHANGELOG.txt, LICENSE.txt
and THIRD-PARTY-NOTICES.txt.
Uninstall: Windows — Settings > Apps > Installed apps > WindowBridge > Uninstall
(or run Uninstall.cmd from the zip); Linux — run `~/.local/share/WindowBridge/uninstall.sh`
or `sh WindowBridge-1.7.0-x86_64.run --uninstall`.
