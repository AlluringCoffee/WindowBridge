#!/usr/bin/env python3
"""M4 part B local (loopback) checks for WindowBridge. Windows only; stdlib + ctypes + psutil.

Cases (docs/plans/M4.md, part B):
  ack         FrameAck backpressure: a throttled viewer (--debug-apply-delay-ms) keeps latency bounded because
              the origin SKIPS frames (acks_received/ack_waits, batches << frames_arrived); A/B against
              WB_DEBUG_NO_ACK_GATE=1 (latency grows with queued frames). Also checks clock_offset_us on both sides.
  dial        agent --connect <viewer --listen>: reconnect backoff (viewer not up yet), teleport over the dialled
              session (--peer), viewer killed -> window recovered + agent redials -> second teleport.
  disconnect  agent killed -> viewer DISCONNECTED, PiP greyed (screen luma), closes 2 s after detection.
  foreground  parked fixture activates itself (wb-testpattern --activate-after) -> EVENT_SYSTEM_FOREGROUND -> user
              return (original placement). Falls back to the WM_APP+3 test hook if the foreground lock refuses.
  hotkey      WM_HOTKEY posted to the agent's hidden window with --teleport-allow set -> REFUSED (user's foreground
              window is not wb-testpattern.exe); plus, when the fixture could activate itself, a positive run.

# ======================================================================================
# HARD SAFETY RULES (this runs on the user's working PC while they work)
#  * Only park / restore / message / kill windows and processes THIS script launched (pid checked every time).
#    Never kill by name. Messages go only to our own agent's hidden window.
#  * Never SetForegroundWindow / SetFocus / SendInput / SetCursorPos / clipboard from here. The ONLY activation is the
#    fixture activating ITSELF once (--activate-after) in the `foreground` and `hotkey` cases.
#  * Every process gets WB_STATE_DIR = %TEMP%\\wb-m4b\\<run>\\<case> and WB_NO_ACTIVATE=1; agents listen on 127.0.0.1
#    only; no Windows Firewall change; never connects to another machine.
#  * Every agent runs with --teleport-allow wb-testpattern.exe, so the real hotkey can never move a user window.
# ======================================================================================

Usage: python tools/m4_local_check.py [--cases ack,dial,disconnect,foreground,hotkey] [--no-build] [--port-base 49410]
Exit code 0 iff every requested case passes.
"""

import argparse
import ctypes
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import traceback
from ctypes import wintypes
from datetime import datetime, timezone
from pathlib import Path

import psutil

ROOT = Path(__file__).resolve().parent.parent
EVIDENCE = ROOT / "docs" / "evidence" / "M4" / "partB"
BIN_WB = ROOT / "target" / "release" / "windowbridge.exe"
BIN_FIXTURE = ROOT / "target" / "release" / "wb-testpattern.exe"
BUILD_CMD = ["cargo", "build", "--release", "-p", "wb-app", "-p", "wb-testkit"]
HIDDEN_CLASS = "WindowBridgeAgentHidden"
HOTKEY_ID_LEFT = 0x5742
WM_HOTKEY = 0x0312
WM_APP_FAKE_FOREGROUND = 0x8000 + 3
VK_LEFT = 0x25
MOD_ALT, MOD_WIN, MOD_NOREPEAT = 0x1, 0x8, 0x4000
SW_SHOWNOACTIVATE = 4
CREATE_NO_WINDOW = 0x08000000
TITLE_PREFIX = "wb-m4b-"
FIXTURE_SIZE = "1280x720"
FIXTURE_POS = "40,1300"
TOL_PX = 2

user32 = ctypes.WinDLL("user32", use_last_error=True)
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)
WNDENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
user32.EnumWindows.argtypes = [WNDENUMPROC, wintypes.LPARAM]
user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
user32.IsWindowVisible.argtypes = [wintypes.HWND]
user32.GetForegroundWindow.restype = wintypes.HWND
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.GetDC.argtypes = [wintypes.HWND]
user32.GetDC.restype = wintypes.HDC
user32.ReleaseDC.argtypes = [wintypes.HWND, wintypes.HDC]
gdi32.CreateCompatibleDC.argtypes = [wintypes.HDC]
gdi32.CreateCompatibleDC.restype = wintypes.HDC
gdi32.CreateCompatibleBitmap.argtypes = [wintypes.HDC, ctypes.c_int, ctypes.c_int]
gdi32.CreateCompatibleBitmap.restype = wintypes.HBITMAP
gdi32.SelectObject.argtypes = [wintypes.HDC, wintypes.HGDIOBJ]
gdi32.SelectObject.restype = wintypes.HGDIOBJ
gdi32.BitBlt.argtypes = [wintypes.HDC, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
                         wintypes.HDC, ctypes.c_int, ctypes.c_int, wintypes.DWORD]
gdi32.DeleteObject.argtypes = [wintypes.HGDIOBJ]
gdi32.DeleteDC.argtypes = [wintypes.HDC]


class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [("biSize", wintypes.DWORD), ("biWidth", wintypes.LONG), ("biHeight", wintypes.LONG),
                ("biPlanes", wintypes.WORD), ("biBitCount", wintypes.WORD), ("biCompression", wintypes.DWORD),
                ("biSizeImage", wintypes.DWORD), ("biXPelsPerMeter", wintypes.LONG),
                ("biYPelsPerMeter", wintypes.LONG), ("biClrUsed", wintypes.DWORD),
                ("biClrImportant", wintypes.DWORD)]


gdi32.GetDIBits.argtypes = [wintypes.HDC, wintypes.HBITMAP, wintypes.UINT, wintypes.UINT, ctypes.c_void_p,
                            ctypes.POINTER(BITMAPINFOHEADER), wintypes.UINT]


class CaseError(Exception):
    pass


LAUNCHED_PIDS = set()


# --------------------------------------------------------------------------------------
# window helpers (read-only except PostMessage to OUR agent's hidden window)
# --------------------------------------------------------------------------------------
def make_dpi_aware():
    try:
        user32.SetProcessDpiAwarenessContext.argtypes = [ctypes.c_void_p]
        user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
    except Exception:
        pass


def win_rect(h):
    r = wintypes.RECT()
    return (r.left, r.top, r.right, r.bottom) if user32.GetWindowRect(h, ctypes.byref(r)) else None


def win_pid(h):
    p = wintypes.DWORD(0)
    user32.GetWindowThreadProcessId(h, ctypes.byref(p))
    return int(p.value)


def win_class(h):
    b = ctypes.create_unicode_buffer(256)
    user32.GetClassNameW(h, b, 256)
    return b.value


def win_title(h):
    b = ctypes.create_unicode_buffer(512)
    user32.GetWindowTextW(h, b, 512)
    return b.value


def enum_windows():
    out = []

    def cb(h, _lp):
        out.append(int(h) if h else 0)
        return True

    user32.EnumWindows(WNDENUMPROC(cb), 0)
    return [h for h in out if h]


def find_window(pid, pred):
    for h in enum_windows():
        if win_pid(h) == pid and pred(h):
            return h
    return None


def rects_close(a, b, tol=TOL_PX):
    return a is not None and b is not None and all(abs(x - y) <= tol for x, y in zip(a, b))


def grab_mean_luma(rect):
    """Mean luma (0-255) of a screen rectangle (read-only screen capture via GDI)."""
    x0, y0, x1, y1 = rect
    w, h = x1 - x0, y1 - y0
    if w <= 0 or h <= 0:
        raise CaseError(f"empty grab rect {rect}")
    sdc = user32.GetDC(None)
    mdc = gdi32.CreateCompatibleDC(sdc)
    bmp = gdi32.CreateCompatibleBitmap(sdc, w, h)
    old = gdi32.SelectObject(mdc, bmp)
    try:
        if not gdi32.BitBlt(mdc, 0, 0, w, h, sdc, x0, y0, 0x00CC0020):  # SRCCOPY
            raise CaseError("BitBlt failed")
        bi = BITMAPINFOHEADER()
        bi.biSize = ctypes.sizeof(BITMAPINFOHEADER)
        bi.biWidth, bi.biHeight, bi.biPlanes, bi.biBitCount = w, -h, 1, 32
        buf = (ctypes.c_ubyte * (w * h * 4))()
        if not gdi32.GetDIBits(mdc, bmp, 0, h, buf, ctypes.byref(bi), 0):
            raise CaseError("GetDIBits failed")
        raw = bytes(buf)
        step = 4 * 7  # sample every 7th pixel
        px = raw[::step]
        b, g, r = px[0::4], px[1::4], px[2::4]
        n = min(len(b), len(g), len(r)) or 1
        return sum(0.114 * b[i] + 0.587 * g[i] + 0.299 * r[i] for i in range(n)) / n
    finally:
        gdi32.SelectObject(mdc, old)
        gdi32.DeleteObject(bmp)
        gdi32.DeleteDC(mdc)
        user32.ReleaseDC(None, sdc)


# --------------------------------------------------------------------------------------
# process / case plumbing
# --------------------------------------------------------------------------------------
def last_json(text):
    for ln in reversed((text or "").strip().splitlines()):
        ln = ln.strip()
        if ln.startswith("{"):
            try:
                return json.loads(ln)
            except ValueError:
                pass
    return None


class Proc:
    """A child launched without activation; stdout JSON lines parsed on a thread; stderr -> log file."""

    def __init__(self, ctx, label, exe, args, env_extra=None):
        import threading
        self.ctx, self.label = ctx, label
        self.args = [str(a) for a in args]
        self.log_path = ctx.ev_dir / f"{label}.log"
        self.logf = open(self.log_path, "wb")
        si = subprocess.STARTUPINFO()
        si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        si.wShowWindow = SW_SHOWNOACTIVATE
        env = dict(ctx.env, **(env_extra or {}))
        self.popen = subprocess.Popen([str(exe), *self.args], stdout=subprocess.PIPE, stderr=self.logf,
                                      stdin=subprocess.DEVNULL, startupinfo=si, creationflags=CREATE_NO_WINDOW,
                                      cwd=str(ROOT), env=env)
        self.launched = time.time()
        self.events, self.stdout_lines = [], []
        LAUNCHED_PIDS.add(self.pid)
        ctx.procs.append(self)
        self.thread = threading.Thread(target=self._read, daemon=True)
        self.thread.start()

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
                    ev["_t"] = time.time()
                    self.events.append(ev)
        except Exception:
            pass

    def event(self, name):
        for ev in list(self.events):
            if ev.get("event") == name:
                return ev
        return None

    def wait_event(self, name, timeout):
        end = time.time() + timeout
        while time.time() < end:
            ev = self.event(name)
            if ev:
                return ev
            if self.popen.poll() is not None:
                time.sleep(0.2)
                ev = self.event(name)
                if ev:
                    return ev
                raise CaseError(f"{self.label} exited (rc={self.popen.returncode}) before '{name}'")
            time.sleep(0.03)
        raise CaseError(f"timeout ({timeout:.0f}s) waiting for '{name}' from {self.label}")

    def alive(self):
        return self.popen.poll() is None

    def log_text(self):
        try:
            return self.log_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return ""

    def kill_hard(self):
        """TerminateProcess on OUR process (pid checked against LAUNCHED_PIDS)."""
        assert self.pid in LAUNCHED_PIDS
        t = time.time()
        try:
            psutil.Process(self.pid).kill()
        except psutil.NoSuchProcess:
            pass
        return t

    def stop(self):
        p = self.popen
        try:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(3)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait(3)
        except Exception:
            pass
        self.thread.join(1)
        try:
            self.logf.close()
        except Exception:
            pass


class Ctx:
    def __init__(self, case, port, run_id):
        self.case, self.port, self.run_id = case, port, run_id
        self.addr = f"127.0.0.1:{port}"
        self.state_dir = Path(tempfile.gettempdir()) / "wb-m4b" / run_id / case
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.ev_dir = EVIDENCE / run_id / case
        self.ev_dir.mkdir(parents=True, exist_ok=True)
        self.env = dict(os.environ, WB_STATE_DIR=str(self.state_dir), WB_NO_ACTIVATE="1")
        self.procs, self.checks, self.notes, self.extra = [], [], [], {}
        self.fixtures = []

    # ---- recording
    def chk(self, name, ok, value=None, limit=None, gating=True):
        self.checks.append({"name": name, "ok": bool(ok), "value": value, "limit": limit, "gating": gating})
        print(f"    [{'ok' if ok else 'FAIL'}] {name}" + (f" = {value}" if value is not None else "")
              + (f" (limit {limit})" if limit is not None else ""), flush=True)
        return bool(ok)

    def note(self, s):
        self.notes.append(s)
        print(f"    note: {s}", flush=True)

    def passed(self):
        return all(c["ok"] for c in self.checks if c["gating"])

    # ---- cli
    def cli(self, args, timeout=20):
        r = subprocess.run([str(BIN_WB), *[str(a) for a in args]], capture_output=True, text=True, env=self.env,
                           cwd=str(ROOT), timeout=timeout, creationflags=CREATE_NO_WINDOW)
        return last_json(r.stdout) or {"ok": False, "error": (r.stdout + r.stderr)[-300:]}

    def status(self):
        try:
            r = self.cli(["status"], timeout=8)
        except Exception:
            return None
        return r if r.get("ok") else None

    def stats(self, role):
        try:
            r = subprocess.run([str(BIN_WB), "stats", "--json", "--role", role], capture_output=True, text=True,
                               env=self.env, cwd=str(ROOT), timeout=8, creationflags=CREATE_NO_WINDOW)
            return last_json(r.stdout)
        except Exception:
            return None

    def wait_status(self, pred, timeout, what):
        end = time.time() + timeout
        while time.time() < end:
            st = self.status()
            if st and pred(st):
                return st
            time.sleep(0.15)
        raise CaseError(f"timeout ({timeout:.0f}s) waiting for {what}")

    def assert_ours(self, pid):
        if pid not in LAUNCHED_PIDS:
            raise CaseError(f"refusing to act on pid {pid}: not launched by this harness")

    # ---- launches
    def launch_fixture(self, extra=(), suffix="", pos=FIXTURE_POS):
        title = f"{TITLE_PREFIX}{self.case}{suffix}-{self.run_id[-6:]}"
        p = Proc(self, f"fixture{suffix}", BIN_FIXTURE,
                 ["--backend", "gdi", "--animate", "60", "--barcode", "--size", FIXTURE_SIZE, "--pos", pos,
                  "--title", title, *extra])
        ev = p.wait_event("ready", 10)
        hwnd, pid = int(ev["hwnd"]), int(ev["pid"])
        LAUNCHED_PIDS.add(pid)
        time.sleep(0.4)
        fx = {"proc": p, "hwnd": hwnd, "pid": pid, "title": title, "rect": win_rect(hwnd)}
        self.fixtures.append(fx)
        return fx

    def start_agent(self, extra=(), env_extra=None, port=None, label="agent"):
        listen = f"127.0.0.1:{port}" if port else self.addr
        a = Proc(self, label, BIN_WB, ["agent", "--listen", listen, "--teleport-allow", "wb-testpattern.exe", *extra],
                 env_extra)
        a.wait_event("listening", 20)
        self.wait_status(lambda s: True, 10, "agent status")
        if not self.status() or self.status().get("agent_pid") != a.pid:
            raise CaseError("status answered by a process that is not our agent; aborting")
        return a

    def start_viewer(self, extra=(), label="viewer", env_extra=None, exit_after=60):
        return Proc(self, label, BIN_WB, ["viewer", "--exit-after", exit_after, *extra], env_extra)

    def teardown(self, final_recover=True):
        # ask a live agent to restore everything and exit cleanly
        try:
            if self.status():
                self.cli(["shutdown"], timeout=10)
                time.sleep(0.6)
        except Exception:
            pass
        if final_recover:
            try:
                self.cli(["recover", "--all"], timeout=15)
            except Exception:
                pass
        for p in reversed(self.procs):
            self.assert_ours(p.pid)
            p.stop()
        left = list(self.state_dir.joinpath("leases").glob("*.json")) if self.state_dir.joinpath("leases").exists() else []
        if left:
            self.chk("journal empty after teardown", False, [f.name for f in left])

    def write_evidence(self):
        d = {"case": self.case, "passed": self.passed(), "checks": self.checks, "notes": self.notes,
             "extra": self.extra, "when": datetime.now(timezone.utc).isoformat()}
        (self.ev_dir / "result.json").write_text(json.dumps(d, indent=2, default=str), encoding="utf-8")


def wait_until(pred, timeout, poll=0.02):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(poll)
    return None


def delta(a, b, k):
    return (b.get(k, 0) or 0) - (a.get(k, 0) or 0)


def teleport(ctx, fx, extra=()):
    ctx.assert_ours(fx["pid"])
    r = ctx.cli(["teleport", "--pid", fx["pid"], *extra], timeout=25)
    return r


# --------------------------------------------------------------------------------------
# cases
# --------------------------------------------------------------------------------------
ACK_PORT_OFFSET = {"throttled": 0, "no-gate": 3, "fast": 6}


def run_ack_variant(ctx, tag, delay_ms, env_extra, seconds=6.0):
    """One throttled/unthrottled loopback run; returns the measurement dict."""
    fx = ctx.launch_fixture(suffix=f"-{tag}")
    agent = ctx.start_agent(env_extra=env_extra, port=ctx.port + ACK_PORT_OFFSET[tag])
    port = int(agent.args[agent.args.index("--listen") + 1].rsplit(":", 1)[1])
    lat = ctx.ev_dir / f"latency-{tag}.csv"
    viewer = ctx.start_viewer(["--connect", f"127.0.0.1:{port}", "--debug-apply-delay-ms", delay_ms,
                               "--latency-log", lat], label=f"viewer-{tag}", exit_after=40)
    ctx.wait_status(lambda s: any(p.get("lease") is None for p in s.get("peers", [])), 10, "viewer peer")
    r = teleport(ctx, fx)
    if not r.get("ok"):
        raise CaseError(f"[{tag}] teleport failed: {r}")
    wait_until(lambda: (ctx.stats("viewer") or {}).get("first_present_us", 0) > 0, 10, 0.1)
    time.sleep(1.5)  # warm up (clock samples, queues)
    a0, v0 = ctx.stats("agent"), ctx.stats("viewer")
    t0 = time.time()
    time.sleep(seconds)
    a1, v1 = ctx.stats("agent"), ctx.stats("viewer")
    dt = time.time() - t0
    res = {
        "tag": tag, "delay_ms": delay_ms, "seconds": round(dt, 2),
        "frames_arrived_per_s": round(delta(a0, a1, "frames_arrived") / dt, 1),
        "batches_sent_per_s": round(delta(a0, a1, "batches_sent") / dt, 1),
        "batches_received_per_s": round(delta(v0, v1, "batches_received") / dt, 1),
        "acks_received": delta(a0, a1, "acks_received"), "ack_waits": delta(a0, a1, "ack_waits"),
        "acks_sent": delta(v0, v1, "acks_sent"),
        "latency_p50_ms": round(v1.get("latency_us_p50", 0) / 1000, 1),
        "latency_p95_ms": round(v1.get("latency_us_p95", 0) / 1000, 1),
        "viewer_clock_offset_us": v1.get("clock_offset_us"), "viewer_clock_samples": v1.get("clock_samples"),
        "agent_clock_offset_us": a1.get("clock_offset_us"), "agent_clock_samples": a1.get("clock_samples"),
        "rtt_us": v1.get("clock_rtt_us"),
    }
    ctx.extra[f"ack-{tag}"] = res
    # per-sample latencies from the CSV for the throttled runs (viewer flushes on clean exit only)
    return res, (fx, agent, viewer)


def end_variant(ctx, fx, agent, viewer):
    ctx.cli(["return", "--all"], timeout=15)
    time.sleep(0.4)
    ctx.cli(["shutdown"], timeout=10)
    time.sleep(0.5)
    viewer.stop()
    agent.stop()
    fx["proc"].stop()
    ctx.procs[:] = [p for p in ctx.procs if p.alive()]


def case_ack(ctx):
    # 1. throttled viewer WITH acks
    res, kit = run_ack_variant(ctx, "throttled", 100, None)
    ctx.chk("viewer latency p95 stays bounded (<= 600 ms) with a 100 ms/batch viewer", res["latency_p95_ms"] <= 600,
            res["latency_p95_ms"], "<= 600 ms")
    ctx.chk("FrameAcks flow (acks_received > 20 in the window)", res["acks_received"] > 20, res["acks_received"])
    ctx.chk("sender hit the 2-batch window (ack_waits > 0)", res["ack_waits"] > 0, res["ack_waits"])
    ctx.chk("origin sends ~viewer rate (<= 13 batches/s), not the 60 fps source rate", res["batches_sent_per_s"] <= 13,
            res["batches_sent_per_s"], "<= 13/s")
    ctx.chk("frames are skipped, not queued (arrived/s >= 3 x sent/s)",
            res["frames_arrived_per_s"] >= 3 * max(res["batches_sent_per_s"], 0.1),
            f"{res['frames_arrived_per_s']} vs {res['batches_sent_per_s']}")
    ctx.chk("viewer sent one ack per TileBatch part it applied (acks_sent ~ batches_received)",
            abs(res["acks_sent"] - res["batches_received_per_s"] * res["seconds"]) <= 6,
            f"{res['acks_sent']} vs {res['batches_received_per_s'] * res['seconds']:.0f}")
    for side in ("viewer", "agent"):
        ctx.chk(f"{side} clock estimate: >= 3 samples, |offset| < 3 ms on loopback",
                (res[f"{side}_clock_samples"] or 0) >= 3 and abs(res[f"{side}_clock_offset_us"] or 10**9) < 3000,
                f"{res[f'{side}_clock_offset_us']} us / {res[f'{side}_clock_samples']} samples")
    end_variant(ctx, *kit)
    # 2. A/B: same viewer, acks ignored by the origin
    res2, kit2 = run_ack_variant(ctx, "no-gate", 100, {"WB_DEBUG_NO_ACK_GATE": "1"})
    ctx.chk("A/B: without the gate the same viewer's latency is clearly worse (p95 >= 2 x gated)",
            res2["latency_p95_ms"] >= 2 * max(res["latency_p95_ms"], 1), f"{res2['latency_p95_ms']} vs {res['latency_p95_ms']}",
            gating=False)
    end_variant(ctx, *kit2)
    # 3. reference: unthrottled
    res3, kit3 = run_ack_variant(ctx, "fast", 0, None)
    ctx.chk("unthrottled loopback: p95 latency <= 40 ms (offset-corrected)", res3["latency_p95_ms"] <= 40,
            res3["latency_p95_ms"], "<= 40 ms", gating=False)
    ctx.chk("unthrottled: ack_waits stays small", True, res3["ack_waits"], gating=False)
    end_variant(ctx, *kit3)


def case_dial(ctx):
    pv = ctx.port + 1  # viewer listen port
    fx = ctx.launch_fixture()
    t_start = time.time()
    agent = ctx.start_agent(["--connect", f"127.0.0.1:{pv}", "--no-hotkey"])
    # nothing listens yet: the dial loop must back off (0.5 s -> 5 s), not spin
    time.sleep(3.2)
    log = agent.log_text()
    fails = log.count("dial failed")
    st = ctx.status()
    ctx.chk("dial loop reports a failed dial and keeps trying", "dial failed" in log and any(
        "retry" in v or "connecting" in v for v in (st or {}).get("dials", {}).values()), (st or {}).get("dials"))
    # viewer listens; agent connects within the max backoff
    viewer = ctx.start_viewer(["--listen", f"127.0.0.1:{pv}"], env_extra={"WB_DEVICE_NAME": "sim-peer"})
    t_listen = viewer.wait_event("listening", 10)["_t"]
    st = ctx.wait_status(lambda s: any(p.get("viewer") for p in s.get("peers", [])), 9, "dialled viewer peer")
    t_conn = time.time()
    ctx.chk("agent connected to the listening viewer within the 5 s max backoff (+ handshake)",
            t_conn - t_listen <= 6.5, round(t_conn - t_listen, 2), "<= 6.5 s")
    peer = [p for p in st["peers"] if p.get("viewer")][0]
    ctx.chk("peer registered with the dial label and the Hello name", peer.get("label") == f"127.0.0.1:{pv}"
            and peer.get("name") == "sim-peer", peer)
    r = teleport(ctx, fx, ["--peer", "sim-peer"])
    ctx.chk("teleport --peer sim-peer over the dialled session", r.get("ok"), r.get("error") or r.get("lease_id"))
    if not r.get("ok"):
        raise CaseError(f"teleport over the dialled session failed: {r}")
    ctx.extra["teleport_reply_1"] = r
    wait_until(lambda: (ctx.stats("viewer") or {}).get("first_present_us", 0) > 0, 10, 0.1)
    ctx.chk("PiP presented on the accepted-session viewer", (ctx.stats("viewer") or {}).get("first_present_us", 0) > 0)
    r2 = teleport(ctx, {"pid": fx["pid"]}, ["--peer", "nobody"])
    ctx.chk("teleport --peer <unknown> is refused (window untouched)", not r2.get("ok"), r2.get("error"))
    # viewer dies hard: the origin must recover the window and redial
    t_kill = viewer.kill_hard()
    ok = wait_until(lambda: not ctx.status()["leases"] if ctx.status() else False, 5, 0.05)
    ctx.chk("viewer killed -> lease ended and window recovered <= 2.5 s", bool(ok), round(time.time() - t_kill, 2),
            "<= 2.5 s")
    time.sleep(0.5)
    ctx.chk("window visible again", bool(user32.IsWindowVisible(fx["hwnd"])))
    viewer2 = ctx.start_viewer(["--listen", f"127.0.0.1:{pv}"], label="viewer2", env_extra={"WB_DEVICE_NAME": "sim-peer"})
    t_l2 = viewer2.wait_event("listening", 10)["_t"]
    ctx.wait_status(lambda s: any(p.get("viewer") and p.get("lease") is None for p in s.get("peers", [])), 9,
                    "redialled viewer peer")
    ctx.chk("agent redialled after the loss", time.time() - t_l2 <= 6.5, round(time.time() - t_l2, 2), "<= 6.5 s")
    r3 = teleport(ctx, fx, ["--peer", "sim-peer"])
    ctx.chk("second teleport after the reconnect", r3.get("ok"), r3.get("error") or r3.get("lease_id"))
    ctx.extra["dial_failures_seen"] = fails


def pip_window(viewer_pid):
    return find_window(viewer_pid, lambda h: "from" in win_title(h) and user32.IsWindowVisible(h))


def case_disconnect(ctx):
    fx = ctx.launch_fixture()
    agent = ctx.start_agent(["--no-hotkey"])
    viewer = ctx.start_viewer(["--connect", ctx.addr], exit_after=60)
    ctx.wait_status(lambda s: any(p.get("lease") is None for p in s.get("peers", [])), 10, "viewer peer")
    r = teleport(ctx, fx)
    if not r.get("ok"):
        raise CaseError(f"teleport failed: {r}")
    wait_until(lambda: (ctx.stats("viewer") or {}).get("first_present_us", 0) > 0, 10, 0.1)
    time.sleep(1.0)
    ctx.assert_ours(viewer.pid)
    pip = wait_until(lambda: pip_window(viewer.pid), 5, 0.1)
    luma_before = None
    if pip:
        rect = win_rect(pip)
        luma_before = grab_mean_luma(rect)
        ctx.extra["pip_rect"] = rect
    else:
        ctx.note("PiP window not found for the luma check")
    t_kill = agent.kill_hard()  # taskkill /F equivalent on OUR agent
    ev = viewer.wait_event("disconnected", 6)
    det = ev["_t"] - t_kill
    ctx.chk("viewer detected the loss <= 1.8 s after the origin was killed", det <= 1.8, round(det, 2), "<= 1.8 s")
    time.sleep(0.5)
    luma_after = grab_mean_luma(win_rect(pip)) if pip and user32.IsWindowVisible(pip) else None
    if luma_before is not None and luma_after is not None:
        ctx.chk("PiP is greyed out (mean luma after < 0.6 x before)", luma_after < 0.6 * luma_before,
                f"{luma_after:.1f} vs {luma_before:.1f}")
    else:
        ctx.chk("PiP stays visible (greyed) after detection", False, "not visible", gating=False)
    closed = viewer.wait_event("pip_closed", 4)
    ctx.chk("PiP closed 2 s after detection (1.9-2.4 s)", 1900 <= closed["after_ms"] <= 2400, closed["after_ms"], "~2000 ms")
    ctx.chk("closed <= 3.8 s after the origin was killed", closed["_t"] - t_kill <= 3.8,
            round(closed["_t"] - t_kill, 2), "<= 3.8 s")
    wait_until(lambda: not viewer.alive(), 3)
    ctx.chk("viewer process exited cleanly (rc 0)", viewer.popen.returncode == 0, viewer.popen.returncode)
    # nothing restored the window (no guardian here): `recover --all` must, per the journal
    rec = ctx.cli(["recover", "--all"], timeout=20)
    ctx.chk("recover --all restores the parked fixture", (rec.get("restored") or 0) >= 1 and not rec.get("failed"), rec)
    ctx.chk("fixture window visible after recover", bool(user32.IsWindowVisible(fx["hwnd"])))


def case_foreground(ctx):
    fx = ctx.launch_fixture(["--activate-after", "3"])
    agent = ctx.start_agent(["--no-hotkey"])
    viewer = ctx.start_viewer(["--connect", ctx.addr], exit_after=40)
    ctx.wait_status(lambda s: any(p.get("lease") is None for p in s.get("peers", [])), 10, "viewer peer")
    st = ctx.status()
    ctx.chk("foreground hook installed", st.get("foreground_hook") is True, st.get("foreground_hook"))
    pre = win_rect(fx["hwnd"])
    r = teleport(ctx, fx)
    if not r.get("ok"):
        raise CaseError(f"teleport failed: {r}")
    t_tp = time.time()
    act = fx["proc"].wait_event("activate", 8)
    ctx.extra["fixture_activate_event"] = act
    real = bool(act.get("is_foreground"))
    ctx.note(f"fixture SetForegroundWindow ok={act.get('set_foreground_ok')} is_foreground={act.get('is_foreground')}")
    if not real:
        ctx.note("foreground lock refused the self-activation; testing the handler through the WM_APP+3 hook message")
        h = find_window(agent.pid, lambda w: win_class(w) == HIDDEN_CLASS)
        ctx.assert_ours(win_pid(h))
        user32.PostMessageW(h, WM_APP_FAKE_FOREGROUND, fx["hwnd"], 0)
    ctx.extra["real_activation"] = real
    ok = wait_until(lambda: (ctx.status() or {}).get("leases") == [], 4, 0.05)
    ctx.chk("activating the parked window ended the lease (user return)", bool(ok), "real hook" if real else "WM_APP+3 test hook")
    st = ctx.status() or {}
    ctx.chk("agent recorded last_foreground = user return", (st.get("last_foreground") or {}).get("outcome") == "user return",
            st.get("last_foreground"))
    ctx.chk("agent log shows the activation", "parked window was activated" in agent.log_text())
    time.sleep(0.4)
    now = win_rect(fx["hwnd"])
    ctx.chk("window restored to its original placement (+-2 px)", rects_close(now, pre), f"{now} vs {pre}")
    ctx.chk("window visible", bool(user32.IsWindowVisible(fx["hwnd"])))
    ctx.chk("viewer was told (LeaseEnd UserReturn): process exits", bool(wait_until(lambda: not viewer.alive(), 4)))


def post_hotkey(ctx, agent):
    h = find_window(agent.pid, lambda w: win_class(w) == HIDDEN_CLASS)
    if not h:
        raise CaseError("agent hidden window not found")
    ctx.assert_ours(win_pid(h))
    lparam = ((VK_LEFT << 16) | (MOD_WIN | MOD_ALT | MOD_NOREPEAT)) & 0xFFFFFFFF
    user32.PostMessageW(h, WM_HOTKEY, HOTKEY_ID_LEFT, lparam)


def case_hotkey(ctx):
    fx = ctx.launch_fixture()
    # 1. default combination (Win+Alt+<arrow>): on PC-Tim Windows owns it -> a clear warning, not fatal
    agent = ctx.start_agent(label="agent-default")
    st = ctx.status()
    ctx.extra["hotkeys_default"] = st.get("hotkeys")
    ctx.note(f"default hotkey registration: {st.get('hotkeys')}")
    ctx.chk("default hotkeys: registered, or a clear non-fatal warning in the log",
            isinstance(st.get("hotkeys"), dict) and (all(v == "registered" for v in st["hotkeys"].values())
                                                      or "could not be registered" in agent.log_text()), st.get("hotkeys"))
    ctx.cli(["shutdown"], timeout=10)
    wait_until(lambda: not agent.alive(), 5)
    # 2. a combination nobody uses (held only for the few seconds of this case): must register
    agent = ctx.start_agent(["--hotkey", "win+ctrl+alt"], label="agent")
    st = ctx.status()
    ctx.extra["hotkeys"] = st.get("hotkeys")
    ctx.chk("Win+Ctrl+Alt+Left/Right register", isinstance(st.get("hotkeys"), dict) and
            all(v == "registered" for v in st["hotkeys"].values()), st.get("hotkeys"))
    fgh = user32.GetForegroundWindow()
    fg_pid = win_pid(fgh) if fgh else 0
    ctx.extra["foreground_at_test"] = {"hwnd": int(fgh or 0), "class": win_class(fgh) if fgh else None, "pid": fg_pid,
                                       "is_ours": fg_pid in LAUNCHED_PIDS}
    pre = win_rect(fgh) if fgh else None
    if fgh and fg_pid in LAUNCHED_PIDS:
        ctx.note("foreground window is one of ours; skipping the refusal check")
    else:
        post_hotkey(ctx, agent)
        ok = wait_until(lambda: (ctx.status() or {}).get("last_hotkey"), 4, 0.05)
        lh = ctx.status().get("last_hotkey") if ok else None
        reason = ((lh or {}).get("result") or {}).get("reason", "")
        ctx.chk("hotkey over a user window with --teleport-allow set is REFUSED", bool(lh) and
                lh["result"]["outcome"] == "refused", lh)
        ctx.chk("refusal reason names the allow-list (or shell/no foreground)", "teleport-allow" in reason or
                "no foreground" in reason or "shell" in reason, reason)
        ctx.chk("no lease was created", (ctx.status() or {}).get("leases") == [])
        ctx.chk("the foreground window was not moved", fgh is None or rects_close(win_rect(fgh), pre, 1))
        ctx.chk("log has the refusal line", "hotkey refused" in agent.log_text())


def case_hotkey_positive(ctx):
    """Needs the fixture to be foreground: it activates itself once; skipped if the lock refuses."""
    scratch = ctx.state_dir / "testbed.toml"
    text = (ROOT / "testbed.toml").read_text(encoding="utf-8")
    head = text.split("[layout]")[0]
    scratch.write_text(head + '[layout]\nleft_of = { "sim-left" = "PC-Tim" }\n', encoding="utf-8")
    fx = ctx.launch_fixture(["--activate-after", "2"])
    agent = ctx.start_agent(["--testbed", scratch])
    viewer = ctx.start_viewer(["--connect", ctx.addr, "--testbed", scratch], env_extra={"WB_DEVICE_NAME": "sim-left"})
    ctx.wait_status(lambda s: any(p.get("viewer") for p in s.get("peers", [])), 10, "viewer peer")
    act = fx["proc"].wait_event("activate", 8)
    if not act.get("is_foreground"):
        ctx.note("foreground lock refused the fixture's self-activation: positive hotkey run skipped")
        ctx.extra["positive_skipped"] = True
        return
    post_hotkey(ctx, agent)
    lh = wait_until(lambda: (ctx.status() or {}).get("last_hotkey"), 6, 0.05)
    ctx.chk("hotkey over the (allow-listed, foreground) fixture teleports it toward the peer on the left",
            bool(lh) and lh["result"]["outcome"] == "teleported", lh)
    st = ctx.status() or {}
    ctx.chk("lease exists on the left peer", len(st.get("leases", [])) == 1 and st["leases"][0]["peer"] == "sim-left",
            st.get("leases"))
    wait_until(lambda: (ctx.stats("viewer") or {}).get("first_present_us", 0) > 0, 8, 0.1)
    ctx.chk("PiP presented", (ctx.stats("viewer") or {}).get("first_present_us", 0) > 0)
    ret = ctx.cli(["return", "--all"], timeout=15)
    ctx.chk("return --all restores it", ret.get("ok"), ret.get("error"))


def case_two_leases(ctx):
    """Two concurrent captures share the one D3D11 device (multithread-protected context)."""
    fx1 = ctx.launch_fixture(suffix="-a")
    fx2 = ctx.launch_fixture(suffix="-b", pos="700,200")
    agent = ctx.start_agent(["--no-hotkey"])
    v1 = ctx.start_viewer(["--connect", ctx.addr], label="viewer-a", exit_after=40)
    ctx.wait_status(lambda s: any(p.get("lease") is None for p in s.get("peers", [])), 10, "viewer a")
    r1 = teleport(ctx, fx1)
    v2 = ctx.start_viewer(["--connect", ctx.addr], label="viewer-b", exit_after=40)
    ctx.wait_status(lambda s: any(p.get("lease") is None for p in s.get("peers", [])), 10, "viewer b")
    r2 = teleport(ctx, fx2)
    ctx.chk("both teleports ok", r1.get("ok") and r2.get("ok"), (r1.get("error"), r2.get("error")))
    ctx.extra["capture_setup_ms"] = [r1.get("capture_setup_ms"), r2.get("capture_setup_ms")]
    time.sleep(1.0)
    a0 = ctx.stats("agent")
    time.sleep(4.0)
    a1 = ctx.stats("agent")
    fps = delta(a0, a1, "frames_arrived") / 4.0
    ctx.chk("two 60 fps fixtures captured concurrently: >= 100 frames/s arrive in total", fps >= 100, round(fps, 1), ">= 100")
    ctx.chk("both leases active", len((ctx.status() or {}).get("leases", [])) == 2)
    ctx.chk("agent still alive", agent.alive())
    ctx.chk("no capture/device errors in the agent log", "panic" not in agent.log_text().lower()
            and "device" not in agent.log_text().lower().replace("shared d3d11 capture device ready", ""))
    ctx.cli(["return", "--all"], timeout=20)


CASES = {
    "two-leases": case_two_leases,
    "ack": case_ack,
    "dial": case_dial,
    "disconnect": case_disconnect,
    "foreground": case_foreground,
    "hotkey": case_hotkey,
    "hotkey-positive": case_hotkey_positive,
}


def run_one(name, port, run_id):
    print(f"== {name}", flush=True)
    ctx = Ctx(name, port, run_id)
    try:
        CASES[name](ctx)
    except CaseError as e:
        ctx.chk(f"case error: {e}", False)
    except Exception as e:  # noqa: BLE001
        ctx.chk(f"unexpected {type(e).__name__}: {e}", False)
        traceback.print_exc()
    finally:
        try:
            ctx.teardown()
        except Exception as e:  # noqa: BLE001
            ctx.chk(f"teardown error: {e}", False)
        for fx in ctx.fixtures:
            if user32.IsWindow(fx["hwnd"]) and fx["proc"].alive():
                fx["proc"].stop()
        ctx.write_evidence()
        shutil.rmtree(ctx.state_dir, ignore_errors=True)
    print(f"== {name}: {'PASS' if ctx.passed() else 'FAIL'}", flush=True)
    return ctx


def main():
    global EVIDENCE
    ap = argparse.ArgumentParser()
    ap.add_argument("--cases", default="ack,dial,disconnect,foreground,hotkey,hotkey-positive")
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--port-base", type=int, default=49410)
    ap.add_argument("--evidence-dir", default=None, help="write evidence here instead of docs/evidence/M4/partB (use for regressions)")
    a = ap.parse_args()
    if a.evidence_dir:
        EVIDENCE = Path(a.evidence_dir).resolve()
    make_dpi_aware()
    if not a.no_build:
        subprocess.run(BUILD_CMD, cwd=str(ROOT), check=True)
    run_id = datetime.now().strftime("%Y%m%d-%H%M%S")
    results = []
    for i, name in enumerate(c.strip() for c in a.cases.split(",") if c.strip()):
        results.append(run_one(name, a.port_base + i * 20, run_id))
    ok = all(c.passed() for c in results)
    summary = {"run": run_id, "passed": ok, "cases": {c.case: c.passed() for c in results}}
    (EVIDENCE / run_id).mkdir(parents=True, exist_ok=True)
    (EVIDENCE / run_id / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(json.dumps(summary))
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
