#!/usr/bin/env python3
"""M5 part C: cross-PC acceptance of the input return path (PC-Tim origin, linux-ai viewer PiP).

Runs on PC-Tim; drives linux-ai over ssh. Input is driven ONLY through the linux viewer's debug command
`windowbridge input --lease ID --json EV` (PiP-pixel, winit-like events through the real mapper) and
`windowbridge pip-size`; results are read from the fixture's `--input-log`, window titles (GetWindowText),
read-only Win32/COM/UIA queries and the agents' `status` / `stats`.

Cases (docs/plans/M5.md, docs/specs/04 M5):
  clicks     100 random source-client points at PiP scales 50/100/150 % -> logged client coords within +-1 px
  drag       gdi fixture + nested Edit drag-select: every move between down and up carries MK_LBUTTON, none after
  wheel      line +-1 notch -> +-120 at the right screen point; pixel deltas accumulate
  keys       "Héllo ✓ 漢字" (per-key text + ime_commit) exact WM_CHAR; Enter/Backspace/arrows; Ctrl+A with Ctrl
             state; PC-Tim's real modifier state untouched (GetAsyncKeyState sampled before/during/after); Alt
  no-false-escalation   20 clicks on a --static blank canvas: profile unchanged, escalations 0
  view-only  a blocklisted fixture -> VIEW_ONLY badge, nothing forwarded
  apps       chrome, edge, explorer, charmap, vscode, wpf, dpi-unaware  (+ docs/evidence/M5/apps/notes.md matrix)
  regressions m2_acceptance, m3_acceptance, m4_local_check into docs/evidence/M5/regression/<m2|m3|m4-local>/

# ======================================================================================
# HARD SAFETY RULES (both machines are the user's working PCs)
#  * PC-Tim: only windows this script launched are teleported (unique titles / our pids); only pids we started are
#    killed (process tree by root pid); explorer.exe is NEVER killed (its folder window gets WM_CLOSE).
#    No SetForegroundWindow / SendInput / cursor / clipboard; WB_NO_ACTIVATE=1; --no-hotkey. Read-only Win32/COM/UIA.
#  * linux-ai: build only in ~/scratch/wb-m5; the agent runs as the transient user unit wb-m5-agent; no input is
#    injected on its desktop, only the `input` debug command (PiP mapper -> session). No sudo.
#  * finally: return the lease, shutdown, recover --all, no journal left, no window invisible/off-screen, linux unit
#    stopped, temp dirs removed.
# ======================================================================================

Usage: python tools/m5_acceptance.py [--cases clicks,drag,...] [--no-build] [--no-sync] [--evidence-dir DIR]
"""

import argparse
import ctypes
import io
import json
import math
import os
import random
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import traceback
from ctypes import wintypes
from datetime import datetime, timezone
from pathlib import Path

import psutil

ROOT = Path(__file__).resolve().parent.parent
EVIDENCE = ROOT / "docs" / "evidence" / "M5"
BIN_WB = ROOT / "target" / "release" / "windowbridge.exe"
BIN_FIXTURE = ROOT / "target" / "release" / "wb-testpattern.exe"
BUILD_CMD = [str(Path(os.environ.get("USERPROFILE", str(Path.home()))) / ".cargo" / "bin" / "cargo.exe"), "build", "--release", "-p", "wb-app", "-p", "wb-testkit"]
PAGE = ROOT / "tools" / "m5_page" / "index.html"
WPF_PS1 = ROOT / "tools" / "m5_wpf.ps1"
EXPL_PS1 = ROOT / "tools" / "m5_explorer.ps1"

LINUX = "linux-ai"
LINUX_IP = "192.168.50.45"
PORT = 49200
REMOTE_DIR = "~/scratch/wb-m5"
REMOTE_BIN = "$HOME/scratch/wb-m5/target/release/windowbridge"
UNIT = "wb-m5-agent"
SYNC_EXCLUDE_PREFIX = ("target",)
SYNC_EXCLUDE_DIRS = {".git", "__pycache__"}

TITLE_PREFIX = "wb-m5-"
FIXTURE_SIZE = "1280x720"
FIXTURE_POS = "40,1300"
SW_SHOWNOACTIVATE = 4
CREATE_NO_WINDOW = subprocess.CREATE_NO_WINDOW
CHROME = Path(r"C:\Program Files\Google\Chrome\Application\chrome.exe")
EDGE = Path(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe")
CHARMAP = Path(r"C:\Windows\System32\charmap.exe")
VSCODE = Path(os.environ.get("LOCALAPPDATA", "")) / "Programs" / "Microsoft VS Code" / "Code.exe"
POWERSHELL = Path(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
ALLOW_EXES = ["wb-testpattern.exe", "wb-m5-blocked.exe", "chrome.exe", "msedge.exe", "charmap.exe", "explorer.exe",
              "Code.exe", "powershell.exe"]

MK_LBUTTON = 0x0001
VK_ = {"ctrl": 0x11, "shift": 0x10, "alt": 0x12, "lwin": 0x5B, "rwin": 0x5C}

# --------------------------------------------------------------------------------------
# Win32 (read-only)
# --------------------------------------------------------------------------------------
user32 = ctypes.WinDLL("user32", use_last_error=True)
dwmapi = ctypes.WinDLL("dwmapi")
WNDENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
user32.EnumWindows.argtypes = [WNDENUMPROC, wintypes.LPARAM]
user32.EnumChildWindows.argtypes = [wintypes.HWND, WNDENUMPROC, wintypes.LPARAM]
user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
user32.IsWindowVisible.argtypes = [wintypes.HWND]
user32.IsWindow.argtypes = [wintypes.HWND]
user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
user32.GetClientRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
user32.ClientToScreen.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.POINT)]
user32.GetWindowLongW.argtypes = [wintypes.HWND, ctypes.c_int]
user32.GetWindowLongW.restype = ctypes.c_long
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.SendMessageTimeoutW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM, wintypes.UINT,
                                       wintypes.UINT, ctypes.POINTER(ctypes.c_size_t)]
user32.SendMessageTimeoutW.restype = ctypes.c_ssize_t
user32.GetAsyncKeyState.argtypes = [ctypes.c_int]
user32.GetAsyncKeyState.restype = ctypes.c_short
user32.MonitorFromRect.argtypes = [ctypes.POINTER(wintypes.RECT), wintypes.DWORD]
user32.MonitorFromRect.restype = wintypes.HANDLE
dwmapi.DwmGetWindowAttribute.argtypes = [wintypes.HWND, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD]
WM_GETTEXT, WM_GETTEXTLENGTH, WM_CLOSE, EM_GETSEL = 0x000D, 0x000E, 0x0010, 0x00B0
WS_EX_LAYERED, WS_EX_TRANSPARENT, GWL_EXSTYLE = 0x80000, 0x20, -20


def make_dpi_aware():
    try:
        user32.SetProcessDpiAwarenessContext.argtypes = [ctypes.c_void_p]
        user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
    except Exception:
        pass


def win_text(h):
    buf = ctypes.create_unicode_buffer(512)
    user32.GetWindowTextW(h, buf, 512)
    return buf.value


def win_class(h):
    buf = ctypes.create_unicode_buffer(256)
    user32.GetClassNameW(h, buf, 256)
    return buf.value


def win_pid(h):
    p = wintypes.DWORD()
    user32.GetWindowThreadProcessId(h, ctypes.byref(p))
    return p.value


def win_rect(h):
    r = wintypes.RECT()
    return (r.left, r.top, r.right, r.bottom) if user32.GetWindowRect(h, ctypes.byref(r)) else None


def client_origin(h):
    p = wintypes.POINT(0, 0)
    user32.ClientToScreen(h, ctypes.byref(p))
    return p.x, p.y


def client_size(h):
    r = wintypes.RECT()
    user32.GetClientRect(h, ctypes.byref(r))
    return r.right, r.bottom


def frame_origin(h):
    """DWMWA_EXTENDED_FRAME_BOUNDS = what the capture covers (S4, ADR 0004)."""
    r = wintypes.RECT()
    if dwmapi.DwmGetWindowAttribute(h, 9, ctypes.byref(r), ctypes.sizeof(r)) == 0:
        return r.left, r.top, r.right, r.bottom
    return win_rect(h)


def exstyle(h):
    return user32.GetWindowLongW(h, GWL_EXSTYLE) & 0xFFFFFFFF


def top_windows():
    out = []

    @WNDENUMPROC
    def cb(h, _):
        out.append(h)
        return True

    user32.EnumWindows(cb, 0)
    return out


def child_windows(h):
    out = []

    @WNDENUMPROC
    def cb(c, _):
        out.append(c)
        return True

    user32.EnumChildWindows(h, cb, 0)
    return out


def child_info(h):
    return [{"hwnd": c, "class": win_class(c), "text": win_text(c), "visible": bool(user32.IsWindowVisible(c)),
             "rect": win_rect(c)} for c in child_windows(h)]


def find_window(title_sub, pids=None, visible=True):
    t = title_sub.lower()
    for h in top_windows():
        if visible and not user32.IsWindowVisible(h):
            continue
        if t in win_text(h).lower() and (pids is None or win_pid(h) in pids):
            return h
    return None


def wm_gettext(h):
    n = ctypes.c_size_t()
    user32.SendMessageTimeoutW(h, WM_GETTEXTLENGTH, 0, 0, 2, 1500, ctypes.byref(n))
    buf = ctypes.create_unicode_buffer(n.value + 2)
    res = ctypes.c_size_t()
    user32.SendMessageTimeoutW(h, WM_GETTEXT, n.value + 1, ctypes.cast(buf, ctypes.c_void_p).value or 0, 2, 1500,
                               ctypes.byref(res))
    return buf.value


def em_getsel(h):
    res = ctypes.c_size_t()
    user32.SendMessageTimeoutW(h, EM_GETSEL, 0, 0, 2, 1500, ctypes.byref(res))
    return res.value & 0xFFFF, (res.value >> 16) & 0xFFFF


def looks_parked(h):
    ex = exstyle(h)
    return bool(ex & WS_EX_LAYERED) and bool(ex & WS_EX_TRANSPARENT)


def on_screen(h):
    """Visible and intersecting a monitor (MONITOR_DEFAULTTONULL)."""
    r = wintypes.RECT()
    if not user32.IsWindow(h) or not user32.IsWindowVisible(h) or not user32.GetWindowRect(h, ctypes.byref(r)):
        return False
    return bool(user32.MonitorFromRect(ctypes.byref(r), 0))


class ModSampler(threading.Thread):
    """Samples PC-Tim's real modifier state (GetAsyncKeyState) every 2 ms; any pressed modifier is recorded."""

    def __init__(self):
        super().__init__(daemon=True)
        self.stop_ev = threading.Event()
        self.seen = {}
        self.samples = 0

    def run(self):
        while not self.stop_ev.is_set():
            self.samples += 1
            for name, vk in VK_.items():
                if user32.GetAsyncKeyState(vk) & 0x8000:
                    self.seen[name] = self.seen.get(name, 0) + 1
            time.sleep(0.002)

    def finish(self):
        self.stop_ev.set()
        self.join(1)
        return self.seen


def mods_now():
    return {n: bool(user32.GetAsyncKeyState(vk) & 0x8000) for n, vk in VK_.items()}


# --------------------------------------------------------------------------------------
# generic helpers
# --------------------------------------------------------------------------------------
class CaseError(Exception):
    pass


LAUNCHED_PIDS = set()


def log(msg):
    print(msg, flush=True)


def now_iso():
    return datetime.now(timezone.utc).isoformat()


def git_commit():
    try:
        r = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, capture_output=True, text=True, timeout=10)
        d = subprocess.run(["git", "status", "--porcelain"], cwd=ROOT, capture_output=True, text=True, timeout=10)
        return r.stdout.strip() + ("+dirty" if d.stdout.strip() else "")
    except Exception:
        return "unknown"


def last_json(text):
    for ln in reversed((text or "").strip().splitlines()):
        ln = ln.strip()
        if ln.startswith("{"):
            try:
                return json.loads(ln)
            except ValueError:
                pass
    return None


def letterbox(win_w, win_h, src_w, src_h):
    """Port of wb-render layout::letterbox."""
    win_w, win_h, src_w, src_h = max(win_w, 1), max(win_h, 1), max(src_w, 1), max(src_h, 1)
    if win_w * src_h <= win_h * src_w:
        w, h = win_w, min(max((win_w * src_h + src_w // 2) // src_w, 1), win_h)
    else:
        w, h = min(max((win_h * src_w + src_h // 2) // src_h, 1), win_w), win_h
    return (win_w - w) // 2, (win_h - h) // 2, w, h


def picture_letterbox(info):
    """Letterbox rect (x, y, w, h) of the source in the PiP *window*: inside the picture rect below the title bar
    (`input` replies carry `bar`, `picture` and `button` rects in window pixels; the window is bar + picture)."""
    px, py, pw, ph = info["picture"]
    cw, ch = info["src"]
    lx, ly, lw, lh = letterbox(pw, ph, cw, ch)
    return px + lx, py + ly, lw, lh


def pip_px(info, sx, sy):
    """PiP window pixel of the centre of source pixel (sx, sy): inverse of sx = floor((px - lx) * cap_w / lw)."""
    cw, ch = info["src"]
    lx, ly, lw, lh = picture_letterbox(info)
    return round(lx + (sx + 0.5) * lw / cw, 3), round(ly + (sy + 0.5) * lh / ch, 3)


def src_from_pip(info, px, py):
    cw, ch = info["src"]
    lx, ly, lw, lh = picture_letterbox(info)
    return math.floor((px - lx) * cw / lw), math.floor((py - ly) * ch / lh)


def jcompact(o):
    return json.dumps(o, ensure_ascii=False, separators=(",", ":"))


# --------------------------------------------------------------------------------------
# linux-ai over ssh
# --------------------------------------------------------------------------------------
ENV_PRELUDE = ("export XDG_RUNTIME_DIR=/run/user/$(id -u) DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus\n"
               "export WAYLAND_DISPLAY=$(ls $XDG_RUNTIME_DIR | grep -m1 -E '^wayland-[0-9]+$')\n")


def rsh(script, timeout=60, check=False):
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", LINUX, "bash -s"], input=(ENV_PRELUDE + script).encode("utf-8"),
                       capture_output=True, timeout=timeout, creationflags=CREATE_NO_WINDOW)
    out, err = r.stdout.decode("utf-8", "replace"), r.stderr.decode("utf-8", "replace")
    if check and r.returncode != 0:
        raise CaseError(f"linux-ai script failed rc={r.returncode}: {err[-600:] or out[-600:]}")
    return r.returncode, out, err


def lx_cli(args, timeout=30):
    _, out, err = rsh(f"{REMOTE_BIN} {args} 2>/dev/null\n", timeout=timeout)
    return last_json(out) or {"ok": False, "error": (out + err)[-300:]}


def lx_stats():
    v = lx_cli("stats --json --role viewer")
    return v if "error" not in v or v.get("role") else None


def lx_status():
    v = lx_cli("status")
    return v if v.get("ok") else None


def lx_input(lease, ev, timeout=120):
    return lx_cli(f"input --lease {lease} --json '{jcompact(ev)}'", timeout=timeout)


def sync_tree():
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tar:
        for dirpath, dirnames, filenames in os.walk(ROOT):
            rel = Path(dirpath).relative_to(ROOT)
            dirnames[:] = [d for d in dirnames if d not in SYNC_EXCLUDE_DIRS and not d.startswith(SYNC_EXCLUDE_PREFIX)
                           and not (rel == Path("docs") and d == "evidence")]
            for f in filenames:
                tar.add(Path(dirpath) / f, arcname=str(rel / f).replace("\\", "/"), recursive=False)
    data = buf.getvalue()
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", LINUX, f"bash -c 'mkdir -p {REMOTE_DIR} && tar -xf - -C {REMOTE_DIR}'"],
                       input=data, capture_output=True, timeout=180, creationflags=CREATE_NO_WINDOW)
    if r.returncode != 0:
        raise CaseError(f"sync failed: {r.stderr.decode(errors='replace')[-500:]}")
    log(f"  synced {len(data) / 1e6:.1f} MB to {LINUX}:{REMOTE_DIR}")


def build_remote():
    t = time.time()
    rc, out, _ = rsh(f"cd {REMOTE_DIR} && cargo build --release -p wb-app -p wb-testkit --bins 2>&1 | tail -5\n"
                     f"test -x {REMOTE_BIN}\n", timeout=2400)
    if rc != 0:
        raise CaseError(f"remote build failed: {out[-1500:]}")
    log(f"  remote release build ok ({time.time() - t:.0f} s)")


class LinuxAgent:
    def __init__(self):
        self.pid = None
        self.started_lx_us = None

    def stop(self):
        rsh(f"systemctl --user stop {UNIT} 2>/dev/null; systemctl --user reset-failed {UNIT} 2>/dev/null; true\n", timeout=30)
        self.pid = None

    def start(self):
        self.stop()
        script = (f"systemd-run --user --quiet --collect --unit {UNIT} "
                  f"--setenv=WAYLAND_DISPLAY=$WAYLAND_DISPLAY --setenv=XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR "
                  f"--setenv=DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS --setenv=WB_LOG=info -- "
                  f"{REMOTE_BIN} agent --listen 0.0.0.0:{PORT} --no-hotkey\n"
                  "date +%s%6N\n")
        _, out, _ = rsh(script, timeout=30, check=True)
        self.started_lx_us = int(out.strip().splitlines()[-1])
        end = time.time() + 20
        while time.time() < end:
            st = lx_status()
            if st:
                self.pid = int(st["agent_pid"])
                return st
            time.sleep(0.3)
        _, j, _ = rsh(f"journalctl --user -u {UNIT} --no-pager -o cat | tail -30\n")
        raise CaseError(f"linux agent did not answer status within 20 s:\n{j}")

    def journal(self, since_us=None):
        since = f"--since @{since_us / 1e6:.6f}" if since_us else ""
        _, out, _ = rsh(f"journalctl --user -u {UNIT} --no-pager -o short-iso-precise {since} 2>/dev/null\n", timeout=30)
        return out


# --------------------------------------------------------------------------------------
# PC-Tim processes
# --------------------------------------------------------------------------------------
class Proc:
    """Child launched without activation; stdout JSON lines parsed on a thread; stderr -> log file."""

    def __init__(self, run, label, exe, args, env_extra=None, json_stdout=True):
        self.run, self.label = run, label
        self.args = [str(a) for a in args]
        self.log_path = run.logdir / f"pc-{label}.log"
        self.logf = open(self.log_path, "ab")
        si = subprocess.STARTUPINFO()
        si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        si.wShowWindow = SW_SHOWNOACTIVATE
        env = dict(run.env, **(env_extra or {}))
        self.popen = subprocess.Popen([str(exe), *self.args], stdout=subprocess.PIPE if json_stdout else subprocess.DEVNULL,
                                      stderr=self.logf, stdin=subprocess.DEVNULL, startupinfo=si,
                                      creationflags=CREATE_NO_WINDOW, cwd=str(ROOT), env=env)
        self.events = []
        self.adopted = set()  # pids that are provably ours although they are not in the popen tree (launcher hand-off)
        self.started = time.time()
        LAUNCHED_PIDS.add(self.pid)
        run.procs.append(self)
        if json_stdout:
            threading.Thread(target=self._read, daemon=True).start()

    @property
    def pid(self):
        return self.popen.pid

    def _read(self):
        try:
            for raw in iter(self.popen.stdout.readline, b""):
                try:
                    ev = json.loads(raw.decode("utf-8", "replace").strip())
                except ValueError:
                    continue
                if isinstance(ev, dict):
                    ev["_t"] = time.time()
                    self.events.append(ev)
        except Exception:
            pass

    def wait_event(self, name, timeout):
        end = time.time() + timeout
        while time.time() < end:
            for ev in list(self.events):
                if ev.get("event") == name:
                    return ev
            if self.popen.poll() is not None:
                raise CaseError(f"{self.label} exited (rc={self.popen.returncode}) before '{name}'")
            time.sleep(0.03)
        raise CaseError(f"timeout waiting for '{name}' from {self.label}")

    def tree_pids(self):
        """Root pid + its descendants right now (only processes in OUR launch tree)."""
        pids = {self.pid}
        try:
            pids |= {c.pid for c in psutil.Process(self.pid).children(recursive=True)}
        except psutil.Error:
            pass
        return pids

    def stop(self):
        """Kill our root pid and every descendant (never by name, never anything outside the tree)."""
        try:
            procs = []
            try:
                root = psutil.Process(self.pid)
                procs = root.children(recursive=True) + [root]
            except psutil.Error:
                pass
            for ap_ in list(self.adopted):
                try:
                    a_ = psutil.Process(ap_)
                    procs += a_.children(recursive=True) + [a_]
                except psutil.Error:
                    pass
            for p in procs:
                LAUNCHED_PIDS.add(p.pid)
                try:
                    p.terminate()
                except psutil.Error:
                    pass
            psutil.wait_procs(procs, timeout=3)
            for p in procs:
                try:
                    if p.is_running():
                        p.kill()
                except psutil.Error:
                    pass
        except Exception:
            pass
        try:
            self.logf.close()
        except Exception:
            pass


# --------------------------------------------------------------------------------------
# Case / Run
# --------------------------------------------------------------------------------------
class Case:
    def __init__(self, run, name, title, gating_default=True):
        self.run, self.name, self.title = run, name, title
        self.dir = run.evidence / name
        shutil.rmtree(self.dir, ignore_errors=True)
        self.dir.mkdir(parents=True, exist_ok=True)
        self.assertions, self.notes, self.extra = [], [], {}
        self.started = now_iso()
        self.error = None
        log(f"\n=== {name}: {title}")

    def chk(self, name, ok, actual=None, expected=None, gating=True):
        self.assertions.append({"name": name, "expected": expected, "actual": actual, "pass": bool(ok), "gating": gating})
        a = json.dumps(actual, ensure_ascii=False, default=str) if not isinstance(actual, str) else actual
        if a is not None and len(a) > 200:
            a = a[:200] + "..."
        log(f"    [{'ok' if ok else 'FAIL' if gating else 'info'}] {name}" + (f" = {a}" if actual is not None else "")
            + (f" (expected {expected})" if expected is not None else ""))
        return bool(ok)

    def note(self, s):
        self.notes.append(s)
        log(f"    note: {s}")

    def passed(self):
        return self.error is None and bool(self.assertions) and all(a["pass"] for a in self.assertions if a["gating"])

    def save(self, name, obj):
        (self.dir / name).write_text(json.dumps(obj, indent=2, default=str, ensure_ascii=False), encoding="utf-8")

    def stats(self, tag):
        """stats-before/after.json: agent stats + status, viewer stats."""
        d = {"agent_stats": self.run.pc_stats(), "agent_status": self.run.status(), "viewer_stats": lx_stats()}
        self.save(f"stats-{tag}.json", d)
        return d

    def finish(self):
        res = {"test": self.name, "title": self.title, "milestone": "M5", "run": self.run.run_id,
               "commit": self.run.commit,
               "machines": {"origin": "PC-Tim (Windows 11, 3840x2160 @100%)",
                            "viewer": "linux-ai (CachyOS, KDE Plasma 6.8 Wayland)"},
               "started": self.started, "finished": now_iso(), "pass": self.passed(), "error": self.error,
               "assertions": self.assertions, "extra": self.extra}
        self.save("result.json", res)
        md = [f"# M5 {self.name}: {self.title}", "", f"- result: **{'PASS' if self.passed() else 'FAIL'}**",
              f"- run: {self.run.run_id}, commit {self.run.commit}", ""]
        md += ["| assertion | expected | actual | pass |", "|---|---|---|---|"]
        for a in self.assertions:
            act = a["actual"] if isinstance(a["actual"], str) else json.dumps(a["actual"], ensure_ascii=False, default=str)
            md.append(f"| {a['name']} | {a['expected'] if a['expected'] is not None else ''} | "
                      f"{str(act).replace('|', '/')[:300]} | {'yes' if a['pass'] else ('no' if a['gating'] else 'info')} |")
        if self.error:
            md += ["", f"Error: `{self.error}`"]
        if self.notes:
            md += ["", "Notes:"] + [f"- {n}" for n in self.notes]
        (self.dir / "notes.md").write_text("\n".join(md) + "\n", encoding="utf-8")
        log(f"  => {self.name}: {'PASS' if self.passed() else 'FAIL'}")
        return self.passed()


class Run:
    def __init__(self, args):
        self.args = args
        self.run_id = datetime.now().strftime("%Y%m%d-%H%M%S")
        self.commit = git_commit()
        self.evidence = Path(args.evidence_dir).resolve() if args.evidence_dir else EVIDENCE
        self.logdir = self.evidence / "logs"
        self.logdir.mkdir(parents=True, exist_ok=True)
        self.tmp = Path(tempfile.gettempdir()) / "wb-m5" / self.run_id
        self.state_dir = self.tmp / "state"
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.state_dirs = [self.state_dir]
        self.suffix = getattr(args, "suffix", "") or ""
        self.wheelfix = {}
        self.agent_n = 0
        self.env = dict(os.environ, WB_STATE_DIR=str(self.state_dir), WB_NO_ACTIVATE="1",
                        WB_BLOCKLIST="wb-m5-blocked.exe")
        self.procs, self.targets, self.windows = [], [], []
        self.guardian = None
        self.allow_override = None  # peer-hotkey: a narrower --teleport-allow list for the agent
        self.agent_extra = []  # peer-hotkey: extra agent flags (--no-peer-teleport)
        self.lx = LinuxAgent()
        self.results = {}
        self.matrix = []
        self.extra_dirs = []

    # ---- PC-Tim CLI
    def cli(self, args, timeout=25):
        r = subprocess.run([str(BIN_WB), *[str(a) for a in args]], capture_output=True, env=self.env, cwd=str(ROOT),
                           timeout=timeout, creationflags=CREATE_NO_WINDOW)
        out = r.stdout.decode("utf-8", "replace")
        return last_json(out) or {"ok": False, "error": (out + r.stderr.decode("utf-8", "replace"))[-300:]}

    def status(self):
        try:
            r = self.cli(["status"], timeout=8)
        except Exception:
            return None
        return r if r.get("ok") else None

    def pc_stats(self):
        try:
            r = subprocess.run([str(BIN_WB), "stats", "--json", "--role", "agent"], capture_output=True, env=self.env,
                               cwd=str(ROOT), timeout=8, creationflags=CREATE_NO_WINDOW)
            return last_json(r.stdout.decode("utf-8", "replace"))
        except Exception:
            return None

    def lease_input(self, lease_id):
        st = self.status() or {}
        for l in st.get("leases", []):
            if l.get("lease_id") == lease_id:
                return l.get("input")
        return None

    def agent_pid_ours(self, pid):
        if not self.guardian or not pid:
            return False
        try:
            p = psutil.Process(pid)
            return p.ppid() == self.guardian.pid and p.name().lower() == "windowbridge.exe"
        except psutil.Error:
            return False

    def wait_peer(self, timeout=20):
        end = time.time() + timeout
        while time.time() < end:
            if self.guardian and self.guardian.popen.poll() is not None:
                raise CaseError(f"guardian exited rc={self.guardian.popen.returncode}")
            st = self.status()
            if st and any(p.get("viewer") and p.get("name") == LINUX and p.get("lease") is None for p in st.get("peers", [])):
                if not self.agent_pid_ours(st.get("agent_pid")):
                    raise CaseError(f"status answered by pid {st.get('agent_pid')}, not our guardian's agent")
                return st
            time.sleep(0.2)
        raise CaseError(f"linux-ai viewer not connected to our agent within {timeout} s (status: {self.status()})")

    def start_guardian(self):
        if self.status():
            raise CaseError("another WindowBridge agent already answers the control pipe on PC-Tim; aborting")
        allow = []
        for e in (self.allow_override or ALLOW_EXES):
            allow += ["--teleport-allow", e]
        args = ["guardian", "--agent-log", self.logdir / "pc-agent.log", "--", "--connect", f"{LINUX_IP}:{PORT}", *allow,
                "--no-hotkey", *self.agent_extra]
        self.guardian = Proc(self, "guardian", BIN_WB, args)
        return self.wait_peer(25)

    def fresh_agent(self, extra_env=None):
        """Restart PC-Tim's guardian+agent with an empty state dir: the learned `app_profiles.json` (keyed by exe path +
        top-level class, so every wb-testpattern mode shares one key) must not leak between cases."""
        try:
            if self.status():
                self.cli(["return", "--all"], timeout=15)
                time.sleep(0.4)
                self.cli(["shutdown"], timeout=15)
        except Exception as e:  # noqa: BLE001
            log(f"  fresh_agent shutdown: {e}")
        end = time.time() + 8
        while time.time() < end and self.guardian and self.guardian.popen.poll() is None:
            time.sleep(0.2)
        if self.guardian:
            self.guardian.stop()
        self.agent_n += 1
        self.state_dir = self.tmp / f"state-{self.agent_n}"
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.state_dirs.append(self.state_dir)
        self.env["WB_STATE_DIR"] = str(self.state_dir)
        self.env.update(extra_env or {})
        try:
            self.start_guardian()
        finally:
            for k_ in (extra_env or {}):
                self.env.pop(k_, None)

    # ---- lease helpers
    def wait_lx_lease(self, timeout=8):
        end = time.time() + timeout
        last = None
        while time.time() < end:
            s = lx_stats()
            last = s
            pip = (s or {}).get("pip") or {}
            if s and s.get("lease_active") and s.get("first_present_us", 0) > 0 and pip.get("placed_us"):
                return s
            if pip.get("error"):
                raise CaseError(f"linux placement error: {pip['error']}")
            time.sleep(0.1)
        raise CaseError(f"PiP not presented+placed on linux-ai within {timeout} s (stats: {json.dumps(last)[:600]})")

    def teardown(self):
        log("\n--- teardown")
        try:
            if self.status():
                self.cli(["return", "--all"], timeout=15)
                time.sleep(0.5)
                self.cli(["shutdown"], timeout=15)
                time.sleep(1.0)
        except Exception as e:
            log(f"  pc shutdown: {e}")
        try:
            log(f"  recover --all: {self.cli(['recover', '--all'], timeout=20)}")
        except Exception as e:
            log(f"  recover: {e}")
        left = []
        for sd in self.state_dirs:
            jdir = sd / "leases"
            if jdir.exists():
                left += [f"{sd.name}/{f.name}" for f in jdir.glob("*.json")]
        for h in self.windows:
            if user32.IsWindow(h) and (looks_parked(h) or not on_screen(h)):
                left.append(f"window {h} ({win_text(h)[:40]!r}) still parked/invisible/off-screen")
        # close explorer windows with WM_CLOSE to that hwnd only; kill everything else by our process trees
        for h in getattr(self, "explorer_hwnds", []):
            if user32.IsWindow(h):
                user32.PostMessageW(h, WM_CLOSE, 0, 0)
        for p in reversed(self.procs):
            p.stop()
        try:
            self.lx.stop()
            log("  linux unit stopped")
        except Exception as e:
            log(f"  linux stop: {e}")
        time.sleep(0.5)
        for d in self.extra_dirs + [self.tmp]:
            shutil.rmtree(d, ignore_errors=True)
        return left


# --------------------------------------------------------------------------------------
# Targets: a launched window teleported to linux-ai
# --------------------------------------------------------------------------------------
def read_log(path):
    out = []
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            for ln in f:
                ln = ln.strip()
                if ln.startswith("{"):
                    try:
                        out.append(json.loads(ln))
                    except ValueError:
                        pass
    except OSError:
        pass
    return out


def wait_log(path, pred, timeout=6.0, start=0):
    """Poll the fixture log until pred(records[start:]) is true; returns the records after `start`."""
    end = time.time() + timeout
    recs = []
    while time.time() < end:
        recs = read_log(path)[start:]
        if pred(recs):
            return recs
        time.sleep(0.1)
    return recs


class Target:
    """A window we launched, teleported through the agent to linux-ai. `hwnd` is the top-level window."""

    def __init__(self, run, tag, hwnd, pid, title, log_path=None, proc=None, pid_select=False):
        self.run, self.tag, self.hwnd, self.pid, self.title = run, tag, hwnd, pid, title
        self.log_path, self.proc = log_path, proc
        self.lease = None
        self.reply = None
        self.pid_select = pid_select
        run.windows.append(hwnd)
        # geometry before the park (the capture covers the extended frame bounds)
        self.frame = frame_origin(hwnd)
        self.client0 = client_origin(hwnd)
        self.client_off = (self.client0[0] - self.frame[0], self.client0[1] - self.frame[1])
        self.client_wh = client_size(hwnd)
        self.pre_children = child_info(hwnd)

    def teleport(self):
        if self.pid not in LAUNCHED_PIDS and not self.pid_select:
            raise CaseError("refusing to teleport a window we did not launch")
        sel = ["--pid", self.pid] if self.pid_select else ["--title", self.title]
        r = self.run.cli(["teleport", *sel, "--peer", LINUX], timeout=30)
        if not r.get("ok"):
            raise CaseError(f"teleport failed: {r}")
        self.reply = r
        self.lease = r["lease_id"]
        self.run.wait_lx_lease()
        time.sleep(0.4)
        return r

    def info(self):
        r = lx_input(self.lease, {"leave": True})
        if not r.get("ok"):
            raise CaseError(f"input info failed: {r}")
        return r

    def src_of_screen(self, x, y):
        """source px of a PRE-PARK screen point."""
        return x - self.frame[0], y - self.frame[1]

    def click_events(self, info, sx, sy, button="left", hold=30, delay=40):
        px, py = pip_px(info, sx, sy)
        return [{"button": button, "pressed": True, "at": [px, py], "delay_ms": delay},
                {"button": button, "pressed": False, "delay_ms": hold}]

    def click(self, info, sx, sy, **kw):
        return lx_input(self.lease, {"batch": self.click_events(info, sx, sy, **kw)})

    def dblclick(self, info, sx, sy):
        evs = self.click_events(info, sx, sy) + [
            {"button": "left", "pressed": True, "delay_ms": 60}, {"button": "left", "pressed": False, "delay_ms": 30}]
        return lx_input(self.lease, {"batch": evs})

    def type_text(self, text, per_key=True):
        evs = []
        for ch in text:
            evs += [{"key": "KeyK", "text": ch, "pressed": True, "delay_ms": 25},
                    {"key": "KeyK", "pressed": False, "delay_ms": 5}]
        return lx_input(self.lease, {"batch": evs})

    def key(self, name, mods=(), text=None, hold=30):
        d = {"key": name, "mods": list(mods)}
        if text is not None:
            d["text"] = text
        return lx_input(self.lease, {"batch": [dict(d, pressed=True, delay_ms=20), dict(d, pressed=False, delay_ms=hold)]})

    def wheel(self, info, sx, sy, dy, n=1, unit="line", gap=50):
        px, py = pip_px(info, sx, sy)
        evs = [{"move": [px, py], "delay_ms": 20}]
        evs += [{"wheel": [0, dy], "unit": unit, "delay_ms": gap} for _ in range(n)]
        return lx_input(self.lease, {"batch": evs})

    def close(self):
        try:
            if self.lease and self.run.status():
                self.run.cli(["return", "--all"], timeout=15)
                time.sleep(0.6)
        except Exception as e:
            log(f"  return: {e}")
        self.lease = None


def launch_fixture(run, tag, extra=(), exe=None, size=FIXTURE_SIZE, pos=FIXTURE_POS):
    title = f"{TITLE_PREFIX}{tag}-{run.run_id[-6:]}"
    logp = run.tmp / f"{tag}-input.jsonl"
    exe = exe or BIN_FIXTURE
    p = Proc(run, f"fixture-{tag}", exe, ["--backend", "gdi", "--size", size, "--pos", pos, "--title", title,
                                           "--input-log", str(logp), *extra])
    ev = p.wait_event("ready", 10)
    LAUNCHED_PIDS.add(int(ev["pid"]))
    time.sleep(0.5)
    t = Target(run, tag, int(ev["hwnd"]), int(ev["pid"]), title, logp, p)
    run.targets.append(t)
    return t


def reset_log(t):
    return len(read_log(t.log_path))


def chk_lx_input_ok(c, r, what):
    return c.chk(f"input debug command ok ({what})", r.get("ok") is True, r.get("error") if not r.get("ok") else r.get("count"))


# --------------------------------------------------------------------------------------
# cases: fixtures
# --------------------------------------------------------------------------------------
def probe_hud(t, info, step=14):
    """The PiP's own UI is not forwarded (02 section 4). Since M5 part D the title bar sits above the picture and never covers
    source pixels, so no client-area grid point is expected to be absent (the 6 px edge zones are outside the grid). Feed a
    grid of window-pixel moves (each preceded by a leave, so an unforwarded point emits nothing) and note which grid points
    produced no move. Returns (bbox|None, n_absent, n_total)."""
    pw, ph = info["pip"]
    cw, ch = info["src"]
    cx, cy, cwid, chei = info["client"] or (0, 0, cw, ch)
    xs = list(range(step // 2, min(pw, 300), step))
    ys = list(range(step // 2, min(ph, 130), step))
    pts = [(x + 0.25, y + 0.25) for y in ys for x in xs]
    evs = []
    for x, y in pts:
        evs += [{"leave": True, "delay_ms": 3}, {"move": [x, y], "delay_ms": 18}]
    r = lx_input(t.lease, {"batch": evs}, timeout=180)
    if not r.get("ok"):
        raise CaseError(f"HUD probe failed: {r}")
    moves = {(e["PointerMove"]["x"], e["PointerMove"]["y"]) for e in r.get("events", []) if "PointerMove" in e}
    absent = []
    for x, y in pts:
        sx, sy = src_from_pip(info, x, y)
        inside = cx <= sx < cx + cwid and cy <= sy < cy + chei
        if inside and (sx, sy) not in moves:
            absent.append((x, y))
    t.last_probe = {"absent": absent, "n": len(pts), "events": len(r.get("events", []))}
    if not absent:
        return None, 0, len(pts)
    return {"step": step, "points": absent}, len(absent), len(pts)


def in_bbox(px, py, bb):
    """Within one grid step (Chebyshev) of a probed, unforwarded point."""
    return bb is not None and any(abs(px - x) <= bb["step"] and abs(py - y) <= bb["step"] for x, y in bb["points"])


def random_points(rng, info, n, bb, margin=2, scale=1.0):
    # Keep clear of the 6 px resize zones that run around the whole PiP window (they are not forwarded).
    margin = max(margin, int(10 / max(scale, 0.1)) + 1)
    cx, cy, cw, ch = info["client"]
    pts = []
    while len(pts) < n:
        sx, sy = rng.randint(cx + margin, cx + cw - margin - 1), rng.randint(cy + margin, cy + ch - margin - 1)
        if not in_bbox(*pip_px(info, sx, sy), bb):
            pts.append((sx, sy))
    return pts


def case_clicks(run):
    c = Case(run, "clicks", "100 random clicks at PiP scales 50/100/150 % land within +-1 source px")
    t = None
    try:
        t = launch_fixture(run, "clicks", ["--static"])
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        c.extra["teleport"] = {k: r.get(k) for k in ("park", "input_profile", "view_only", "exe")}
        info = t.info()
        c.extra["info_100"] = info
        cx, cy, cw, ch = info["client"]
        c.chk("viewer client rect == origin-side client offset (WindowGeometry)",
              (cx, cy) == t.client_off, {"viewer": [cx, cy], "win32": list(t.client_off)}, "equal")
        c.chk("viewer client size == GetClientRect", (cw, ch) == t.client_wh, [cw, ch], list(t.client_wh))
        for scale in (0.5, 1.0, 1.5):
            tag = f"{int(scale * 100)}"
            pr = lx_cli(f"pip-size --lease {t.lease} --scale {scale}")
            c.chk(f"pip-size {scale}", pr.get("ok") is True, pr)
            time.sleep(0.8)
            info = t.info()
            c.extra[f"info_{tag}"] = info
            want_w = round(info["src"][0] * scale)
            c.chk(f"PiP picture width at {tag} %", abs(info["picture"][2] - want_w) <= 2, info["picture"], f"~{want_w}", gating=False)
            c.chk(f"window = bar + picture at {tag} %", info["pip"][1] == info["bar"][3] + info["picture"][3] and info["bar"][3] >= 28,
                  {"pip": info["pip"], "bar": info["bar"], "picture": info["picture"]}, gating=False)
            bb, nabs, ntot = probe_hud(t, info)
            c.extra[f"hud_bbox_{tag}"] = {"unforwarded_points": (bb or {}).get("points"), "absent": nabs, "probed": ntot}
            c.save(f"probe-{tag}.json", t.last_probe)
            c.note(f"@{tag}%: UI probe (title bar is above the picture, expected 0 absent): {nabs}/{ntot} grid points in the client area were not forwarded")
            rng = random.Random(5150 + int(scale * 100))
            pts = random_points(rng, info, 100, bb, scale=scale)
            evs = []
            for sx, sy in pts:
                evs += t.click_events(info, sx, sy, delay=40, hold=25)
            start = reset_log(t)
            reply = lx_input(t.lease, {"batch": evs}, timeout=180)
            chk_lx_input_ok(c, reply, f"100 clicks @{tag}%")
            c.save(f"reply-{tag}.json", {"points": pts, "reply": reply})
            recs = wait_log(t.log_path, lambda rs: sum(1 for r_ in rs if r_.get("kind") == "button" and r_.get("pressed")) >= 100,
                            timeout=12, start=start)
            downs = [r_ for r_ in recs if r_.get("kind") == "button" and r_.get("pressed") and r_.get("button") == "left"]
            ups = [r_ for r_ in recs if r_.get("kind") == "button" and r_.get("pressed") is False]
            c.chk(f"@{tag}% logged 100 left-down / 100 up", len(downs) == 100 and len(ups) == 100, [len(downs), len(ups)], "100/100")
            errs, vz = [], []
            wire = [e for e in reply.get("events", []) if isinstance(e, dict)]
            wire_downs = [e for e in wire if "PointerButton" in e and e["PointerButton"].get("pressed")] if wire and "PointerButton" in wire[0] else []
            for (sx, sy), d in zip(pts, downs):
                errs.append(max(abs(d["x"] - (sx - cx)), abs(d["y"] - (sy - cy))))
            mx, mean = (max(errs), sum(errs) / len(errs)) if errs else (None, None)
            c.chk(f"@{tag}% max click error <= 1 source px", bool(errs) and len(errs) == 100 and mx <= 1, f"max {mx}, mean {mean:.3f}", "<= 1")
            c.extra[f"error_{tag}"] = {"max": mx, "mean": mean, "n": len(errs), "histogram": {str(k): errs.count(k) for k in sorted(set(errs))}}
            # all clicks hit the top-level canvas window class
            c.chk(f"@{tag}% target class", all(d.get("target") == "WbTestPattern" for d in downs) if downs else False,
                  sorted({d.get("target") for d in downs}))
        c.stats("after")
        shutil.copy(t.log_path, c.dir / "input-log.jsonl")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def client_wh_now(hwnd):
    return tuple(client_size(hwnd))


user32.IsZoomed.argtypes = [wintypes.HWND]
user32.IsZoomed.restype = wintypes.BOOL
user32.ShowWindow.argtypes = [wintypes.HWND, ctypes.c_int]
user32.GetWindowLongPtrW.argtypes = [wintypes.HWND, ctypes.c_int]
user32.GetWindowLongPtrW.restype = ctypes.c_ssize_t
user32.SetWindowLongPtrW.argtypes = [wintypes.HWND, ctypes.c_int, ctypes.c_ssize_t]
user32.SetWindowLongPtrW.restype = ctypes.c_ssize_t
WS_EX_NOACTIVATE = 0x08000000
SW_SHOWMAXIMIZED = 3


def maximise_own_fixture(h):
    """Maximise OUR fixture without activating it: temporary WS_EX_NOACTIVATE, ShowWindow, restore the ex-style."""
    orig = int(user32.GetWindowLongPtrW(h, GWL_EXSTYLE))
    user32.SetWindowLongPtrW(h, GWL_EXSTYLE, orig | WS_EX_NOACTIVATE)
    try:
        user32.ShowWindow(h, SW_SHOWMAXIMIZED)
        time.sleep(0.4)
    finally:
        user32.SetWindowLongPtrW(h, GWL_EXSTYLE, orig)
    return bool(user32.IsZoomed(h))


def rc_counts(run, lease):
    """Origin-side resize counters of a lease (agent status `input`)."""
    li = run.lease_input(lease) or {}
    return {k: li.get(k) for k in ("resize_requests", "resize_applied", "resize_refused", "last_resize_refusal")}


def wait_requests_stable(run, lease, quiet=2.0, timeout=10.0):
    """Origin `resize_requests` stops growing for `quiet` seconds. Returns (counts, seconds_to_stable)."""
    t0 = time.time()
    last = rc_counts(run, lease)
    since = time.time()
    while time.time() - t0 < timeout:
        time.sleep(0.25)
        cur = rc_counts(run, lease)
        if cur.get("resize_requests") != last.get("resize_requests"):
            last, since = cur, time.time()
        elif time.time() - since >= quiet:
            return last, round(since - t0, 2)
    return last, None


def picture_zoom(info):
    return letterbox(info["picture"][2], info["picture"][3], *info["src"])[2] / info["src"][0]


def wait_src_change(t, src0, timeout=10.0):
    info = None
    end = time.time() + timeout
    while time.time() < end:
        info = t.info()
        if tuple(info["src"]) != tuple(src0):
            time.sleep(0.8)
            return t.info()
        time.sleep(0.3)
    return info


def do_resize(c, run, t, tag, want_pic):
    """One pip-resize with all origin-side numbers. Returns (reply, info_after, counts_delta)."""
    before = rc_counts(run, t.lease)
    info0 = t.info()
    src0 = tuple(info0["src"])
    zoom0 = picture_zoom(info0)
    r = lx_cli(f"pip-resize --lease {t.lease} --size {want_pic[0]}x{want_pic[1]}", timeout=30)
    c.save(f"pip-resize-{tag}.json", r)
    c.chk(f"[{tag}] pip-resize ok", r.get("ok") is True, r)
    # the viewer's counter is cumulative over the PiP's life: use the delta of this resize
    sent_total = int(r.get("resize_requests", 0))
    sent = sent_total - getattr(t, "viewer_sent_total", 0)
    t.viewer_sent_total = sent_total
    info = wait_src_change(t, src0)
    counts, stable_s = wait_requests_stable(run, t.lease)
    info = t.info()
    got = (counts.get("resize_requests") or 0) - (before.get("resize_requests") or 0)
    applied = (counts.get("resize_applied") or 0) - (before.get("resize_applied") or 0)
    refused = (counts.get("resize_refused") or 0) - (before.get("resize_refused") or 0)
    want_src = (round(want_pic[0] / zoom0), round(want_pic[1] / zoom0))
    c.extra[f"{tag}"] = {"want_picture": list(want_pic), "zoom_before": zoom0, "want_src": list(want_src), "src_before": list(src0),
                         "info_after": info, "viewer_sent": sent, "origin_requests": got, "origin_applied": applied,
                         "origin_refused": refused, "stable_after_s": stable_s, "counts": counts}
    return r, info, src0, zoom0, want_src, sent, got, applied, refused, stable_s


def check_resize_result(c, run, t, tag, want_pic, expect_exact=True, expect_requests=(1, 4)):
    r, info, src0, zoom0, want_src, sent, got, applied, refused, stable_s = do_resize(c, run, t, tag, want_pic)
    c.chk(f"[{tag}] source capture size changed", tuple(info["src"]) != src0, info["src"], f"!= {list(src0)}")
    if expect_exact:
        c.chk(f"[{tag}] capture size == requested size (+-1 px)", abs(info["src"][0] - want_src[0]) <= 1 and abs(info["src"][1] - want_src[1]) <= 1,
              info["src"], list(want_src))
    cw, ch = client_wh_now(t.hwnd)
    c.chk(f"[{tag}] viewer client rect size == GetClientRect of the resized window",
          info["client"] is not None and (info["client"][2], info["client"][3]) == (cw, ch),
          {"viewer": info["client"], "win32": [cw, ch]})
    z1 = picture_zoom(info)
    c.chk(f"[{tag}] zoom constant (+-1 %)", abs(z1 - zoom0) / zoom0 <= 0.01, {"before": round(zoom0, 4), "after": round(z1, 4)}, "equal")
    c.chk(f"[{tag}] origin saw exactly what the viewer sent", got == sent, {"viewer_sent": sent, "origin": got})
    c.chk(f"[{tag}] ResizeRequest count within {expect_requests}", expect_requests[0] <= got <= expect_requests[1], got, list(expect_requests))
    c.chk(f"[{tag}] origin applied >= 1, refused 0", applied >= 1 and refused == 0, {"applied": applied, "refused": refused})
    c.chk(f"[{tag}] resize_requests stopped growing within 2 s of the last resize", stable_s is not None, stable_s, "stable")
    return info


def random_click_check(c, run, t, tag, n=20, seed=7):
    info = t.info()
    rng = random.Random(seed)
    scale = picture_zoom(info)
    pts = random_points(rng, info, n, None, scale=scale)
    evs = []
    for sx, sy in pts:
        evs += t.click_events(info, sx, sy, delay=40, hold=25)
    start = reset_log(t)
    reply = lx_input(t.lease, {"batch": evs}, timeout=120)
    chk_lx_input_ok(c, reply, f"{n} clicks {tag}")
    recs = wait_log(t.log_path, lambda rs: sum(1 for r_ in rs if r_.get("kind") == "button" and r_.get("pressed")) >= n, timeout=10, start=start)
    downs = [r_ for r_ in recs if r_.get("kind") == "button" and r_.get("pressed") and r_.get("button") == "left"]
    cx, cy = info["client"][0], info["client"][1]
    errs = [max(abs(d["x"] - (sx - cx)), abs(d["y"] - (sy - cy))) for (sx, sy), d in zip(pts, downs)]
    mx = max(errs) if errs else None
    c.chk(f"[{tag}] {n} random clicks logged", len(downs) == n, len(downs), n)
    c.chk(f"[{tag}] max click error <= 1 source px", bool(errs) and len(errs) == n and mx <= 1, {"max": mx, "histogram": {str(k): errs.count(k) for k in sorted(set(errs))}}, "<= 1")
    c.extra[f"clicks_{tag}"] = {"points": pts, "errors": errs}


def case_pip_resize(run):
    """pip-resize (the interactive-resize path) -> ResizeRequest -> the origin resizes the real window: the source capture size
    changes, the client rect updates (WindowGeometry), the zoom stays constant, clicks stay exact, no request loop."""
    c = Case(run, "pip-resize", "pip-resize on the gdi fixture: capture size, client rect, zoom, clicks, request count, no loop")
    t = None
    try:
        t = launch_fixture(run, "pipresize", ["--static"])
        run.wait_peer()
        c.stats("before")
        t.teleport()
        info0 = t.info()
        c.extra["info_before"] = info0
        pw0, ph0 = info0["picture"][2], info0["picture"][3]
        # smaller, then larger than the start (the fixture is 1280x720, the PiP shows it at ~0.7)
        check_resize_result(c, run, t, "smaller", (max(int(pw0 * 0.7), 200), max(int(ph0 * 0.7), 140)))
        random_click_check(c, run, t, "after-smaller", seed=11)
        info1 = t.info()
        check_resize_result(c, run, t, "larger", (int(info1["picture"][2] * 1.5), int(info1["picture"][3] * 1.5)))
        random_click_check(c, run, t, "after-larger", seed=12)
        # a non-uniform drag: wider only
        info2 = t.info()
        check_resize_result(c, run, t, "wider", (int(info2["picture"][2] * 1.25), info2["picture"][3]))
        random_click_check(c, run, t, "after-wider", n=10, seed=13)
        c.stats("after")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def snap_win(h):
    return {"rect": win_rect(h), "zoomed": bool(user32.IsZoomed(h)), "visible": bool(user32.IsWindowVisible(h)), "ex": exstyle(h)}


def rect_close(a, b, tol=2):
    return a is not None and b is not None and all(abs(x - y) <= tol for x, y in zip(a, b))


def case_pip_resize_maximised(run):
    c = Case(run, "pip-resize-maximised", "pip-resize of a maximised window: un-maximised, resized, still parked; return restores it maximised")
    t = None
    try:
        t = launch_fixture(run, "pipresizemax", ["--static"])
        zoomed = maximise_own_fixture(t.hwnd)
        c.chk("fixture is maximised before the teleport", zoomed, zoomed)
        if not zoomed:
            raise CaseError("could not maximise the fixture")
        t.frame = frame_origin(t.hwnd)
        t.client_off = (client_origin(t.hwnd)[0] - t.frame[0], client_origin(t.hwnd)[1] - t.frame[1])
        pre = snap_win(t.hwnd)
        c.extra["pre"] = pre
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        c.extra["teleport"] = {k: r.get(k) for k in ("park", "input_profile", "view_only", "exe")}
        info0 = t.info()
        c.extra["info_before"] = info0
        pw0, ph0 = info0["picture"][2], info0["picture"][3]
        want = (max(int(pw0 * 0.6), 200), max(int(ph0 * 0.6), 140))
        info = check_resize_result(c, run, t, "from-maximised", want)
        c.chk("window is no longer maximised while parked", not user32.IsZoomed(t.hwnd), bool(user32.IsZoomed(t.hwnd)))
        c.chk("window is still parked (not on the user's screens)", looks_parked(t.hwnd) or not on_screen(t.hwnd),
              {"looks_parked": looks_parked(t.hwnd), "on_screen": on_screen(t.hwnd)})
        random_click_check(c, run, t, "after-resize", n=10, seed=21)
        # return: maximised again, original rect
        run.cli(["return", "--all"], timeout=20)
        end = time.time() + 6
        post = None
        while time.time() < end:
            post = snap_win(t.hwnd)
            if post["zoomed"] and rect_close(post["rect"], pre["rect"]):
                break
            time.sleep(0.2)
        c.extra["post"] = post
        c.chk("after return: maximised again", post and post["zoomed"], post)
        c.chk("after return: original rect (+-2 px)", post and rect_close(post["rect"], pre["rect"]), {"pre": pre["rect"], "post": post and post["rect"]})
        c.chk("after return: visible, ex-style restored", post and post["visible"] and post["ex"] == pre["ex"], {"pre_ex": hex(pre["ex"]), "post_ex": post and hex(post["ex"])})
        c.stats("after")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_pip_resize_viewonly(run):
    c = Case(run, "pip-resize-viewonly", "view-only lease: pip-resize sends no ResizeRequest, the picture scales")
    t = None
    try:
        exe = run.tmp / "wb-m5-blocked.exe"
        shutil.copy(BIN_FIXTURE, exe)
        t = launch_fixture(run, "viewonlyresize", ["--static"], exe=exe)
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        c.chk("agent: view_only at teleport", (r.get("view_only") or "") == "Blocklisted", r.get("view_only"), "Blocklisted")
        time.sleep(0.6)
        info0 = t.info()
        src0 = tuple(info0["src"])
        want = (int(info0["picture"][2] * 0.7), int(info0["picture"][3] * 0.7))
        before = rc_counts(run, t.lease)
        rr = lx_cli(f"pip-resize --lease {t.lease} --size {want[0]}x{want[1]}", timeout=30)
        c.save("pip-resize-reply.json", rr)
        c.chk("pip-resize ok (picture reached the size)", rr.get("ok") is True, rr)
        c.chk("viewer sent 0 ResizeRequests", int(rr.get("resize_requests", -1)) == 0, rr.get("resize_requests"), 0)
        time.sleep(2.0)
        info = t.info()
        after = rc_counts(run, t.lease)
        c.chk("origin saw 0 ResizeRequests", (after.get("resize_requests") or 0) - (before.get("resize_requests") or 0) == 0, {"before": before, "after": after}, 0)
        c.chk("capture size unchanged", tuple(info["src"]) == src0, info["src"], list(src0))
        c.chk("picture scaled to the requested size (+-1 px)", abs(info["picture"][2] - want[0]) <= 1 and abs(info["picture"][3] - want[1]) <= 1, info["picture"], list(want))
        c.extra.update({"info_before": info0, "info_after": info, "counts_before": before, "counts_after": after})
        c.stats("after")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_return_button(run):
    c = Case(run, "return-button", "input click at the title bar's Return button centre: lease ends UserReturn, window restored")
    t = None
    try:
        t = launch_fixture(run, "returnbtn", ["--static"])
        run.wait_peer()
        c.stats("before")
        pre = snap_win(t.hwnd)
        t.teleport()
        time.sleep(0.5)
        info = t.info()
        c.extra["info"] = info
        c.chk("input reply carries bar, picture and button rects", all(info.get(k) for k in ("bar", "picture", "button")),
              {k: info.get(k) for k in ("pip", "bar", "picture", "button")})
        bx, by, bw, bh = info["button"]
        c.chk("button is centred in the bar", abs((bx + bw / 2) - info["pip"][0] / 2) <= 2 and by >= 0 and by + bh <= info["bar"][3],
              {"button": info["button"], "bar": info["bar"], "pip": info["pip"]})
        cx, cy = bx + bw / 2, by + bh / 2
        # a click on the bar next to the button must NOT end the lease
        r0 = lx_input(t.lease, {"batch": [{"button": "left", "pressed": True, "at": [bx - 20, cy], "delay_ms": 20}, {"button": "left", "pressed": False, "delay_ms": 20}]})
        c.chk("click on the bar beside the button: no return, drag requested", r0.get("return_click") is False and r0.get("drag") is True, {k: r0.get(k) for k in ("return_click", "drag")})
        time.sleep(0.5)
        st = run.status() or {}
        c.chk("lease still active after the bar click", any(l.get("lease_id") == t.lease for l in st.get("leases", [])), len(st.get("leases", [])))
        r = lx_input(t.lease, {"batch": [{"button": "left", "pressed": True, "at": [cx, cy], "delay_ms": 30}, {"button": "left", "pressed": False, "delay_ms": 60}]})
        c.save("click-reply.json", r)
        c.chk("input click on the button reports return_click", r.get("return_click") is True and not r.get("events"), {k: r.get(k) for k in ("return_click", "count")})
        end = time.time() + 8
        post = None
        gone = False
        while time.time() < end:
            st = run.status() or {}
            gone = not any(l.get("lease_id") == t.lease for l in st.get("leases", []))
            post = snap_win(t.hwnd)
            if gone and rect_close(post["rect"], pre["rect"]) and not looks_parked(t.hwnd):
                break
            time.sleep(0.2)
        c.chk("lease ended at the origin", gone, gone)
        c.chk("window restored at its original rect (+-2 px)", rect_close(post["rect"], pre["rect"]), {"pre": pre["rect"], "post": post["rect"]})
        c.chk("window visible and not parked", post["visible"] and not looks_parked(t.hwnd), post)
        j = ""
        try:
            j = (run.lx.journal(run.lx.started_lx_us) or "")
        except Exception:
            pass
        c.save("linux-journal-tail.txt", "\n".join(ln for ln in j.splitlines() if "Return clicked" in ln or "UserReturn" in ln)[-3000:])
        c.chk("linux journal: title bar Return clicked -> UserReturn", "title bar Return clicked" in j and "UserReturn" in j, None)
        c.stats("after")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_pip_resize_chrome(run):
    c = Case(run, "pip-resize-chrome", "throwaway Chrome: pip-resize larger and smaller, the page reflows (innerWidth/innerHeight), link + wheel still work")
    t = None
    exe = CHROME
    prof = run.tmp / "wb-m5-chrome-resize"
    try:
        if not exe.exists():
            c.chk("chrome installed", False, str(exe))
            return c.finish()
        uid = f"chrome{run.run_id[-6:]}"
        url = PAGE.as_uri() + "?" + uid
        title_sub = f"WB-M5-{uid}"
        args = [f"--user-data-dir={prof}", "--no-first-run", "--no-default-browser-check", "--disable-sync",
                "--window-size=1100,900", "--window-position=60,60", "--new-window", url]
        c.extra["launch_args"] = [a_ if "user-data-dir" not in a_ else "--user-data-dir=<temp>" for a_ in args]
        p, h, pid = launch_app_window(run, "chrome-resize", exe, args, title_sub, marker=prof.name)
        t = Target(run, "chrome", h, pid, title_sub, proc=p)
        run.targets.append(t)
        end_ = time.time() + 15
        geo = None
        while time.time() < end_ and not geo:
            geo = browser_geometry(t)
            time.sleep(0.4)
        c.chk("render child found", geo is not None, geo)
        if not geo:
            raise CaseError("no Chrome_RenderWidgetHostHWND child")
        run.wait_peer()
        c.stats("before")
        t.teleport()
        time.sleep(1.2)

        def inner_size():
            """(innerWidth, innerHeight) from the page title (WB-SIZE:WxH, set by the page's resize listener)."""
            tt = win_text(t.hwnd)
            if "WB-SIZE:" in tt:
                v = tt.split("WB-SIZE:")[1].split(" - ")[0].split()[0]
                try:
                    w_, h_ = v.split("x")
                    return int(w_), int(h_)
                except ValueError:
                    return None
            return None

        def read_inner(timeout=5.0, differs_from=None):
            end = time.time() + timeout
            v = None
            while time.time() < end:
                v = inner_size()
                if v and v != differs_from:
                    time.sleep(0.5)
                    return inner_size() or v
                time.sleep(0.2)
            return v

        results = []
        prev_inner = None
        prev_src = None
        for tag, factor in (("larger", 1.25), ("smaller", 0.6)):
            info_b = t.info()
            src_b = tuple(info_b["src"])
            inner_b = inner_size()
            want_pic = (int(info_b["picture"][2] * factor), int(info_b["picture"][3] * factor))
            info = check_resize_result(c, run, t, tag, want_pic, expect_exact=False)
            inner_a = read_inner(differs_from=inner_b)
            d_src = (info["src"][0] - src_b[0], info["src"][1] - src_b[1])
            d_inner = None if not (inner_a and inner_b) else (inner_a[0] - inner_b[0], inner_a[1] - inner_b[1])
            c.extra[f"{tag}_page"] = {"inner_before": inner_b, "inner_after": inner_a, "d_src": d_src, "d_inner": d_inner,
                                      "src_after": info["src"], "client": info["client"]}
            c.chk(f"[{tag}] page innerWidth/innerHeight changed", bool(inner_a) and inner_a != inner_b, {"before": inner_b, "after": inner_a})
            c.chk(f"[{tag}] page inner size tracks the requested capture delta (+-3 px)",
                  d_inner is not None and abs(d_inner[0] - d_src[0]) <= 3 and abs(d_inner[1] - d_src[1]) <= 3,
                  {"d_inner": d_inner, "d_capture": d_src})
            if inner_a and info["client"]:
                c.chk(f"[{tag}] innerWidth == client width (+-3 px)", abs(inner_a[0] - info["client"][2]) <= 3, {"inner": inner_a, "client": info["client"]}, gating=False)
        # after the resizes: link click, type, wheel (page origin re-read from the window)
        time.sleep(0.8)
        geo = browser_geometry(t)
        c.extra["geo_after"] = geo
        info = t.info()
        if geo:
            ox, oy = geo["page_src"]
            t.click(info, ox + 160, oy + 65)
            tt, ok = wait_title(t.hwnd, lambda s: "WB-LINK-OK#" in s, 4)
            c.chk("link click after the resizes delivered", ok, tt, "WB-LINK-OK#")
            t.wheel(info, ox + 600, oy + 400, -1, n=3, gap=120)
            tt, ok = wait_title(t.hwnd, lambda s: "WB-SCROLL:" in s and int(s.split("WB-SCROLL:")[1].split(":")[0]) > 0, 4)
            c.chk("3-notch wheel scroll after the resizes scrolled the page", ok, tt)
        else:
            c.chk("render child found after the resizes", False, None)
        li = run.lease_input(t.lease)
        c.extra["lease_input"] = li
        c.chk("no escalation", (li or {}).get("escalations", 0) == 0, (li or {}).get("escalations"), gating=False)
        c.stats("after")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def mouse_recs(recs, kinds=("mouse_move",)):
    return [r for r in recs if r.get("kind") in kinds]


def case_drag(run):
    c = Case(run, "drag", "drag keeps MK_LBUTTON on every move between down and up (gdi fixture + nested Edit drag-select)")
    t = None
    try:
        # --- 1. plain gdi fixture
        t = launch_fixture(run, "drag", ["--static"])
        run.wait_peer()
        c.stats("before")
        t.teleport()
        info = t.info()
        cx, cy, cw, ch = info["client"]
        x0, y0 = cx + 100, cy + 100
        evs = [{"button": "left", "pressed": True, "at": list(pip_px(info, x0, y0)), "delay_ms": 60}]
        for i in range(1, 15):
            evs.append({"move": list(pip_px(info, x0 + i * 20, y0 + i * 8)), "delay_ms": 25})
        evs.append({"button": "left", "pressed": False, "delay_ms": 40})
        for i in range(4):
            evs.append({"move": list(pip_px(info, x0 + 300 + i * 15, y0 + 120)), "delay_ms": 25})
        start = reset_log(t)
        reply = lx_input(t.lease, {"batch": evs})
        chk_lx_input_ok(c, reply, "drag")
        recs = wait_log(t.log_path, lambda rs: any(r_.get("kind") == "button" and r_.get("pressed") is False for r_ in rs),
                        timeout=8, start=start)
        time.sleep(0.6)
        recs = read_log(t.log_path)[start:]
        i_dn = next((i for i, r_ in enumerate(recs) if r_.get("kind") == "button" and r_.get("pressed")), None)
        i_up = next((i for i, r_ in enumerate(recs) if r_.get("kind") == "button" and r_.get("pressed") is False), None)
        c.chk("logged button down and up", i_dn is not None and i_up is not None and i_dn < i_up, [i_dn, i_up])
        if i_dn is not None and i_up is not None:
            between = mouse_recs(recs[i_dn + 1:i_up])
            after = mouse_recs(recs[i_up + 1:])
            c.chk("moves between down and up >= 10", len(between) >= 10, len(between), ">= 10")
            c.chk("every move between down and up carries MK_LBUTTON", all(r_["wparam"] & MK_LBUTTON for r_ in between),
                  [r_["wparam"] for r_ in between])
            c.chk("no move after up carries MK_LBUTTON", all(not (r_["wparam"] & MK_LBUTTON) for r_ in after),
                  [r_["wparam"] for r_ in after])
            c.chk("moves after up delivered (cursor still inside)", len(after) >= 1, len(after), ">= 1", gating=False)
            dn = recs[i_dn]
            c.chk("down at the target point", abs(dn["x"] - (x0 - cx)) <= 1 and abs(dn["y"] - (y0 - cy)) <= 1,
                  [dn["x"], dn["y"]], [x0 - cx, y0 - cy])
        shutil.copy(t.log_path, c.dir / "input-log-gdi.jsonl")
        t.close()
        t.proc.stop()

        # --- 2. nested Edit: real drag-select
        t = launch_fixture(run, "dragedit", ["--static", "--nested"])
        run.wait_peer()
        r = t.teleport()
        c.extra["nested_profile"] = r.get("input_profile")
        info = t.info()
        cx, cy, cw, ch = info["client"]
        edit = next((k for k in t.pre_children if k["class"].lower() == "edit" and k["visible"]), None)
        c.chk("nested fixture has a visible Edit child", edit is not None, [k["class"] for k in t.pre_children])
        if edit:
            er = edit["rect"]
            ex_src, ey_src = er[0] - t.frame[0], er[1] - t.frame[1]
            mid_y = ey_src + (er[3] - er[1]) // 2
            # focus + type
            reply = t.click(info, ex_src + 20, mid_y)
            time.sleep(0.4)
            t.type_text("hello world selection")
            time.sleep(0.8)
            txt = wm_gettext(edit["hwnd"])
            c.chk("typed text reached the nested Edit (WM_GETTEXT)", txt == "hello world selection", txt)
            start = reset_log(t)
            xa, xb = ex_src + 4, ex_src + 4 + 70
            evs = [{"button": "left", "pressed": True, "at": list(pip_px(info, xa, mid_y)), "delay_ms": 60}]
            for i in range(1, 13):
                evs.append({"move": list(pip_px(info, xa + round(i * (xb - xa) / 12), mid_y)), "delay_ms": 25})
            evs.append({"button": "left", "pressed": False, "delay_ms": 40})
            reply = lx_input(t.lease, {"batch": evs})
            chk_lx_input_ok(c, reply, "edit drag")
            time.sleep(1.0)
            recs = read_log(t.log_path)[start:]
            i_dn = next((i for i, r_ in enumerate(recs) if r_.get("kind") == "button" and r_.get("pressed")), None)
            i_up = next((i for i, r_ in enumerate(recs) if r_.get("kind") == "button" and r_.get("pressed") is False), None)
            if i_dn is not None and i_up is not None:
                between = [r_ for r_ in mouse_recs(recs[i_dn + 1:i_up]) if r_.get("hwnd") == edit["hwnd"]]
                c.chk("Edit: >= 10 moves between down and up, all with MK_LBUTTON",
                      len(between) >= 10 and all(r_["wparam"] & MK_LBUTTON for r_ in between),
                      [r_["wparam"] for r_ in between])
            else:
                c.chk("Edit: down and up logged", False, [i_dn, i_up])
            s, e = em_getsel(edit["hwnd"])
            c.chk("Edit selection after drag (EM_GETSEL)", e > s, [s, e], "end > start")
        c.stats("after")
        shutil.copy(t.log_path, c.dir / "input-log-edit.jsonl")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_burst_kill(run):
    """Crash safety: kill the agent in the middle of a wheel hit-test burst (test hook makes a testpattern fixture eligible);
    the guardian's journal restore must bring back the original ex-style, not topmost, visible."""
    c = Case(run, "wheel-burst-kill", "kill -9 the agent during a wheel hit-test burst: journal restore recovers the window")
    t = None
    try:
        run.fresh_agent({"WB_TEST_WHEEL_BURST_ANY": "1"})
        t = launch_fixture(run, "burstkill", ["--static"])
        pre_ex = exstyle(t.hwnd)
        pre_rect = win_rect(t.hwnd)
        t.teleport()
        info = t.info()
        cx, cy, cw, ch = info["client"]
        agent_pid = (run.status() or {}).get("agent_pid")
        c.chk("agent pid is our guardian's child", run.agent_pid_ours(agent_pid), agent_pid)
        th = threading.Thread(target=lambda: t.wheel(info, cx + 400, cy + 300, -1, n=80, gap=60), daemon=True)
        th.start()
        end_ = time.time() + 6
        in_burst = False
        while time.time() < end_ and not in_burst:
            ex = exstyle(t.hwnd)
            in_burst = not (ex & WS_EX_TRANSPARENT) and bool(ex & 0x8)
            time.sleep(0.01)
        c.chk("burst active: ghost not WS_EX_TRANSPARENT and topmost", in_burst, hex(exstyle(t.hwnd)))
        if run.agent_pid_ours(agent_pid):
            psutil.Process(agent_pid).kill()  # our agent only
        t_kill = time.time()
        ok = False
        while time.time() < t_kill + 12:
            ex = exstyle(t.hwnd)
            r = win_rect(t.hwnd)
            if user32.IsWindowVisible(t.hwnd) and ex == pre_ex and on_screen(t.hwnd):
                ok = True
                break
            time.sleep(0.05)
        ex = exstyle(t.hwnd)
        c.chk("window restored by the guardian (crash restore centres it): visible, on screen, original ex-style (no LAYERED/TRANSPARENT/TOPMOST)", ok,
              {"rect_now": win_rect(t.hwnd), "rect_before": pre_rect, "ex": hex(ex), "pre_ex": hex(pre_ex), "topmost": bool(ex & 0x8), "restore_s": round(time.time() - t_kill, 2)})
        time.sleep(1.0)
        left = []
        for sd in run.state_dirs:
            jd = sd / "leases"
            if jd.exists():
                left += [f.name for f in jd.glob("*.json")]
        c.chk("no journal entry left", not left, left, [])
        c.chk("not parked any more (no LAYERED+TRANSPARENT)", not looks_parked(t.hwnd), hex(exstyle(t.hwnd)))
        th.join(10)
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.proc.stop()
    return c.finish()


def case_wheel_fix_summary(run):
    """Aggregates the wheel hit-test burst measurements of this run (chrome, edge, vscode, wheel, wheel-burst-kill)."""
    c = Case(run, "apps-chrome-wheel-fix", "AlphaGhost wheel hit-test burst for Chromium: summary of this run's measurements")
    wf = run.wheelfix
    for key in ("chrome", "edge"):
        for kind in ("uncovered", "covered"):
            d = (wf.get(key) or {}).get(kind)
            c.chk(f"{key} {kind}: 20/20 JS wheel events, +2000 px", bool(d) and d["delivered"] >= 20 and d["dy"] == 2000,
                  d and {"delivered": d["delivered"], "dy": d["dy"]}, "20 / 2000", gating=key in run.results or True)
            if d:
                c.chk(f"{key} {kind}: hit-test during burst / idle probe", d["after_idle"]["transparent"] and not d["after_idle"]["topmost"]
                      and not d["after_idle"]["ours"], {"during": d["hit"], "300ms_after": d["after_idle"]})
    c.chk("vscode: marker line shift after 10 notches >= 15", (wf.get("vscode_marker_shift") or 0) >= 15, wf.get("vscode_marker_shift"), ">= 15")
    c.chk("gdi fixture wheel: no burst counted", wf.get("gdi_fixture_bursts") == 0, wf.get("gdi_fixture_bursts"), 0)
    c.chk("kill -9 during a burst restores the window (wheel-burst-kill)", run.results.get("wheel-burst-kill") is True, run.results.get("wheel-burst-kill"))
    c.note("Per-case evidence: apps-chrome-r2, apps-edge-r2, apps-vscode-r2, wheel-r2, wheel-burst-kill. Raw numbers in extra.")
    c.extra["wheelfix"] = wf
    return c.finish()


def case_wheel(run):
    c = Case(run, f"wheel{run.suffix}", "wheel +-1 notch -> +-120 at the right screen point; pixel deltas accumulate")
    t = None
    try:
        t = launch_fixture(run, "wheel", ["--static"])
        run.wait_peer()
        c.stats("before")
        t.teleport()
        info = t.info()
        cx, cy, cw, ch = info["client"]
        sx, sy = cx + 400, cy + 300
        for dy, name in ((-1, "line down"), (1, "line up")):
            start = reset_log(t)
            reply = t.wheel(info, sx, sy, dy, n=1)
            chk_lx_input_ok(c, reply, name)
            recs = wait_log(t.log_path, lambda rs: any(r_.get("kind") == "wheel" for r_ in rs), timeout=5, start=start)
            w = [r_ for r_ in recs if r_.get("kind") == "wheel"]
            c.chk(f"{name}: one WM_MOUSEWHEEL, delta {120 * dy}", len(w) == 1 and w[0]["delta"] == 120 * dy,
                  [r_.get("delta") for r_ in w], 120 * dy)
            if w:
                exp = (t.client0[0] + (sx - cx), t.client0[1] + (sy - cy))
                got = (w[0]["screen_x"], w[0]["screen_y"])
                live = client_origin(t.hwnd)
                exp_live = (live[0] + (sx - cx), live[1] + (sy - cy))
                ok = abs(got[0] - exp_live[0]) <= 1 and abs(got[1] - exp_live[1]) <= 1
                c.chk(f"{name}: wheel lParam screen point == parked window's current client point",
                      ok, {"got": got, "expected_live": exp_live, "pre_park": exp}, "+-1")
        # horizontal
        start = reset_log(t)
        reply = lx_input(t.lease, {"batch": [{"move": list(pip_px(info, sx, sy)), "delay_ms": 20},
                                             {"wheel": [1, 0], "unit": "line", "delay_ms": 40}]})
        recs = wait_log(t.log_path, lambda rs: any(r_.get("kind") == "hwheel" for r_ in rs), timeout=5, start=start)
        w = [r_ for r_ in recs if r_.get("kind") == "hwheel"]
        c.chk("line dx +1: WM_MOUSEHWHEEL +120", len(w) == 1 and w[0]["delta"] == 120, [r_.get("delta") for r_ in w], 120)
        # pixel accumulation: the viewer turns 40 px into one notch (120) keeping fractions; the origin accumulates
        # to whole WM_MOUSEWHEEL notches (remainder kept <= 250 ms, `WheelAccum`)
        for dy, n, label in ((-1.0, 40, "40 x -1 px"), (0.7, 75, "75 x +0.7 px"), (-0.3, 20, "20 x -0.3 px (sub-notch)"),
                             (-1.0, 130, "130 x -1 px")):
            start = reset_log(t)
            reply = t.wheel(info, sx, sy, dy, n=n, unit="pixel", gap=22)
            time.sleep(1.2)
            recs = read_log(t.log_path)[start:]
            deltas = [r_["delta"] for r_ in recs if r_.get("kind") == "wheel"]
            total = sum(deltas)
            vsum = sum(e["Wheel"]["dy_v120"] for e in reply.get("events", []) if "Wheel" in e)
            exp_v = math.trunc(dy * n * 3)
            c.chk(f"pixel {label}: viewer emits {exp_v} (+-1) v120 units", abs(vsum - exp_v) <= 1, vsum, exp_v)
            exp = math.trunc(vsum / 120) * 120
            c.chk(f"pixel {label}: origin posts whole notches, sum == {exp}", total == exp and all(d % 120 == 0 for d in deltas),
                  {"sum": total, "messages": deltas[:8], "n": len(deltas)}, exp)
        li_w = run.lease_input(t.lease) or {}
        run.wheelfix["gdi_fixture_bursts"] = li_w.get("wheel_hit_test_bursts")
        c.chk("non-Chromium wheel unchanged: no hit-test burst counted", li_w.get("wheel_hit_test_bursts") == 0,
              li_w.get("wheel_hit_test_bursts"), 0)
        c.stats("after")
        shutil.copy(t.log_path, c.dir / "input-log.jsonl")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_keys(run):
    c = Case(run, "keys", "text/keys: exact WM_CHAR, Enter/Backspace/arrows, Ctrl+A state, real modifiers untouched, Alt")
    t = None
    try:
        t = launch_fixture(run, "keys", ["--static"])
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        info = t.info()
        cx, cy, cw, ch = info["client"]
        TEXT = "H\u00e9llo \u2713 \u6f22\u5b57"

        def chars(recs):
            return "".join(r_.get("ch") or "" for r_ in recs if r_.get("kind") == "char")

        # 1. per-key text events
        start = reset_log(t)
        reply = t.type_text(TEXT)
        chk_lx_input_ok(c, reply, "per-key text")
        recs = wait_log(t.log_path, lambda rs: len([r_ for r_ in rs if r_.get("kind") == "char"]) >= len(TEXT), timeout=6, start=start)
        c.chk("per-key text: exact WM_CHAR sequence", chars(recs) == TEXT, chars(recs), TEXT)
        c.chk("per-key text: no WM_KEYDOWN of the printable keys", not [r_ for r_ in recs if r_.get("kind") == "key"],
              len([r_ for r_ in recs if r_.get("kind") == "key"]), 0)
        # 2. ime_commit
        start = reset_log(t)
        reply = lx_input(t.lease, {"ime_commit": "\u6f22\u5b57"})
        recs = wait_log(t.log_path, lambda rs: len([r_ for r_ in rs if r_.get("kind") == "char"]) >= 2, timeout=5, start=start)
        c.chk("ime_commit 漢字: exact WM_CHAR sequence", chars(recs) == "\u6f22\u5b57", chars(recs), "漢字")
        # 3. non-text keys
        keys = [("Enter", 0x0D, False), ("Backspace", 0x08, False), ("ArrowLeft", 0x25, True), ("ArrowRight", 0x27, True),
                ("ArrowUp", 0x26, True), ("ArrowDown", 0x28, True)]
        for name, vk, ext in keys:
            start = reset_log(t)
            t.key(name)
            recs = wait_log(t.log_path, lambda rs: len([r_ for r_ in rs if r_.get("kind") == "key" and r_.get("pressed") is False]) >= 1,
                            timeout=4, start=start)
            ks = [r_ for r_ in recs if r_.get("kind") == "key"]
            dn = [r_ for r_ in ks if r_["pressed"]]
            up = [r_ for r_ in ks if not r_["pressed"]]
            ok = len(dn) == 1 and len(up) == 1 and dn[0]["vk"] == vk and (dn[0]["extended"] == ext)
            c.chk(f"{name}: WM_KEYDOWN+WM_KEYUP vk={vk:#x} extended={ext}", ok,
                  [(r_["msg"], hex(r_["vk"]), r_["scan"], r_["extended"]) for r_ in ks])
        # 4. Ctrl+A with Ctrl state, real modifiers untouched
        before = mods_now()
        samp = ModSampler()
        samp.start()
        start = reset_log(t)
        evs = [{"key": "ControlLeft", "pressed": True, "mods": ["ctrl"], "delay_ms": 30},
               {"key": "KeyA", "pressed": True, "mods": ["ctrl"], "text": "a", "delay_ms": 30},
               {"key": "KeyA", "pressed": False, "mods": ["ctrl"], "delay_ms": 60},
               {"key": "ControlLeft", "pressed": False, "delay_ms": 30}]
        reply = lx_input(t.lease, {"batch": evs})
        chk_lx_input_ok(c, reply, "ctrl+a")
        recs = wait_log(t.log_path, lambda rs: any(r_.get("kind") == "key" and r_.get("vk") == 0x41 and not r_["pressed"] for r_ in rs),
                        timeout=5, start=start)
        time.sleep(0.3)
        seen = samp.finish()
        after = mods_now()
        ka = [r_ for r_ in recs if r_.get("kind") == "key" and r_.get("vk") == 0x41]
        c.chk("Ctrl+A: WM_KEYDOWN 'A' arrived", any(r_["pressed"] for r_ in ka), [(r_["msg"], r_["pressed"], r_["mods"]) for r_ in ka])
        c.chk("Ctrl+A: key arrives with Ctrl state (log mods.ctrl)", any(r_["pressed"] and r_["mods"]["ctrl"] for r_ in ka),
              [r_["mods"] for r_ in ka])
        c.chk("Ctrl+A: no WM_CHAR 'a' from it", "a" not in chars(recs), chars(recs), gating=False)
        c.chk("PC-Tim real modifier state untouched (GetAsyncKeyState before/during/after)",
              not any(before.values()) and not any(after.values()) and not seen,
              {"before": before, "after": after, "seen_during": seen, "samples": samp.samples}, "all released")
        # 5. Alt -> WM_SYSKEYDOWN
        start = reset_log(t)
        evs = [{"key": "AltLeft", "pressed": True, "mods": ["alt"], "delay_ms": 30},
               {"key": "KeyX", "pressed": True, "mods": ["alt"], "text": "x", "delay_ms": 30},
               {"key": "KeyX", "pressed": False, "mods": ["alt"], "delay_ms": 60},
               {"key": "AltLeft", "pressed": False, "delay_ms": 30}]
        lx_input(t.lease, {"batch": evs})
        recs = wait_log(t.log_path, lambda rs: any(r_.get("vk") == 0x58 for r_ in rs), timeout=5, start=start)
        kx = [r_ for r_ in recs if r_.get("kind") == "key" and r_.get("vk") == 0x58]
        c.chk("Alt+X: WM_SYSKEYDOWN/UP with Alt state", any(r_["msg"] == "WM_SYSKEYDOWN" and r_["mods"]["alt"] for r_ in kx),
              [(r_["msg"], r_["mods"]) for r_ in kx], gating=False)
        c.extra["alt_records"] = kx
        c.stats("after")
        shutil.copy(t.log_path, c.dir / "input-log.jsonl")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_no_false_escalation(run):
    c = Case(run, "no-false-escalation", "20 clicks on a --static blank canvas: profile unchanged, escalations 0")
    t = None
    try:
        t = launch_fixture(run, "noesc", ["--static"])
        run.wait_peer()
        t.teleport()
        info = t.info()
        cx, cy, cw, ch = info["client"]
        before = run.lease_input(t.lease)
        c.stats("before")
        rng = random.Random(77)
        evs = []
        for _ in range(20):
            evs += t.click_events(info, rng.randint(cx + 5, cx + cw - 6), rng.randint(cy + 5, cy + ch - 6), delay=120, hold=40)
        start = reset_log(t)
        reply = lx_input(t.lease, {"batch": evs})
        chk_lx_input_ok(c, reply, "20 clicks")
        recs = wait_log(t.log_path, lambda rs: sum(1 for r_ in rs if r_.get("kind") == "button" and r_.get("pressed")) >= 20, timeout=8, start=start)
        time.sleep(1.5)
        after = run.lease_input(t.lease)
        d = c.stats("after")
        c.chk("20 clicks delivered", sum(1 for r_ in recs if r_.get("kind") == "button" and r_.get("pressed")) == 20,
              sum(1 for r_ in recs if r_.get("kind") == "button" and r_.get("pressed")), 20)
        c.chk("profile unchanged", before and after and before["profile"] == after["profile"], {"before": (before or {}).get("profile"),
                                                                                                "after": (after or {}).get("profile")})
        c.chk("escalations == 0 (lease)", after and after["escalations"] == 0, (after or {}).get("escalations"), 0)
        c.chk("escalations == 0 (agent stats)", ((d["agent_stats"] or {}).get("escalations") or 0) == 0,
              (d["agent_stats"] or {}).get("escalations"), 0)
        fb = (d["viewer_stats"] or {}).get("input_feedback") or {}
        c.chk("no escalated feedback on the viewer", not any(k.startswith("escalated") for k in fb), fb)
        c.chk("input_events counted", (after or {}).get("input_events", 0) >= 20, (after or {}).get("input_events"), ">= 20")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_view_only(run):
    c = Case(run, "view-only", "blocklisted fixture: VIEW_ONLY badge, nothing forwarded")
    t = None
    try:
        exe = run.tmp / "wb-m5-blocked.exe"
        shutil.copy(BIN_FIXTURE, exe)
        t = launch_fixture(run, "viewonly", ["--static"], exe=exe)
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        c.chk("agent: view_only reported at teleport", (r.get("view_only") or "") == "Blocklisted", r.get("view_only"), "Blocklisted")
        time.sleep(0.5)
        st = lx_status() or {}
        sess = next((s for s in st.get("sessions", []) if s.get("lease_id") == t.lease), {})
        badge = sess.get("badge") or ""
        c.extra["linux_session"] = sess
        c.chk("linux badge shows VIEW_ONLY", "VIEW_ONLY" in badge.upper().replace("-", "_").replace(" ", "_"), badge)
        info = t.info()
        c.chk("viewer mapper is view_only", info.get("view_only") is True, info.get("view_only"))
        cx, cy, cw, ch = info["client"] or (0, 0, 1280, 720)
        start = reset_log(t)
        reply = lx_input(t.lease, {"batch": t.click_events(info, cx + 200, cy + 200) + [
            {"key": "KeyA", "text": "a", "delay_ms": 20}, {"key": "KeyA", "pressed": False}, {"wheel": [0, -1], "unit": "line"}]})
        c.chk("viewer forwards nothing (count 0)", reply.get("count") == 0 and not reply.get("events"), {"count": reply.get("count"), "events": reply.get("events")})
        time.sleep(1.0)
        recs = read_log(t.log_path)[start:]
        recs = [r_ for r_ in recs if r_.get("kind") in ("button", "mouse_move", "key", "char", "wheel")]
        c.chk("nothing in the fixture input log", not recs, len(recs), 0)
        li = run.lease_input(t.lease) or {}
        c.chk("origin counted no events", li.get("input_events") == 0, li.get("input_events"), 0)
        c.note("The viewer filters locally (ViewOnly lease, `01 §7`): nothing reaches the origin, so Rejected(ViewOnly) "
               "feedback is not exercised end to end here (origin-side rejection is covered by agent unit tests).")
        d = c.stats("after")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


# --------------------------------------------------------------------------------------
# apps
# --------------------------------------------------------------------------------------
def record_matrix(run, case, app, t, rows):
    """rows: list of (action, outcome, detail)."""
    inp = run.lease_input(t.lease) if t and t.lease else None
    prof = (inp or {}).get("profile", {})
    for action, outcome, detail in rows:
        run.matrix.append({"app": app, "class": (t.reply or {}).get("input_profile") if t else None,
                           "wnd_class": win_class(t.hwnd) if t and user32.IsWindow(t.hwnd) else None,
                           "profile": prof, "leaf": (inp or {}).get("leaf"), "action": action, "outcome": outcome,
                           "detail": detail, "escalations": (inp or {}).get("escalations")})


def wait_title(hwnd, pred, timeout=4.0):
    end = time.time() + timeout
    tt = ""
    while time.time() < end:
        tt = win_text(hwnd)
        if pred(tt):
            return tt, True
        time.sleep(0.1)
    return tt, False


def launch_app_window(run, label, exe, args, title_sub, wait=25, pids_hint=True, marker=None):
    p = Proc(run, label, exe, args, json_stdout=False)
    end = time.time() + wait
    h = None
    while time.time() < end:
        h = find_window(title_sub)
        if h:
            break
        if p.popen.poll() is not None and not psutil.pid_exists(p.pid):
            pass
        time.sleep(0.4)
    if not h:
        raise CaseError(f"no window with title containing {title_sub!r} within {wait} s")
    # the window's owner process must be in our launch tree (never adopt somebody else's window)
    pid = win_pid(h)
    if pids_hint and pid not in p.tree_pids() and marker:
        # launcher hand-off (Edge): accept the window's process only if its command line carries our throwaway profile
        try:
            cl = " ".join(psutil.Process(pid).cmdline())
        except psutil.Error:
            cl = ""
        if marker in cl:
            p.adopted.add(pid)
            LAUNCHED_PIDS.add(pid)
    if pids_hint and pid not in p.tree_pids() and pid not in p.adopted:
        raise CaseError(f"window {title_sub!r} belongs to pid {pid}, not our launch tree {sorted(p.tree_pids())}")
    LAUNCHED_PIDS.add(pid)
    time.sleep(1.0)
    return p, h, pid


def browser_geometry(t):
    """Page origin in source px = largest visible Chrome_RenderWidgetHostHWND (client origin) - frame origin."""
    best = None
    for k in child_info(t.hwnd):
        if k["class"] == "Chrome_RenderWidgetHostHWND" and k["visible"] and k["rect"]:
            area = (k["rect"][2] - k["rect"][0]) * (k["rect"][3] - k["rect"][1])
            if best is None or area > best[0]:
                best = (area, k)
    if not best:
        return None
    r = best[1]["rect"]
    return {"page_screen": (r[0], r[1]), "page_src": (r[0] - t.frame[0], r[1] - t.frame[1]), "size": (r[2] - r[0], r[3] - r[1])}


class HitProbe(threading.Thread):
    """Read-only: samples WindowFromPoint(pt) every 4 ms (only a bool is kept, never a title) and the ghost's ex-style."""

    def __init__(self, hwnd, pt):
        super().__init__(daemon=True)
        self.hwnd, self.pt = hwnd, pt
        self.stop_ev = threading.Event()
        self.n = self.ours = 0
        self.max_topmost = False
        self.classes = {}
        user32.WindowFromPoint.argtypes = [wintypes.POINT]
        user32.WindowFromPoint.restype = wintypes.HWND
        user32.IsChild.argtypes = [wintypes.HWND, wintypes.HWND]

    def sample_once(self):
        w = user32.WindowFromPoint(wintypes.POINT(*self.pt))
        ex = exstyle(self.hwnd)
        return {"ours": bool(w) and (w == self.hwnd or bool(user32.IsChild(self.hwnd, w))),
                "transparent": bool(ex & WS_EX_TRANSPARENT), "topmost": bool(ex & 0x8)}

    def run(self):
        while not self.stop_ev.is_set():
            s = self.sample_once()
            w_ = user32.WindowFromPoint(wintypes.POINT(*self.pt))
            cls_ = win_class(w_) if w_ else "none"
            self.classes[cls_] = self.classes.get(cls_, 0) + 1
            self.n += 1
            self.ours += s["ours"]
            self.max_topmost |= s["topmost"]
            time.sleep(0.004)

    def finish(self):
        self.stop_ev.set()
        self.join(1)

    def summary(self):
        return {"n": self.n, "ours": self.ours, "topmost_seen": self.max_topmost, "classes": dict(self.classes)}


def case_browser(run, key, exe):
    name = f"apps-{key}{run.suffix}"
    c = Case(run, name, f"throwaway {key}: click a link, type into a field, scroll, wheel count, parked single click")
    t = None
    prof = run.tmp / f"wb-m5-{key}"
    rows = []
    gating = key == "chrome" or bool(run.suffix)
    try:
        if not exe.exists():
            c.note(f"{exe} not installed: skipped")
            c.chk(f"{key} installed", False, str(exe), gating=False)
            return c.finish()
        uid = f"{key}{run.run_id[-6:]}"
        url = PAGE.as_uri() + "?" + uid
        title_sub = f"WB-M5-{uid}"
        args = [f"--user-data-dir={prof}", "--no-first-run", "--no-default-browser-check", "--disable-sync",
                "--window-size=1100,900", "--window-position=60,60"]
        # Edge opens a promo tab next to ours in a fresh profile and keeps it active (clicks would hit that page):
        # use an app-mode window (single page, same Chrome_WidgetWin_1 shell, no tab strip) for Edge.
        if os.environ.get("M5_NO_OCCLUSION"):
            args.append("--disable-features=CalculateNativeWinOcclusion")
        args += [f"--app={url}"] if key == "edge" else ["--new-window", url]
        c.extra["launch_args"] = [a_ if "user-data-dir" not in a_ else "--user-data-dir=<temp>" for a_ in args]
        p, h, pid = launch_app_window(run, f"{key}", exe, args, title_sub, marker=prof.name)
        t = Target(run, key, h, pid, title_sub, proc=p)
        run.targets.append(t)
        c.extra["window_class"] = win_class(h)
        geo = None
        end_ = time.time() + 15
        while time.time() < end_ and not geo:
            geo = browser_geometry(t)
            time.sleep(0.4)
        c.chk("render child found (page origin)", geo is not None, geo)
        if not geo:
            raise CaseError("no Chrome_RenderWidgetHostHWND child")
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        time.sleep(1.0)
        info = t.info()
        c.extra["teleport"] = {k: r.get(k) for k in ("park", "input_profile", "view_only", "exe")}
        c.extra["info"] = info
        c.chk("viewer client rect == win32 client offset", tuple(info["client"][:2]) == t.client_off,
              {"viewer": info["client"], "win32": t.client_off}, gating=False)
        ox, oy = geo["page_src"]

        def page_pt(x, y):
            return ox + x, oy + y

        # 1. first single click while parked (S2: lost 3/3)
        lx, ly = page_pt(160, 65)
        t0 = win_text(t.hwnd)
        t.click(info, lx, ly)
        tt, ok = wait_title(t.hwnd, lambda s: "WB-LINK-OK#1" in s, 4)
        c.chk("link: first single click while parked delivered", ok, tt, "WB-LINK-OK#1", gating=gating)
        rows.append(("first single click on link (parked)", "OK" if ok else "LOST", tt))
        # more single clicks, 2 s apart (count how many arrive)
        got = 1 if ok else 0
        n_extra = 5
        for i in range(n_extra):
            time.sleep(1.2)
            t.click(info, lx, ly)
            time.sleep(0.8)
            m = [x for x in [win_text(t.hwnd)] if "WB-LINK-OK#" in x]
            got = int(m[0].split("WB-LINK-OK#")[1].split()[0].split(" - ")[0]) if m else got
        c.chk(f"link: single clicks delivered of {n_extra + 1}", got >= n_extra + 1 - 0, f"{got}/{n_extra + 1}", f"{n_extra + 1}/{n_extra + 1}", gating=False)
        rows.append((f"single clicks on link ({n_extra + 1} total)", f"{got}/{n_extra + 1}", ""))
        # 2. type into the field
        fx_, fy_ = page_pt(240, 160)
        t.click(info, fx_, fy_)
        time.sleep(0.6)
        TEXT = "H\u00e9llo \u2713 \u6f22\u5b57"
        t.type_text(TEXT)
        tt, ok = wait_title(t.hwnd, lambda s: ("WB-TYPED:" + TEXT) in s, 4)
        c.chk("field: typed text arrived exactly (title)", ok, tt, "WB-TYPED:" + TEXT, gating=gating)
        rows.append(("type 'Héllo ✓ 漢字' into field", "OK" if ok else "FAIL", tt))
        # ASCII-only fallback diagnosis when the unicode text failed
        if not ok:
            t.type_text("abc")
            tt2, ok2 = wait_title(t.hwnd, lambda s: "WB-TYPED:" in s, 3)
            rows.append(("type ascii 'abc' (diagnosis)", "OK" if ok2 else "FAIL", tt2))
        # 3. scroll >= 3 notches (uncovered: nothing of ours above the ghost)
        sx_, sy_ = page_pt(600, 500)
        pt_screen = (geo["page_screen"][0] + 600, geo["page_screen"][1] + 500)
        t.wheel(info, sx_, sy_, -1, n=3, gap=120)
        tt, ok = wait_title(t.hwnd, lambda s: "WB-SCROLL:" in s and int(s.split("WB-SCROLL:")[1].split(":")[0]) > 0, 4)
        c.chk("scroll: 3 notches scrolled the page (title WB-SCROLL:y>0)", ok, tt, gating=gating)
        rows.append(("wheel 3 notches", "OK" if ok else "FAIL", tt))

        # 4. wheel delivery count over 20 notches, uncovered and covered by one of our own windows
        def wcount(s):
            for pfx in ("WB-WHEEL:", "WB-SCROLL:"):
                if pfx in s:
                    parts = s.split(pfx)[1].split(" - ")[0].split(":")
                    return (int(parts[0]), int(parts[1])) if pfx == "WB-WHEEL:" else (int(parts[1]), int(parts[0]))
            return None

        def wheel_run(label, gating_):
            time.sleep(1.5)  # smooth scrolling of the previous step must have settled
            before = wcount(win_text(t.hwnd)) or (0, 0)
            probe = HitProbe(t.hwnd, pt_screen)
            probe.start()
            t0_ = time.time()
            t.wheel(info, sx_, sy_, -1, n=20, gap=60)
            t_end = time.time()
            time.sleep(0.45)
            after_idle = probe.sample_once()  # ~300+ ms after the last wheel
            probe.finish()
            time.sleep(1.5)
            after = wcount(win_text(t.hwnd)) or before
            delivered, dy = after[0] - before[0], after[1] - before[1]
            c.chk(f"wheel {label}: 20 notches -> JS wheel events", delivered >= 20, f"{delivered}/20", "20/20", gating=gating_)
            c.chk(f"wheel {label}: scroll offset moved 100 px per notch", dy == 2000, f"{dy} px (scrollY {after[1]})", "2000", gating=gating_)
            hit = probe.summary()
            c.chk(f"wheel {label}: during the wheels WindowFromPoint(point) is the ghost or a descendant", hit["ours"] >= 0.5 * hit["n"] > 0,
                  hit, "mostly", gating=False)
            c.chk(f"wheel {label}: 300 ms after the last wheel the ghost is hit-test transparent, not topmost, WindowFromPoint is not it",
                  after_idle["transparent"] and not after_idle["topmost"] and not after_idle["ours"], after_idle, gating=gating_)
            rows.append((f"wheel 20 notches {label} (JS events / scroll px)", f"{delivered}/20", f"{dy} px"))
            return delivered, dy, hit, after_idle

        if not os.environ.get("M5_SKIP_UNCOVERED"):
            res_unc = wheel_run("uncovered", gating)
            c.extra["wheel_uncovered"] = {"delivered": res_unc[0], "dy": res_unc[1], "hit": res_unc[2], "after_idle": res_unc[3]}
        cover = None
        try:
            fw, fh = t.frame[2] - t.frame[0], t.frame[3] - t.frame[1]
            cover = launch_fixture(run, f"cover-{key}", ["--static"], size=f"{fw + 60}x{fh + 60}", pos=f"{t.frame[0] - 30},{t.frame[1] - 30}")
            time.sleep(0.8)
            below = HitProbe(t.hwnd, pt_screen).sample_once()
            c.chk("covered: our fixture is above the ghost at the wheel point (WindowFromPoint is not the ghost)", not below["ours"], below, gating=False)
            res_cov = wheel_run("covered", gating)
            c.extra["wheel_covered"] = {"delivered": res_cov[0], "dy": res_cov[1], "hit": res_cov[2], "after_idle": res_cov[3]}
        finally:
            if cover:
                cover.proc.stop()
        run.wheelfix[key] = {"uncovered": c.extra.get("wheel_uncovered"), "covered": c.extra.get("wheel_covered")}
        li_w = run.lease_input(t.lease) or {}
        c.chk("wheel hit-test bursts counted (lease status)", li_w.get("wheel_hit_test_bursts", 0) >= 2, li_w.get("wheel_hit_test_bursts"), ">= 2", gating=False)
        # 5. dblclick
        dx_, dy_ = page_pt(160, 260)
        t.dblclick(info, dx_, dy_)
        tt, ok = wait_title(t.hwnd, lambda s: "WB-DBL-OK" in s, 3)
        c.chk("dblclick target fired", ok, tt, gating=False)
        rows.append(("double-click", "OK" if ok else "FAIL", tt))
        li = run.lease_input(t.lease)
        c.extra["lease_input"] = li
        c.chk("no escalation", (li or {}).get("escalations", 0) == 0, (li or {}).get("escalations"), gating=False)
        c.stats("after")
        record_matrix(run, c, key, t, rows)
        c.extra["rows"] = rows
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
        if t:
            record_matrix(run, c, key, t, rows + [("case error", "ERROR", c.error)])
    finally:
        if t:
            t.close()
            t.proc.stop()
    shutil.rmtree(prof, ignore_errors=True)
    return c.finish()


def case_wheel_diagnosis(run):
    """S2 gap: Chrome wheel 16/16 vs 0/18. Posts WM_MOUSEWHEEL straight to our own throwaway Chrome (no agent): visible,
    then AlphaGhost-style (WS_EX_LAYERED|WS_EX_TRANSPARENT, alpha 1), then layered without WS_EX_TRANSPARENT. A throwaway
    fixture sits fully beneath so a re-routed wheel would show in its input log (never a user window)."""
    c = Case(run, "apps-chrome-wheel-diagnosis", "why Chromium drops posted wheel messages while parked (S2 16/16 vs 0/18)")
    F = C = None
    prof = run.tmp / "wb-m5-wheeldiag"
    try:
        if not CHROME.exists():
            c.chk("chrome installed", False, gating=False)
            return c.finish()
        F = launch_fixture(run, "wheelbeneath", ["--static"], size="1500x1000", pos="30,30")
        uid = f"wd{run.run_id[-6:]}"
        args = [f"--user-data-dir={prof}", "--no-first-run", "--no-default-browser-check", "--new-window",
                "--window-size=1100,900", "--window-position=60,60", PAGE.as_uri() + "?" + uid]
        C, h, pid = launch_app_window(run, "chrome-wheeldiag", CHROME, args, f"WB-M5-{uid}")
        run.windows.append(h)
        time.sleep(2.0)
        rch = None
        end_ = time.time() + 15
        while time.time() < end_ and not rch:
            kids_ = [k for k in child_info(h) if k["class"] == "Chrome_RenderWidgetHostHWND" and k["visible"]]
            rch = max(kids_, key=lambda k: (k["rect"][2] - k["rect"][0]) * (k["rect"][3] - k["rect"][1]), default=None)
            time.sleep(0.4)
        if not rch:
            raise CaseError("no visible Chrome_RenderWidgetHostHWND within 15 s")
        co = client_origin(h)
        px, py = rch["rect"][0] + 500, rch["rect"][1] + 400
        lp = lambda x, y: ((y & 0xFFFF) << 16) | (x & 0xFFFF)  # noqa: E731

        def wcount():
            s = win_text(h)
            for pfx in ("WB-WHEEL:", "WB-SCROLL:"):
                if pfx in s:
                    p = s.split(pfx)[1].split(" - ")[0].split(":")
                    return (int(p[0]), int(p[1])) if pfx == "WB-WHEEL:" else (int(p[1]), int(p[0]))
            return (0, 0)

        def trial(label, target, n=10, exp_ok=None):
            c0 = wcount()
            f0 = len(read_log(F.log_path))
            user32.PostMessageW(target, 0x0200, 0, lp(px - co[0], py - co[1]))
            time.sleep(0.1)
            for _ in range(n):
                user32.PostMessageW(target, 0x020A, (-120 & 0xFFFF) << 16, lp(px, py))
                time.sleep(0.12)
            time.sleep(2.0)
            c1 = wcount()
            beneath = len([r_ for r_ in read_log(F.log_path)[f0:] if r_["kind"] == "wheel"])
            got = c1[0] - c0[0]
            c.chk(f"{label}: JS wheel events {got}/{n}, scrollY {c1[1]}, re-routed to the window beneath: {beneath}",
                  True if exp_ok is None else ((got >= n) == exp_ok), got, f"{n}" if exp_ok else "0", gating=False)
            return got

        trial("visible window, top-level", h, exp_ok=True)
        ex = user32.GetWindowLongW(h, GWL_EXSTYLE) & 0xFFFFFFFF
        user32.SetWindowLongW.argtypes = [wintypes.HWND, ctypes.c_int, ctypes.c_long]
        user32.SetLayeredWindowAttributes.argtypes = [wintypes.HWND, wintypes.DWORD, ctypes.c_ubyte, wintypes.DWORD]
        user32.SetWindowLongW(h, GWL_EXSTYLE, ctypes.c_long(ex | WS_EX_LAYERED | WS_EX_TRANSPARENT).value)
        user32.SetLayeredWindowAttributes(h, 0, 1, 2)
        time.sleep(0.5)
        trial("AlphaGhost-style (layered+transparent, alpha 1), top-level", h, exp_ok=False)
        trial("AlphaGhost-style, render child", rch["hwnd"], exp_ok=False)
        user32.SetWindowLongW(h, GWL_EXSTYLE, ctypes.c_long((ex | WS_EX_LAYERED) & ~WS_EX_TRANSPARENT).value)
        time.sleep(0.4)
        trial("layered alpha 1 WITHOUT WS_EX_TRANSPARENT, top-level", h, exp_ok=True)
        user32.SetWindowLongW(h, GWL_EXSTYLE, ctypes.c_long(ex).value)
        c.note("Finding: Chromium drops a WM_MOUSEWHEEL whose screen point is not over its own window "
               "(WindowFromPoint skips WS_EX_TRANSPARENT windows), it is neither handled nor re-routed to the window beneath. "
               "Visible window and the non-transparent ghost: 10/10; AlphaGhost (WS_EX_TRANSPARENT): 0/10, also posted to the "
               "render child and with an off-screen lParam. This explains S2's 16/16 (visible) vs 0/18 (parked).")
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        for t_ in (C, F.proc if F else None):
            if t_:
                t_.stop()
        shutil.rmtree(prof, ignore_errors=True)
    return c.finish()


def ps_json(script_args, timeout=30):
    r = subprocess.run([str(POWERSHELL), "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", *map(str, script_args)],
                       capture_output=True, timeout=timeout, creationflags=CREATE_NO_WINDOW)
    return last_json(r.stdout.decode("utf-8", "replace")) or {"error": (r.stdout + r.stderr).decode("utf-8", "replace")[-400:]}


def case_explorer(run):
    c = Case(run, "apps-explorer", "Explorer on a temp folder: select a file, double-click a subfolder")
    t = None
    rows = []
    try:
        d = Path(tempfile.gettempdir()) / f"wb-m5-expl-{run.run_id[-6:]}"
        (d / "sub1").mkdir(parents=True, exist_ok=True)
        (d / "sub1" / "inner.txt").write_text("x")
        for n in ("alpha.txt", "bravo.txt", "charlie.txt"):
            (d / n).write_text(n)
        run.extra_dirs.append(d)
        leaf = d.name
        p = Proc(run, "explorer-open", Path(r"C:\Windows\explorer.exe"), [str(d)], json_stdout=False)  # hands off to the shell process
        hwnd = 0
        end = time.time() + 20
        while time.time() < end:
            r = ps_json([EXPL_PS1, "-Op", "find", "-Path", d])
            hwnd = int(r.get("hwnd") or 0)
            if hwnd:
                break
            time.sleep(0.8)
        c.chk("our Explorer window found via Shell.Application (LocationURL)", hwnd != 0, hwnd)
        if not hwnd:
            raise CaseError("no explorer window for the temp dir")
        run.explorer_hwnds = getattr(run, "explorer_hwnds", []) + [hwnd]
        c.chk("window title is the folder name", leaf.lower() in win_text(hwnd).lower(), win_text(hwnd))
        time.sleep(1.5)
        t = Target(run, "explorer", hwnd, win_pid(hwnd), leaf, proc=p, pid_select=False)
        t.pid = win_pid(hwnd)
        LAUNCHED_PIDS.add(t.pid)  # the window is ours; the process (explorer.exe) is NEVER killed
        run.wait_peer()
        c.stats("before")
        items = ps_json([EXPL_PS1, "-Op", "items", "-Hwnd", hwnd]).get("items", [])
        c.extra["uia_items"] = items
        c.chk("UIA lists our folder items", len(items) >= 4, [i_["name"] for i_ in items])
        r = t.teleport()
        time.sleep(1.5)
        info = t.info()
        c.extra["teleport"] = {k: r.get(k) for k in ("park", "input_profile", "view_only", "exe")}
        c.extra["info"] = info

        def find_item(prefix):
            for i_ in items:
                if i_["name"].lower().startswith(prefix.lower()):
                    return i_
            return None

        def centre(i_):
            return t.src_of_screen((i_["left"] + i_["right"]) // 2, (i_["top"] + i_["bottom"]) // 2)

        # 1. select a file (click)
        bravo = find_item("bravo")
        c.chk("item 'bravo' located (UIA)", bravo is not None, bravo)
        sel_ok = False
        if bravo:
            t.click(info, *centre(bravo))
            time.sleep(1.2)
            sel = ps_json([EXPL_PS1, "-Op", "selected", "-Hwnd", hwnd])
            sel_ok = any(s.lower().endswith("bravo.txt") for s in sel.get("selected", []))
            c.chk("select a file: click selected bravo.txt (SelectedItems)", sel_ok, sel)
            rows.append(("click a file -> selected", "OK" if sel_ok else "FAIL", sel))
            if not sel_ok:
                # diagnosis: keyboard selection (route via hwndFocus)
                t.key("ArrowDown")
                time.sleep(1.0)
                sel2 = ps_json([EXPL_PS1, "-Op", "selected", "-Hwnd", hwnd])
                rows.append(("ArrowDown key (diagnosis) -> selection", "OK" if sel2.get("selected") else "FAIL", sel2))
                c.note(f"click did not select; ArrowDown selection: {sel2}")
        # 2. double-click the subfolder
        sub = find_item("sub1")
        c.chk("item 'sub1' located (UIA)", sub is not None, sub)
        if sub:
            t.dblclick(info, *centre(sub))
            tt, ok = wait_title(hwnd, lambda s: "sub1" in s.lower(), 5)
            c.chk("double-click opened the subfolder (window title)", ok, tt, "…sub1")
            rows.append(("double-click folder -> opens", "OK" if ok else "FAIL", tt))
            if not ok:
                t.key("Enter")
                tt2, ok2 = wait_title(hwnd, lambda s: "sub1" in s.lower(), 4)
                rows.append(("Enter key (diagnosis) -> opens selected", "OK" if ok2 else "FAIL", tt2))
        li = run.lease_input(t.lease)
        c.extra["lease_input"] = li
        c.stats("after")
        record_matrix(run, c, "explorer", t, rows)
        c.extra["rows"] = rows
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
        if t:
            record_matrix(run, c, "explorer", t, rows + [("case error", "ERROR", c.error)])
    finally:
        if t:
            t.close()
            if user32.IsWindow(t.hwnd):
                user32.PostMessageW(t.hwnd, WM_CLOSE, 0, 0)  # that hwnd only; explorer.exe is never killed
                time.sleep(0.5)
    return c.finish()


def case_charmap(run):
    c = Case(run, "apps-charmap", "charmap: click a glyph, click Select, read 'Characters to copy'")
    t = None
    rows = []
    try:
        p = Proc(run, "charmap", CHARMAP, [], json_stdout=False)
        h = None
        end = time.time() + 15
        while time.time() < end:
            for w in top_windows():
                if user32.IsWindowVisible(w) and win_pid(w) in p.tree_pids() and win_text(w):
                    h = w
                    break
            if h:
                break
            time.sleep(0.3)
        if not h:
            raise CaseError("charmap window not found by our pid")
        time.sleep(1.0)
        t = Target(run, "charmap", h, win_pid(h), win_text(h), proc=p, pid_select=False)
        t.pid_select = True
        t.pid = win_pid(h)
        kids = t.pre_children
        c.extra["children"] = [{k: v for k, v in x.items() if k != "hwnd"} for x in kids]
        grid = max((k for k in kids if k["visible"] and k["rect"] and ("grid" in k["class"].lower())),
                   key=lambda k: (k["rect"][2] - k["rect"][0]) * (k["rect"][3] - k["rect"][1]), default=None)
        sel_btn = next((k for k in kids if k["class"] == "Button" and k["visible"] and k["text"].replace("&", "").lower() == "select"), None)
        edits = [k for k in kids if "edit" in k["class"].lower() and k["visible"]]
        c.chk("grid, Select button and an Edit found", grid is not None and sel_btn is not None and bool(edits),
              {"grid": grid and grid["class"], "btn": sel_btn and sel_btn["text"], "edits": len(edits)})
        if not (grid and sel_btn and edits):
            raise CaseError("charmap controls not found")
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        time.sleep(1.0)
        info = t.info()
        c.extra["teleport"] = {k: r.get(k) for k in ("park", "input_profile", "view_only", "exe")}
        gr = grid["rect"]

        def sp(x, y):
            return t.src_of_screen(x, y)

        before_txt = [wm_gettext(e["hwnd"]) for e in edits]
        gx, gy = sp(gr[0] + (gr[2] - gr[0]) * 0.42, gr[1] + (gr[3] - gr[1]) * 0.36)
        t.click(info, int(gx), int(gy))
        time.sleep(0.8)
        bx, by = sp((sel_btn["rect"][0] + sel_btn["rect"][2]) // 2, (sel_btn["rect"][1] + sel_btn["rect"][3]) // 2)
        t.click(info, bx, by)
        time.sleep(1.0)
        after_txt = [wm_gettext(e["hwnd"]) for e in edits]
        ok = any(a and a != b for a, b in zip(after_txt, before_txt))
        c.chk("glyph picked: 'Characters to copy' Edit holds a character", ok, {"before": before_txt, "after": after_txt})
        rows.append(("click glyph, click Select -> Characters to copy", "OK" if ok else "FAIL", after_txt))
        li = run.lease_input(t.lease)
        c.extra["lease_input"] = li
        c.stats("after")
        record_matrix(run, c, "charmap", t, rows)
        c.extra["rows"] = rows
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
        if t:
            record_matrix(run, c, "charmap", t, rows + [("case error", "ERROR", c.error)])
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_vscode(run):
    c = Case(run, f"apps-vscode{run.suffix}", "VS Code (throwaway profile): click the editor, type, Ctrl+S, file content")
    t = None
    rows = []
    prof = run.tmp / "wb-m5-code"
    ext = run.tmp / "wb-m5-code-ext"
    try:
        if not VSCODE.exists():
            c.note("VS Code not installed: skipped")
            c.chk("vscode installed", False, str(VSCODE), gating=False)
            return c.finish()
        fname = f"wb-m5-code-{run.run_id[-6:]}.txt"
        f = run.tmp / fname
        f.write_text("".join(f"L{i:03d} filler text" + chr(10) for i in range(1, 401)), encoding="utf-8")
        p, h, pid = launch_app_window(run, "vscode", VSCODE, [f"--user-data-dir={prof}", f"--extensions-dir={ext}", "--disable-extensions",
                                                              "--disable-workspace-trust", "--skip-welcome", "--skip-release-notes",
                                                              "--new-window", "--disable-updates", str(f)], fname, wait=60, marker=prof.name)
        time.sleep(4.0)
        t = Target(run, "vscode", h, pid, fname, proc=p)
        run.targets.append(t)
        c.extra["window_class"] = win_class(h)
        c.extra["title0"] = win_text(h)
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        time.sleep(1.5)
        info = t.info()
        c.extra["teleport"] = {k: r.get(k) for k in ("park", "input_profile", "view_only", "exe")}
        cx, cy, cw, ch = info["client"]
        sx, sy = cx + cw // 2, cy + ch // 2
        t.click(info, sx, sy)
        time.sleep(0.8)
        t.type_text("Hello VSC 123")
        tt, ok = wait_title(h, lambda s: "\u25cf" in s, 4)
        c.chk("typing: title shows the dirty marker", ok, tt, gating=False)
        rows.append(("click editor + type 'Hello VSC 123' -> dirty marker", "OK" if ok else "FAIL", tt))
        # Ctrl+S
        evs = [{"key": "ControlLeft", "pressed": True, "mods": ["ctrl"], "delay_ms": 30},
               {"key": "KeyS", "pressed": True, "mods": ["ctrl"], "text": "s", "delay_ms": 30},
               {"key": "KeyS", "pressed": False, "mods": ["ctrl"], "delay_ms": 80},
               {"key": "ControlLeft", "pressed": False, "delay_ms": 30}]
        lx_input(t.lease, {"batch": evs})
        end_ = time.time() + 8
        while time.time() < end_ and "Hello VSC 123" not in f.read_text(encoding="utf-8", errors="replace"):
            time.sleep(0.4)
        c.extra["title_after_ctrl_s"] = win_text(h)
        content = f.read_text(encoding="utf-8", errors="replace")
        saved = "Hello VSC 123" in content
        c.chk("Ctrl+S saved the typed text to the file", saved, "text found in file" if saved else "not found", "text in file", gating=False)
        rows.append(("Ctrl+S -> file content", "OK" if saved else "FAIL", "text found in file" if saved else "not found"))
        # wheel scroll in the editor: the file is clean now, so VS Code reloads a longer file written from outside; the
        # line a marker typed at the middle of the editor lands on tells the scroll offset

        def mark_line(txt):
            t.click(info, sx, sy)
            time.sleep(0.4)
            t.key("Home")
            t.type_text(txt)
            time.sleep(0.6)
            c.extra.setdefault("mark_titles", []).append(win_text(h))
            lx_input(t.lease, {"batch": evs})
            end2 = time.time() + 8
            while time.time() < end2 and txt not in f.read_text(encoding="utf-8", errors="replace"):
                time.sleep(0.4)
            lines = f.read_text(encoding="utf-8", errors="replace").splitlines()
            return next((i for i, ln in enumerate(lines) if ln.startswith(txt)), None)

        a_line = mark_line("@A@")
        c.extra["file_head_after_first_mark"] = f.read_text(encoding="utf-8", errors="replace").splitlines()[:3]
        c.extra["file_lines"] = len(f.read_text(encoding="utf-8", errors="replace").splitlines())
        li0 = run.lease_input(t.lease) or {}
        t.wheel(info, sx, sy, -1, n=10, gap=80)
        time.sleep(1.5)
        b_line = mark_line("@B@")
        shift = None if a_line is None or b_line is None else b_line - a_line
        c.chk("VS Code: wheel scroll moves the editor (marker line shifts by >= 15 lines after 10 notches)", shift is not None and shift >= 15,
              {"before_line": a_line, "after_line": b_line, "shift": shift}, ">= 15", gating=bool(run.suffix))
        rows.append(("wheel 10 notches in the editor (marker line shift)", "OK" if shift is not None and shift >= 15 else "FAIL", f"{shift}"))
        li = run.lease_input(t.lease)
        run.wheelfix["vscode_marker_shift"] = shift
        c.chk("wheel hit-test burst counted", (li or {}).get("wheel_hit_test_bursts", 0) >= 1, (li or {}).get("wheel_hit_test_bursts"), ">= 1", gating=False)
        c.extra["lease_input"] = li
        c.stats("after")
        record_matrix(run, c, "vscode", t, rows)
        c.extra["rows"] = rows
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
        if t:
            record_matrix(run, c, "vscode", t, rows + [("case error", "ERROR", c.error)])
    finally:
        if t:
            t.close()
            t.proc.stop()
    shutil.rmtree(prof, ignore_errors=True)
    shutil.rmtree(ext, ignore_errors=True)
    return c.finish()


def case_wpf(run):
    c = Case(run, "apps-wpf", "WPF window (PowerShell STA): click the button, type into the TextBox")
    t = None
    rows = []
    try:
        uid = f"WB-M5-WPF-{run.run_id[-6:]}"
        p, h, pid = launch_app_window(run, "wpf", POWERSHELL, ["-STA", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", WPF_PS1,
                                                              "-Title", uid, "-X", "300", "-Y", "300"], uid, wait=30)
        t = Target(run, "wpf", h, pid, uid, proc=p)
        run.targets.append(t)
        c.extra["window_class"] = win_class(h)
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        time.sleep(1.0)
        info = t.info()
        c.extra["teleport"] = {k: r.get(k) for k in ("park", "input_profile", "view_only", "exe")}
        co = t.client_off
        bx, by = co[0] + 20 + 100, co[1] + 20 + 20
        t.click(info, bx, by)
        tt, ok = wait_title(h, lambda s: "WB-WPF-CLICK#1" in s, 4)
        c.chk("button click", ok, tt, "WB-WPF-CLICK#1", gating=False)
        rows.append(("click Button", "OK" if ok else "FAIL", tt))
        t.click(info, co[0] + 20 + 150, co[1] + 90 + 15)
        time.sleep(0.6)
        TEXT = "H\u00e9llo \u2713 \u6f22\u5b57"
        t.type_text(TEXT)
        tt, ok = wait_title(h, lambda s: ("WB-WPF-TYPED:" + TEXT) in s, 4)
        c.chk("TextBox text 'Héllo ✓ 漢字'", ok, tt, gating=False)
        rows.append(("click TextBox + type text (WM_CHAR)", "OK" if ok else "FAIL", tt))
        if not ok:
            t.key("KeyA")
            tt2, ok2 = wait_title(h, lambda s: "WB-WPF-TYPED:" in s, 3)
            rows.append(("raw key KeyA (diagnosis: WM_KEYDOWN route)", "OK" if ok2 else "FAIL", tt2))
            # closed loop: 4 more clicks at distinct points of the Button within 10 s -> escalation ladder
            for i, (dx_, dy_) in enumerate(((30, 10), (170, 30), (60, 28), (140, 12))):
                t.click(info, co[0] + 20 + dx_, co[1] + 20 + dy_)
                time.sleep(1.2)
            tt3, ok3 = wait_title(h, lambda s: "WB-WPF-CLICK" in s, 1.5)
            li2 = run.lease_input(t.lease) or {}
            c.extra["after_extra_clicks"] = {"title": tt3, "lease_input": li2}
            rows.append(("5 clicks on the Button at 5 points (closed loop)", "OK" if ok3 else "no effect",
                         f"escalations {li2.get('escalations')}, profile {li2.get('profile')}"))
        li = run.lease_input(t.lease)
        c.extra["lease_input"] = li
        c.stats("after")
        record_matrix(run, c, "wpf", t, rows)
        c.extra["rows"] = rows
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
        if t:
            record_matrix(run, c, "wpf", t, rows + [("case error", "ERROR", c.error)])
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def case_dpi_unaware(run):
    c = Case(run, "apps-dpi-unaware", "DPI-unaware fixture clicks (identity path on this 100 % monitor)")
    t = None
    rows = []
    try:
        t = launch_fixture(run, "dpiu", ["--static", "--dpi-unaware"])
        run.wait_peer()
        c.stats("before")
        r = t.teleport()
        info = t.info()
        c.extra["teleport"] = {k: r.get(k) for k in ("park", "input_profile", "view_only", "exe")}
        cx, cy, cw, ch = info["client"]
        rng = random.Random(31)
        pts = [(rng.randint(cx + 2, cx + cw - 3), rng.randint(cy + 2, cy + ch - 3)) for _ in range(20)]
        evs = []
        for sx, sy in pts:
            evs += t.click_events(info, sx, sy, delay=40, hold=25)
        start = reset_log(t)
        lx_input(t.lease, {"batch": evs})
        recs = wait_log(t.log_path, lambda rs: sum(1 for r_ in rs if r_.get("kind") == "button" and r_.get("pressed")) >= 20, timeout=8, start=start)
        downs = [r_ for r_ in recs if r_.get("kind") == "button" and r_.get("pressed")]
        errs = [max(abs(d["x"] - (sx - cx)), abs(d["y"] - (sy - cy))) for (sx, sy), d in zip(pts, downs)]
        c.chk("20 clicks within +-1 px (identity DPI path)", len(errs) == 20 and max(errs) <= 1, {"max": max(errs) if errs else None, "n": len(errs)}, "<= 1")
        rows.append(("20 clicks, +-1 px", "OK" if errs and len(errs) == 20 and max(errs) <= 1 else "FAIL", f"max {max(errs) if errs else None}"))
        c.note("This monitor is 100 %: only the identity DPI path is exercised; PhysicalToLogicalPointForPerMonitorDPI is covered by wb-win32 unit tests only.")
        c.stats("after")
        record_matrix(run, c, "dpi-unaware wb-testpattern", t, rows)
        c.extra["rows"] = rows
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            t.close()
            t.proc.stop()
    return c.finish()


def write_matrix(run):
    d = run.evidence / f"apps{run.suffix}"
    d.mkdir(parents=True, exist_ok=True)
    md = ["# M5 app matrix (measured; `02 §3` S2 table)", "", f"Run {run.run_id}, commit {run.commit}. Profile = what the agent chose "
          "(class column of `02 §3`), per-kind route from the lease's `status.input.profile`; outcome = what the app "
          "visibly did (window title / selection / file content).", "",
          "| app | window class | agent profile | mouse | wheel | key | text | modifier | action | outcome | detail | escalations |",
          "|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for r in run.matrix:
        p = r.get("profile") or {}
        det = json.dumps(r["detail"], ensure_ascii=False) if not isinstance(r["detail"], str) else r["detail"]
        md.append(f"| {r['app']} | {r.get('wnd_class')} | {r.get('class')} | {p.get('mouse')} | {p.get('wheel')} | {p.get('key')} | "
                  f"{p.get('text')} | {p.get('modifier')} | {r['action']} | **{r['outcome']}** | {det.replace('|', '/')[:160]} | {r.get('escalations')} |")
    (d / "notes.md").write_text("\n".join(md) + "\n", encoding="utf-8")
    (d / "matrix.json").write_text(json.dumps(run.matrix, indent=2, ensure_ascii=False, default=str), encoding="utf-8")


# --------------------------------------------------------------------------------------
# regressions
# --------------------------------------------------------------------------------------
def case_regressions(run, which):
    out = {}
    base = run.evidence / "regression"
    specs = {
        "m2": ["tools/m2_acceptance.py", "--no-build", "--evidence-dir", str(base / "m2")],
        "m3": ["tools/m3_acceptance.py", "--no-build", "--evidence-dir", str(base / "m3")],
        "m4-local": ["tools/m4_local_check.py", "--no-build", "--evidence-dir", str(base / "m4-local")],
    }
    for k in which:
        c = Case(run, f"regression-{k}", f"{k} regression into {base / k}")
        shutil.rmtree(base / k, ignore_errors=True)
        (base / k).mkdir(parents=True, exist_ok=True)
        t0 = time.time()
        r = subprocess.run([sys.executable, *specs[k]], cwd=ROOT, capture_output=True, text=True, encoding="utf-8",
                           errors="replace", timeout=3600, env=dict(os.environ, PYTHONIOENCODING="utf-8"))
        (c.dir / "stdout.txt").write_text(r.stdout[-20000:], encoding="utf-8")
        (c.dir / "stderr.txt").write_text(r.stderr[-5000:], encoding="utf-8")
        c.chk(f"{k} exit code 0", r.returncode == 0, r.returncode, 0)
        c.extra["seconds"] = round(time.time() - t0)
        c.extra["tail"] = r.stdout[-1500:]
        out[k] = c.finish()
    return out


# --------------------------------------------------------------------------------------
# peer-hotkey (M5 part D): the teleport hotkey pressed on the RECEIVING PC (linux-ai)
# --------------------------------------------------------------------------------------
def lx_report_hotkey(payload):
    """The exact call the persistent KWin script makes (`callDBus(.., "Report", "hotkey", JSON)`), made with busctl on
    linux-ai. This is not desktop input: nothing is injected, only the agent's D-Bus method is called."""
    js = json.dumps(payload, separators=(",", ":"))
    rc, out, err = rsh("busctl --user call io.windowbridge.Agent /io/windowbridge/Agent io.windowbridge.Agent Report ss "
                       f"hotkey '{js}'\n", timeout=20)
    return rc, (out + err).strip()


# what the KWin script reports: pressed arrow + action + the active window (a neutral stand-in, not a user window)
def kwin_hotkey(key, action):
    return {"key": key, "action": action,
            "active": {"pid": 1, "resourceClass": "harness.stand-in", "caption": "harness", "internalId": "{0}"}}


def pc_foreground():
    h = user32.GetForegroundWindow()
    if not h:
        return {"hwnd": 0, "exe": None, "ours": False}
    pid = win_pid(h)
    try:
        exe = psutil.Process(pid).name()
    except psutil.Error:
        exe = None
    return {"hwnd": int(h), "pid": pid, "exe": exe, "class": win_class(h), "ours": pid in LAUNCHED_PIDS}


def wait_status(fn, timeout, step=0.1):
    end = time.time() + timeout
    while time.time() < end:
        v = fn()
        if v:
            return v
        time.sleep(step)
    return None


def case_peer_hotkey(run):
    c = Case(run, "peer-hotkey", "the teleport hotkey pressed on linux-ai (simulated KWin Report over D-Bus) teleports PC-Tim's "
             "foreground fixture to linux-ai; Return restores it; a non-allowed foreground and --no-peer-teleport are refused")
    t = None
    try:
        run.allow_override = ["wb-testpattern.exe"]
        run.fresh_agent()
        st = run.status() or {}
        c.chk("PC-Tim agent runs with --teleport-allow wb-testpattern.exe only", st.get("teleport_allow") == ["wb-testpattern.exe"],
              st.get("teleport_allow"))
        c.chk("peer teleport enabled by default", st.get("peer_teleport_enabled") is True, st.get("peer_teleport_enabled"))
        base_req, base_ref = st.get("peer_teleport_requests", 0), st.get("peer_teleport_refused", 0)

        # ---- A: positive. The fixture activates itself (the agent runs with WB_NO_ACTIVATE=1; the fixture does not read it).
        # The Windows foreground lock may refuse the fixture's self-activation (e.g. a game is in front): retry a few times,
        # and when it never wins, record that the positive half was NOT exercised (never forced: no SetForegroundWindow/SendInput).
        fg_ok = False
        for attempt in range(1, 6):
            t = launch_fixture(run, "peerhk", ["--static", "--activate-after", "2"])
            act = t.proc.wait_event("activate", 10)
            fg = pc_foreground()
            fg_ok = bool(act.get("is_foreground")) and fg["hwnd"] == t.hwnd
            c.extra[f"foreground_before_pull_attempt{attempt}"] = {k: fg.get(k) for k in ("hwnd", "exe", "ours")}
            if fg_ok:
                break
            t.close()
            t.proc.stop()
            t = None
        c.chk("fixture is the PC-Tim foreground window (self-activated, <= 5 attempts)", fg_ok, c.extra)
        if not fg_ok:
            c.note("POSITIVE HALF NOT EXERCISED: the foreground lock refused the fixture's self-activation 5 times")
            c.extra["positive_skipped"] = True
        else:
            pre = snap_win(t.hwnd)
            c.stats("before")
            rc, out = lx_report_hotkey(kwin_hotkey("Left", "teleport"))
            c.chk("D-Bus Report(hotkey, teleport Left) accepted by the linux agent", rc == 0, out)
            ptp = wait_status(lambda: ((run.status() or {}).get("last_peer_teleport") or {}).get("result"), 10)
            st = run.status() or {}
            c.save("pc-status-after-pull.json", st)
            c.chk("PC-Tim: last_peer_teleport outcome teleported", bool(ptp) and ptp.get("outcome") == "teleported", ptp)
            c.chk("lease starts via peer-hotkey", bool(ptp) and ptp.get("via") == "peer-hotkey"
                  and any(l.get("via") == "peer-hotkey" for l in st.get("leases", [])), [l.get("via") for l in st.get("leases", [])])
            lease = (st.get("leases") or [{}])[0]
            c.chk("exactly one lease, for the fixture window, on linux-ai", len(st.get("leases", [])) == 1 and lease.get("hwnd") == t.hwnd
                  and lease.get("peer") == LINUX, {k: lease.get(k) for k in ("hwnd", "peer", "park")})
            c.chk("counters: 1 request, 0 refused", st.get("peer_teleport_requests") == base_req + 1 and st.get("peer_teleport_refused") == base_ref,
                  {k: st.get(k) for k in ("peer_teleport_requests", "peer_teleport_refused")})
            t.lease = lease.get("lease_id")
            stats = run.wait_lx_lease()
            c.chk("PiP presented and placed on linux-ai", bool(stats.get("lease_active")) and stats.get("first_present_us", 0) > 0, {k: stats.get(k) for k in ("lease_active", "first_present_us")})
            lxs = lx_status() or {}
            lh = lxs.get("last_hotkey") or {}
            c.save("linux-last-hotkey-teleport.json", lh)
            c.chk("linux: last_hotkey records the request", (lh.get("result") or {}).get("outcome") == "requested", lh.get("result"))
            c.chk("the window is parked at the origin", looks_parked(t.hwnd) or not on_screen(t.hwnd), snap_win(t.hwnd))

            # pull again while that peer already shows a lease. M5: refused on linux-ai (one PiP per peer). M7 (several
            # windows per peer): the request goes out; PC-Tim's foreground is still the parked fixture (WB_NO_ACTIVATE=1)
            # -> no-op "already teleported" (or, if the foreground moved meanwhile, refused by --teleport-allow).
            time.sleep(1.1)  # past the 1/s per-peer rate limit
            rc, out = lx_report_hotkey(kwin_hotkey("Left", "teleport"))
            wait_status(lambda: (run.status() or {}).get("peer_teleport_requests", 0) >= base_req + 2, 8, 0.1)
            lh2 = (lx_status() or {}).get("last_hotkey") or {}
            st2 = run.status() or {}
            res2 = (st2.get("last_peer_teleport") or {}).get("result") or {}
            c.save("linux-last-hotkey-pull-while-lease.json", lh2)
            c.chk("pull while the peer shows a lease: request sent from linux-ai (M7)",
                  (lh2.get("result") or {}).get("outcome") == "requested", lh2.get("result"))
            c.chk("PC-Tim: second request is a no-op on the already-teleported window (or refused); still exactly one lease",
                  st2.get("peer_teleport_requests") == base_req + 2 and res2.get("outcome") in ("noop", "refused")
                  and len(st2.get("leases", [])) == 1,
                  {"requests": st2.get("peer_teleport_requests"), "result": res2, "leases": len(st2.get("leases", []))})

            # Return via the linux return shortcut (same D-Bus simulation)
            rc, out = lx_report_hotkey(kwin_hotkey("Right", "return"))
            c.chk("D-Bus Report(hotkey, return Right) accepted", rc == 0, out)
            gone = wait_status(lambda: not (run.status() or {}).get("leases"), 10, 0.2)
            post = snap_win(t.hwnd)
            lh3 = (lx_status() or {}).get("last_hotkey") or {}
            c.save("linux-last-hotkey-return.json", lh3)
            c.chk("linux: return shortcut returned the lease", (lh3.get("result") or {}).get("outcome") == "returned", lh3.get("result"))
            c.chk("lease ended at the origin", bool(gone), gone)
            c.chk("fixture restored at its original rect (+-2 px), visible, not parked",
                  rect_close(post["rect"], pre["rect"]) and post["visible"] and not looks_parked(t.hwnd), {"pre": pre["rect"], "post": post["rect"]})
            c.stats("after")
            t.close()
            t.proc.stop()
            t = None
            run.wait_peer(15)

        # ---- B: negative. Nothing of ours is in front; whatever is foreground is not allow-listed -> refused, untouched.
        t = launch_fixture(run, "peerhk-bg", ["--static"])  # launched without activation: stays in the background
        fgb = pc_foreground()
        c.extra["foreground_negative"] = {k: fgb.get(k) for k in ("hwnd", "exe", "class", "ours")}
        if fgb["ours"]:
            c.note("a harness window is in front; the not-allowed-foreground check is skipped")
        else:
            rect_fg = win_rect(fgb["hwnd"]) if fgb["hwnd"] else None
            st0 = run.status() or {}
            rc, out = lx_report_hotkey(kwin_hotkey("Left", "teleport"))
            ok = wait_status(lambda: (run.status() or {}).get("peer_teleport_requests", 0) > st0.get("peer_teleport_requests", 0), 8, 0.1)
            st1 = run.status() or {}
            res = ((st1.get("last_peer_teleport") or {}).get("result")) or {}
            c.save("pc-status-negative.json", st1)
            c.chk("foreground is not allow-listed: request refused", bool(ok) and res.get("outcome") == "refused", res)
            c.chk("refusal names the allow-list, the shell, or no foreground",
                  any(w in str(res.get("reason")) for w in ("teleport-allow", "shell", "no foreground")), res.get("reason"))
            c.chk("refused counter +1", st1.get("peer_teleport_refused") == st0.get("peer_teleport_refused", 0) + 1,
                  {k: st1.get(k) for k in ("peer_teleport_requests", "peer_teleport_refused")})
            c.chk("nothing parked: no lease", st1.get("leases") == [], st1.get("leases"))
            alive = bool(fgb["hwnd"]) and bool(user32.IsWindow(fgb["hwnd"]))
            now_fg = win_rect(fgb["hwnd"]) if alive else None
            c.chk("the foreground window is untouched (not parked, same rect +-2 px)",
                  (not alive) or (not looks_parked(fgb["hwnd"]) and (rect_fg is None or rect_close(now_fg, rect_fg))), {"before": rect_fg, "after": now_fg})
            c.chk("the background fixture is untouched", not looks_parked(t.hwnd) and on_screen(t.hwnd), snap_win(t.hwnd))
            c.save("linux-last-hotkey-negative.json", (lx_status() or {}).get("last_hotkey"))
        t.close()
        t.proc.stop()
        t = None

        # ---- C: --no-peer-teleport refuses everything
        run.agent_extra = ["--no-peer-teleport"]
        run.fresh_agent()
        st0 = run.status() or {}
        c.chk("status shows peer teleport disabled", st0.get("peer_teleport_enabled") is False, st0.get("peer_teleport_enabled"))
        rc, out = lx_report_hotkey(kwin_hotkey("Left", "teleport"))
        ok = wait_status(lambda: (run.status() or {}).get("peer_teleport_requests", 0) >= 1, 8, 0.1)
        st1 = run.status() or {}
        res = ((st1.get("last_peer_teleport") or {}).get("result")) or {}
        c.save("pc-status-no-peer-teleport.json", st1)
        c.chk("--no-peer-teleport: request refused, counted", bool(ok) and res.get("outcome") == "refused" and "--no-peer-teleport" in str(res.get("reason"))
              and st1.get("peer_teleport_refused") == 1 and st1.get("leases") == [], {"res": res, "refused": st1.get("peer_teleport_refused")})
        j = ""
        try:
            j = run.lx.journal(run.lx.started_lx_us) or ""
        except Exception:
            pass
        c.save("linux-journal-tail.txt", "\n".join(ln for ln in j.splitlines() if "hotkey" in ln or "TeleportRequest" in ln)[-4000:])
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        run.allow_override = None
        run.agent_extra = []
        if t:
            try:
                t.close()
                t.proc.stop()
            except Exception:  # noqa: BLE001
                pass
    return c.finish()


# --------------------------------------------------------------------------------------
CASE_FUNCS = {
    "clicks": case_clicks, "pip-resize": case_pip_resize, "pip-resize-maximised": case_pip_resize_maximised,
    "pip-resize-viewonly": case_pip_resize_viewonly, "return-button": case_return_button, "pip-resize-chrome": case_pip_resize_chrome, "drag": case_drag, "wheel": case_wheel, "keys": case_keys,
    "wheel-burst-kill": case_burst_kill, "wheel-fix-summary": case_wheel_fix_summary, "no-false-escalation": case_no_false_escalation, "view-only": case_view_only,
    "chrome": lambda r: case_browser(r, "chrome", CHROME), "edge": lambda r: case_browser(r, "edge", EDGE),
    "chrome-wheel-diagnosis": case_wheel_diagnosis, "explorer": case_explorer, "charmap": case_charmap, "vscode": case_vscode, "wpf": case_wpf,
    "dpi-unaware": case_dpi_unaware, "peer-hotkey": case_peer_hotkey,
}
ORDER = ["clicks", "pip-resize", "pip-resize-maximised", "pip-resize-viewonly", "return-button", "peer-hotkey", "pip-resize-chrome", "drag", "wheel", "wheel-burst-kill", "keys", "no-false-escalation", "view-only", "dpi-unaware", "chrome", "chrome-wheel-diagnosis", "edge", "explorer",
         "charmap", "vscode", "wpf", "wheel-fix-summary"]
APPS = {"chrome", "chrome-wheel-diagnosis", "edge", "explorer", "charmap", "vscode", "wpf", "dpi-unaware"}


def main():
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser()
    ap.add_argument("--cases", default=",".join(ORDER) + ",regressions", help="comma list of " + ",".join(ORDER) + ",regressions[=m2|m3|m4-local]")
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--no-sync", action="store_true")
    ap.add_argument("--evidence-dir", default=None, help="evidence root (default docs/evidence/M5)")
    ap.add_argument("--suffix", default="", help="suffix for the app case / matrix directory names (e.g. -r2)")
    a = ap.parse_args()
    want = [x.strip() for x in a.cases.split(",") if x.strip()]
    reg = [x for x in want if x.startswith("regressions")]
    want = [x for x in want if not x.startswith("regressions")]
    bad = [x for x in want if x not in CASE_FUNCS]
    if bad:
        ap.error(f"unknown cases {bad}")
    reg_which = []
    for r_ in reg:
        reg_which += r_.split("=", 1)[1].split("+") if "=" in r_ else ["m2", "m3", "m4-local"]
    make_dpi_aware()
    run = Run(a)
    log(f"M5 acceptance run {run.run_id} (commit {run.commit}), cases {want} regressions {reg_which}, evidence {run.evidence}")
    leftovers = []
    started = now_iso()
    try:
        if not a.no_build:
            log("building PC-Tim release ...")
            env = dict(os.environ)
            env["PATH"] = str(Path(os.environ.get("USERPROFILE", str(Path.home()))) / ".cargo" / "bin") + os.pathsep + env.get("PATH", "")
            r = subprocess.run(BUILD_CMD, cwd=ROOT, capture_output=True, text=True, env=env)
            if r.returncode != 0:
                raise CaseError(f"local build failed: {r.stderr[-1500:]}")
        if want:
            if not a.no_sync:
                log("syncing to linux-ai ...")
                sync_tree()
                if not a.no_build:
                    build_remote()
            log(f"starting the linux agent (unit {UNIT}) ...")
            st = run.lx.start()
            log(f"  linux agent pid {run.lx.pid}")
            log("starting PC-Tim guardian + agent (--connect) ...")
            st = run.start_guardian()
            log(f"  PC agent pid {st.get('agent_pid')}, peers {st.get('peers')}")
            first = True
            for name in ORDER:
                if name in want:
                    if not first:
                        try:
                            run.fresh_agent()
                        except Exception as e:  # noqa: BLE001
                            log(f"  fresh agent failed: {e}")
                    first = False
                    try:
                        run.results[name] = CASE_FUNCS[name](run)
                    except Exception as e:  # noqa: BLE001
                        log(f"CASE {name} harness error {type(e).__name__}: {e}")
                        traceback.print_exc()
                        run.results[name] = False
                    # every case leaves nothing behind
                    try:
                        run.cli(["return", "--all"], timeout=15)
                    except Exception:
                        pass
                    try:
                        run.wait_peer(12)
                    except Exception as e:  # noqa: BLE001
                        log(f"  peer not free after {name}: {e}")
            if any(x in APPS for x in want):
                write_matrix(run)
    except Exception as e:  # noqa: BLE001
        log(f"RUN ERROR: {type(e).__name__}: {e}")
        traceback.print_exc()
        run.results["_run"] = False
    finally:
        if want:
            try:
                (run.logdir / "linux-agent.journal.txt").write_text(run.lx.journal(run.lx.started_lx_us), encoding="utf-8")
            except Exception:
                pass
            leftovers = run.teardown()
    if leftovers:
        log(f"LEFTOVERS: {leftovers}")
    if reg_which:
        try:
            run.results.update({f"regression-{k}": v for k, v in case_regressions(run, reg_which).items()})
        except Exception as e:  # noqa: BLE001
            log(f"regression error: {e}")
            run.results["regressions"] = False
    summary = {"milestone": "M5", "run": run.run_id, "commit": run.commit, "started": started, "finished": now_iso(),
               "cases": run.results, "leftovers": leftovers,
               "pass": bool(run.results) and all(run.results.values()) and not leftovers}
    (run.evidence / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    log(f"\nSUMMARY: {json.dumps(summary, indent=1)}")
    return 0 if summary["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
