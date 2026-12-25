#!/usr/bin/env python3
"""M2 acceptance harness for WindowBridge (Windows only; stdlib + ctypes + psutil).

Single-machine loopback: `windowbridge origin` captures a `wb-testpattern` fixture window,
`windowbridge viewer` shows it as a PiP. Cases (see docs/plans/M2.md, Acceptance):

  static   no bytes while static; viewer CPU < 0.5 % of the machine; GPU 3D delta <= 1 %
  caret    <= 2 tiles per blink, <= 2 KB/s payload
  animate  >= 55 fps delivered, p95 barcode latency <= 25 ms
  verify   VerifyHashes: viewer mirror bit-exact after settle

All processes are launched WITHOUT activation (SW_SHOWNOACTIVATE + CREATE_NO_WINDOW); the
harness never calls SetForegroundWindow/SetFocus/SendInput and never touches windows it did not
launch. Evidence goes to docs/evidence/M2/<case>/ plus docs/evidence/M2/summary.json.

Usage: python tools/m2_acceptance.py [--cases static,caret,animate,verify] [--no-build] [--port 49200]
Exit code 0 iff every requested case passes.
"""

import argparse
import atexit
import csv
import ctypes
import json
import math
import os
import shutil
import subprocess
import sys
import threading
import time
import traceback
from ctypes import wintypes
from datetime import datetime, timezone
from pathlib import Path

import psutil

# --------------------------------------------------------------------------------------
# Constants: adjust here if the windowbridge CLI / stats names change.
# --------------------------------------------------------------------------------------
ROOT = Path(__file__).resolve().parent.parent
EVIDENCE = ROOT / "docs" / "evidence" / "M2"
BIN_WB = ROOT / "target" / "release" / "windowbridge.exe"
BIN_FIXTURE = ROOT / "target" / "release" / "wb-testpattern.exe"
BUILD_CMD = ["cargo", "build", "--release", "-p", "wb-app", "-p", "wb-testkit"]

FIXTURE_SIZE = "1280x720"
FIXTURE_POS = "20,1340"

EV_READY = "ready"  # fixture stdout
EV_LISTENING = "listening"  # origin stdout
EV_FIRST_PRESENT = "first_present"  # viewer stdout (informational; polling uses stats)

# stats field names
S_PAYLOAD = "payload_bytes"
S_BATCHES = "batches_sent"
S_TILES = "tiles_sent"
S_FRAMES_ARRIVED = "frames_arrived"
S_FRAMES_DROPPED = "frames_dropped_unchanged"
S_SOCK_TX = "socket_bytes_tx"
S_FIRST_PRESENT = "first_present_us"
S_FRAMES_PRESENTED = "frames_presented"
S_VERIFY_OK = "verify_ok"
S_VERIFY_MISMATCH = "verify_mismatch"
S_VERIFY_SENT = "verify_sent"
S_LAT_P50 = "latency_us_p50"
S_LAT_P95 = "latency_us_p95"
S_FPS = "fps"
S_NOW_US = "now_us"

LATENCY_CSV_HEADER = ["counter", "barcode_us", "present_us", "latency_us"]

# thresholds
STATIC_WINDOW_S = 10.0
STATIC_BASELINE_S = 10.0
STATIC_WARMUP_S = 1.5
STATIC_MAX_VIEWER_CPU_PCT_ALL = 0.5
STATIC_MAX_GPU3D_DELTA = 1.0
STATIC_MAX_ENC_DELTA = 0.5
STATIC_MAX_ATTEMPTS = 3
CARET_WINDOW_S = 10.0
CARET_WARMUP_S = 1.5
CARET_MAX_TILES_PER_BLINK = 2.0
CARET_MAX_BYTES_PER_S = 2048.0
CARET_MIN_BATCHES = 15
ANIM_WARMUP_S = 2.0
ANIM_WINDOW_S = 10.0
ANIM_MIN_FPS = 55.0
ANIM_MAX_P95_US = 25000
VERIFY_ANIM_S = 3.0
VERIFY_SETTLE_S = 2.0
# Extra animation time covering fixture->origin->viewer startup, so ~VERIFY_ANIM_S of motion happens during the lease.
VERIFY_SETUP_S = 4.0
VERIFY_MIN_LIVE_S = 2.0
VERIFY_POLL_S = 8.0

VIEWER_EXIT_AFTER_DEFAULT = 28  # safety net: PiP closes itself (lifetime must stay <= 30 s)
VIEWER_EXIT_AFTER_ANIMATE = 22  # clean exit flushes latency.csv
READY_TIMEOUT_S = 10.0
LISTEN_TIMEOUT_S = 20.0
FIRST_PRESENT_TIMEOUT_S = 10.0
STATS_TIMEOUT_S = 8.0

SW_SHOWNOACTIVATE = 4
CASES_ALL = ["static", "caret", "animate", "verify"]

# --------------------------------------------------------------------------------------
# Win32 foreground probing (read-only)
# --------------------------------------------------------------------------------------
user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.GetForegroundWindow.restype = wintypes.HWND
user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
user32.GetWindowThreadProcessId.restype = wintypes.DWORD


def fg_info():
    h = user32.GetForegroundWindow()
    hwnd = int(h) if h else 0
    pid = 0
    name = None
    if hwnd:
        p = wintypes.DWORD(0)
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(p))
        pid = int(p.value)
        try:
            name = psutil.Process(pid).name()
        except Exception:
            name = None
    return {"hwnd": hwnd, "pid": pid, "process": name}


class FgMonitor(threading.Thread):
    """Samples GetForegroundWindow every 100 ms; records any change of the foreground hwnd."""

    def __init__(self, fixture_hwnd):
        super().__init__(daemon=True)
        self.fixture_hwnd = fixture_hwnd
        self.stop_evt = threading.Event()
        self.initial = fg_info()
        self.changes = []
        self.fixture_seen = False
        self.samples = 0

    def run(self):
        while not self.stop_evt.is_set():
            info = fg_info()
            self.samples += 1
            h = info["hwnd"]
            if h:  # 0 is a transient state during window switches; ignore it
                if self.fixture_hwnd and h == self.fixture_hwnd:
                    self.fixture_seen = True
                if not self.initial["hwnd"]:
                    self.initial = info
                elif h != self.initial["hwnd"] and (not self.changes or self.changes[-1]["hwnd"] != h):
                    self.changes.append({"t": time.time(), **info})
            self.stop_evt.wait(0.1)

    def finish(self):
        self.stop_evt.set()
        if self.is_alive():
            self.join(2)

    @property
    def disturbed(self):
        return bool(self.changes)


# --------------------------------------------------------------------------------------
# Helpers
# --------------------------------------------------------------------------------------
def now_iso():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


class CaseError(Exception):
    pass


class Results:
    def __init__(self):
        self.assertions = []

    def check(self, name, expected, actual, ok=None):
        if ok is None:
            ok = expected == actual
        self.assertions.append(
            {"name": name, "expected": expected, "actual": actual, "pass": bool(ok)}
        )
        print(f"    [{'PASS' if ok else 'FAIL'}] {name}: expected={expected!r} actual={actual!r}")
        return ok

    def info(self, name, expected, actual, ok):
        """Recorded like an assertion but non-gating (`gating: false`): context, not a verdict."""
        self.assertions.append(
            {"name": name, "expected": expected, "actual": actual, "pass": bool(ok), "gating": False}
        )
        print(f"    [INFO-{'PASS' if ok else 'FAIL'}] {name}: expected={expected!r} actual={actual!r}")
        return ok

    @property
    def passed(self):
        gating = [a for a in self.assertions if a.get("gating", True)]
        return bool(gating) and all(a["pass"] for a in gating)


def git_commit():
    try:
        r = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True, timeout=10,
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        s = r.stdout.strip()
        return s if r.returncode == 0 and s else None
    except Exception:
        return None


def pct_nearest_rank(values, p):
    if not values:
        return None
    v = sorted(values)
    k = max(1, math.ceil(p / 100.0 * len(v)))
    return v[k - 1]


def mean(xs):
    return sum(xs) / len(xs) if xs else None


def need(stats, key, role):
    if key not in stats:
        raise CaseError(f"{role} stats missing field '{key}'")
    return stats[key]


def sleep_until(deadline_wall, procs=()):
    """Sleep until wall-clock time `deadline_wall`, aborting early if a process died."""
    while True:
        rem = deadline_wall - time.time()
        if rem <= 0:
            return
        check_alive(procs)
        time.sleep(min(0.2, rem))


def check_alive(procs):
    for p in procs:
        if p is not None and p.popen.poll() is not None:
            raise CaseError(f"{p.label} exited unexpectedly (rc={p.popen.returncode})")


def tail(path, n=30):
    try:
        lines = Path(path).read_text(encoding="utf-8", errors="replace").splitlines()
        return "\n".join(lines[-n:])
    except Exception as e:
        return f"<cannot read {path}: {e}>"


# --------------------------------------------------------------------------------------
# Process management
# --------------------------------------------------------------------------------------
ALL_PROCS = []


class Proc:
    """A child process launched without activation; stdout lines parsed on a thread."""

    def __init__(self, att, label, exe, args, log_name):
        self.label = label
        self.args = [str(a) for a in args]
        self.log_path = att.dir / log_name
        self.stdout_path = att.dir / (Path(log_name).stem + ".stdout.jsonl")
        self.logf = open(self.log_path, "wb")
        si = subprocess.STARTUPINFO()
        si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        si.wShowWindow = SW_SHOWNOACTIVATE
        self.popen = subprocess.Popen(
            [str(exe), *self.args],
            stdout=subprocess.PIPE,
            stderr=self.logf,
            stdin=subprocess.DEVNULL,
            startupinfo=si,
            creationflags=subprocess.CREATE_NO_WINDOW,
            cwd=str(ROOT),
        )
        self.launched = time.time()
        self.events = []
        self.stdout_lines = []
        self.thread = threading.Thread(target=self._read, daemon=True)
        self.thread.start()
        ALL_PROCS.append(self)
        att.procs.append(self)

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
                time.sleep(0.2)  # let the reader drain
                for ev in list(self.events):
                    if ev.get("event") == name:
                        return ev
                raise CaseError(f"{self.label} exited (rc={self.popen.returncode}) before '{name}' event")
            if time.time() >= deadline:
                raise CaseError(f"timeout ({timeout:.0f}s) waiting for '{name}' event from {self.label}")
            time.sleep(0.05)

    def stop(self):
        """terminate -> wait 3 s -> kill. Returns True when the process is gone."""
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
        gone = p.poll() is not None
        self.thread.join(1)
        try:
            self.stdout_path.write_text("\n".join(self.stdout_lines) + "\n", encoding="utf-8")
        except Exception:
            pass
        try:
            self.logf.close()
        except Exception:
            pass
        return gone


def kill_everything():
    for p in ALL_PROCS:
        try:
            p.stop()
        except Exception:
            pass


atexit.register(kill_everything)


def get_stats(role, timeout=STATS_TIMEOUT_S):
    try:
        r = subprocess.run(
            [str(BIN_WB), "stats", "--json", "--role", role],
            capture_output=True, text=True, timeout=timeout, cwd=str(ROOT),
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
    except subprocess.TimeoutExpired:
        raise CaseError(f"`windowbridge stats --role {role}` timed out after {timeout}s")
    if r.returncode != 0:
        raise CaseError(
            f"`windowbridge stats --role {role}` rc={r.returncode}: {r.stderr.strip()[-300:]}"
        )
    lines = [ln for ln in r.stdout.splitlines() if ln.strip()]
    if not lines:
        raise CaseError(f"`windowbridge stats --role {role}` printed nothing")
    try:
        d = json.loads(lines[-1])
    except ValueError as e:
        raise CaseError(f"stats --role {role}: bad JSON ({e}): {lines[-1][:200]}")
    if not isinstance(d, dict):
        raise CaseError(f"stats --role {role}: not a JSON object")
    return d


def both_stats():
    return {"origin": get_stats("origin"), "viewer": get_stats("viewer")}


# --------------------------------------------------------------------------------------
# GPU sampling (nvidia-smi -lms 500). Rows are assigned to phases by their own timestamp.
# --------------------------------------------------------------------------------------
class GpuSampler:
    QUERY = "timestamp,utilization.gpu,utilization.encoder,utilization.decoder"

    def __init__(self, path):
        self.path = Path(path)
        self.rows = []  # (arrival_epoch, ts_epoch|None, ts_str, gpu, enc, dec)
        self.phases = []  # [name, t0, t1]
        self.proc = None
        self.thread = None
        self.error = None
        self.stopped = False

    def start(self):
        try:
            self.proc = subprocess.Popen(
                ["nvidia-smi", f"--query-gpu={self.QUERY}", "--format=csv,noheader,nounits", "-lms", "500"],
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL,
                creationflags=subprocess.CREATE_NO_WINDOW,
            )
        except Exception as e:
            self.error = f"cannot start nvidia-smi: {e}"
            return
        self.thread = threading.Thread(target=self._read, daemon=True)
        self.thread.start()

    def _read(self):
        try:
            for raw in iter(self.proc.stdout.readline, b""):
                parts = [x.strip() for x in raw.decode("utf-8", "replace").split(",")]
                if len(parts) < 4:
                    continue
                arrival = time.time()
                try:
                    ts = datetime.strptime(parts[0], "%Y/%m/%d %H:%M:%S.%f").timestamp()
                except ValueError:
                    ts = None

                def num(s):
                    try:
                        return float(s)
                    except ValueError:
                        return None

                self.rows.append((arrival, ts, parts[0], num(parts[1]), num(parts[2]), num(parts[3])))
        except Exception:
            pass

    def wait_first_sample(self, timeout=5.0):
        end = time.time() + timeout
        while time.time() < end and not self.rows:
            time.sleep(0.1)
        return bool(self.rows)

    def mark(self, name):
        now = time.time()
        if self.phases and self.phases[-1][2] is None:
            self.phases[-1][2] = now
        self.phases.append([name, now, None])

    def stop(self):
        if self.stopped:
            return
        self.stopped = True
        now = time.time()
        if self.phases and self.phases[-1][2] is None:
            self.phases[-1][2] = now
        if self.proc is not None:
            try:
                if self.proc.poll() is None:
                    self.proc.terminate()
                    try:
                        self.proc.wait(3)
                    except subprocess.TimeoutExpired:
                        self.proc.kill()
                        self.proc.wait(3)
            except Exception:
                pass
        if self.thread is not None:
            self.thread.join(1)
        with open(self.path, "w", newline="", encoding="utf-8") as f:
            w = csv.writer(f)
            w.writerow(["epoch_s", "phase", "nvsmi_timestamp", "utilization_gpu_pct",
                        "utilization_encoder_pct", "utilization_decoder_pct"])
            for arrival, ts, tstr, g, e, d in self.rows:
                t = ts if ts is not None else arrival
                w.writerow([f"{t:.3f}", self.phase_of(t), tstr,
                            "" if g is None else g, "" if e is None else e, "" if d is None else d])

    def phase_of(self, t):
        for name, t0, t1 in self.phases:
            if t0 <= t < (t1 if t1 is not None else float("inf")):
                return name
        return ""

    def means(self, phase):
        sel = [r for r in self.rows if self.phase_of(r[1] if r[1] is not None else r[0]) == phase]
        g = [r[3] for r in sel if r[3] is not None]
        e = [r[4] for r in sel if r[4] is not None]
        d = [r[5] for r in sel if r[5] is not None]
        return {"samples": len(sel), "gpu": mean(g), "encoder": mean(e), "decoder": mean(d)}


# --------------------------------------------------------------------------------------
# Per-attempt state and the shared launch pipeline
# --------------------------------------------------------------------------------------
class GpuEngineSampler:
    r"""Per-process GPU engine utilisation from the Windows PDH counters
    `\GPU Engine(pid_<PID>_..._engtype_<E>)\Utilization Percentage` (what Task Manager shows),
    sampled once per second by `typeperf`. Attributable to our processes, unlike the
    system-wide nvidia-smi numbers on a GPU the user is also using."""

    PATHS = [r"\GPU Engine(*engtype_3D)\Utilization Percentage",
             r"\GPU Engine(*engtype_VideoEncode)\Utilization Percentage"]

    def __init__(self, path, samples):
        self.path = Path(path)
        self.samples = samples
        self.proc = None
        self.error = None

    def start(self):
        try:
            self.proc = subprocess.Popen(
                ["typeperf", *self.PATHS, "-si", "1", "-sc", str(self.samples), "-f", "CSV", "-o", str(self.path), "-y"],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW)
        except OSError as e:
            self.error = str(e)

    def finish(self, timeout):
        if self.proc is None:
            return
        try:
            self.proc.wait(timeout)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.error = "typeperf timed out"

    def per_pid(self, pids):
        """{label: {"3D": mean %, "VideoEncode": mean %, "samples": n}} for the given {label: pid}."""
        import re
        out = {k: {"3D": None, "VideoEncode": None, "samples": 0} for k in pids}
        try:
            with open(self.path, newline="", encoding="utf-8", errors="replace") as f:
                rows = list(csv.reader(f))
        except OSError as e:
            self.error = self.error or str(e)
            return out
        if len(rows) < 2:
            return out
        cols = []
        for i, h in enumerate(rows[0][1:], start=1):
            mm = re.search(r"pid_(\d+)_.*engtype_(\w+)\)", h)
            if mm:
                cols.append((i, int(mm.group(1)), mm.group(2)))
        for label, pid in pids.items():
            for eng in ("3D", "VideoEncode"):
                per_sample = []
                for row in rows[1:]:
                    tot = 0.0
                    for i, cpid, ceng in cols:
                        if cpid == pid and ceng == eng and i < len(row):
                            try:
                                tot += float(row[i])
                            except ValueError:
                                pass
                    per_sample.append(tot)
                out[label][eng] = sum(per_sample) / len(per_sample) if per_sample else None
                out[label]["samples"] = len(per_sample)
        return out


class Attempt:
    def __init__(self, case, n, adir):
        self.case = case
        self.n = n
        self.dir = adir
        self.res = Results()
        self.notes = []
        self.procs = []
        self.fixture = self.origin = self.viewer = None
        self.fixture_hwnd = None
        self.fixture_pid = None
        self.t_fixture_ready = None
        self.t_first = None
        self.viewer_exit_after = None
        self.focus_changes = []
        self.fg = None
        self.gpu = None
        self.measure = {}
        self.extra = {}
        self.error = None
        self.disturbed = False
        self.gone = None
        self.summary = ""

    def note(self, s):
        self.notes.append(s)

    def focus_check(self, label, fg_before):
        """~1 s after a window appeared: did the foreground window change?"""
        fg_after = fg_info()
        if fg_after["hwnd"] and fg_after["hwnd"] != fg_before["hwnd"]:
            rec = {"launched": label, "before": fg_before, "after": fg_after,
                   "process_that_took_focus": fg_after["process"]}
            self.focus_changes.append(rec)
            self.note(f"FOCUS CHANGE at launch of {label}: foreground went from "
                      f"{fg_before['process']}(pid {fg_before['pid']}) to "
                      f"{fg_after['process']}(pid {fg_after['pid']})")

    def cleanup(self):
        if self.fg is not None:
            self.fg.finish()
        if self.gpu is not None:
            try:
                self.gpu.stop()
            except Exception as e:
                self.note(f"gpu sampler stop failed: {e}")
        # viewer first: keep PiP lifetime short
        order = [p for p in (self.viewer, self.origin, self.fixture) if p is not None]
        gone = True
        for p in order:
            gone = p.stop() and gone
        gone = all(p.popen.poll() is not None for p in self.procs) and gone
        self.gone = gone
        return gone


def start_pipeline(att, port, fixture_args, origin_extra=(), viewer_extra=(), viewer_exit_after=VIEWER_EXIT_AFTER_DEFAULT):
    """fixture -> ready -> origin -> listening -> viewer -> first present (stats poll)."""
    addr = f"127.0.0.1:{port}"
    title = f"wb-m2 {att.case}"

    fg0 = fg_info()
    att.fixture = Proc(att, "fixture", BIN_FIXTURE,
                       ["--backend", "gdi", "--size", FIXTURE_SIZE, "--pos", FIXTURE_POS,
                        "--title", title, *fixture_args], "fixture.log")
    ev = att.fixture.wait_event(EV_READY, READY_TIMEOUT_S)
    att.t_fixture_ready = time.time()
    att.fixture_pid = int(ev["pid"])
    att.fixture_hwnd = int(ev["hwnd"]) if ev.get("hwnd") else None
    time.sleep(1.0)
    att.focus_check("fixture", fg0)

    fg0 = fg_info()
    att.origin = Proc(att, "origin", BIN_WB,
                      ["origin", "--pid", att.fixture_pid, "--listen", addr, *origin_extra], "origin.log")
    lev = att.origin.wait_event(EV_LISTENING, LISTEN_TIMEOUT_S)
    att.extra["origin_listening_event"] = lev
    time.sleep(1.0)
    check_alive([att.fixture, att.origin])
    att.focus_check("origin", fg0)

    fg0 = fg_info()
    att.viewer_exit_after = viewer_exit_after
    att.viewer = Proc(att, "viewer", BIN_WB,
                      ["viewer", "--connect", addr, "--exit-after", viewer_exit_after, *viewer_extra],
                      "viewer.log")
    deadline = time.time() + FIRST_PRESENT_TIMEOUT_S
    fp = 0
    last_err = None
    while time.time() < deadline:
        check_alive([att.fixture, att.origin, att.viewer])
        try:
            fp = int(get_stats("viewer").get(S_FIRST_PRESENT, 0) or 0)
            if fp > 0:
                break
        except CaseError as e:
            last_err = str(e)
        time.sleep(0.2)
    if fp <= 0:
        raise CaseError(f"viewer {S_FIRST_PRESENT} still 0 after {FIRST_PRESENT_TIMEOUT_S:.0f}s"
                        + (f" (last stats error: {last_err})" if last_err else ""))
    t_first = fp / 1e6
    if abs(t_first - time.time()) > 60:
        att.note(f"first_present_us ({fp}) is far from local wall clock; using local detection time")
        t_first = time.time()
    att.t_first = t_first
    att.extra["first_present_us"] = fp
    att.extra["viewer_launch_to_first_present_s"] = round(t_first - att.viewer.launched, 3)
    sleep_until(t_first + 1.0, [att.fixture, att.origin, att.viewer])
    att.focus_check("viewer", fg0)


def cpu_snapshot(proc):
    p = psutil.Process(proc.pid)
    t = p.cpu_times()
    return time.perf_counter(), t.user + t.system


def cpu_pct(s0, s1):
    dw = s1[0] - s0[0]
    if dw <= 0:
        return {"pct_of_one_core": None, "pct_of_all_cores": None, "cpu_seconds": s1[1] - s0[1], "wall_s": dw}
    one = (s1[1] - s0[1]) / dw * 100.0
    return {"pct_of_one_core": one, "pct_of_all_cores": one / (os.cpu_count() or 1),
            "cpu_seconds": s1[1] - s0[1], "wall_s": dw}


def measure_window(att, seconds, phase, save_stats=True):
    """Stats before/after, CPU deltas for viewer+origin, foreground and GPU phase marking."""
    procs = [att.fixture, att.origin, att.viewer]
    fg = FgMonitor(att.fixture_hwnd)
    att.fg = fg
    fg.start()
    if att.gpu is not None:
        att.gpu.mark(phase)
    before = both_stats()
    cpu0 = {"viewer": cpu_snapshot(att.viewer), "origin": cpu_snapshot(att.origin)}
    t0 = time.time()
    perf0 = time.perf_counter()
    sleep_until(t0 + seconds, procs)
    cpu1 = {"viewer": cpu_snapshot(att.viewer), "origin": cpu_snapshot(att.origin)}
    t1 = time.time()
    after = both_stats()
    if att.gpu is not None:
        att.gpu.mark("after")
    fg.finish()
    check_alive(procs)
    if save_stats:
        (att.dir / "stats-before.json").write_text(json.dumps(before, indent=2), encoding="utf-8")
        (att.dir / "stats-after.json").write_text(json.dumps(after, indent=2), encoding="utf-8")
    att.disturbed = fg.disturbed
    m = {
        "window_s": time.perf_counter() - perf0,
        "t0_wall_us": int(t0 * 1e6),
        "t1_wall_us": int(t1 * 1e6),
        "before": before,
        "after": after,
        "cpu": {"viewer": cpu_pct(cpu0["viewer"], cpu1["viewer"]),
                "origin": cpu_pct(cpu0["origin"], cpu1["origin"])},
        "foreground": {
            "initial": fg.initial, "changes": fg.changes, "samples": fg.samples,
            "fixture_hwnd_ever_foreground": fg.fixture_seen, "disturbed": fg.disturbed,
        },
    }
    att.measure = m
    return m


def delta(m, role, key):
    return need(m["after"][role], key, role) - need(m["before"][role], key, role)


def stats_dt(m):
    """Window duration from the origin's own clock when available, else local."""
    try:
        d = (m["after"]["origin"][S_NOW_US] - m["before"]["origin"][S_NOW_US]) / 1e6
        if d > 0:
            return d
    except (KeyError, TypeError):
        pass
    return m["window_s"]


# --------------------------------------------------------------------------------------
# Cases
# --------------------------------------------------------------------------------------
def fmt(x, nd=3):
    return "n/a" if x is None else (f"{x:.{nd}f}" if isinstance(x, float) else str(x))


def gpu_sd(sampler, phase):
    """Population standard deviation of utilization.gpu in a phase (noise level of the shared GPU)."""
    sel = [r for r in sampler.rows if sampler.phase_of(r[1] if r[1] is not None else r[0]) == phase]
    vals = [r[3] for r in sel if r[3] is not None]
    if len(vals) < 2:
        return None
    mu = sum(vals) / len(vals)
    return (sum((x - mu) ** 2 for x in vals) / len(vals)) ** 0.5


def body_static(att, port):
    r = att.res
    att.gpu = GpuSampler(att.dir / "nvidia-smi.csv")
    att.gpu.start()
    if not att.gpu.wait_first_sample(5.0):
        att.note(f"nvidia-smi produced no samples ({att.gpu.error or 'no output in 5 s'})")
    att.gpu.mark("baseline")
    time.sleep(STATIC_BASELINE_S)
    att.gpu.mark("setup")
    start_pipeline(att, port, ["--static"], viewer_exit_after=VIEWER_EXIT_AFTER_DEFAULT)
    sleep_until(att.t_first + STATIC_WARMUP_S, [att.fixture, att.origin, att.viewer])
    eng = GpuEngineSampler(att.dir / "gpu-engines.csv", int(STATIC_WINDOW_S))
    eng.start()
    m = measure_window(att, STATIC_WINDOW_S, "window")
    att.gpu.stop()
    eng.finish(15)
    per = eng.per_pid({"viewer": att.viewer.pid, "origin": att.origin.pid})
    m["gpu_engines"] = {"per_process": per, "error": eng.error}
    have = all(per[k]["samples"] for k in per)
    ours_3d = sum((per[k]["3D"] or 0.0) for k in per) if have else None
    ours_enc = sum((per[k]["VideoEncode"] or 0.0) for k in per) if have else None
    base = att.gpu.means("baseline")
    win = att.gpu.means("window")
    base_sd = gpu_sd(att.gpu, "baseline")
    win_sd = gpu_sd(att.gpu, "window")

    dpayload = delta(m, "origin", S_PAYLOAD)
    dbatches = delta(m, "origin", S_BATCHES)
    dtiles = delta(m, "origin", S_TILES)
    vcpu = m["cpu"]["viewer"]
    ocpu = m["cpu"]["origin"]
    gpu_delta = None if base["gpu"] is None or win["gpu"] is None else win["gpu"] - base["gpu"]
    enc_delta = None if base["encoder"] is None or win["encoder"] is None else win["encoder"] - base["encoder"]
    m["gpu"] = {"baseline": base, "window": win, "gpu3d_delta": gpu_delta, "encoder_delta": enc_delta}
    m["origin_deltas"] = {
        "payload_bytes": dpayload, "batches_sent": dbatches, "tiles_sent": dtiles,
        "socket_bytes_tx": delta(m, "origin", S_SOCK_TX) if S_SOCK_TX in m["after"]["origin"] else None,
        "frames_arrived": delta(m, "origin", S_FRAMES_ARRIVED) if S_FRAMES_ARRIVED in m["after"]["origin"] else None,
        "frames_dropped_unchanged": delta(m, "origin", S_FRAMES_DROPPED) if S_FRAMES_DROPPED in m["after"]["origin"] else None,
    }

    r.check("origin delta payload_bytes == 0", 0, dpayload)
    r.check("origin delta batches_sent == 0", 0, dbatches)
    v = vcpu["pct_of_all_cores"]
    r.check(f"viewer CPU % of all cores < {STATIC_MAX_VIEWER_CPU_PCT_ALL}",
            f"< {STATIC_MAX_VIEWER_CPU_PCT_ALL}", None if v is None else round(v, 4),
            ok=v is not None and v < STATIC_MAX_VIEWER_CPU_PCT_ALL)
    r.check(f"GPU 3D engine utilisation of viewer+origin (per-process PDH counters) <= {STATIC_MAX_GPU3D_DELTA} %",
            f"<= {STATIC_MAX_GPU3D_DELTA}", None if ours_3d is None else round(ours_3d, 3),
            ok=ours_3d is not None and ours_3d <= STATIC_MAX_GPU3D_DELTA)
    r.check("video encode engine utilisation of viewer+origin == 0 %", 0.0,
            None if ours_enc is None else round(ours_enc, 3), ok=ours_enc is not None and ours_enc == 0.0)
    # System-wide nvidia-smi deltas: recorded, not gating -- on this shared GPU the user's own load
    # (~50 % 3D, ~8 % NVENC, drifting by several %) dominates them (see notes.md).
    r.info(f"system-wide GPU 3D delta, nvidia-smi (window mean - baseline mean) <= {STATIC_MAX_GPU3D_DELTA}",
           f"<= {STATIC_MAX_GPU3D_DELTA}", None if gpu_delta is None else round(gpu_delta, 3),
           ok=gpu_delta is not None and gpu_delta <= STATIC_MAX_GPU3D_DELTA)
    r.info(f"system-wide encoder delta, nvidia-smi <= {STATIC_MAX_ENC_DELTA}",
           f"<= {STATIC_MAX_ENC_DELTA}", None if enc_delta is None else round(enc_delta, 3),
           ok=enc_delta is not None and enc_delta <= STATIC_MAX_ENC_DELTA)
    r.check("foreground window unchanged during window", True, not att.disturbed)

    att.summary = (f"dpayload={dpayload} dbatches={dbatches} viewerCPU={fmt(v)}%(all cores) "
                   f"ours3D={fmt(ours_3d, 3)}% oursEnc={fmt(ours_enc, 3)}% "
                   f"sys gpu3dDelta={fmt(gpu_delta, 2)} encDelta={fmt(enc_delta, 2)} "
                   f"disturbed={att.disturbed}")
    att.note("## static")
    att.note(f"- Window: {m['window_s']:.2f} s starting {STATIC_WARMUP_S} s after first present; counters are after-before deltas.")
    att.note(f"- origin deltas: payload_bytes={dpayload}, batches_sent={dbatches}, tiles_sent={dtiles}, "
             f"socket_bytes_tx={m['origin_deltas']['socket_bytes_tx']}, "
             f"frames_arrived={m['origin_deltas']['frames_arrived']}, "
             f"frames_dropped_unchanged={m['origin_deltas']['frames_dropped_unchanged']}")
    att.note("- Viewer CPU: psutil Process.cpu_times() (GetProcessTimes) user+kernel delta over wall delta. "
             f"The 0.5 % threshold applies to % of ALL cores (÷ os.cpu_count() = {os.cpu_count()}).")
    att.note(f"  - viewer: {fmt(vcpu['pct_of_one_core'], 4)} % of one core, {fmt(vcpu['pct_of_all_cores'], 4)} % of all cores "
             f"({vcpu['cpu_seconds']:.4f} CPU-s in {vcpu['wall_s']:.2f} s)")
    att.note(f"  - origin (informational): {fmt(ocpu['pct_of_one_core'], 4)} % of one core, "
             f"{fmt(ocpu['pct_of_all_cores'], 4)} % of all cores")
    att.note("- GPU: `nvidia-smi --query-gpu=... -lms 500` sampled in the background (nvidia-smi.csv, `phase` column: "
             "baseline = 10 s before anything was launched, window = measurement window).")
    att.note(f"  - baseline means: gpu={fmt(base['gpu'], 2)} % enc={fmt(base['encoder'], 2)} % dec={fmt(base['decoder'], 2)} % "
             f"({base['samples']} samples)")
    att.note(f"  - window means:   gpu={fmt(win['gpu'], 2)} % enc={fmt(win['encoder'], 2)} % dec={fmt(win['decoder'], 2)} % "
             f"({win['samples']} samples)")
    att.note(f"  - sample standard deviation of utilization.gpu: baseline {fmt(base_sd, 2)}, window {fmt(win_sd, 2)} "
             "(the user's own GPU load; the system-wide deltas are recorded but not gating)")
    att.note("- GPU attributable to WindowBridge (gating): per-process PDH counters `\\GPU Engine(pid_*_engtype_3D / "
             "_engtype_VideoEncode)\\Utilization Percentage` via `typeperf -si 1` during the window (gpu-engines.csv), "
             "summed over each process's engines: " + "; ".join(
                 f"{k}: 3D {fmt(v_['3D'], 3)} %, VideoEncode {fmt(v_['VideoEncode'], 3)} % ({v_['samples']} samples)"
                 for k, v_ in per.items()) + (f" (error: {eng.error})" if eng.error else ""))
    att.note("  - Our app uses no NVENC in M2, so the encoder delta must be ~0. If the ABSOLUTE encoder numbers above are "
             "non-zero, something else on this PC (e.g. recording/streaming software) is using NVENC; the delta is what is asserted.")
    fgm = m["foreground"]
    att.note(f"- Foreground sampled every 100 ms ({fgm['samples']} samples): disturbed={fgm['disturbed']}, "
             f"fixture hwnd ever foreground={fgm['fixture_hwnd_ever_foreground']}")
    for c in fgm["changes"]:
        att.note(f"  - foreground changed to {c['process']} (pid {c['pid']}, hwnd {c['hwnd']})")


def body_caret(att, port):
    r = att.res
    att.gpu = GpuSampler(att.dir / "nvidia-smi.csv")
    att.gpu.start()
    start_pipeline(att, port, ["--caret"], viewer_exit_after=VIEWER_EXIT_AFTER_DEFAULT)
    sleep_until(att.t_first + CARET_WARMUP_S, [att.fixture, att.origin, att.viewer])
    m = measure_window(att, CARET_WINDOW_S, "window")
    att.gpu.stop()
    dt = stats_dt(m)
    dpayload = delta(m, "origin", S_PAYLOAD)
    dbatches = delta(m, "origin", S_BATCHES)
    dtiles = delta(m, "origin", S_TILES)
    tiles_per_blink = dtiles / dbatches if dbatches > 0 else None
    rate = dpayload / dt
    bytes_per_blink = dpayload / dbatches if dbatches > 0 else None
    m["derived"] = {"dt_s": dt, "tiles_per_blink": tiles_per_blink, "payload_bytes_per_s": rate,
                    "bytes_per_blink": bytes_per_blink, "dpayload": dpayload, "dbatches": dbatches, "dtiles": dtiles}
    m["gpu"] = {"window": att.gpu.means("window")}

    r.check(f"tiles per blink (dtiles/dbatches) <= {CARET_MAX_TILES_PER_BLINK}",
            f"<= {CARET_MAX_TILES_PER_BLINK}", None if tiles_per_blink is None else round(tiles_per_blink, 3),
            ok=tiles_per_blink is not None and tiles_per_blink <= CARET_MAX_TILES_PER_BLINK)
    r.check(f"payload rate <= {CARET_MAX_BYTES_PER_S:.0f} B/s", f"<= {CARET_MAX_BYTES_PER_S:.0f}",
            round(rate, 1), ok=rate <= CARET_MAX_BYTES_PER_S)
    r.check(f"sanity: delta batches_sent >= {CARET_MIN_BATCHES} (caret actually blinked)",
            f">= {CARET_MIN_BATCHES}", dbatches, ok=dbatches >= CARET_MIN_BATCHES)
    r.check("foreground window unchanged during window (informational, no retry)", True, not att.disturbed,
            ok=True)

    att.summary = (f"tiles/blink={fmt(tiles_per_blink, 2)} rate={rate:.0f}B/s bytes/blink={fmt(bytes_per_blink, 1)} "
                   f"dbatches={dbatches}")
    att.note("## caret")
    att.note(f"- Window {dt:.2f} s (origin clock). dtiles={dtiles}, dbatches={dbatches}, dpayload={dpayload} B")
    att.note(f"- tiles per blink = dtiles/dbatches = {fmt(tiles_per_blink, 3)}; payload rate = {rate:.1f} B/s; "
             f"bytes per blink = {fmt(bytes_per_blink, 1)}")
    att.note(f"- Viewer CPU: {fmt(m['cpu']['viewer']['pct_of_all_cores'], 4)} % of all cores "
             f"({fmt(m['cpu']['viewer']['pct_of_one_core'], 4)} % of one core); origin "
             f"{fmt(m['cpu']['origin']['pct_of_all_cores'], 4)} % of all cores (informational)")
    fgm = m["foreground"]
    att.note(f"- Foreground disturbed={fgm['disturbed']}, fixture hwnd ever foreground={fgm['fixture_hwnd_ever_foreground']}")
    for c in fgm["changes"]:
        att.note(f"  - foreground changed to {c['process']} (pid {c['pid']})")


def read_latency_csv(path):
    rows = []
    with open(path, newline="", encoding="utf-8") as f:
        rd = csv.reader(f)
        header = next(rd, None)
        # Extra trailing columns (latency breakdown) are allowed.
        if header is None or [h.strip() for h in header[:len(LATENCY_CSV_HEADER)]] != LATENCY_CSV_HEADER:
            raise CaseError(f"latency.csv header is {header!r}, expected {LATENCY_CSV_HEADER!r}")
        for row in rd:
            if len(row) < 4:
                continue
            try:
                rows.append(tuple(int(float(x)) for x in row[:4]))
            except ValueError:
                continue
    return rows


def body_animate(att, port):
    r = att.res
    att.gpu = GpuSampler(att.dir / "nvidia-smi.csv")
    att.gpu.start()
    csv_path = att.dir / "latency.csv"
    start_pipeline(att, port, ["--animate", "60", "--barcode"],
                   viewer_extra=["--latency-log", csv_path],
                   viewer_exit_after=VIEWER_EXIT_AFTER_ANIMATE)
    sleep_until(att.t_first + ANIM_WARMUP_S, [att.fixture, att.origin, att.viewer])
    remaining = att.viewer.launched + VIEWER_EXIT_AFTER_ANIMATE - time.time()
    if remaining < ANIM_WINDOW_S + 2:
        raise CaseError(f"viewer would exit (--exit-after {VIEWER_EXIT_AFTER_ANIMATE}) before the window "
                        f"ends: only {remaining:.1f} s left (first present was slow)")
    m = measure_window(att, ANIM_WINDOW_S, "window")
    att.gpu.stop()
    # The viewer writes latency.csv through a LineWriter (flushed per row), so it can be stopped
    # right away: keeps the PiP lifetime ~13 s instead of waiting for --exit-after.
    att.viewer.stop()
    if not csv_path.exists():
        raise CaseError("latency.csv was not written by the viewer")
    rows = read_latency_csv(csv_path)
    w0, w1 = m["t0_wall_us"], m["t1_wall_us"]
    inwin = [x for x in rows if w0 <= x[2] <= w1]
    counters = {x[0] for x in inwin}
    secs = (w1 - w0) / 1e6
    fps = len(counters) / secs
    lats = [x[3] for x in inwin]
    p50 = pct_nearest_rank(lats, 50)
    p95 = pct_nearest_rank(lats, 95)
    s_after = m["after"]["viewer"]
    dt = stats_dt(m)
    dpres = delta(m, "viewer", S_FRAMES_PRESENTED)
    m["derived"] = {
        "csv_rows_total": len(rows), "csv_rows_in_window": len(inwin), "distinct_counters": len(counters),
        "window_s": secs, "delivered_fps_csv": fps, "latency_us_p50_csv": p50, "latency_us_p95_csv": p95,
        "stats_latency_us_p50": s_after.get(S_LAT_P50), "stats_latency_us_p95": s_after.get(S_LAT_P95),
        "stats_fps": s_after.get(S_FPS), "frames_presented_per_s": dpres / dt if dt > 0 else None,
        "delta_frames_presented": dpres,
    }
    m["gpu"] = {"window": att.gpu.means("window")}
    bd = latency_breakdown(csv_path, w0, w1)
    m["derived"]["breakdown_us"] = bd

    r.check("latency.csv has rows inside the window", "> 0", len(inwin), ok=len(inwin) > 0)
    r.check(f"delivered fps (distinct counters / window s) >= {ANIM_MIN_FPS:.0f}", f">= {ANIM_MIN_FPS:.0f}",
            round(fps, 2), ok=fps >= ANIM_MIN_FPS)
    r.check(f"latency p95 <= {ANIM_MAX_P95_US} us", f"<= {ANIM_MAX_P95_US}", p95,
            ok=p95 is not None and p95 <= ANIM_MAX_P95_US)
    att.summary = (f"fps={fps:.1f} p50={fmt(p50)}us p95={fmt(p95)}us "
                   f"stats(p50={s_after.get(S_LAT_P50)} p95={s_after.get(S_LAT_P95)} fps={s_after.get(S_FPS)}) "
                   f"dpresented/s={fmt(m['derived']['frames_presented_per_s'], 1)}")
    att.note("## animate")
    att.note(f"- Window {secs:.2f} s ({ANIM_WARMUP_S} s warm-up after first present). latency.csv rows total {len(rows)}, "
             f"in window {len(inwin)}, distinct counters {len(counters)}")
    att.note(f"- Delivered fps (CSV) = {fps:.2f}; latency p50 = {fmt(p50)} us, p95 = {fmt(p95)} us (nearest-rank, barcode clock = same machine wall clock)")
    att.note(f"- Stats-reported: p50={s_after.get(S_LAT_P50)} us p95={s_after.get(S_LAT_P95)} us fps={s_after.get(S_FPS)}; "
             f"delta frames_presented/dt = {fmt(m['derived']['frames_presented_per_s'], 2)}/s")
    att.note(f"- Viewer CPU {fmt(m['cpu']['viewer']['pct_of_all_cores'], 3)} % of all cores; origin "
             f"{fmt(m['cpu']['origin']['pct_of_all_cores'], 3)} %")
    if bd:
        att.note("- Latency breakdown (p50 / p95 us, window rows): " + "; ".join(
            f"{k} {v['p50']} / {v['p95']}" for k, v in bd.items()))
        att.note("  render->capture = fixture paint + wait for the next DWM composition (0-16.7 ms at 60 Hz, "
                 "depends on the fixture-vs-vsync phase of this run) + WGC delivery + readback; "
                 "capture->present = WindowBridge pipeline (diff, encode, QUIC, decode, upload, present).")


def latency_breakdown(path, w0, w1):
    """p50/p95 per stage from the viewer's extra CSV columns (capture_us, applied_us, upload_us)."""
    rows = []
    with open(path, newline="", encoding="utf-8") as f:
        rd = csv.reader(f)
        header = [h.strip() for h in next(rd, [])]
        need_cols = ["barcode_us", "present_us", "capture_us", "applied_us", "upload_us"]
        if not all(c in header for c in need_cols):
            return None
        ix = {c: header.index(c) for c in need_cols}
        for row in rd:
            try:
                v = {c: int(row[i]) for c, i in ix.items()}
            except (ValueError, IndexError):
                continue
            if w0 <= v["present_us"] <= w1 and v["capture_us"] > 0:
                rows.append(v)
    if not rows:
        return None
    stages = {
        "render->capture": [v["capture_us"] - v["barcode_us"] for v in rows],
        "capture->applied": [v["applied_us"] - v["capture_us"] for v in rows],
        "applied->upload": [v["upload_us"] - v["applied_us"] for v in rows],
        "upload->present": [v["present_us"] - v["upload_us"] for v in rows],
        "capture->present": [v["present_us"] - v["capture_us"] for v in rows],
    }
    return {k: {"p50": pct_nearest_rank(x, 50), "p95": pct_nearest_rank(x, 95)} for k, x in stages.items()}


def body_verify(att, port):
    r = att.res
    att.gpu = GpuSampler(att.dir / "nvidia-smi.csv")
    att.gpu.start()
    anim_for = VERIFY_ANIM_S + VERIFY_SETUP_S
    start_pipeline(att, port, ["--animate", "60", "--barcode", "--animate-for", f"{anim_for:g}"],
                   origin_extra=["--verify"], viewer_exit_after=VIEWER_EXIT_AFTER_DEFAULT)
    procs = [att.fixture, att.origin, att.viewer]
    att.gpu.mark("window")
    before = both_stats()
    anim_end = att.t_fixture_ready + anim_for
    anim_over_before_first = anim_end < att.t_first
    live_s = anim_end - att.t_first
    settle_at = max(att.t_first, anim_end) + VERIFY_SETTLE_S
    sleep_until(settle_at, procs)
    deadline = time.time() + VERIFY_POLL_S
    after = None
    while True:
        check_alive(procs)
        after = both_stats()
        if need(after["viewer"], S_VERIFY_OK, "viewer") >= 1 or time.time() >= deadline:
            break
        time.sleep(0.5)
    att.gpu.mark("after")
    att.gpu.stop()
    (att.dir / "stats-before.json").write_text(json.dumps(before, indent=2), encoding="utf-8")
    (att.dir / "stats-after.json").write_text(json.dumps(after, indent=2), encoding="utf-8")
    att.measure = {"before": before, "after": after, "animation_ended_before_first_present": anim_over_before_first}
    vok = need(after["viewer"], S_VERIFY_OK, "viewer")
    vmm = need(after["viewer"], S_VERIFY_MISMATCH, "viewer")
    osent = need(after["origin"], S_VERIFY_SENT, "origin")
    r.check("viewer verify_ok >= 1", ">= 1", vok, ok=vok >= 1)
    r.check("viewer verify_mismatch == 0", 0, vmm)
    r.check("origin verify_sent >= 1", ">= 1", osent, ok=osent >= 1)
    r.check(f"animation ran >= {VERIFY_MIN_LIVE_S:g} s during the lease (MOTION + settle exercised)",
            f">= {VERIFY_MIN_LIVE_S:g}", round(live_s, 2), ok=live_s >= VERIFY_MIN_LIVE_S)
    nb = need(after["origin"], S_BATCHES, "origin")
    r.check("origin batches_sent >= 60 (animation streamed before the freeze)", ">= 60", nb, ok=nb >= 60)
    att.extra["animation_s_during_lease"] = round(live_s, 3)
    att.summary = f"verify_ok={vok} verify_mismatch={vmm} origin_verify_sent={osent} live_s={live_s:.2f} batches={nb}"
    att.note("## verify")
    att.note(f"- Fixture animates {anim_for:g} s from its ready line (t={att.t_fixture_ready:.3f}), then keeps the last frame. "
             f"Waited until max(first present, animation end) + {VERIFY_SETTLE_S:g} s, then polled up to {VERIFY_POLL_S:g} s for verify_ok >= 1.")
    if anim_over_before_first:
        att.note("- NOTE: the 3 s animation had already finished before the viewer's first present "
                 "(origin/viewer startup takes longer), so VerifyHashes ran against the settled final frame.")
    att.note(f"- viewer verify_ok={vok} verify_mismatch={vmm}; origin verify_sent={osent}")


CASE_TABLE = {
    "static": (body_static, STATIC_MAX_ATTEMPTS),
    "caret": (body_caret, 1),
    "animate": (body_animate, 1),
    "verify": (body_verify, 1),
}
CASE_FILES = ["result.json", "notes.md", "stats-before.json", "stats-after.json", "nvidia-smi.csv",
              "origin.log", "viewer.log", "fixture.log", "latency.csv", "origin.stdout.jsonl",
              "viewer.stdout.jsonl", "fixture.stdout.jsonl", "gpu-engines.csv"]


def build_notes(case, final, attempts, passed):
    L = [f"# M2 acceptance: {case} ({'PASS' if passed else 'FAIL'})", ""]
    L.append(f"- Attempts: {len(attempts)} (static retries when the foreground window changes during the window).")
    for a in attempts:
        L.append(f"  - attempt {a['attempt']}: disturbed={a['disturbed']} error={a['error']} pass={a['pass']}")
    L.append("- All processes launched with SW_SHOWNOACTIVATE + CREATE_NO_WINDOW; harness never activates or touches other windows.")
    L.append(f"- Launch focus changes (foreground hwnd changed ~1 s after a window appeared): "
             f"{len(final.focus_changes)}")
    for c in final.focus_changes:
        L.append(f"  - after launching {c['launched']}: {c['before']['process']} -> {c['process_that_took_focus']}")
    L.append("")
    L.extend(final.notes)
    L.append("")
    L.append("## Assertions")
    for a in final.res.assertions:
        L.append(f"- [{'PASS' if a['pass'] else 'FAIL'}] {a['name']}: expected={a['expected']!r} actual={a['actual']!r}")
    if final.error:
        L.append("")
        L.append(f"## Error\n{final.error}")
    if not passed:
        for label, name in (("origin", "origin.log"), ("viewer", "viewer.log"), ("fixture", "fixture.log")):
            L.append("")
            L.append(f"## {label} log tail (stderr)")
            L.append("```")
            L.append(tail(final.dir / name))
            L.append("```")
    return "\n".join(L) + "\n"


def run_case(name, port):
    body, max_attempts = CASE_TABLE[name]
    cdir = EVIDENCE / name
    cdir.mkdir(parents=True, exist_ok=True)
    for f in CASE_FILES:
        try:
            (cdir / f).unlink()
        except FileNotFoundError:
            pass
    for old in cdir.glob("attempt-*"):
        shutil.rmtree(old, ignore_errors=True)
    started = now_iso()
    print(f"[{name}] running (max attempts {max_attempts})")
    attempts = []
    final = None
    for n in range(1, max_attempts + 1):
        adir = cdir / f"attempt-{n}" if max_attempts > 1 else cdir
        adir.mkdir(parents=True, exist_ok=True)
        att = Attempt(name, n, adir)
        print(f"  attempt {n}")
        try:
            body(att, port)
        except CaseError as e:
            att.error = str(e)
            att.res.check("case ran to completion", True, f"CaseError: {e}", ok=False)
        except Exception as e:  # noqa: BLE001
            att.error = f"{type(e).__name__}: {e}"
            att.note("```\n" + traceback.format_exc() + "```")
            att.res.check("case ran to completion", True, att.error, ok=False)
        finally:
            gone = att.cleanup()
        att.res.check("all started processes are gone after cleanup", True, gone)
        final = att
        attempts.append({"attempt": n, "dir": str(adir.relative_to(ROOT)), "disturbed": att.disturbed,
                         "error": att.error, "pass": att.res.passed, "assertions": att.res.assertions,
                         "launch_focus_changes": att.focus_changes, "summary": att.summary,
                         "foreground": (att.measure or {}).get("foreground")})
        if att.disturbed and n < max_attempts and att.error is None:
            print(f"  attempt {n} disturbed by a foreground change; retrying")
            time.sleep(1.0)
            continue
        break
    if max_attempts > 1:
        for f in CASE_FILES:
            src = final.dir / f
            if src.exists():
                shutil.copyfile(src, cdir / f)
    passed = final.res.passed
    finished = now_iso()
    result = {
        "test": f"m2-{name}",
        "milestone": "M2",
        "commit": git_commit(),
        "machines": ["PC-Tim"],
        "started": started,
        "finished": finished,
        "pass": passed,
        "assertions": final.res.assertions,
        "launch_focus_changes": final.focus_changes,
        "attempts": attempts,
        "error": final.error,
        "measurements": final.measure,
        "extra": final.extra,
        "cpu_count": os.cpu_count(),
    }
    (cdir / "result.json").write_text(json.dumps(result, indent=2, default=str), encoding="utf-8")
    (cdir / "notes.md").write_text(build_notes(name, final, attempts, passed), encoding="utf-8")
    print(f"{'PASS' if passed else 'FAIL'} {name}: {final.summary or final.error or ''}")
    time.sleep(0.5)  # let the UDP port be released
    return passed, started, finished


def write_summary(started, cases, extra=None):
    d = {"milestone": "M2", "started": started, "finished": now_iso(), "cases": cases,
         "pass": bool(cases) and all(cases.values())}
    if extra:
        d.update(extra)
    EVIDENCE.mkdir(parents=True, exist_ok=True)
    (EVIDENCE / "summary.json").write_text(json.dumps(d, indent=2), encoding="utf-8")


def build():
    env = dict(os.environ)
    env["PATH"] = str(Path(os.environ.get("USERPROFILE", str(Path.home()))) / ".cargo" / "bin") + os.pathsep + env.get("PATH", "")
    print("building:", " ".join(BUILD_CMD))
    r = subprocess.run(BUILD_CMD, cwd=ROOT, env=env)
    return r.returncode == 0


def main():
    global EVIDENCE
    ap = argparse.ArgumentParser(description="M2 acceptance harness for WindowBridge (no GUI is launched with --help).")
    ap.add_argument("--cases", default=",".join(CASES_ALL),
                    help=f"comma-separated subset of {','.join(CASES_ALL)} (default: all)")
    ap.add_argument("--no-build", action="store_true", help="skip `cargo build --release -p wb-app -p wb-testkit`")
    ap.add_argument("--port", type=int, default=49200, help="loopback QUIC port for origin/viewer (default 49200)")
    ap.add_argument("--evidence-dir", default=None, help="write evidence here instead of docs/evidence/M2 (use for regressions)")
    args = ap.parse_args()
    if args.evidence_dir:
        EVIDENCE = Path(args.evidence_dir).resolve()
    cases = [c.strip() for c in args.cases.split(",") if c.strip()]
    bad = [c for c in cases if c not in CASE_TABLE]
    if bad or not cases:
        ap.error(f"unknown case(s) {bad}; choose from {CASES_ALL}")

    started = now_iso()
    if not args.no_build and not build():
        print("FAIL: cargo build failed")
        write_summary(started, {c: False for c in cases}, {"error": "cargo build failed"})
        return 2
    missing = [str(p) for p in (BIN_WB, BIN_FIXTURE) if not p.exists()]
    if missing:
        print(f"FAIL: missing binaries: {missing}")
        write_summary(started, {c: False for c in cases}, {"error": f"missing binaries {missing}"})
        return 2

    results = {}
    try:
        for c in cases:
            try:
                results[c] = run_case(c, args.port)[0]
            except Exception as e:  # noqa: BLE001
                print(f"FAIL {c}: harness error {type(e).__name__}: {e}")
                traceback.print_exc()
                results[c] = False
            finally:
                kill_everything()
    finally:
        kill_everything()
        write_summary(started, results)
    ok = bool(results) and all(results.values())
    print(f"M2 acceptance: {'PASS' if ok else 'FAIL'} {results}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
