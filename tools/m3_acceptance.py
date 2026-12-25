#!/usr/bin/env python3
"""M3 acceptance harness for WindowBridge (Windows only; stdlib + ctypes + psutil).

M3's promise (docs/plans/M3.md): a parked window can never be lost. Every exit path ends in a verified
restore to the CENTRE of the primary monitor's work area (or, on user return, the original placement).

Cases (each run for every park strategy AlphaGhost / EdgeSliver / Offscreen):
  1-kill-agent     taskkill /F the agent               -> restored <= 1 s, guardian restarts the agent
  2-kill-tree      taskkill /F /T the guardian tree    -> relaunch -> sweep restores BEFORE the port is bound
  3-stale-entry    stale journal entries (wrong pid / wrong start time) -> discarded, other window untouched
  4a-hang          --simulate-hang                     -> restored <= 3.5 s
  4b-panic         --simulate-panic                    -> restored <= 1 s
  5a-endsession    WM_QUERYENDSESSION + WM_ENDSESSION to the agent's hidden window
  5b-suspend       WM_POWERBROADCAST / PBT_APMSUSPEND to the agent's hidden window
  6-user-return    viewer UserReturn (normal) + `return --all` (maximised) -> original placement
  7-viewer-killed  kill the viewer -> connection loss (~1.5 s) -> centre restore

# ======================================================================================
# HARD SAFETY RULES (this runs on the user's working PC while they work)
#  * Only park / move / restyle / restore / message / kill windows and processes THIS harness launched:
#    before every window action the pid (and title / class) is checked against what we launched.
#    Never kill processes by name: only by pids we started, or pids taken from our own guardian's
#    children via psutil and checked to be `windowbridge.exe` children of our guardian pid.
#  * Never SetForegroundWindow / SetFocus / SetCursorPos / SendInput / keybd_event / clipboard.
#    Never touch a window that is not ours.
#  * Every windowbridge process gets env WB_STATE_DIR = %TEMP%\\wb-m3\\<run-id>\\<case>-<strategy> and
#    WB_NO_ACTIVATE=1 (the real %LOCALAPPDATA%\\WindowBridge is never used). Listen on 127.0.0.1 only.
#  * Everything started is cleaned up in `finally` (processes and journal files). At the very end every
#    top-level window titled `wb-m3-*` owned by a pid we launched is checked: if one is still parked it is
#    restored with `windowbridge recover --all` (that case's WB_STATE_DIR) and a failure is recorded.
# ======================================================================================

Usage: python tools/m3_acceptance.py [--cases 1,2,3,4a,4b,5a,5b,6,7] [--strategies AlphaGhost,EdgeSliver,Offscreen]
                                     [--no-build] [--port-base 49300]
Exit code 0 iff every requested case passes.
"""

import argparse
import atexit
import ctypes
import json
import os
import random
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from ctypes import wintypes
from datetime import datetime, timezone
from pathlib import Path

import psutil

# --------------------------------------------------------------------------------------
# Constants: adjust here if the windowbridge CLI / log wording changes.
# --------------------------------------------------------------------------------------
ROOT = Path(__file__).resolve().parent.parent
EVIDENCE = ROOT / "docs" / "evidence" / "M3"
BIN_WB = ROOT / "target" / "release" / "windowbridge.exe"
BIN_FIXTURE = ROOT / "target" / "release" / "wb-testpattern.exe"
BUILD_CMD = ["cargo", "build", "--release", "-p", "wb-app", "-p", "wb-testkit"]
WB_PROC_NAME = "windowbridge.exe"

STRATEGIES = ["AlphaGhost", "EdgeSliver", "Offscreen"]
FIXTURE_SIZE = "1280x720"
FIXTURE_POS = "40,1300"
FIXTURE2_POS = "700,200"
TITLE_PREFIX = "wb-m3-"
HIDDEN_CLASS = "WindowBridgeAgentHidden"

# timing limits (ms unless noted)
LIMIT_KILL_AGENT_MS = 1000
LIMIT_HANG_MS = 3500
LIMIT_PANIC_MS = 1000
LIMIT_SUSPEND_MS = 1000
LIMIT_VIEWER_KILLED_MS = 2500
RESTORE_OBSERVE_EXTRA_MS = 3000  # keep polling past the limit so a failing run still records the real latency
RESTART_NEW_AGENT_S = 5.0
RESTART_LOG_WAIT_S = 8.0
CASE2_TIMEOUT_S = 10.0
CASE2_MAX_TRIES = 3
VIEWER_EXIT_AFTER = 25  # safety net: PiPs must stay on screen only briefly
VIEWER_EXIT_AFTER_RETURN_A = 8
PARKED_TIMEOUT_S = 2.0
READY_TIMEOUT_S = 10.0
STATUS_TIMEOUT_S = 15.0
PEER_TIMEOUT_S = 10.0
LISTEN_TIMEOUT_S = 20.0
TELEPORT_TIMEOUT_S = 20.0
GUARDIAN_EXIT_S = 10.0
POLL_S = 0.01
TOL_PX = 2

CASE_LIMITS = {
    "1-kill-agent": LIMIT_KILL_AGENT_MS,
    "4a-hang": LIMIT_HANG_MS,
    "4b-panic": LIMIT_PANIC_MS,
    "5b-suspend": LIMIT_SUSPEND_MS,
    "7-viewer-killed": LIMIT_VIEWER_KILLED_MS,
}

# log substrings (tracing format; best-effort evidence, keep all of them here)
L_AG_SWEEP_DONE = "startup sweep done"
L_AG_LISTENING = "listening"
L_AG_DISCARDED = "discarded journal entry"
L_AG_RESTORED = "restored lease"
L_AG_HANG = "simulate-hang"
L_AG_PANIC = "simulate-panic"
L_AG_PEER_LOST = "peer lost"
L_G_SWEEP_DONE = "guardian sweep done"
L_G_STARTED = "agent started"
L_G_ABNORMAL = "agent exited abnormally"
L_G_HUNG = "agent hung"
L_G_RESTARTING = "restarting agent in"
L_G_CLEAN = "agent exited cleanly"
EV_SWEEP = "sweep"
EV_LISTENING = "listening"
EV_READY = "ready"

# win32 constants
SW_SHOWNOACTIVATE = 4
SW_SHOWMAXIMIZED = 3
GWL_EXSTYLE = -20
WS_EX_LAYERED = 0x80000
WS_EX_TRANSPARENT = 0x20
WS_EX_NOACTIVATE = 0x08000000
LWA_ALPHA = 0x2
SMTO_ABORTIFHUNG = 0x2
SMTO_BLOCK = 0x1
WM_QUERYENDSESSION = 0x11
WM_ENDSESSION = 0x16
WM_POWERBROADCAST = 0x218
PBT_APMSUSPEND = 4
ENDSESSION_LOGOFF = 0x80000000
MONITOR_DEFAULTTOPRIMARY = 1
CREATE_NO_WINDOW = subprocess.CREATE_NO_WINDOW

PERF0 = time.perf_counter()
WALL0 = time.time()

# --------------------------------------------------------------------------------------
# Win32 (ctypes, 64-bit safe argtypes)
# --------------------------------------------------------------------------------------
user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
HWND = ctypes.c_void_p
WNDENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, HWND, wintypes.LPARAM)


class MONITORINFO(ctypes.Structure):
    _fields_ = [("cbSize", wintypes.DWORD), ("rcMonitor", wintypes.RECT),
                ("rcWork", wintypes.RECT), ("dwFlags", wintypes.DWORD)]


user32.GetForegroundWindow.argtypes = []
user32.GetForegroundWindow.restype = ctypes.c_void_p
user32.GetWindowRect.argtypes = [HWND, ctypes.POINTER(wintypes.RECT)]
user32.GetWindowRect.restype = wintypes.BOOL
user32.IsWindowVisible.argtypes = [HWND]
user32.IsWindowVisible.restype = wintypes.BOOL
user32.IsWindow.argtypes = [HWND]
user32.IsWindow.restype = wintypes.BOOL
user32.IsZoomed.argtypes = [HWND]
user32.IsZoomed.restype = wintypes.BOOL
user32.GetWindowLongPtrW.argtypes = [HWND, ctypes.c_int]
user32.GetWindowLongPtrW.restype = ctypes.c_ssize_t
user32.SetWindowLongPtrW.argtypes = [HWND, ctypes.c_int, ctypes.c_ssize_t]
user32.SetWindowLongPtrW.restype = ctypes.c_ssize_t
user32.GetLayeredWindowAttributes.argtypes = [HWND, ctypes.POINTER(wintypes.DWORD),
                                              ctypes.POINTER(ctypes.c_ubyte), ctypes.POINTER(wintypes.DWORD)]
user32.GetLayeredWindowAttributes.restype = wintypes.BOOL
user32.ShowWindow.argtypes = [HWND, ctypes.c_int]
user32.ShowWindow.restype = wintypes.BOOL
user32.GetWindowThreadProcessId.argtypes = [HWND, ctypes.POINTER(wintypes.DWORD)]
user32.GetWindowThreadProcessId.restype = wintypes.DWORD
user32.GetClassNameW.argtypes = [HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetClassNameW.restype = ctypes.c_int
user32.GetWindowTextW.argtypes = [HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetWindowTextW.restype = ctypes.c_int
user32.EnumWindows.argtypes = [WNDENUMPROC, wintypes.LPARAM]
user32.EnumWindows.restype = wintypes.BOOL
user32.SendMessageTimeoutW.argtypes = [HWND, wintypes.UINT, ctypes.c_size_t, ctypes.c_ssize_t,
                                       wintypes.UINT, wintypes.UINT, ctypes.POINTER(ctypes.c_size_t)]
user32.SendMessageTimeoutW.restype = ctypes.c_ssize_t
user32.MonitorFromPoint.argtypes = [wintypes.POINT, wintypes.DWORD]
user32.MonitorFromPoint.restype = ctypes.c_void_p
user32.GetMonitorInfoW.argtypes = [ctypes.c_void_p, ctypes.POINTER(MONITORINFO)]
user32.GetMonitorInfoW.restype = wintypes.BOOL
user32.GetSystemMetrics.argtypes = [ctypes.c_int]
user32.GetSystemMetrics.restype = ctypes.c_int
kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
kernel32.OpenProcess.restype = ctypes.c_void_p
kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
kernel32.CloseHandle.restype = wintypes.BOOL
kernel32.GetProcessTimes.argtypes = [ctypes.c_void_p] + [ctypes.POINTER(wintypes.FILETIME)] * 4
kernel32.GetProcessTimes.restype = wintypes.BOOL


def make_dpi_aware():
    try:
        user32.SetProcessDpiAwarenessContext.argtypes = [ctypes.c_void_p]
        user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))  # PER_MONITOR_AWARE_V2
    except Exception:
        pass


def win_rect(h):
    r = wintypes.RECT()
    if not user32.GetWindowRect(h, ctypes.byref(r)):
        return None
    return (r.left, r.top, r.right, r.bottom)


def win_exstyle(h):
    return int(user32.GetWindowLongPtrW(h, GWL_EXSTYLE)) & 0xFFFFFFFF


def win_alpha(h):
    """Layered alpha (0-255) or None when not a layered window / alpha attribute not set."""
    key = wintypes.DWORD(0)
    a = ctypes.c_ubyte(0)
    f = wintypes.DWORD(0)
    if not user32.GetLayeredWindowAttributes(h, ctypes.byref(key), ctypes.byref(a), ctypes.byref(f)):
        return None
    return a.value if (f.value & LWA_ALPHA) else 255


def win_pid(h):
    p = wintypes.DWORD(0)
    user32.GetWindowThreadProcessId(h, ctypes.byref(p))
    return int(p.value)


def win_class(h):
    buf = ctypes.create_unicode_buffer(256)
    user32.GetClassNameW(h, buf, 256)
    return buf.value


def win_title(h):
    buf = ctypes.create_unicode_buffer(512)
    user32.GetWindowTextW(h, buf, 512)
    return buf.value


def enum_windows():
    out = []

    def cb(h, _lp):
        out.append(int(h) if h else 0)
        return True

    user32.EnumWindows(WNDENUMPROC(cb), 0)
    return [h for h in out if h]


def primary_work_area():
    mi = MONITORINFO()
    mi.cbSize = ctypes.sizeof(MONITORINFO)
    mon = user32.MonitorFromPoint(wintypes.POINT(0, 0), MONITOR_DEFAULTTOPRIMARY)
    if not mon or not user32.GetMonitorInfoW(mon, ctypes.byref(mi)):
        raise RuntimeError("GetMonitorInfoW failed")
    r = mi.rcWork
    return (r.left, r.top, r.right, r.bottom)


def virtual_screen():
    x, y = user32.GetSystemMetrics(76), user32.GetSystemMetrics(77)
    w, h = user32.GetSystemMetrics(78), user32.GetSystemMetrics(79)
    return (x, y, x + w, y + h)


def proc_start_filetime(pid):
    h = kernel32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
    if not h:
        raise RuntimeError(f"OpenProcess({pid}) failed")
    try:
        c, e, k, u = (wintypes.FILETIME() for _ in range(4))
        if not kernel32.GetProcessTimes(h, ctypes.byref(c), ctypes.byref(e), ctypes.byref(k), ctypes.byref(u)):
            raise RuntimeError("GetProcessTimes failed")
        return (c.dwHighDateTime << 32) | c.dwLowDateTime
    finally:
        kernel32.CloseHandle(h)


def centre_rect(wa, w, h):
    wa_w, wa_h = wa[2] - wa[0], wa[3] - wa[1]
    w2 = min(w, int(0.9 * wa_w))
    h2 = min(h, int(0.9 * wa_h))
    x = wa[0] + (wa_w - w2) // 2
    y = wa[1] + (wa_h - h2) // 2
    return (x, y, x + w2, y + h2)


def rects_close(a, b, tol=TOL_PX):
    return a is not None and b is not None and all(abs(x - y) <= tol for x, y in zip(a, b))


def overlap_area(r, vs):
    w = min(r[2], vs[2]) - max(r[0], vs[0])
    h = min(r[3], vs[3]) - max(r[1], vs[1])
    return max(0, w) * max(0, h)


def snap(h):
    r = win_rect(h)
    ex = win_exstyle(h)
    return {"rect": r, "ex": ex, "layered": bool(ex & WS_EX_LAYERED), "visible": bool(user32.IsWindowVisible(h)),
            "zoomed": bool(user32.IsZoomed(h)), "alpha": win_alpha(h),
            "w": None if r is None else r[2] - r[0], "h": None if r is None else r[3] - r[1]}


def is_restored(h, pre):
    """RESTORED = visible AND centred (+-2 px) AND ex-style == pre-park ex-style AND (pre not layered -> LAYERED clear)."""
    if not user32.IsWindow(h) or pre.get("rect") is None:
        return False
    r = win_rect(h)
    if r is None or not user32.IsWindowVisible(h):
        return False
    ex = win_exstyle(h)
    if ex != pre["ex"]:
        return False
    if not pre["layered"] and (ex & WS_EX_LAYERED):
        return False
    return rects_close(r, centre_rect(primary_work_area(), pre["w"], pre["h"]))


def is_original(h, pre):
    """Original placement: visible, rect == pre rect +-2 px, ex-style equal, same zoomed state."""
    if not user32.IsWindow(h):
        return False
    r = win_rect(h)
    return (r is not None and bool(user32.IsWindowVisible(h)) and rects_close(r, pre["rect"])
            and win_exstyle(h) == pre["ex"] and bool(user32.IsZoomed(h)) == pre["zoomed"])


def parked_state(h, strategy):
    """The PARKED check from the spec (per strategy)."""
    if not user32.IsWindow(h):
        return False
    r = win_rect(h)
    if r is None:
        return False
    vs = virtual_screen()
    area = max(1, (r[2] - r[0]) * (r[3] - r[1]))
    ov = overlap_area(r, vs)
    if strategy == "AlphaGhost":
        ex = win_exstyle(h)
        return bool(ex & WS_EX_LAYERED) and bool(ex & WS_EX_TRANSPARENT) and win_alpha(h) == 1
    if strategy == "EdgeSliver":
        return ov / area < 0.05 and abs(r[0] - vs[2]) <= 40
    if strategy == "Offscreen":
        return ov == 0
    return False


def looks_parked(h):
    """Generic 'is this window parked' test used by the final leftover check."""
    r = win_rect(h)
    if r is None:
        return False
    ex = win_exstyle(h)
    a = win_alpha(h)
    if (ex & WS_EX_LAYERED) and (ex & WS_EX_TRANSPARENT) and a is not None and a < 255:
        return True
    area = max(1, (r[2] - r[0]) * (r[3] - r[1]))
    return overlap_area(r, virtual_screen()) / area < 0.5


def send_msg_timeout(h, msg, wparam, lparam, timeout_ms):
    res = ctypes.c_size_t(0)
    ret = user32.SendMessageTimeoutW(h, msg, wparam, lparam, SMTO_ABORTIFHUNG | SMTO_BLOCK, timeout_ms,
                                     ctypes.byref(res))
    return int(ret), int(res.value), (ctypes.get_last_error() if ret == 0 else 0)


# --------------------------------------------------------------------------------------
# Generic helpers
# --------------------------------------------------------------------------------------
def now_iso():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def perf_iso(t):
    if t is None:
        return None
    w = WALL0 + (t - PERF0)
    return datetime.fromtimestamp(w, timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def git_commit():
    try:
        r = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True, timeout=10,
                           creationflags=CREATE_NO_WINDOW)
        s = r.stdout.strip()
        return s if r.returncode == 0 and s else None
    except Exception:
        return None


class CaseError(Exception):
    pass


FG_SAMPLE_S = 0.02
FG_CLOCK_SLACK_S = 0.03  # harness wall clock vs tracing timestamps (same system clock)
FG_ATTRIB_AFTER_S = 0.30  # an activation caused by a window operation shows up within this


def wb_window_ops(ev_dir):
    """Wall-clock windows (start, end, line) in which WindowBridge operated on a window (park, restore,
    re-park), from the agent/guardian logs; plus restore lines that did NOT report activated=false."""
    ops, activated = [], []
    for p in sorted(Path(ev_dir).glob("*.log")):
        if not (p.name.startswith("agent") or p.name.startswith("guardian")):
            continue
        for ln in log_lines(p):
            ts = line_ts(ln)
            if ts is None:
                continue
            m = None
            if L_AG_RESTORED in ln:
                m = re.search(r"\bms=([\d.]+)", ln)
                if "activated=false" not in ln:
                    activated.append(ln[:200])
            elif "lease started (window parked)" in ln:
                m = re.search(r"\bpark_ms=([\d.]+)", ln)
            if m:
                ops.append((ts - float(m.group(1)) / 1000.0, ts, ln[:160]))
            elif "re-parking" in ln or "undoing" in ln:
                ops.append((ts, ts + 2.0, ln[:160]))
            elif "restore not verified" in ln or "restore failed" in ln or "did not finish" in ln:
                ops.append((ts - 2.5, ts, ln[:160]))
    return ops, activated


def wait_for(pred, t0, timeout_s, poll=POLL_S):
    """Poll `pred` every ~10 ms; return ms since t0 at first True, or None on timeout."""
    while True:
        try:
            ok = pred()
        except Exception:
            ok = False
        now = time.perf_counter()
        if ok:
            return (now - t0) * 1000.0
        if now - t0 > timeout_s:
            return None
        time.sleep(poll)


def last_json(text):
    for ln in reversed([x for x in (text or "").splitlines() if x.strip()]):
        try:
            d = json.loads(ln)
        except ValueError:
            continue
        if isinstance(d, dict):
            return d
    return None


ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
TS_RE = re.compile(r"(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d):(\d\d)(\.\d+)?Z")


def line_ts(line):
    """UTC epoch seconds of the first ISO timestamp in a tracing line, or None."""
    m = TS_RE.search(line)
    if not m:
        return None
    y, mo, d, hh, mi, ss = (int(m.group(i)) for i in range(1, 7))
    frac = float(m.group(7)) if m.group(7) else 0.0
    return datetime(y, mo, d, hh, mi, ss, tzinfo=timezone.utc).timestamp() + frac


def log_lines(path):
    try:
        txt = Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    return [ANSI_RE.sub("", ln) for ln in txt.splitlines()]


def log_find(path, needle, after_idx=-1, need_ts=False):
    """First (idx, line, ts) with `needle` and idx > after_idx (optionally only lines with a timestamp)."""
    for i, ln in enumerate(log_lines(path)):
        if i > after_idx and needle in ln:
            ts = line_ts(ln)
            if need_ts and ts is None:
                continue
            return i, ln, ts
    return None


def log_count(path, needle):
    return sum(1 for ln in log_lines(path) if needle in ln)


def log_wait(path, needle, timeout_s, after_idx=-1, need_ts=False):
    end = time.time() + timeout_s
    while True:
        r = log_find(path, needle, after_idx, need_ts)
        if r or time.time() >= end:
            return r
        time.sleep(0.05)


def tail(path, n=25):
    ls = log_lines(path)
    return "\n".join(ls[-n:]) if ls else f"<empty or unreadable: {path}>"


def ps_children_wb(parent_pid):
    try:
        return [c for c in psutil.Process(parent_pid).children() if c.name().lower() == WB_PROC_NAME]
    except psutil.Error:
        return []


def ps_udp_bound(ps, port):
    try:
        fn = getattr(ps, "net_connections", None) or ps.connections
        return any(c.laddr and c.laddr.port == port for c in fn(kind="udp"))
    except psutil.Error:
        return False


# --------------------------------------------------------------------------------------
# Process management (every process we start is registered; pids are the only kill handles)
# --------------------------------------------------------------------------------------
LAUNCHED_PIDS = set()  # every pid this harness started or verified as its own guardian's agent child
FIXTURE_REGISTRY = {}  # fixture pid -> (state_dir, label)
ALL_CTX = []
GLOBAL_FAILURES = []


class Proc:
    """A child process launched without activation; stdout lines parsed on a thread; stderr -> log file."""

    def __init__(self, ctx, label, exe, args, log_name):
        self.ctx = ctx
        self.label = label
        self.args = [str(a) for a in args]
        self.log_path = ctx.ev_dir / log_name
        self.stdout_path = ctx.ev_dir / (Path(log_name).stem + ".stdout.jsonl")
        self.logf = open(self.log_path, "wb")
        si = subprocess.STARTUPINFO()
        si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        si.wShowWindow = SW_SHOWNOACTIVATE
        self.popen = subprocess.Popen(
            [str(exe), *self.args], stdout=subprocess.PIPE, stderr=self.logf, stdin=subprocess.DEVNULL,
            startupinfo=si, creationflags=CREATE_NO_WINDOW, cwd=str(ROOT), env=ctx.env)
        self.launched = time.time()
        self.events = []
        self.stdout_lines = []
        self.thread = threading.Thread(target=self._read, daemon=True)
        self.thread.start()
        LAUNCHED_PIDS.add(self.pid)
        ctx.procs.append(self)
        ctx.pids[label] = self.pid
        ctx.track(self.pid)

    @property
    def pid(self):
        return self.popen.pid

    def _read(self):
        try:
            for raw in iter(self.popen.stdout.readline, b""):
                line = raw.decode("utf-8", "replace").strip()
                if not line:
                    continue
                self.stdout_lines.append(line)
                try:
                    ev = json.loads(line)
                except ValueError:
                    continue
                if isinstance(ev, dict):
                    self.events.append(ev)
        except Exception:
            pass

    def wait_event(self, name, timeout):
        deadline = time.time() + timeout
        while True:
            for ev in list(self.events):
                if ev.get("event") == name:
                    return ev
            if self.popen.poll() is not None:
                time.sleep(0.2)
                for ev in list(self.events):
                    if ev.get("event") == name:
                        return ev
                raise CaseError(f"{self.label} exited (rc={self.popen.returncode}) before '{name}' event")
            if time.time() >= deadline:
                raise CaseError(f"timeout ({timeout:.0f}s) waiting for '{name}' event from {self.label}")
            time.sleep(0.05)

    def stop(self):
        p = self.popen
        try:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(3)
                except subprocess.TimeoutExpired:
                    p.kill()
                    try:
                        p.wait(3)
                    except subprocess.TimeoutExpired:
                        pass
        except Exception:
            pass
        self.thread.join(1)
        try:
            self.stdout_path.write_text("\n".join(self.stdout_lines) + "\n", encoding="utf-8")
        except Exception:
            pass
        try:
            self.logf.close()
        except Exception:
            pass
        return p.poll() is not None


def kill_everything():
    for c in list(ALL_CTX):
        try:
            c.kill_all()
        except Exception:
            pass


atexit.register(kill_everything)


# --------------------------------------------------------------------------------------
# Foreground monitor (read-only): fails the case if the foreground window is ever ours
# --------------------------------------------------------------------------------------
class FgMonitor(threading.Thread):
    """Samples GetForegroundWindow every 20 ms; records any sample whose owner pid is one we launched."""

    def __init__(self):
        super().__init__(daemon=True)
        self.stop_evt = threading.Event()
        self.violations = []
        self.samples = 0
        self.initial = None

    def run(self):
        while not self.stop_evt.is_set():
            h = user32.GetForegroundWindow()
            hwnd = int(h) if h else 0
            if hwnd:
                pid = win_pid(hwnd)
                if self.initial is None:
                    self.initial = {"hwnd": hwnd, "pid": pid}
                self.samples += 1
                ours = pid in LAUNCHED_PIDS
                if not ours and pid:
                    try:  # a restarted agent we did not enumerate yet: child of one of our processes?
                        pp = psutil.Process(pid)
                        if pp.ppid() in LAUNCHED_PIDS and pp.name().lower() == WB_PROC_NAME:
                            LAUNCHED_PIDS.add(pid)
                            ours = True
                    except psutil.Error:
                        pass
                if ours and (not self.violations or self.violations[-1]["hwnd"] != hwnd):
                    tp = time.perf_counter()
                    self.violations.append({"t": perf_iso(tp), "t_wall": WALL0 + (tp - PERF0), "hwnd": hwnd,
                                            "pid": pid, "class": win_class(hwnd), "title": win_title(hwnd)})
            self.stop_evt.wait(FG_SAMPLE_S)

    def finish(self):
        self.stop_evt.set()
        if self.is_alive():
            self.join(2)


# --------------------------------------------------------------------------------------
# Per case x strategy context
# --------------------------------------------------------------------------------------
class Fixture:
    def __init__(self, proc, hwnd, pid, title):
        self.proc, self.hwnd, self.pid, self.title = proc, hwnd, pid, title
        self.pre = None


class Ctx:
    def __init__(self, case, strategy, port, run_id):
        self.case = case
        self.strategy = strategy
        self.port = port
        self.addr = f"127.0.0.1:{port}"
        self.title = f"{TITLE_PREFIX}{case}-{strategy}"
        self.ev_dir = EVIDENCE / f"{case}-{strategy}"
        self.state_dir = Path(tempfile.gettempdir()) / "wb-m3" / run_id / f"{case}-{strategy}"
        self.jdir = self.state_dir / "leases"
        self.env = dict(os.environ, WB_STATE_DIR=str(self.state_dir), WB_NO_ACTIVATE="1")
        self.limit_ms = CASE_LIMITS.get(case)
        self.checks = {}
        self.notes = []
        self.procs = []
        self.fixtures = []
        self.guardians = []
        self.owned = []  # psutil.Process handles (identity-safe kill list)
        self.pids = {}
        self.extra = {}
        self.cli_log = []
        self.restore_ms = None
        self.t0 = None
        self.t_restored = None
        self.teleport = None
        self.error = None
        self.fg = None
        self.leftover_failed = False
        self.started = now_iso()
        ALL_CTX.append(self)

    # ---- bookkeeping -------------------------------------------------------------
    def chk(self, name, ok, value=None, limit=None, gating=True):
        n = name
        i = 2
        while n in self.checks:
            n = f"{name} #{i}"
            i += 1
        self.checks[n] = {"pass": bool(ok), "value": value, "limit": limit, "gating": gating}
        print(f"    [{'PASS' if ok else ('FAIL' if gating else 'INFO-FAIL')}] {n}: value={value!r} limit={limit!r}")
        return bool(ok)

    def note(self, s):
        self.notes.append(s)

    def track(self, pid):
        try:
            self.owned.append(psutil.Process(pid))
        except psutil.Error:
            pass

    @property
    def passed(self):
        g = [c for c in self.checks.values() if c["gating"]]
        return bool(g) and all(c["pass"] for c in g)

    def prepare(self):
        ev = EVIDENCE.resolve()
        d = self.ev_dir.resolve()
        if ev not in d.parents:
            raise RuntimeError(f"refusing to wipe {d}")
        shutil.rmtree(d, ignore_errors=True)
        d.mkdir(parents=True, exist_ok=True)
        shutil.rmtree(self.state_dir, ignore_errors=True)
        self.jdir.mkdir(parents=True, exist_ok=True)
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            s.bind(("127.0.0.1", self.port))
        except OSError as e:
            raise CaseError(f"UDP port {self.port} not free: {e}")
        finally:
            s.close()
        self.fg = FgMonitor()
        self.fg.start()

    # ---- identity-safe helpers -----------------------------------------------------
    def agent_is_ours(self, pid):
        if not pid:
            return False
        for p in self.procs:
            if p.pid == pid:
                return True
        for g in self.guardians:
            if g.popen.poll() is None:
                for c in ps_children_wb(g.pid):
                    if c.pid == pid:
                        return True
        return False

    def discover_agents(self):
        for g in self.guardians:
            if g.popen.poll() is None:
                for c in ps_children_wb(g.pid):
                    if c.pid not in LAUNCHED_PIDS:
                        LAUNCHED_PIDS.add(c.pid)
                        self.owned.append(c)

    def assert_our_pid(self, pid):
        if pid not in LAUNCHED_PIDS and not self.agent_is_ours(pid):
            raise CaseError(f"refusing to act on pid {pid}: not launched by this harness")

    def assert_our_fixture(self, hwnd):
        for fx in self.fixtures:
            if fx.hwnd == hwnd:
                if (user32.IsWindow(hwnd) and win_pid(hwnd) == fx.pid and fx.pid in LAUNCHED_PIDS
                        and win_title(hwnd).startswith(TITLE_PREFIX)):
                    return fx
                raise CaseError(f"refusing to act on hwnd {hwnd}: pid/title no longer matches our fixture")
        raise CaseError(f"refusing to act on hwnd {hwnd}: not one of our fixtures")

    # ---- CLI -----------------------------------------------------------------------
    def cli(self, args, timeout=20):
        cmd = [str(BIN_WB), *[str(a) for a in args]]
        t = time.perf_counter()
        try:
            r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, env=self.env, cwd=str(ROOT),
                               creationflags=CREATE_NO_WINDOW)
            res = {"rc": r.returncode, "json": last_json(r.stdout), "out": r.stdout.strip(), "err": r.stderr.strip()}
        except subprocess.TimeoutExpired:
            res = {"rc": None, "json": None, "out": "", "err": f"timeout after {timeout}s"}
        self.cli_log.append({"args": [str(a) for a in args], "ms": round((time.perf_counter() - t) * 1000, 1),
                             "rc": res["rc"], "out": res["out"][-600:], "err": res["err"][-300:]})
        return res

    def popen_cli(self, args):
        return subprocess.Popen([str(BIN_WB), *[str(a) for a in args]], stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, stdin=subprocess.DEVNULL, env=self.env, cwd=str(ROOT),
                                creationflags=CREATE_NO_WINDOW, text=True)

    def status(self):
        r = self.cli(["status"], timeout=5)
        j = r["json"]
        return j if (r["rc"] == 0 and j and j.get("ok")) else None

    def require_our_agent(self):
        st = self.status()
        if not st:
            raise CaseError("no agent answers `status`")
        if not self.agent_is_ours(st.get("agent_pid")):
            raise CaseError(f"status answered by agent pid {st.get('agent_pid')} which is not ours; refusing")
        return st

    def journal_files(self):
        try:
            return sorted(p for p in self.jdir.glob("*.json"))
        except OSError:
            return []

    def wait_journal_empty(self, timeout_s=2.0):
        end = time.time() + timeout_s
        while True:
            if not self.journal_files():
                return True
            if time.time() >= end:
                return False
            time.sleep(0.02)

    # ---- restore observation -------------------------------------------------------
    def observe_restore(self, fx, t0, limit_ms, name="RESTORED (visible, centred +-2px, ex-style)"):
        ms = wait_for(lambda: is_restored(fx.hwnd, fx.pre), t0, (limit_ms + RESTORE_OBSERVE_EXTRA_MS) / 1000.0)
        self.t0 = t0
        self.limit_ms = limit_ms
        if ms is not None:
            self.restore_ms = round(max(ms, 0.0), 1)
            self.t_restored = t0 + ms / 1000.0
        else:
            self.note(f"never RESTORED; last snapshot {snap(fx.hwnd)} expected centre "
                      f"{centre_rect(primary_work_area(), fx.pre['w'], fx.pre['h'])}")
        self.chk(f"{name} within {limit_ms} ms", ms is not None and ms <= limit_ms,
                 None if ms is None else round(ms, 1), limit_ms)
        return ms

    # ---- teardown ------------------------------------------------------------------
    def teardown(self):
        if self.fg is not None:
            self.fg.finish()
            ops, activated = wb_window_ops(self.ev_dir)
            caused, external = [], []
            for v in self.fg.violations:
                t = v.get("t_wall")
                hit = [o for o in ops if t is not None and o[0] - FG_CLOCK_SLACK_S <= t <= o[1] + FG_ATTRIB_AFTER_S]
                (caused if hit else external).append(dict(v, near_ops=[o[2] for o in hit][:3]))
            self.chk("foreground never moved to our windows during/just after a WindowBridge window operation",
                     not caused, caused[:5] or None,
                     f"op window [start-{FG_CLOCK_SLACK_S}s, end+{FG_ATTRIB_AFTER_S}s]")
            self.chk("every WindowBridge restore reported activated=false", not activated, activated[:3] or None)
            self.chk("external (user/OS) activations of our windows, no WindowBridge op nearby (informational)",
                     not external, external[:5] or None, gating=False)
            if external:
                self.note(f"{len(external)} foreground change(s) to our windows with no WindowBridge window "
                          f"operation nearby (user click/Alt-Tab/next-in-z-order activation): {external[:3]}")
        try:
            self.discover_agents()
        except Exception:
            pass
        # graceful: shutdown (only when the answering agent is verifiably ours)
        try:
            st = self.status()
            if st and self.agent_is_ours(st.get("agent_pid")):
                r = self.cli(["shutdown"], timeout=15)
                self.extra["teardown_shutdown"] = {"rc": r["rc"], "json": r["json"]}
        except Exception as e:  # noqa: BLE001
            self.note(f"teardown shutdown failed: {e}")
        for g in self.guardians:
            try:
                if g.popen.poll() is None:
                    g.popen.wait(GUARDIAN_EXIT_S)
            except subprocess.TimeoutExpired:
                self.note(f"{g.label} did not exit within {GUARDIAN_EXIT_S}s of shutdown")
            self.extra[f"{g.label}_exit_code"] = g.popen.poll()
        for p in self.procs:
            if p.label == "agent":
                try:
                    p.popen.wait(5)
                except subprocess.TimeoutExpired:
                    pass
        self.final_window_check()
        self.kill_all()
        if self.leftover_failed:
            print(f"    !! state dir kept for manual recovery: {self.state_dir}")
        else:
            shutil.rmtree(self.state_dir, ignore_errors=True)

    def final_window_check(self):
        pids = {fx.pid for fx in self.fixtures}
        left = [h for h in enum_windows() if win_pid(h) in pids and win_title(h).startswith(TITLE_PREFIX)]
        parked = [h for h in left if looks_parked(h)]
        self.extra["final_windows"] = [{"hwnd": h, "title": win_title(h), "parked": h in parked} for h in left]
        if parked:
            self.leftover_failed = True
            r = self.cli(["recover", "--all"], timeout=30)
            self.note(f"leftover parked window(s) {parked}; ran `recover --all`: rc={r['rc']} {r['out'][-300:]}")
            time.sleep(0.5)
            still = [h for h in parked if looks_parked(h)]
            if still:
                self.note(f"STILL parked after recover --all: {still}")
        self.chk("no wb-m3-* window of ours left parked at the end", not parked,
                 [win_title(h) for h in parked] or None)

    def kill_all(self):
        for g in self.guardians:  # agent children first (never by name: only our guardian's windowbridge.exe children)
            try:
                if g.popen.poll() is None:
                    for c in ps_children_wb(g.pid):
                        LAUNCHED_PIDS.add(c.pid)
                        self.owned.append(c)
            except Exception:
                pass
        for ps in list(self.owned):
            try:
                if ps.is_running() and ps.pid != os.getpid() and ps.pid in LAUNCHED_PIDS and ps.pid not in (
                        fx.pid for fx in self.fixtures):
                    if ps.name().lower() == WB_PROC_NAME:
                        ps.kill()
            except psutil.Error:
                pass
        for p in reversed(self.procs):
            try:
                p.stop()
            except Exception:
                pass
        for fx in self.fixtures:
            try:
                if fx.proc.popen.poll() is None:
                    fx.proc.stop()
            except Exception:
                pass
        for ps in list(self.owned):
            try:
                if ps.is_running() and ps.pid in LAUNCHED_PIDS:
                    ps.kill()
            except psutil.Error:
                pass

    # ---- evidence ------------------------------------------------------------------
    def write_evidence(self):
        d = self.ev_dir
        d.mkdir(parents=True, exist_ok=True)
        result = {
            "case": self.case, "strategy": self.strategy, "pass": self.passed,
            "checks": {k: {"pass": v["pass"], "value": v["value"], "limit": v["limit"], "gating": v["gating"]}
                       for k, v in self.checks.items()},
            "restore_ms": self.restore_ms, "limit_ms": self.limit_ms,
            "t0": perf_iso(self.t0), "t_restored": perf_iso(self.t_restored),
            "pids": self.pids, "teleport": self.teleport, "notes": self.notes, "extra": self.extra,
            "error": self.error, "git_commit": git_commit(), "started": self.started, "finished": now_iso(),
            "port": self.port, "state_dir": str(self.state_dir),
        }
        (d / "result.json").write_text(json.dumps(result, indent=2, default=str), encoding="utf-8")
        (d / "cli.json").write_text(json.dumps(self.cli_log, indent=2, default=str), encoding="utf-8")
        L = [f"# M3 acceptance: {self.case} / {self.strategy} ({'PASS' if self.passed else 'FAIL'})", ""]
        L.append(f"- restore latency: {self.restore_ms} ms (limit {self.limit_ms}); port {self.port}")
        L.append(f"- pids: {self.pids}")
        L.append("- All processes launched with SW_SHOWNOACTIVATE + CREATE_NO_WINDOW, WB_NO_ACTIVATE=1, scratch WB_STATE_DIR; "
                 "the harness never activates or touches windows/processes it did not launch.")
        L.extend(f"- {n}" for n in self.notes)
        L.append("")
        L.append("## Checks")
        for k, v in self.checks.items():
            L.append(f"- [{'PASS' if v['pass'] else 'FAIL'}{'' if v['gating'] else ' (info)'}] {k}: "
                     f"value={v['value']!r} limit={v['limit']!r}")
        if self.error:
            L.append(f"\n## Error\n{self.error}")
        if not self.passed:
            for p in self.procs:
                L.append(f"\n## {p.label} log tail\n```\n{tail(p.log_path)}\n```")
            for extra in ("agent.log", "agent2.log"):
                if (d / extra).exists():
                    L.append(f"\n## {extra} tail\n```\n{tail(d / extra)}\n```")
        (d / "notes.md").write_text("\n".join(L) + "\n", encoding="utf-8")


# --------------------------------------------------------------------------------------
# Launch pipeline pieces
# --------------------------------------------------------------------------------------
def launch_fixture(ctx, suffix="", pos=FIXTURE_POS):
    title = ctx.title + suffix
    p = Proc(ctx, f"fixture{suffix}", BIN_FIXTURE,
             ["--backend", "gdi", "--animate", "60", "--size", FIXTURE_SIZE, "--pos", pos, "--title", title],
             f"fixture{suffix}.log")
    ev = p.wait_event(EV_READY, READY_TIMEOUT_S)
    hwnd, pid = int(ev["hwnd"]), int(ev["pid"])
    LAUNCHED_PIDS.add(pid)
    ctx.track(pid)
    fx = Fixture(p, hwnd, pid, title)
    ctx.fixtures.append(fx)
    FIXTURE_REGISTRY[pid] = (ctx.state_dir, f"{ctx.case}-{ctx.strategy}")
    ctx.pids[f"fixture{suffix}_window_pid"] = pid
    ctx.assert_our_fixture(hwnd)
    time.sleep(0.5)
    fx.pre = snap(hwnd)
    return fx


def start_guardian(ctx, n=1, agent_extra=()):
    suf = "" if n == 1 else str(n)
    args = ["guardian", "--agent-log", ctx.ev_dir / f"agent{suf}.log", "--",
            "--listen", ctx.addr, "--teleport-allow", "wb-testpattern.exe", *agent_extra]
    g = Proc(ctx, f"guardian{suf}", BIN_WB, args, f"guardian{suf}.log")
    ctx.guardians.append(g)
    return g


def wait_status(ctx, g, pred=None, timeout=STATUS_TIMEOUT_S, what="agent status"):
    end = time.time() + timeout
    while True:
        if g is not None and g.popen.poll() is not None:
            raise CaseError(f"{g.label} exited (rc={g.popen.returncode}) while waiting for {what}")
        st = ctx.status()
        if st and (pred is None or pred(st)):
            return st
        if time.time() >= end:
            raise CaseError(f"timeout ({timeout:.0f}s) waiting for {what}")
        time.sleep(0.15)


def start_guardian_ready(ctx, agent_extra=()):
    g = start_guardian(ctx, 1, agent_extra)
    st = wait_status(ctx, g, what="status ok from the agent")
    ctx.discover_agents()
    ctx.chk("status agent_pid is a windowbridge.exe child of our guardian", ctx.agent_is_ours(st.get("agent_pid")),
            st.get("agent_pid"))
    if not ctx.agent_is_ours(st.get("agent_pid")):
        raise CaseError("agent answering status is not ours; aborting for safety")
    return g


def has_free_peer(st):
    return any(p.get("lease") is None for p in st.get("peers", []))


def start_viewer_ready(ctx, g, exit_after=VIEWER_EXIT_AFTER, end_reason=None, label="viewer"):
    args = ["viewer", "--connect", ctx.addr, "--exit-after", exit_after]
    if end_reason:
        args += ["--end-reason", end_reason]
    v = Proc(ctx, label, BIN_WB, args, f"{label}.log")
    wait_status(ctx, g, pred=has_free_peer, timeout=PEER_TIMEOUT_S, what="a connected viewer peer")
    return v


def teleport_and_park(ctx, fx, g, strict=True, parked_required=True):
    """teleport --pid; poll PARKED concurrently. Returns (t0, reply). t0 = reply time (or first PARKED sighting)."""
    ctx.assert_our_fixture(fx.hwnd)
    ctx.require_our_agent()
    fx.pre = snap(fx.hwnd)
    ctx.extra.setdefault("pre_park", {})[fx.title] = fx.pre
    p = ctx.popen_cli(["teleport", "--pid", fx.pid, "--park", ctx.strategy])
    t_call = time.perf_counter()
    t_reply = t_parked = None
    while time.perf_counter() - t_call < TELEPORT_TIMEOUT_S:
        if t_reply is None and p.poll() is not None:
            t_reply = time.perf_counter()
        if t_parked is None and parked_state(fx.hwnd, ctx.strategy):
            t_parked = time.perf_counter()
        if t_reply is not None and t_parked is not None:
            break
        if t_parked is not None and is_restored(fx.hwnd, fx.pre):
            break
        if t_reply is not None and t_parked is None and time.perf_counter() - t_reply > PARKED_TIMEOUT_S:
            break
        if t_reply is not None and not parked_required:
            # 4b: the park may last only a few ms before the panic restores it; never delay the
            # restore observation by waiting for a PARKED sighting (the agent log proves the park).
            break
        time.sleep(0.005)
    if p.poll() is None:
        p.kill()
    try:
        out, err = p.communicate(timeout=5)
    except Exception:
        out, err = "", ""
    reply = last_json(out)
    ctx.teleport = {"reply": reply, "rc": p.returncode, "stderr": (err or "")[-300:]}
    ok = bool(reply and reply.get("ok"))
    if strict:
        ctx.chk("teleport reply ok", ok, reply if not ok else {k: reply.get(k) for k in ("lease_id", "park", "first_frame_ms")})
        if not ok:
            raise CaseError(f"teleport failed: {reply or (err or '')[-200:]}")
        ctx.chk("teleport reply matches fixture hwnd/pid/park",
                reply.get("hwnd") == fx.hwnd and reply.get("pid") == fx.pid and reply.get("park") == ctx.strategy,
                {k: reply.get(k) for k in ("hwnd", "pid", "park")})
    if ok:
        apid = reply.get("agent_pid")
        ctx.discover_agents()
        ctx.chk("teleport agent_pid is a windowbridge.exe child of our guardian", ctx.agent_is_ours(apid), apid,
                gating=strict)
        ctx.pids["agent"] = apid if "agent" not in ctx.pids else ctx.pids["agent"]
        ctx.pids["agent_at_teleport"] = apid
    ctx.chk("PARKED after teleport", t_parked is not None, None if t_parked is None else
            round((t_parked - t_call) * 1000, 1), f"<= {PARKED_TIMEOUT_S}s", gating=strict and parked_required)
    if strict and parked_required and t_parked is None:
        raise CaseError(f"window never reached PARKED ({ctx.strategy}); snapshot {snap(fx.hwnd)}")
    if strict:
        n = len(ctx.journal_files())
        ctx.chk("journal has exactly 1 entry after teleport", n == 1, n, 1)
    t0 = t_reply if ok and t_reply is not None else (t_parked if t_parked is not None else t_call)
    ctx.extra["t_teleport_reply"] = perf_iso(t_reply)
    ctx.extra["t_first_parked"] = perf_iso(t_parked)
    return t0, reply


def setup_parked(ctx, agent_extra=(), viewer_exit_after=VIEWER_EXIT_AFTER, end_reason=None, strict=True,
                 parked_required=True):
    fx = launch_fixture(ctx)
    g = start_guardian_ready(ctx, agent_extra)
    v = start_viewer_ready(ctx, g, viewer_exit_after, end_reason)
    t0, reply = teleport_and_park(ctx, fx, g, strict=strict, parked_required=parked_required)
    return fx, g, v, t0, reply


def kill_pid_taskkill(ctx, pid, tree=False, wait=True):
    ctx.assert_our_pid(pid)
    cmd = ["taskkill", "/F"] + (["/T"] if tree else []) + ["/PID", str(pid)]
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL,
                         creationflags=CREATE_NO_WINDOW)
    if wait:
        try:
            p.wait(10)
        except subprocess.TimeoutExpired:
            p.kill()
    return p


def guardian_log(ctx, n=1):
    return ctx.ev_dir / ("guardian.log" if n == 1 else f"guardian{n}.log")


def agent_log(ctx, n=1):
    return ctx.ev_dir / ("agent.log" if n == 1 else f"agent{n}.log")


def check_restart(ctx, abnormal_needle, wait_s=RESTART_LOG_WAIT_S, name_prefix=""):
    """guardian.log has `abnormal_needle` and a LATER `agent started`."""
    gl = guardian_log(ctx)
    ab = log_wait(gl, abnormal_needle, wait_s)
    ctx.chk(f"{name_prefix}guardian.log has '{abnormal_needle}'", ab is not None, None if ab is None else ab[1][-120:])
    later = log_wait(gl, L_G_STARTED, wait_s, after_idx=ab[0] if ab else -1)
    ctx.chk(f"{name_prefix}guardian.log has a later '{L_G_STARTED}'", later is not None,
            None if later is None else later[1][-120:])
    if ab and later and ab[2] and later[2]:
        ctx.extra["restart_gap_s"] = round(later[2] - ab[2], 3)
    return ab, later


# --------------------------------------------------------------------------------------
# Cases
# --------------------------------------------------------------------------------------
def case_kill_agent(ctx):
    fx, g, v, t0, reply = setup_parked(ctx)
    old = reply["agent_pid"]
    t0 = time.perf_counter()
    tk = kill_pid_taskkill(ctx, old, wait=False)
    ms = ctx.observe_restore(fx, t0, LIMIT_KILL_AGENT_MS)
    try:
        tk.wait(5)
    except subprocess.TimeoutExpired:
        pass
    ctx.chk("taskkill exit code 0", tk.returncode == 0, tk.returncode)
    ctx.chk("journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
    check_restart(ctx, L_G_ABNORMAL)
    t_base = ms
    end = time.time() + RESTART_NEW_AGENT_S
    new_pid = None
    while time.time() < end:
        st = ctx.status()
        if st and st.get("agent_pid") != old:
            new_pid = st.get("agent_pid")
            break
        time.sleep(0.1)
    ctx.discover_agents()
    ctx.chk("status answers with a NEW agent_pid (restart after backoff)",
            new_pid is not None and ctx.agent_is_ours(new_pid), new_pid, f"within {RESTART_NEW_AGENT_S}s of restore")
    ctx.pids["agent_restarted"] = new_pid
    ctx.extra["restore_ms_observed"] = t_base


def case_kill_tree(ctx):
    for attempt in range(1, CASE2_MAX_TRIES + 1):
        ctx.extra["attempts"] = attempt
        if _kill_tree_attempt(ctx, attempt):  # True = raced
            ctx.note(f"attempt {attempt}: guardian restored before dying (raced=true); retrying")
            ctx.chk(f"attempt {attempt} raced (guardian restored before dying)", False, True, gating=False)
            ctx.reset_for_retry()
            continue
        return
    ctx.chk("window still parked after tree kill in some attempt (not raced)", False,
            f"raced in all {CASE2_MAX_TRIES} tries")


def _ctx_reset_for_retry(ctx):
    ctx.kill_all()
    ctx.procs.clear()
    ctx.guardians.clear()
    ctx.fixtures.clear()
    ctx.owned.clear()
    for f in list(ctx.jdir.glob("*")):
        try:
            f.unlink()
        except OSError:
            pass
    time.sleep(1.0)


Ctx.reset_for_retry = _ctx_reset_for_retry


def _kill_tree_attempt(ctx, attempt):
    fx, g1, v, t0, reply = setup_parked(ctx)
    a1 = reply["agent_pid"]
    g1_ps, a1_ps = psutil.Process(g1.pid), psutil.Process(a1)
    kill_pid_taskkill(ctx, g1.pid, tree=True)
    gone, alive = psutil.wait_procs([g1_ps, a1_ps], timeout=5)
    time.sleep(0.2)
    still_parked = parked_state(fx.hwnd, ctx.strategy)
    restored_early = is_restored(fx.hwnd, fx.pre)
    jn = len(ctx.journal_files())
    ctx.extra["after_tree_kill"] = {"still_parked": still_parked, "journal_entries": jn, "restored": restored_early,
                                    "guardian_dead": g1_ps not in alive, "agent_dead": a1_ps not in alive}
    if restored_early or (not still_parked and jn == 0):
        ctx.extra["raced"] = True
        return True
    ctx.chk("guardian and agent both dead after taskkill /F /T", not alive, [p.pid for p in alive] or None)
    ctx.chk("window STILL parked after the tree kill", still_parked, still_parked)
    ctx.chk("journal entry still exists after the tree kill", jn >= 1, jn)
    if not still_parked or jn < 1:
        raise CaseError("window not parked / journal missing after tree kill (not a clean race)")
    # relaunch a new guardian: sweep must restore before any network activity
    t0 = time.perf_counter()
    g2 = start_guardian(ctx, 2)
    t_rest = t_bound = None
    agent2 = None
    while time.perf_counter() - t0 < CASE2_TIMEOUT_S and (t_rest is None or t_bound is None):
        if t_rest is None and is_restored(fx.hwnd, fx.pre):
            t_rest = time.perf_counter()
        if t_bound is None:
            if agent2 is None:
                kids = ps_children_wb(g2.pid)
                if kids:
                    agent2 = kids[0]
                    LAUNCHED_PIDS.add(agent2.pid)
                    ctx.owned.append(agent2)
                    ctx.pids["agent2"] = agent2.pid
            if agent2 is not None and ps_udp_bound(agent2, ctx.port):
                t_bound = time.perf_counter()
        if g2.popen.poll() is not None:
            break
        time.sleep(POLL_S)
    ctx.t0 = t0
    ms = None if t_rest is None else round((t_rest - t0) * 1000, 1)
    ctx.restore_ms = ms
    ctx.t_restored = t_rest
    ctx.chk("RESTORED after relaunch (from relaunch time)", t_rest is not None, ms)
    ctx.chk("journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
    pb = None if t_bound is None else round((t_bound - t0) * 1000, 1)
    ctx.extra["port_bound_ms"] = pb
    ctx.chk("restored BEFORE the new agent bound its UDP port (poll order)",
            t_rest is not None and t_bound is not None and t_rest < t_bound,
            {"restored_ms": ms, "port_bound_ms": pb}, "t_restored < t_port_bound")
    gs = log_wait(guardian_log(ctx, 2), L_G_SWEEP_DONE, 5, need_ts=True)
    al = log_wait(agent_log(ctx, 2), L_AG_LISTENING, 8, need_ts=True)
    asw = log_find(agent_log(ctx, 2), L_AG_SWEEP_DONE, need_ts=True)
    ctx.chk("log order: guardian2 'guardian sweep done' < agent2 'listening'",
            bool(gs and al and gs[2] < al[2]), {"guardian_sweep": gs and gs[2], "agent_listening": al and al[2]})
    ctx.chk("log order: agent2 'startup sweep done' < 'listening'",
            bool(asw and al and asw[2] < al[2]), {"agent_sweep": asw and asw[2], "agent_listening": al and al[2]})
    return False


def case_stale_entry(ctx):
    S = ctx.strategy
    fx = launch_fixture(ctx, "-other", FIXTURE2_POS)
    h = fx.hwnd
    ctx.assert_our_fixture(h)
    before = snap(h)
    real_ft = proc_start_filetime(fx.pid)
    cls = win_class(h)
    ctx.jdir.mkdir(parents=True, exist_ok=True)

    def entry(lease_id, pid, ft):
        return {"schema": 1, "lease_id": lease_id, "created": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                "peer_device_id": "test", "peer_name": "test", "hwnd": h, "pid": pid, "process_start_filetime": ft,
                "exe": str(BIN_FIXTURE), "class": cls, "title_at_park": fx.title,
                "placement": {"show_cmd": 1, "normal_rect": [100, 80, 1380, 800]}, "rect": [100, 80, 1280, 720],
                "ex_style": 256, "layered": None, "park": S, "taskbar_tab_deleted": True}

    ids = ["%016x" % random.getrandbits(64) for _ in range(2)]
    entries = [entry(ids[0], os.getpid(), proc_start_filetime(os.getpid())),  # (a) wrong pid
               entry(ids[1], fx.pid, real_ft - 10_000_000)]  # (b) right pid, start time 1 s off
    for e in entries:
        tmp = ctx.jdir / (e["lease_id"] + ".tmp")
        tmp.write_text(json.dumps(e, indent=2), encoding="utf-8")
        os.replace(tmp, ctx.jdir / (e["lease_id"] + ".json"))
    ctx.extra["stale_lease_ids"] = ids
    a = Proc(ctx, "agent", BIN_WB, ["agent", "--listen", ctx.addr, "--teleport-allow", "wb-testpattern.exe"], "agent.log")
    a.wait_event(EV_LISTENING, LISTEN_TIMEOUT_S)
    sweep = next((e for e in a.events if e.get("event") == EV_SWEEP), None)
    time.sleep(0.3)
    after = snap(h)
    ctx.chk("other window unchanged (rect, ex-style, visibility, zoom)",
            all(before[k] == after[k] for k in ("rect", "ex", "visible", "zoomed")),
            {"before": before, "after": after})
    left = [p.name for p in ctx.jdir.iterdir()] if ctx.jdir.exists() else []
    ctx.chk("journal dir empty (no *.json, no .corrupt)", not left, left or None)
    ctx.chk("sweep event: discarded == 2 (restored == 0)", bool(sweep) and sweep.get("discarded") == 2
            and sweep.get("restored", 0) == 0, sweep)
    lines = [ln for ln in log_lines(a.log_path) if L_AG_DISCARDED in ln]
    ctx.chk("agent.log has 2 'discarded journal entry' lines naming both lease ids",
            len(lines) == 2 and all(any(i in ln for ln in lines) for i in ids), len(lines))
    ctx.extra["discard_lines"] = lines
    ctx.require_our_agent()
    r = ctx.cli(["shutdown"], timeout=15)
    ctx.chk("shutdown ok", r["rc"] == 0, r["json"])
    try:
        a.popen.wait(10)
    except subprocess.TimeoutExpired:
        pass
    ctx.chk("agent exited after shutdown", a.popen.poll() is not None, a.popen.poll())


def case_hang(ctx):
    fx, g, v, t0, reply = setup_parked(ctx, agent_extra=["--simulate-hang"], strict=False, parked_required=True)
    ctx.observe_restore(fx, t0, LIMIT_HANG_MS)
    check_restart(ctx, L_G_HUNG)
    ctx.chk("journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
    ctx.chk("agent.log mentions simulate-hang", log_find(agent_log(ctx), L_AG_HANG) is not None, None, gating=False)


def case_panic(ctx):
    fx, g, v, t0, reply = setup_parked(ctx, agent_extra=["--simulate-panic"], strict=False, parked_required=False)
    ctx.observe_restore(fx, t0, LIMIT_PANIC_MS)
    # The panic fires right after the teleport reply is flushed, so the restore can complete before
    # the harness even receives the reply: measure panic -> verified restore from the agent log too.
    lines = log_lines(agent_log(ctx))
    i_park = next((i for i, ln in enumerate(lines) if "lease started (window parked)" in ln), None)
    i_panic = next((i for i, ln in enumerate(lines) if "simulate-panic: panicking" in ln), None)
    i_rest = None if i_panic is None else next(
        (i for i in range(i_panic, len(lines)) if L_AG_RESTORED in lines[i]), None)
    ctx.chk("agent.log: window was parked before the panic", i_park is not None and i_panic is not None
            and i_park < i_panic, None if i_park is None else lines[i_park][:140])
    log_ms = None
    if i_panic is not None and i_rest is not None:
        a, b = line_ts(lines[i_panic]), line_ts(lines[i_rest])
        if a is not None and b is not None:
            log_ms = round((b - a) * 1000.0, 1)
    ctx.extra["panic_to_restored_ms_log"] = log_ms
    ctx.chk(f"agent.log: panic -> verified restore within {LIMIT_PANIC_MS} ms", log_ms is not None
            and log_ms <= LIMIT_PANIC_MS, log_ms, LIMIT_PANIC_MS)
    if log_ms is not None and (ctx.restore_ms is None or log_ms > ctx.restore_ms):
        ctx.restore_ms = log_ms
    ctx.chk("journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
    ctx.chk("agent.log has 'simulate-panic'", log_wait(agent_log(ctx), L_AG_PANIC, 3) is not None)
    check_restart(ctx, L_G_ABNORMAL, name_prefix="panic: ")


def find_agent_hidden(ctx, agent_pid):
    ctx.assert_our_pid(agent_pid)
    c = [h for h in enum_windows() if win_class(h) == HIDDEN_CLASS and win_pid(h) == agent_pid]
    if len(c) != 1:
        raise CaseError(f"expected exactly one {HIDDEN_CLASS} window owned by agent pid {agent_pid}, found {len(c)}")
    return c[0]


def send_to_agent_hidden(ctx, hwnd, agent_pid, msg, wp, lp, timeout_ms=5000):
    ctx.assert_our_pid(agent_pid)
    if win_class(hwnd) != HIDDEN_CLASS or win_pid(hwnd) != agent_pid:
        raise CaseError("refusing to send: hidden window no longer matches our agent")
    return send_msg_timeout(hwnd, msg, wp, lp, timeout_ms)


def case_endsession(ctx):
    fx, g, v, t0, reply = setup_parked(ctx)
    apid = reply["agent_pid"]
    hidden = find_agent_hidden(ctx, apid)
    ag_ps = psutil.Process(apid)
    t0 = time.perf_counter()
    ret, res, err = send_to_agent_hidden(ctx, hidden, apid, WM_QUERYENDSESSION, 0, ENDSESSION_LOGOFF)
    t_ret = time.perf_counter()
    restored_at_return = is_restored(fx.hwnd, fx.pre)
    ctx.t0 = t0
    ctx.extra["queryendsession"] = {"ret": ret, "result": res, "lasterror": err,
                                    "call_ms": round((t_ret - t0) * 1000, 1)}
    ctx.chk("WM_QUERYENDSESSION returned TRUE", ret != 0 and res == 1, ctx.extra["queryendsession"], gating=False)
    ctx.chk("RESTORED at the moment QUERYENDSESSION returned (synchronous recovery)", restored_at_return,
            round((t_ret - t0) * 1000, 1))
    if restored_at_return:
        ctx.restore_ms = round((t_ret - t0) * 1000, 1)
        ctx.t_restored = t_ret
    else:
        ms = wait_for(lambda: is_restored(fx.hwnd, fx.pre), t0, 3.0)
        ctx.restore_ms = None if ms is None else round(ms, 1)
    ctx.chk("journal empty", ctx.wait_journal_empty(1.0), [p.name for p in ctx.journal_files()] or None)
    # WM_ENDSESSION: the agent exits inside it; a failed return is fine
    hidden2 = hidden if user32.IsWindow(hidden) else None
    if hidden2:
        try:
            ret2, res2, err2 = send_to_agent_hidden(ctx, hidden2, apid, WM_ENDSESSION, 1, ENDSESSION_LOGOFF)
            ctx.extra["endsession"] = {"ret": ret2, "result": res2, "lasterror": err2}
        except CaseError as e:
            ctx.note(f"WM_ENDSESSION not sent: {e}")
    try:
        ag_ps.wait(3)
        agent_exited = True
    except psutil.TimeoutExpired:
        agent_exited = False
    ctx.chk("agent process exits within 3 s of WM_ENDSESSION", agent_exited, agent_exited)
    try:
        g.popen.wait(5)
    except subprocess.TimeoutExpired:
        pass
    ctx.chk("guardian exits with code 0 within 5 s", g.popen.poll() == 0, g.popen.poll())
    gl = guardian_log(ctx)
    ctx.chk(f"guardian.log has '{L_G_CLEAN}'", log_find(gl, L_G_CLEAN) is not None)
    starts = log_count(gl, L_G_STARTED)
    ctx.chk("agent NOT restarted (exactly one 'agent started')", starts == 1, starts, 1)


def case_suspend(ctx):
    fx, g, v, t0, reply = setup_parked(ctx)
    apid = reply["agent_pid"]
    hidden = find_agent_hidden(ctx, apid)
    t0 = time.perf_counter()
    ret, res, err = send_to_agent_hidden(ctx, hidden, apid, WM_POWERBROADCAST, PBT_APMSUSPEND, 0)
    t_ret = time.perf_counter()
    at_return = is_restored(fx.hwnd, fx.pre)
    ctx.extra["powerbroadcast"] = {"ret": ret, "result": res, "lasterror": err,
                                   "call_ms": round((t_ret - t0) * 1000, 1), "restored_at_return": at_return}
    ctx.note(f"restored at call return: {at_return} (call took {ctx.extra['powerbroadcast']['call_ms']} ms)")
    ctx.observe_restore(fx, t0, LIMIT_SUSPEND_MS)
    ctx.chk("journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
    st = ctx.status()
    ctx.chk("agent still running (status ok)", st is not None and ctx.agent_is_ours(st.get("agent_pid")),
            None if st is None else st.get("agent_pid"))
    ctx.chk("agent has no leases", bool(st) and not st.get("leases"), None if st is None else st.get("leases"))
    try:
        v.popen.wait(5)
    except subprocess.TimeoutExpired:
        pass
    ctx.chk("viewer exits within 5 s (its lease was ended)", v.popen.poll() is not None, v.popen.poll())


def maximise_own_fixture(ctx, fx):
    """Maximise OUR fixture without activating it: temporary WS_EX_NOACTIVATE, ShowWindow, restore ex-style."""
    ctx.assert_our_fixture(fx.hwnd)
    h = fx.hwnd
    orig = int(user32.GetWindowLongPtrW(h, GWL_EXSTYLE))
    user32.SetWindowLongPtrW(h, GWL_EXSTYLE, orig | WS_EX_NOACTIVATE)
    try:
        user32.ShowWindow(h, SW_SHOWMAXIMIZED)
        time.sleep(0.3)
    finally:
        user32.SetWindowLongPtrW(h, GWL_EXSTYLE, orig)
    return bool(user32.IsZoomed(h))


def case_user_return(ctx):
    # ---- part A: normal window, viewer ends with UserReturn
    fx, g, v, t0, reply = setup_parked(ctx, viewer_exit_after=VIEWER_EXIT_AFTER_RETURN_A, end_reason="user-return")
    end = time.time() + VIEWER_EXIT_AFTER_RETURN_A + 12
    while v.popen.poll() is None and time.time() < end:
        time.sleep(0.01)
    t_exit = time.perf_counter()
    ctx.chk("A: viewer exited by itself", v.popen.poll() is not None, v.popen.poll())
    msA = wait_for(lambda: is_original(fx.hwnd, fx.pre), t_exit, 3.0)
    ctx.extra["restore_ms_A"] = None if msA is None else round(msA, 1)
    ctx.chk("A: original placement restored (rect +-2px, ex-style, visible)", msA is not None,
            None if msA is None else round(msA, 1), "<= 3000 ms after viewer exit")
    ctx.chk("A: journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
    if msA is None:
        ctx.note(f"A: final snapshot {snap(fx.hwnd)} expected {fx.pre}")
    # ---- part B: maximised window, `return --all`
    fb = launch_fixture(ctx, "-max", FIXTURE2_POS)
    zoomed = maximise_own_fixture(ctx, fb)
    fb.pre = snap(fb.hwnd)
    ctx.chk("B: fixture is maximised (IsZoomed) before park", zoomed and fb.pre["zoomed"], fb.pre["zoomed"])
    if not fb.pre["zoomed"]:
        raise CaseError("could not maximise the fixture; B skipped")
    v2 = start_viewer_ready(ctx, g, VIEWER_EXIT_AFTER, None, label="viewer-b")
    teleport_and_park(ctx, fb, g)
    ctx.require_our_agent()
    t0 = time.perf_counter()
    pr = ctx.popen_cli(["return", "--all"])
    msB = wait_for(lambda: is_original(fb.hwnd, fb.pre), t0, 5.0)
    try:
        out, _ = pr.communicate(timeout=10)
    except subprocess.TimeoutExpired:
        pr.kill()
        out = ""
    ctx.extra["return_reply"] = last_json(out)
    ctx.t0 = t0
    ctx.restore_ms = None if msB is None else round(msB, 1)
    ctx.t_restored = None if msB is None else t0 + msB / 1000.0
    ctx.chk("B: maximised + rect +-2px + ex-style + visible restored by `return --all`", msB is not None,
            None if msB is None else round(msB, 1))
    ctx.chk("B: IsZoomed again", bool(user32.IsZoomed(fb.hwnd)), bool(user32.IsZoomed(fb.hwnd)))
    ctx.chk("B: journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
    if msB is None:
        ctx.note(f"B: final snapshot {snap(fb.hwnd)} expected {fb.pre}")


def case_viewer_killed(ctx):
    fx, g, v, t0, reply = setup_parked(ctx)
    ctx.assert_our_pid(v.pid)
    vps = psutil.Process(v.pid)
    t0 = time.perf_counter()
    vps.kill()
    ctx.observe_restore(fx, t0, LIMIT_VIEWER_KILLED_MS)
    ctx.chk("journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
    st = ctx.status()
    ctx.chk("agent still running (status ok)", st is not None and ctx.agent_is_ours(st.get("agent_pid")),
            None if st is None else st.get("agent_pid"))
    ctx.chk("agent has no leases", bool(st) and not st.get("leases"), None if st is None else st.get("leases"))
    ctx.chk(f"agent.log has '{L_AG_PEER_LOST}'", log_wait(agent_log(ctx), L_AG_PEER_LOST, 3) is not None)


def case_app_exit(ctx):
    """Extra (03 §4 trigger): the captured app exits -> capture `Closed` -> LeaseEnd AppExited,
    journal entry deleted (nothing to restore), the viewer is told and leaves."""
    fx, g, v, t0, reply = setup_parked(ctx)
    ctx.assert_our_pid(fx.pid)
    fps = psutil.Process(fx.pid)
    t0 = time.perf_counter()
    fps.kill()
    t_empty = None
    deadline = t0 + 3.0
    while time.perf_counter() < deadline:
        if not ctx.journal_files():
            t_empty = time.perf_counter()
            break
        time.sleep(POLL_S)
    ctx.chk("journal entry deleted after the app exited", t_empty is not None,
            None if t_empty is None else round((t_empty - t0) * 1000, 1), "<= 3000 ms")
    ctx.chk("agent.log has 'captured window closed'",
            log_wait(agent_log(ctx), "captured window closed", 3) is not None)
    ctx.chk("agent.log: entry discarded (window gone), not restored",
            log_wait(agent_log(ctx), L_AG_DISCARDED, 3) is not None
            and log_find(agent_log(ctx), L_AG_RESTORED) is None)
    ctx.chk("agent.log has 'LeaseEnd sent' (AppExited)",
            log_wait(agent_log(ctx), "reason=AppExited", 3) is not None)
    try:
        v.popen.wait(5)
        vgone = True
    except subprocess.TimeoutExpired:
        vgone = False
    ctx.chk("viewer exited after LeaseEnd AppExited", vgone, v.popen.returncode)
    st = ctx.status()
    ctx.chk("agent still running with no leases",
            st is not None and ctx.agent_is_ours(st.get("agent_pid")) and not st.get("leases"),
            None if st is None else st.get("leases"))
    if t_empty is not None:
        ctx.restore_ms = round((t_empty - t0) * 1000, 1)


WM_DISPLAYCHANGE = 0x7E
SWP_NOSIZE, SWP_NOZORDER, SWP_NOACTIVATE = 0x1, 0x4, 0x10
user32.SetWindowPos.argtypes = [HWND, HWND, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int, wintypes.UINT]
user32.SetWindowPos.restype = wintypes.BOOL


def case_display_change(ctx):
    """Extra (03 §4 display row): simulate what a display change does to a parked window (only to
    OUR fixture), then send WM_DISPLAYCHANGE to the agent's own hidden window.
    EdgeSliver/Offscreen: the window is moved back on screen -> the agent re-parks it.
    AlphaGhost: the ghost styles are gone -> the agent cannot re-park in place -> centre restore."""
    fx, g, v, t0, reply = setup_parked(ctx)
    apid = reply["agent_pid"]
    hidden = find_agent_hidden(ctx, apid)
    ctx.assert_our_fixture(fx.hwnd)
    h = fx.hwnd
    if ctx.strategy == "AlphaGhost":
        ex = win_exstyle(h)
        user32.SetWindowLongPtrW(h, GWL_EXSTYLE, ex & ~(WS_EX_LAYERED | WS_EX_TRANSPARENT))
        expect = "recover"
    else:
        x, y = fx.pre["rect"][0], fx.pre["rect"][1]
        user32.SetWindowPos(h, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE)
        expect = "repark"
    ctx.chk("simulated display effect un-parked the window", not parked_state(h, ctx.strategy))
    t0 = time.perf_counter()
    send_to_agent_hidden(ctx, hidden, apid, WM_DISPLAYCHANGE, 32, (2160 << 16) | 3840)
    if expect == "repark":
        ms = wait_for(lambda: parked_state(h, ctx.strategy), t0, 1.0)
        ctx.chk("re-parked after WM_DISPLAYCHANGE", ms is not None, None if ms is None else round(ms, 1), "<= 1000 ms")
        ctx.chk("journal still has the entry", len(ctx.journal_files()) == 1, len(ctx.journal_files()))
        st = ctx.status()
        ctx.chk("lease still active", bool(st) and len(st.get("leases") or []) == 1,
                None if st is None else st.get("leases"))
        ctx.chk("agent.log has 're-parking'", log_wait(agent_log(ctx), "re-parking", 3) is not None)
        if ms is not None:
            ctx.restore_ms = round(ms, 1)
    else:
        ctx.observe_restore(fx, t0, 1000)
        ctx.chk("journal empty", ctx.wait_journal_empty(2.0), [p.name for p in ctx.journal_files()] or None)
        ctx.chk("agent.log has 'stranded'", log_wait(agent_log(ctx), "stranded", 3) is not None)
        try:
            v.popen.wait(5)
        except subprocess.TimeoutExpired:
            pass
        ctx.chk("viewer exits within 5 s (LeaseEnd Error)", v.popen.poll() is not None, v.popen.poll())


CASE_TABLE = [
    ("1-kill-agent", case_kill_agent),
    ("2-kill-tree", case_kill_tree),
    ("3-stale-entry", case_stale_entry),
    ("4a-hang", case_hang),
    ("4b-panic", case_panic),
    ("5a-endsession", case_endsession),
    ("5b-suspend", case_suspend),
    ("6-user-return", case_user_return),
    ("7-viewer-killed", case_viewer_killed),
    ("8-app-exit", case_app_exit),
    ("9-display-change", case_display_change),
]


# --------------------------------------------------------------------------------------
# Runner
# --------------------------------------------------------------------------------------
def run_one(name, fn, strategy, port, run_id):
    ctx = Ctx(name, strategy, port, run_id)
    print(f"[{name} / {strategy}] port {port}")
    try:
        ctx.prepare()
        fn(ctx)
    except CaseError as e:
        ctx.error = str(e)
        ctx.chk("case ran to completion", False, f"CaseError: {e}")
    except Exception as e:  # noqa: BLE001
        ctx.error = f"{type(e).__name__}: {e}"
        ctx.note("```\n" + traceback.format_exc() + "```")
        ctx.chk("case ran to completion", False, ctx.error)
    finally:
        try:
            ctx.teardown()
        except Exception as e:  # noqa: BLE001
            ctx.note(f"teardown error: {type(e).__name__}: {e}")
            try:
                ctx.kill_all()
            except Exception:
                pass
    try:
        ctx.write_evidence()
    except Exception as e:  # noqa: BLE001
        print(f"  could not write evidence: {e}")
    print(f"  => {'PASS' if ctx.passed else 'FAIL'}  restore_ms={ctx.restore_ms} limit={ctx.limit_ms}")
    time.sleep(0.5)  # let the UDP port go
    return ctx


def global_leftover_check():
    """End of run: any wb-m3-* window of a pid we launched still parked -> recover (that case's state dir) + failure."""
    bad = []
    for h in enum_windows():
        t = win_title(h)
        pid = win_pid(h)
        if t.startswith(TITLE_PREFIX) and pid in FIXTURE_REGISTRY and looks_parked(h):
            sd, label = FIXTURE_REGISTRY[pid]
            env = dict(os.environ, WB_STATE_DIR=str(sd), WB_NO_ACTIVATE="1")
            try:
                subprocess.run([str(BIN_WB), "recover", "--all"], env=env, capture_output=True, timeout=30,
                               creationflags=CREATE_NO_WINDOW)
            except Exception:
                pass
            bad.append({"hwnd": h, "title": t, "case": label})
    return bad


def build():
    env = dict(os.environ)
    env["PATH"] = str(Path(os.environ.get("USERPROFILE", str(Path.home()))) / ".cargo" / "bin") + os.pathsep + env.get("PATH", "")
    print("building:", " ".join(BUILD_CMD))
    return subprocess.run(BUILD_CMD, cwd=ROOT, env=env).returncode == 0


def select_cases(spec):
    if not spec:
        return list(CASE_TABLE)
    out = []
    for tok in [t.strip() for t in spec.split(",") if t.strip()]:
        hit = [c for c in CASE_TABLE if c[0] == tok or c[0].startswith(tok + "-")]
        if not hit:
            raise SystemExit(f"unknown case '{tok}'; choose from {[c[0] for c in CASE_TABLE]}")
        out.extend(h for h in hit if h not in out)
    return out


def main():
    global EVIDENCE
    ap = argparse.ArgumentParser(description="M3 acceptance harness for WindowBridge")
    ap.add_argument("--cases", default="", help="comma list of case ids/names (1,2,3,4a,4b,5a,5b,6,7); default all")
    ap.add_argument("--strategies", default=",".join(STRATEGIES), help="comma list of AlphaGhost,EdgeSliver,Offscreen")
    ap.add_argument("--no-build", action="store_true", help="skip cargo build")
    ap.add_argument("--port-base", type=int, default=49300, help="UDP port base; case x strategy index is added")
    ap.add_argument("--evidence-dir", default=None, help="write evidence here instead of docs/evidence/M3 (use for regressions)")
    args = ap.parse_args()
    if args.evidence_dir:
        EVIDENCE = Path(args.evidence_dir).resolve()
    cases = select_cases(args.cases)
    strategies = [s.strip() for s in args.strategies.split(",") if s.strip()]
    bad = [s for s in strategies if s not in STRATEGIES]
    if bad or not strategies:
        ap.error(f"unknown strategies {bad}; choose from {STRATEGIES}")

    make_dpi_aware()
    try:
        ctypes.windll.winmm.timeBeginPeriod(1)
        atexit.register(lambda: ctypes.windll.winmm.timeEndPeriod(1))
    except Exception:
        pass
    started = now_iso()
    run_id = time.strftime("%Y%m%d-%H%M%S")
    EVIDENCE.mkdir(parents=True, exist_ok=True)
    if not args.no_build and not build():
        print("FAIL: cargo build failed")
        return 2
    missing = [str(p) for p in (BIN_WB, BIN_FIXTURE) if not p.exists()]
    if missing:
        print(f"FAIL: missing binaries: {missing}")
        return 2
    # Pre-flight: the control pipe name may be global; never drive an agent that is not ours.
    pre_env = dict(os.environ, WB_STATE_DIR=str(Path(tempfile.gettempdir()) / "wb-m3" / run_id / "preflight"),
                   WB_NO_ACTIVATE="1")
    try:
        r = subprocess.run([str(BIN_WB), "status"], env=pre_env, capture_output=True, text=True, timeout=10,
                           creationflags=CREATE_NO_WINDOW)
        j = last_json(r.stdout)
        if r.returncode == 0 and j and j.get("ok"):
            print(f"ABORT: a windowbridge agent is already reachable (pid {j.get('agent_pid')}); "
                  "refusing to run (it is not ours).")
            return 2
    except Exception as e:  # noqa: BLE001
        print(f"preflight status failed to run: {e}")
        return 2

    rows = []
    ctxs = []
    try:
        for ci, (name, fn) in enumerate(CASE_TABLE):
            if (name, fn) not in cases:
                continue
            for si, strat in enumerate(STRATEGIES):
                if strat not in strategies:
                    continue
                port = args.port_base + ci * len(STRATEGIES) + si
                try:
                    ctx = run_one(name, fn, strat, port, run_id)
                except Exception as e:  # noqa: BLE001
                    print(f"FAIL {name}/{strat}: harness error {type(e).__name__}: {e}")
                    traceback.print_exc()
                    rows.append({"case": name, "strategy": strat, "pass": False, "restore_ms": None,
                                 "limit_ms": CASE_LIMITS.get(name)})
                    continue
                finally:
                    kill_everything()
                ctxs.append(ctx)
                rows.append({"case": name, "strategy": strat, "pass": ctx.passed, "restore_ms": ctx.restore_ms,
                             "limit_ms": ctx.limit_ms})
    finally:
        kill_everything()
        leftovers = global_leftover_check()
        if leftovers:
            GLOBAL_FAILURES.extend(leftovers)
            print(f"FAIL: parked windows left at the end (recovered): {leftovers}")
        overall = bool(rows) and all(r_["pass"] for r_ in rows) and not GLOBAL_FAILURES
        summary = {"milestone": "M3", "started": started, "finished": now_iso(), "commit": git_commit(),
                   "pass": overall, "rows": rows, "global_failures": GLOBAL_FAILURES}
        EVIDENCE.mkdir(parents=True, exist_ok=True)
        (EVIDENCE / "summary.json").write_text(json.dumps(summary, indent=2, default=str), encoding="utf-8")
    print()
    print(f"{'case':<18}{'strategy':<12}{'pass':<6}{'restore_ms':>11}{'limit_ms':>10}")
    for r_ in rows:
        print(f"{r_['case']:<18}{r_['strategy']:<12}{('PASS' if r_['pass'] else 'FAIL'):<6}"
              f"{'' if r_['restore_ms'] is None else r_['restore_ms']:>11}"
              f"{'' if r_['limit_ms'] is None else r_['limit_ms']:>10}")
    print(f"M3 acceptance: {'PASS' if overall else 'FAIL'}")
    return 0 if overall else 1


if __name__ == "__main__":
    sys.exit(main())
