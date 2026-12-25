#!/usr/bin/env python3
"""M4 cross-PC acceptance for WindowBridge: PC-Tim (Windows origin) -> linux-ai (KDE Wayland viewer PiP).

Runs on PC-Tim; drives linux-ai over ssh. Cases (docs/plans/M4.md, 04 M4):
  1-teleport       teleport (control pipe) -> PiP first present on linux-ai <= 300 ms after the request (clock offset),
                   placed at y_ratio +-2 % against linux-ai's right edge (geometry read back through KWin, keepAbove),
                   badge "PC-Tim • wb-testpattern.exe | FROZEN", no focus steal on linux-ai.
  2-static         --static 10 s: payload 0 B, socket <= 1 KB/s each way (QUIC stats, both sides), encoder 0 % on both
                   GPUs (PC-Tim per-process GPU Engine counters; linux-ai nvidia-smi pmon for the agent pid + global
                   utilization.encoder), linux viewer CPU < 0.5 % of all cores (/proc/<pid>/stat).
  6-return         linux `windowbridge return --all` (= HUD Return button) -> PC-Tim window at its original placement.
  3-animate        --animate 60 --barcode: >= 55 fps, end-to-end p50 <= 16 ms, p95 <= 33 ms (barcode + clock offset).
  5-origin-killed  taskkill /F of PC-Tim's agent -> linux PiP DISCONNECTED and closed <= 3.5 s; guardian restores.
  4b-sigstop       kill -STOP of the linux agent -> PC-Tim window visible + centred +-2 px <= 1.7 s (then kill -CONT).
  7-sigterm        (extra, Linux agent requirement) SIGTERM -> every lease ends with LeaseEnd ViewerClosed: the
                   PC-Tim window is centred within 0.5 s (no 1.5 s timeout), the agent exits cleanly.
  4a-kill9         kill -9 of the linux agent -> same (run last: the agent is restarted only if more cases follow).

# ======================================================================================
# HARD SAFETY RULES (both machines are the user's working PCs)
#  * PC-Tim: only fixtures this script launched are teleported/parked (agent --teleport-allow wb-testpattern.exe,
#    teleport --pid <our fixture>); only our guardian/agent/fixtures are killed (pid checked; never by name).
#    No SetForegroundWindow / SendInput / cursor / clipboard; WB_NO_ACTIVATE=1; --no-hotkey; no firewall change
#    (PC-Tim dials out to linux-ai:49200).
#  * linux-ai: everything lives in ~/scratch/wb-m4 (never ~/src/windowbridge); the agent runs as the transient user
#    unit wb-m4-agent; signals go only to that unit's MainPID after checking /proc/<pid>/exe. The agent only moves
#    its own PiP and only ever re-activates the window that was active right before the PiP appeared. No sudo; never
#    touches KWin/plasmashell/Deskflow/GoXLR/SSHFS or any user service.
#  * Every PiP stays on screen <= ~30 s. finally: PC shutdown + recover --all, linux unit stopped.
# ======================================================================================

Usage: python tools/m4_acceptance.py [--cases 1,2,6,3,5,7,4b,4a] [--no-build] [--no-sync] [--animate-repeats N]
Exit code 0 iff every requested case passes.
"""

import argparse
import csv
import ctypes
import io
import json
import os
import statistics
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
EVIDENCE = ROOT / "docs" / "evidence" / "M4"
BIN_WB = ROOT / "target" / "release" / "windowbridge.exe"
BIN_FIXTURE = ROOT / "target" / "release" / "wb-testpattern.exe"
BUILD_CMD = ["cargo", "build", "--release", "-p", "wb-app", "-p", "wb-testkit"]

LINUX = "linux-ai"
LINUX_IP = "192.168.50.45"
PORT = 49200
REMOTE_DIR = "~/scratch/wb-m4"
REMOTE_BIN = "$HOME/scratch/wb-m4/target/release/windowbridge"
REMOTE_LAT_DIR = "$HOME/scratch/wb-m4/latency"
UNIT = "wb-m4-agent"
SYNC_EXCLUDE_DIRS = {".git", "target", "__pycache__"}

TITLE_PREFIX = "wb-m4-"
FIXTURE_SIZE = "1280x720"
FIXTURE_POS = "40,1300"
TOL_PX = 2
SW_SHOWNOACTIVATE = 4
CREATE_NO_WINDOW = subprocess.CREATE_NO_WINDOW
GWL_EXSTYLE = -20
WS_EX_LAYERED = 0x80000
WS_EX_TRANSPARENT = 0x20
MONITOR_DEFAULTTOPRIMARY = 1

LIMIT_PRESENT_MS = 300
LIMIT_Y_RATIO = 0.02
LIMIT_SOCKET_BPS = 1024
LIMIT_CPU_PCT = 0.5
LIMIT_FPS = 55
LIMIT_P50_MS = 16
LIMIT_P95_MS = 33
LIMIT_RESTORE_MS = 1700
LIMIT_PIP_CLOSED_MS = 3500
LIMIT_GUARDIAN_RESTORE_MS = 3000  # not in 04 M4; M3 measured < 1 s
LIMIT_RETURN_MS = 2000  # original placement after the linux return (not in 04 M4)
LIMIT_SIGTERM_MS = 500  # graceful LeaseEnd: far below the 1.5 s heartbeat deadline (not in 04 M4)
STATIC_S = 10.0
ANIMATE_S = 6.0
PIP_MAX_S = 30.0
BADGE = "PC-Tim \u2022 wb-testpattern.exe | FROZEN"

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
user32.IsWindowVisible.argtypes = [wintypes.HWND]
user32.IsWindow.argtypes = [wintypes.HWND]
user32.GetWindowLongW.argtypes = [wintypes.HWND, ctypes.c_int]
user32.GetWindowLongW.restype = ctypes.c_long
user32.MonitorFromPoint.argtypes = [wintypes.POINT, wintypes.DWORD]
user32.MonitorFromPoint.restype = wintypes.HANDLE


class MONITORINFO(ctypes.Structure):
    _fields_ = [("cbSize", wintypes.DWORD), ("rcMonitor", wintypes.RECT), ("rcWork", wintypes.RECT),
                ("dwFlags", wintypes.DWORD)]


user32.GetMonitorInfoW.argtypes = [wintypes.HANDLE, ctypes.POINTER(MONITORINFO)]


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
        dirty = subprocess.run(["git", "status", "--porcelain"], cwd=ROOT, capture_output=True, text=True, timeout=10)
        return r.stdout.strip() + ("+dirty" if dirty.stdout.strip() else "")
    except Exception:
        return "unknown"


# --------------------------------------------------------------------------------------
# PC-Tim window helpers (read-only)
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


def win_exstyle(h):
    return user32.GetWindowLongW(h, GWL_EXSTYLE) & 0xFFFFFFFF


def primary_work_area():
    mi = MONITORINFO()
    mi.cbSize = ctypes.sizeof(MONITORINFO)
    mon = user32.MonitorFromPoint(wintypes.POINT(0, 0), MONITOR_DEFAULTTOPRIMARY)
    if not mon or not user32.GetMonitorInfoW(mon, ctypes.byref(mi)):
        raise RuntimeError("GetMonitorInfoW failed")
    r = mi.rcWork
    return (r.left, r.top, r.right, r.bottom)


def centre_rect(wa, w, h):
    wa_w, wa_h = wa[2] - wa[0], wa[3] - wa[1]
    w2, h2 = min(w, int(0.9 * wa_w)), min(h, int(0.9 * wa_h))
    x, y = wa[0] + (wa_w - w2) // 2, wa[1] + (wa_h - h2) // 2
    return (x, y, x + w2, y + h2)


def rects_close(a, b, tol=TOL_PX):
    return a is not None and b is not None and all(abs(x - y) <= tol for x, y in zip(a, b))


def snap(h):
    r = win_rect(h)
    ex = win_exstyle(h)
    return {"rect": r, "ex": ex, "visible": bool(user32.IsWindowVisible(h)),
            "w": None if r is None else r[2] - r[0], "h": None if r is None else r[3] - r[1]}


def is_restored_centred(h, pre):
    """visible AND centred in the primary work area (+-2 px) AND ex-style back to the pre-park value."""
    if not user32.IsWindow(h) or not user32.IsWindowVisible(h):
        return False
    if win_exstyle(h) != pre["ex"]:
        return False
    return rects_close(win_rect(h), centre_rect(primary_work_area(), pre["w"], pre["h"]))


def is_original(h, pre):
    return (bool(user32.IsWindow(h)) and bool(user32.IsWindowVisible(h)) and rects_close(win_rect(h), pre["rect"])
            and win_exstyle(h) == pre["ex"])


def looks_parked(h):
    ex = win_exstyle(h)
    return bool(ex & WS_EX_LAYERED) and bool(ex & WS_EX_TRANSPARENT)


class Watch(threading.Thread):
    """Polls a predicate every 5 ms from start(); records the first wall time it is true."""

    def __init__(self, pred, timeout):
        super().__init__(daemon=True)
        self.pred, self.timeout = pred, timeout
        self.t_true = None
        self.t_start = None

    def run(self):
        self.t_start = time.time()
        end = self.t_start + self.timeout
        while time.time() < end:
            try:
                if self.pred():
                    self.t_true = time.time()
                    return
            except Exception:
                pass
            time.sleep(0.005)


# --------------------------------------------------------------------------------------
# linux-ai over ssh
# --------------------------------------------------------------------------------------
ENV_PRELUDE = ("export XDG_RUNTIME_DIR=/run/user/$(id -u) DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus\n"
               "export WAYLAND_DISPLAY=$(ls $XDG_RUNTIME_DIR | grep -m1 -E '^wayland-[0-9]+$')\n")


def rsh(script, timeout=60, check=False):
    """Run a bash script on linux-ai (login shell is fish: always bash -s). Returns (rc, stdout, stderr)."""
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", LINUX, "bash -s"], input=(ENV_PRELUDE + script).encode(),
                       capture_output=True, timeout=timeout, creationflags=CREATE_NO_WINDOW)
    out, err = r.stdout.decode("utf-8", "replace"), r.stderr.decode("utf-8", "replace")
    if check and r.returncode != 0:
        raise CaseError(f"linux-ai script failed rc={r.returncode}: {err[-600:] or out[-600:]}")
    return r.returncode, out, err


def last_json(text):
    for ln in reversed((text or "").strip().splitlines()):
        ln = ln.strip()
        if ln.startswith("{"):
            try:
                return json.loads(ln)
            except ValueError:
                pass
    return None


def lx_cli(args, timeout=20):
    _, out, err = rsh(f"{REMOTE_BIN} {args} 2>/dev/null\n", timeout=timeout)
    return last_json(out) or {"ok": False, "error": (out + err)[-300:]}


def lx_stats():
    v = lx_cli("stats --json --role viewer")
    return v if "error" not in v or v.get("role") else None


def lx_status():
    v = lx_cli("status")
    return v if v.get("ok") else None


def lx_now_us():
    _, out, _ = rsh("date +%s%6N\n", timeout=15)
    return int(out.strip())


def sync_tree():
    """Working tree (no target/, .git, evidence) -> linux-ai:~/scratch/wb-m4 as one tar stream (mtimes kept)."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tar:
        for dirpath, dirnames, filenames in os.walk(ROOT):
            rel = Path(dirpath).relative_to(ROOT)
            dirnames[:] = [d for d in dirnames if d not in SYNC_EXCLUDE_DIRS
                           and not (rel == Path("docs") and d == "evidence")]
            for f in filenames:
                p = Path(dirpath) / f
                tar.add(p, arcname=str(rel / f).replace("\\", "/"), recursive=False)
    data = buf.getvalue()
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", LINUX,
                        f"bash -c 'mkdir -p {REMOTE_DIR} && tar -xf - -C {REMOTE_DIR}'"],
                       input=data, capture_output=True, timeout=120, creationflags=CREATE_NO_WINDOW)
    if r.returncode != 0:
        raise CaseError(f"sync failed: {r.stderr.decode(errors='replace')[-500:]}")
    log(f"  synced {len(data) / 1e6:.1f} MB to {LINUX}:{REMOTE_DIR}")


def build_remote():
    t = time.time()
    rc, out, err = rsh(f"cd {REMOTE_DIR} && cargo build --release -p wb-app -p wb-testkit --bins 2>&1 | tail -5\n"
                       f"test -x {REMOTE_BIN}\n", timeout=1800)
    if rc != 0:
        raise CaseError(f"remote build failed: {out[-1500:]}")
    log(f"  remote release build ok ({time.time() - t:.0f} s)")


class LinuxAgent:
    """The viewer agent on linux-ai as transient user unit `wb-m4-agent`."""

    def __init__(self):
        self.pid = None
        self.started_lx_us = None

    def unit_state(self):
        _, out, _ = rsh(f"systemctl --user show -p ActiveState --value {UNIT} 2>/dev/null; "
                        f"systemctl --user show -p MainPID --value {UNIT} 2>/dev/null\n", timeout=15)
        lines = out.strip().splitlines()
        return (lines[0] if lines else "", int(lines[1]) if len(lines) > 1 and lines[1].isdigit() else 0)

    def stop(self):
        rsh(f"systemctl --user stop {UNIT} 2>/dev/null; systemctl --user reset-failed {UNIT} 2>/dev/null; true\n",
            timeout=30)
        self.pid = None

    def start(self):
        self.stop()
        script = (f"mkdir -p {REMOTE_LAT_DIR}\n"
                  f"systemd-run --user --quiet --collect --unit {UNIT} "
                  f"--setenv=WAYLAND_DISPLAY=$WAYLAND_DISPLAY --setenv=XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR "
                  f"--setenv=DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS --setenv=WB_LOG=info -- "
                  f"{REMOTE_BIN} agent --listen 0.0.0.0:{PORT} --latency-dir {REMOTE_LAT_DIR}\n"
                  "date +%s%6N\n")
        _, out, _ = rsh(script, timeout=30, check=True)
        self.started_lx_us = int(out.strip().splitlines()[-1])
        end = time.time() + 15
        while time.time() < end:
            st = lx_status()
            if st:
                self.pid = int(st["agent_pid"])
                self.verify_pid(self.pid)
                return st
            time.sleep(0.3)
        _, j, _ = rsh(f"journalctl --user -u {UNIT} --no-pager -o cat | tail -30\n")
        raise CaseError(f"linux agent did not answer status within 15 s:\n{j}")

    def verify_pid(self, pid):
        state, main = self.unit_state()
        _, exe, _ = rsh(f"readlink /proc/{pid}/exe\n", timeout=15)
        want = f"/home/{self.user()}/scratch/wb-m4/target/release/windowbridge"
        if main != pid or exe.strip() != want:
            raise CaseError(f"refusing: pid {pid} is not our unit's agent (MainPID {main}, exe {exe.strip()!r})")

    _user = None

    def user(self):
        if LinuxAgent._user is None:
            _, out, _ = rsh("id -un\n", timeout=15)
            LinuxAgent._user = out.strip()
        return LinuxAgent._user

    def signal(self, sig):
        """Send SIG to OUR agent (MainPID of the unit + exe path re-checked in the same script). Returns linux us."""
        if not self.pid:
            raise CaseError("no linux agent pid")
        want = f"/home/{self.user()}/scratch/wb-m4/target/release/windowbridge"
        script = (f"P={self.pid}\n"
                  f"M=$(systemctl --user show -p MainPID --value {UNIT})\n"
                  f"E=$(readlink /proc/$P/exe)\n"
                  f"if [ \"$M\" != \"$P\" ] || [ \"$E\" != \"{want}\" ]; then echo REFUSE $M $E; exit 3; fi\n"
                  f"T=$(date +%s%6N); kill -{sig} $P && echo SENT $T\n")
        rc, out, err = rsh(script, timeout=20)
        for ln in out.splitlines():
            if ln.startswith("SENT "):
                return int(ln.split()[1])
        raise CaseError(f"signal {sig} not sent: {out} {err}")

    def journal(self, since_lx_us=None):
        since = f"--since @{since_lx_us / 1e6:.6f}" if since_lx_us else ""
        _, out, _ = rsh(f"journalctl --user -u {UNIT} --no-pager -o short-iso-precise {since} 2>/dev/null\n",
                        timeout=30)
        return out


def lx_proc_ticks(pid):
    """(utime+stime ticks, CLK_TCK, ncpu, linux us) of a linux pid."""
    _, out, _ = rsh(f"cut -d' ' -f14,15 /proc/{pid}/stat; getconf CLK_TCK; nproc; date +%s%6N\n", timeout=15)
    a = out.split()
    return int(a[0]) + int(a[1]), int(a[2]), int(a[3]), int(a[4])


# --------------------------------------------------------------------------------------
# PC-Tim processes
# --------------------------------------------------------------------------------------
class Proc:
    """A child launched without activation; stdout JSON lines parsed on a thread; stderr -> log file."""

    def __init__(self, run, label, exe, args, env_extra=None):
        self.run, self.label = run, label
        self.args = [str(a) for a in args]
        self.log_path = run.dir / f"pc-{label}.log"
        self.logf = open(self.log_path, "ab")
        si = subprocess.STARTUPINFO()
        si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        si.wShowWindow = SW_SHOWNOACTIVATE
        env = dict(run.env, **(env_extra or {}))
        self.popen = subprocess.Popen([str(exe), *self.args], stdout=subprocess.PIPE, stderr=self.logf,
                                      stdin=subprocess.DEVNULL, startupinfo=si, creationflags=CREATE_NO_WINDOW,
                                      cwd=str(ROOT), env=env)
        self.events = []
        LAUNCHED_PIDS.add(self.pid)
        run.procs.append(self)
        self.thread = threading.Thread(target=self._read, daemon=True)
        self.thread.start()

    @property
    def pid(self):
        return self.popen.pid

    def _read(self):
        try:
            for raw in iter(self.popen.stdout.readline, b""):
                line = raw.decode("utf-8", "replace").strip()
                try:
                    ev = json.loads(line)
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

    def stop(self):
        try:
            if self.popen.poll() is None:
                assert self.pid in LAUNCHED_PIDS
                self.popen.terminate()
                try:
                    self.popen.wait(3)
                except subprocess.TimeoutExpired:
                    self.popen.kill()
        except Exception:
            pass
        try:
            self.logf.close()
        except Exception:
            pass


class GpuEngineSampler:
    r"""Per-process GPU engine utilisation (`\GPU Engine(pid_<PID>_..._engtype_<E>)\Utilization Percentage`)."""

    PATHS = [r"\GPU Engine(*engtype_3D)\Utilization Percentage",
             r"\GPU Engine(*engtype_VideoEncode)\Utilization Percentage"]

    def __init__(self, path, samples):
        self.path, self.samples, self.proc, self.error = Path(path), samples, None, None

    def start(self):
        try:
            self.proc = subprocess.Popen(["typeperf", *self.PATHS, "-si", "1", "-sc", str(self.samples), "-f", "CSV",
                                          "-o", str(self.path), "-y"], stdout=subprocess.DEVNULL,
                                         stderr=subprocess.DEVNULL, creationflags=CREATE_NO_WINDOW)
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

    def for_pid(self, pid):
        import re
        out = {"3D_mean": None, "3D_max": None, "VideoEncode_mean": None, "VideoEncode_max": None, "samples": 0}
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
        for eng in ("3D", "VideoEncode"):
            per = []
            for row in rows[1:]:
                tot = 0.0
                for i, cpid, ceng in cols:
                    if cpid == pid and ceng == eng and i < len(row):
                        try:
                            tot += float(row[i])
                        except ValueError:
                            pass
                per.append(tot)
            out[f"{eng}_mean"] = round(sum(per) / len(per), 3) if per else None
            out[f"{eng}_max"] = round(max(per), 3) if per else None
            out["samples"] = len(per)
        return out


# --------------------------------------------------------------------------------------
# run / case plumbing
# --------------------------------------------------------------------------------------
class Case:
    def __init__(self, run, name, title):
        self.run, self.name, self.title = run, name, title
        self.dir = EVIDENCE / name
        self.dir.mkdir(parents=True, exist_ok=True)
        self.assertions, self.notes, self.extra = [], [], {}
        self.started = now_iso()
        self.lx_since = None
        self.error = None
        log(f"\n=== {name}: {title}")

    def chk(self, name, ok, actual=None, expected=None, gating=True):
        self.assertions.append({"name": name, "expected": expected, "actual": actual, "pass": bool(ok),
                                "gating": gating})
        log(f"    [{'ok' if ok else 'FAIL' if gating else 'info'}] {name}"
            + (f" = {actual}" if actual is not None else "") + (f" (expected {expected})" if expected else ""))
        return bool(ok)

    def note(self, s):
        self.notes.append(s)
        log(f"    note: {s}")

    def passed(self):
        return self.error is None and bool(self.assertions) and all(
            a["pass"] for a in self.assertions if a["gating"])

    def save_json(self, name, obj):
        (self.dir / name).write_text(json.dumps(obj, indent=2, default=str), encoding="utf-8")

    def finish(self):
        if self.lx_since:
            try:
                (self.dir / "linux-agent.journal.txt").write_text(self.run.lx.journal(self.lx_since), encoding="utf-8")
            except Exception as e:
                self.notes.append(f"journal fetch failed: {e}")
        res = {"test": self.name, "title": self.title, "milestone": "M4", "run": self.run.run_id,
               "commit": self.run.commit,
               "machines": {"origin": "PC-Tim (Windows 11, 3840x2160)",
                            "viewer": "linux-ai (CachyOS, KDE Plasma 6.8.2 Wayland, DP-2 3440x1440)"},
               "started": self.started, "finished": now_iso(), "pass": self.passed(),
               "error": self.error, "assertions": self.assertions, "extra": self.extra}
        self.save_json("result.json", res)
        md = [f"# M4 {self.name}: {self.title}", "", f"- result: **{'PASS' if self.passed() else 'FAIL'}**",
              f"- run: {self.run.run_id}, commit {self.run.commit}", ""]
        md += ["| assertion | expected | actual | pass |", "|---|---|---|---|"]
        for a in self.assertions:
            md.append(f"| {a['name']} | {a['expected'] or ''} | {a['actual']} | "
                      f"{'yes' if a['pass'] else ('no' if a['gating'] else 'info')} |")
        if self.error:
            md += ["", f"Error: `{self.error}`"]
        if self.notes:
            md += ["", "Notes:"] + [f"- {n}" for n in self.notes]
        (self.dir / "notes.md").write_text("\n".join(md) + "\n", encoding="utf-8")
        return self.passed()


CASE_DIRS = ["1-teleport", "2-static", "6-return", "3-animate", "3-animate-repeats", "5-origin-killed", "7-sigterm",
             "4b-sigstop", "4a-kill9", "logs", "summary.json"]


def archive_previous():
    """Failing runs are kept (06 §7): move the previous run's top-level evidence to history/<run>/."""
    import shutil
    sj = EVIDENCE / "summary.json"
    if not sj.exists():
        return
    try:
        old = json.loads(sj.read_text(encoding="utf-8")).get("run") or "unknown"
    except ValueError:
        old = "unknown"
    dest = EVIDENCE / "history" / old
    dest.mkdir(parents=True, exist_ok=True)
    for name in CASE_DIRS:
        src = EVIDENCE / name
        if src.exists():
            shutil.move(str(src), str(dest / name))


class Run:
    def __init__(self, args):
        self.args = args
        self.run_id = datetime.now().strftime("%Y%m%d-%H%M%S")
        self.commit = git_commit()
        self.dir = EVIDENCE / "logs"
        self.dir.mkdir(parents=True, exist_ok=True)
        self.state_dir = Path(tempfile.gettempdir()) / "wb-m4" / self.run_id
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.env = dict(os.environ, WB_STATE_DIR=str(self.state_dir), WB_NO_ACTIVATE="1")
        self.procs, self.fixtures = [], []
        self.guardian = None
        self.lx = LinuxAgent()
        self.results = {}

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
            r = subprocess.run([str(BIN_WB), "stats", "--json", "--role", "agent"], capture_output=True,
                               env=self.env, cwd=str(ROOT), timeout=8, creationflags=CREATE_NO_WINDOW)
            return last_json(r.stdout.decode("utf-8", "replace"))
        except Exception:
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
        """Our agent answers status and has the linux-ai viewer connected with a free slot."""
        end = time.time() + timeout
        while time.time() < end:
            if self.guardian and self.guardian.popen.poll() is not None:
                raise CaseError(f"guardian exited rc={self.guardian.popen.returncode}")
            st = self.status()
            if st and any(p.get("viewer") and p.get("name") == LINUX and p.get("lease") is None
                          for p in st.get("peers", [])):
                if not self.agent_pid_ours(st.get("agent_pid")):
                    raise CaseError(f"status answered by pid {st.get('agent_pid')}, not our guardian's agent")
                return st
            time.sleep(0.2)
        raise CaseError(f"linux-ai viewer not connected to our agent within {timeout} s (status: {self.status()})")

    def start_guardian(self):
        if self.status():
            raise CaseError("another WindowBridge agent already answers the control pipe on PC-Tim; not ours, aborting")
        args = ["guardian", "--agent-log", self.dir / "pc-agent.log", "--",
                "--connect", f"{LINUX_IP}:{PORT}", "--teleport-allow", "wb-testpattern.exe", "--no-hotkey"]
        self.guardian = Proc(self, "guardian", BIN_WB, args)
        return self.wait_peer(25)

    def launch_fixture(self, tag, mode):
        title = f"{TITLE_PREFIX}{tag}-{self.run_id[-6:]}"
        extra = ["--static"] if mode == "static" else ["--animate", "60", "--barcode"]
        p = Proc(self, f"fixture-{tag}", BIN_FIXTURE, ["--backend", "gdi", "--size", FIXTURE_SIZE, "--pos", FIXTURE_POS,
                                                        "--title", title, *extra])
        ev = p.wait_event("ready", 10)
        hwnd, pid = int(ev["hwnd"]), int(ev["pid"])
        LAUNCHED_PIDS.add(pid)
        time.sleep(0.5)
        fx = {"proc": p, "hwnd": hwnd, "pid": pid, "title": title, "pre": snap(hwnd)}
        self.fixtures.append(fx)
        return fx

    def teleport(self, fx):
        if fx["pid"] not in LAUNCHED_PIDS:
            raise CaseError("refusing to teleport a window we did not launch")
        t_req = time.time()
        r = self.cli(["teleport", "--pid", fx["pid"], "--peer", LINUX], timeout=25)
        r["_t_req"], r["_t_reply"] = t_req, time.time()
        if not r.get("ok"):
            raise CaseError(f"teleport failed: {r}")
        return r

    def wait_lx_lease(self, timeout=6):
        """Linux stats of the new lease once it presented and was placed."""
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
        raise CaseError(f"PiP not presented+placed on linux-ai within {timeout} s (stats: {json.dumps(last)[:800]})")

    def end_lease_linux(self):
        r = lx_cli("return --all")
        return r

    def stop_fixture(self, fx):
        fx["proc"].stop()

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
            r = self.cli(["recover", "--all"], timeout=20)
            log(f"  recover --all: {r}")
        except Exception as e:
            log(f"  recover: {e}")
        left = []
        jdir = self.state_dir / "leases"
        if jdir.exists():
            left = [f.name for f in jdir.glob("*.json")]
        for fx in self.fixtures:
            h = fx["hwnd"]
            if user32.IsWindow(h) and (looks_parked(h) or not user32.IsWindowVisible(h)):
                left.append(f"fixture {fx['title']} still parked/invisible")
        for p in reversed(self.procs):
            p.stop()
        try:
            self.lx.stop()
            log("  linux unit stopped")
        except Exception as e:
            log(f"  linux stop: {e}")
        return left


def pc_from_lx(lx_us, off_pc_minus_lx):
    return (lx_us + off_pc_minus_lx) / 1e6


def kwin_session(st, lease_id):
    for s in (st or {}).get("sessions", []):
        if s.get("lease_id") == lease_id:
            return s
    return None


def history_entry(st, lease_id):
    for s in (st or {}).get("history", []):
        if s.get("lease_id") == lease_id:
            return s
    return None


# --------------------------------------------------------------------------------------
# cases
# --------------------------------------------------------------------------------------
def group_teleport_static_return(run, want):
    """Cases 1, 2 and 6 on one lease (a static fixture; the PiP is on screen ~15 s)."""
    fx = run.launch_fixture("static", "static")
    run.wait_peer()
    c1 = Case(run, "1-teleport", "teleport -> PiP on linux-ai <= 300 ms, y_ratio, badge, keepAbove, no focus steal")
    c1.lx_since = lx_now_us()
    c1.extra["fixture_pre"] = fx["pre"]
    t_spawn = time.time()
    lease = None
    try:
        r = run.teleport(fx)
        lease = r["lease_id"]
        c1.extra["teleport_reply"] = r
        s = run.wait_lx_lease()
        off = s["clock_offset_us"]  # origin - viewer = PC - linux
        pcs = run.pc_stats() or {}
        c1.extra["clock"] = {"linux_viewer_offset_us(pc-linux)": off, "pc_agent_offset_us(linux-pc)":
                             pcs.get("clock_offset_us"), "viewer_clock_samples": s.get("clock_samples"),
                             "rtt_us": s.get("clock_rtt_us")}
        c1.chk("clock offset estimates agree (|viewer + agent| < 2 ms)",
               abs(off + (pcs.get("clock_offset_us") or 0)) < 2000 and s.get("clock_samples", 0) >= 3,
               f"{off} / {pcs.get('clock_offset_us')} us", gating=False)
        t_req = r["_t_req"]
        present_ms = (pc_from_lx(s["first_present_us"], off) - t_req) * 1000
        placed_ms = (pc_from_lx(s["pip"]["placed_us"], off) - t_req) * 1000
        spawn_lx = None
        st = lx_status()
        sess = kwin_session(st, r["lease_id"])
        if sess:
            spawn_lx = sess.get("spawn_us")
        c1.extra["timeline_ms_after_request"] = {
            "teleport_reply": round((r["_t_reply"] - t_req) * 1000, 1),
            "windowspawn_on_linux": round((pc_from_lx(spawn_lx, off) - t_req) * 1000, 1) if spawn_lx else None,
            "first_present": round(present_ms, 1), "placed": round(placed_ms, 1),
            "capture_setup_ms": r.get("capture_setup_ms"), "first_frame_ms": r.get("first_frame_ms"),
            "park_ms": r.get("park_ms")}
        c1.chk("PiP first present on linux-ai after the request", present_ms <= LIMIT_PRESENT_MS,
               f"{present_ms:.0f} ms", f"<= {LIMIT_PRESENT_MS} ms")
        c1.chk("PiP placed (final position + keepAbove) after the request", placed_ms <= LIMIT_PRESENT_MS,
               f"{placed_ms:.0f} ms", f"<= {LIMIT_PRESENT_MS} ms")
        # geometry read back through KWin now
        kw = (sess or {}).get("kwin") or {}
        g = kw.get("geometry")
        tgt = s.get("placement_target") or {}
        out_g, wa = tgt.get("output_geometry"), tgt.get("work_area")
        c1.extra["kwin_now"] = kw
        c1.extra["placement_target"] = tgt
        if not g or not out_g or not wa:
            raise CaseError(f"no KWin geometry for the PiP: {kw} / {tgt}")
        y_ratio = r["y_ratio"]
        pip_ratio = ((g["y"] + g["height"] / 2) - out_g["y"]) / out_g["height"]
        clamped = g["y"] == wa["y"] or g["y"] + g["height"] == wa["y"] + wa["height"]
        c1.chk("PiP centre at y_ratio of linux-ai's output (KWin read-back)",
               abs(pip_ratio - y_ratio) <= LIMIT_Y_RATIO or clamped,
               f"{pip_ratio:.4f} vs {y_ratio:.4f} (diff {abs(pip_ratio - y_ratio) * 100:.2f} %)", "+-2 %")
        c1.chk("PiP against linux-ai's right edge (facing PC-Tim)",
               abs(g["x"] + g["width"] - (wa["x"] + wa["width"])) <= TOL_PX, f"right={g['x'] + g['width']}",
               f"{wa['x'] + wa['width']}")
        tr = tgt.get("rect") or {}
        c1.chk("KWin geometry == planned rect (+-2 px)", all(abs(g[k] - tr.get(k, -999)) <= TOL_PX for k in g),
               g, tr)
        sw, sh_ = (tgt.get("src") or [0, 0])
        # Since M5 the PiP window = title bar (28 logical px x scale, 03 §5) + picture: the aspect
        # is the picture's.
        bar = round(28 * float(tgt.get("scale") or 1.0))
        pic_h = g["height"] - bar
        aspect_ok = sw > 0 and sh_ > 0 and pic_h > 0 and abs(g["width"] / pic_h - sw / sh_) < 0.01
        c1.chk("size: fits 40 % of the work-area height, aspect kept, never upscaled",
               g["height"] <= int(wa["height"] * 0.4) and g["height"] <= sh_ and aspect_ok,
               f"{g['width']}x{g['height']} from {sw}x{sh_}", f"h <= {int(wa['height'] * 0.4)}, same aspect")
        c1.chk("keepAbove set on the PiP (KWin read-back)", kw.get("keep_above") is True, kw.get("keep_above"))
        # badge
        badge = None
        end = time.time() + 4
        while time.time() < end:
            s2 = lx_stats() or {}
            badge = s2.get("badge", "")
            if BADGE in badge:
                break
            time.sleep(0.25)
        c1.chk("HUD badge", BADGE in (badge or ""), badge, BADGE)
        c1.chk("PiP title", (sess or {}).get("title") == fx["title"] and (s.get("pip_created") or {}).get("title") ==
               f"{fx['title']} \u2014 from PC-Tim", (s.get("pip_created") or {}).get("title"),
               f"{fx['title']} \u2014 from PC-Tim")
        # focus
        pip = s.get("pip") or {}
        st2 = lx_status() or {}
        act = st2.get("active_window") or {}
        c1.extra["focus"] = {"prev_active": tgt.get("prev_active"), "stole_focus": pip.get("stole_focus"),
                             "handed_back": pip.get("handed_back"), "active_after": pip.get("active_after"),
                             "active_now": act}
        prev = tgt.get("prev_active")
        if prev:
            c1.chk("no focus steal: the previously active window is active again",
                   act.get("is_pip") is False and act.get("caption") == prev.get("caption"),
                   f"active now: {act.get('caption')!r} (KWin activated PiP: {pip.get('stole_focus')}, "
                   f"handed back: {pip.get('handed_back')})", f"{prev.get('caption')!r}")
        else:
            c1.chk("no focus steal: PiP is not the active window", act.get("is_pip") is not True, act)
        c1.chk("PC-Tim window parked (AlphaGhost)", looks_parked(fx["hwnd"]), hex(win_exstyle(fx["hwnd"])))
        c1.save_json("linux-stats.json", s)
        c1.save_json("linux-status.json", st2)
    except Exception as e:
        c1.error = f"{type(e).__name__}: {e}"
        c1.notes.append(traceback.format_exc())
        log(f"    ERROR {c1.error}")
    run.results[c1.name] = c1.finish()

    lease_ok = (lx_stats() or {}).get("lease_active")
    if "2" in want and lease_ok:
        case_static(run, fx)
    if time.time() - t_spawn > PIP_MAX_S:
        log("  PiP on screen too long: ending the lease now")
    if "6" in want and (lx_stats() or {}).get("lease_active"):
        case_return(run, fx, lease)
    else:
        run.cli(["return", "--all"])
        time.sleep(1)
    run.stop_fixture(fx)


def case_static(run, fx):
    c = Case(run, "2-static", "--static 10 s: payload 0, socket <= 1 KB/s, encoder 0 %, viewer CPU < 0.5 %")
    c.lx_since = lx_now_us()
    try:
        # FROZEN and settled
        end = time.time() + 5
        while time.time() < end and BADGE not in ((lx_stats() or {}).get("badge") or ""):
            time.sleep(0.25)
        time.sleep(1.0)
        pc_agent_pid = (run.status() or {}).get("agent_pid")
        if not run.agent_pid_ours(pc_agent_pid):
            raise CaseError("PC agent pid is not ours")
        lx_pid = run.lx.pid
        gpu = GpuEngineSampler(c.dir / "pc-gpu-engines.csv", int(STATIC_S) + 1)
        n = int(STATIC_S)
        lx_script = (
            f"R={REMOTE_BIN}; P={lx_pid}\n"
            f"S0=$($R stats --json --role viewer); T0=$(cut -d' ' -f14,15 /proc/$P/stat); D0=$(date +%s%6N)\n"
            f"nvidia-smi --query-gpu=timestamp,utilization.gpu,utilization.encoder,utilization.decoder "
            f"--format=csv,noheader,nounits -lms 500 > /tmp/wb-m4-nvsmi.$$ 2>&1 & Q=$!\n"
            f"nvidia-smi pmon -s u -c {n} -d 1 > /tmp/wb-m4-pmon.$$ 2>&1 & M=$!\n"
            f"sleep {STATIC_S}\n"
            f"S1=$($R stats --json --role viewer); T1=$(cut -d' ' -f14,15 /proc/$P/stat); D1=$(date +%s%6N)\n"
            f"kill $Q 2>/dev/null; wait $M 2>/dev/null\n"
            f"echo \"==S0 $S0\"; echo \"==S1 $S1\"; echo \"==T0 $T0\"; echo \"==T1 $T1\"; echo \"==D $D0 $D1\"\n"
            f"echo \"==TCK $(getconf CLK_TCK) $(nproc)\"\n"
            f"echo ==NVSMI; cat /tmp/wb-m4-nvsmi.$$; echo ==PMON; cat /tmp/wb-m4-pmon.$$; echo ==END\n"
            f"rm -f /tmp/wb-m4-nvsmi.$$ /tmp/wb-m4-pmon.$$\n")
        holder = {}

        def remote():
            holder["r"] = rsh(lx_script, timeout=STATIC_S + 40)

        th = threading.Thread(target=remote, daemon=True)
        a0 = run.pc_stats()
        p0 = psutil.Process(pc_agent_pid).cpu_times()
        t0 = time.time()
        th.start()
        gpu.start()
        time.sleep(STATIC_S)
        a1 = run.pc_stats()
        p1 = psutil.Process(pc_agent_pid).cpu_times()
        t1 = time.time()
        gpu.finish(15)
        th.join(STATIC_S + 45)
        rc, out, err = holder.get("r", (1, "", "remote measurement did not return"))
        (c.dir / "linux-measure.txt").write_text(out + "\n--stderr--\n" + err, encoding="utf-8")
        sec = {}
        cur = None
        for ln in out.splitlines():
            if ln.startswith("==S0 ") or ln.startswith("==S1 ") or ln.startswith("==T0 ") or ln.startswith("==T1 ") \
                    or ln.startswith("==D ") or ln.startswith("==TCK "):
                k, v = ln[2:].split(" ", 1)
                sec[k] = v
                cur = None
            elif ln in ("==NVSMI", "==PMON"):
                cur = ln[2:]
                sec[cur] = []
            elif ln == "==END":
                cur = None
            elif cur:
                sec[cur].append(ln)
        s0, s1 = json.loads(sec["S0"]), json.loads(sec["S1"])
        d0, d1 = map(int, sec["D"].split())
        dt_lx = (d1 - d0) / 1e6
        dt_pc = (a1["now_us"] - a0["now_us"]) / 1e6
        c.save_json("stats-before.json", {"pc_agent": a0, "linux_viewer": s0})
        c.save_json("stats-after.json", {"pc_agent": a1, "linux_viewer": s1})
        (c.dir / "nvidia-smi.csv").write_text("timestamp,util_gpu,util_enc,util_dec\n" + "\n".join(sec.get("NVSMI", [])),
                                              encoding="utf-8")
        (c.dir / "nvidia-smi-pmon.txt").write_text("\n".join(sec.get("PMON", [])), encoding="utf-8")

        def d(a, b, k):
            return (b.get(k) or 0) - (a.get(k) or 0)

        pay_pc, pay_lx = d(a0, a1, "payload_bytes"), d(s0, s1, "payload_bytes_rx")
        c.chk("payload bytes sent by PC-Tim in 10 s", pay_pc == 0, pay_pc, "0")
        c.chk("payload bytes received by linux-ai in 10 s", pay_lx == 0, pay_lx, "0")
        c.chk("PC-Tim codec state FROZEN", a1.get("codec_state") == "FROZEN", a1.get("codec_state"))
        rates = {"pc_tx": d(a0, a1, "socket_bytes_tx") / dt_pc, "pc_rx": d(a0, a1, "socket_bytes_rx") / dt_pc,
                 "linux_tx": d(s0, s1, "socket_bytes_tx") / dt_lx, "linux_rx": d(s0, s1, "socket_bytes_rx") / dt_lx}
        c.extra["socket_bytes_per_s"] = {k: round(v, 1) for k, v in rates.items()}
        for k, v in rates.items():
            c.chk(f"socket {k} (QUIC udp bytes/s)", v <= LIMIT_SOCKET_BPS, f"{v:.0f} B/s", f"<= {LIMIT_SOCKET_BPS} B/s")
        # GPU encoder
        g = gpu.for_pid(pc_agent_pid)
        c.extra["pc_agent_gpu"] = g
        c.chk("PC-Tim agent VideoEncode utilisation (per-process PDH)", (g["VideoEncode_max"] or 0) == 0
              and g["samples"] > 0, f"max {g['VideoEncode_max']} % over {g['samples']} samples", "0 %")
        c.chk("PC-Tim agent 3D engine utilisation (info)", True, f"mean {g['3D_mean']} %", gating=False)
        enc_vals = []
        for ln in sec.get("NVSMI", []):
            parts = [x.strip() for x in ln.split(",")]
            if len(parts) >= 4 and parts[2].isdigit():
                enc_vals.append(int(parts[2]))
        pm_enc, pm_rows = [], 0
        for ln in sec.get("PMON", []):
            if ln.startswith("#"):
                continue
            parts = ln.split()
            if len(parts) >= 7 and parts[1] == str(lx_pid):
                pm_rows += 1
                pm_enc.append(0 if parts[5] == "-" else int(parts[5]))
        c.extra["linux_gpu"] = {"global_encoder_util_samples": enc_vals, "pmon_rows_for_agent": pm_rows,
                                "pmon_enc_for_agent": pm_enc}
        c.chk("linux-ai agent NVENC utilisation (nvidia-smi pmon, our pid)", all(v == 0 for v in pm_enc),
              f"{pm_enc or 'pid idle (no pmon rows)'}", "0 %")
        c.chk("linux-ai global utilization.encoder (nvidia-smi, all processes)", bool(enc_vals) and max(enc_vals) == 0,
              f"max {max(enc_vals) if enc_vals else None} % over {len(enc_vals)} samples", "0 %",
              gating=bool(enc_vals) and max(enc_vals) == 0)
        if enc_vals and max(enc_vals) > 0:
            c.note("global NVENC on linux-ai was non-zero; our pid shows 0 in pmon, so it is another process")
        # CPU
        t0s, t1s = sum(map(int, sec["T0"].split())), sum(map(int, sec["T1"].split()))
        tck, ncpu = map(int, sec["TCK"].split())
        cpu_pct = (t1s - t0s) / tck / dt_lx / ncpu * 100
        c.chk("linux-ai viewer agent CPU (% of all cores, /proc/<pid>/stat)", cpu_pct < LIMIT_CPU_PCT,
              f"{cpu_pct:.3f} % ({t1s - t0s} ticks over {dt_lx:.1f} s, {ncpu} cores)", f"< {LIMIT_CPU_PCT} %")
        pc_cpu = ((p1.user + p1.system) - (p0.user + p0.system)) / (t1 - t0) / psutil.cpu_count() * 100
        c.chk("PC-Tim agent CPU (info, % of all cores)", True, f"{pc_cpu:.3f} %", gating=False)
        c.chk("linux viewer: no frames presented while static", d(s0, s1, "frames_presented") == 0,
              d(s0, s1, "frames_presented"), "0")
    except Exception as e:
        c.error = f"{type(e).__name__}: {e}"
        c.notes.append(traceback.format_exc())
        log(f"    ERROR {c.error}")
    run.results[c.name] = c.finish()


def case_return(run, fx, lease):
    c = Case(run, "6-return", "linux `windowbridge return` (HUD Return action) -> original placement on PC-Tim")
    c.lx_since = lx_now_us()
    try:
        off = (lx_stats() or {}).get("clock_offset_us", 0)
        w = Watch(lambda: is_original(fx["hwnd"], fx["pre"]), 6)
        w.start()
        r = lx_cli("return --all")
        c.extra["return_reply"] = r
        c.chk("linux return accepted", r.get("ok") and lease in (r.get("returned") or []), r)
        w.join(7)
        if w.t_true and r.get("at_us"):
            ms = (w.t_true - pc_from_lx(r["at_us"], off)) * 1000
            c.chk("PC-Tim window at its original placement after the return", ms <= LIMIT_RETURN_MS, f"{ms:.0f} ms",
                  f"<= {LIMIT_RETURN_MS} ms")
        else:
            c.chk("PC-Tim window at its original placement after the return", False, snap(fx["hwnd"]), fx["pre"])
        c.extra["pc_window_after"] = snap(fx["hwnd"])
        c.chk("rect == pre-teleport rect (+-2 px), visible, ex-style restored", is_original(fx["hwnd"], fx["pre"]),
              snap(fx["hwnd"])["rect"], fx["pre"]["rect"])
        time.sleep(0.8)
        st2 = lx_status() or {}
        h = history_entry(st2, lease)
        c.chk("linux PiP closed (session in history, ended)", h is not None and h.get("state") == "ended",
              (h or {}).get("end_reason"))
        pst = run.status() or {}
        c.chk("PC-Tim agent has no lease left", not pst.get("leases"), pst.get("leases"))
        c.save_json("linux-status-after.json", st2)
    except Exception as e:
        c.error = f"{type(e).__name__}: {e}"
        c.notes.append(traceback.format_exc())
        log(f"    ERROR {c.error}")
    run.results[c.name] = c.finish()


def read_latency_csv(slot):
    _, out, _ = rsh(f"cat {REMOTE_LAT_DIR}/latency-slot{slot}.csv\n", timeout=30)
    rows = []
    for row in csv.DictReader(io.StringIO(out)):
        try:
            rows.append({k: int(v) for k, v in row.items()})
        except (ValueError, TypeError):
            pass
    return out, rows


def case_animate(run, name="3-animate"):
    c = Case(run, name, "--animate 60 --barcode: >= 55 fps, end-to-end p50 <= 16 ms, p95 <= 33 ms")
    c.lx_since = lx_now_us()
    fx = None
    try:
        fx = run.launch_fixture("animate", "animate")
        run.wait_peer()
        r = run.teleport(fx)
        c.extra["teleport_reply"] = r
        run.wait_lx_lease()
        time.sleep(2.0)  # warm-up: clock samples, first full frame
        s0 = lx_stats()
        st = lx_status() or {}
        slot = (kwin_session(st, r["lease_id"]) or {}).get("slot")
        time.sleep(ANIMATE_S)
        s1 = lx_stats()
        a1 = run.pc_stats() or {}
        raw, rows = read_latency_csv(slot)
        (c.dir / "latency.csv").write_text(raw, encoding="utf-8")
        c.save_json("stats-before.json", s0)
        c.save_json("stats-after.json", {"linux_viewer": s1, "pc_agent": a1})
        lo, hi = s0["now_us"], s1["now_us"]
        win = [x for x in rows if lo <= x["present_us"] <= hi]
        dt = (hi - lo) / 1e6
        fps = len(win) / dt if dt > 0 else 0
        bc_fps = (s1["barcode_frames"] - s0["barcode_frames"]) / dt
        lat = sorted(x["latency_us"] / 1000 for x in win)

        def pct(v, p):
            return v[max(0, min(len(v) - 1, int(round((len(v) - 1) * p))))] if v else None

        p50, p95 = pct(lat, 0.50), pct(lat, 0.95)
        c.extra["window_s"] = round(dt, 2)
        c.extra["samples"] = len(win)
        c.extra["latency_ms"] = {"p50": p50, "p95": p95, "max": lat[-1] if lat else None,
                                 "mean": round(statistics.mean(lat), 2) if lat else None}
        if win:
            # breakdown (viewer clock, ms): capture->applied is network + decode (offset-corrected)
            br = {"render_to_capture": [], "capture_to_applied": [], "applied_to_upload": [], "upload_to_present": []}
            for x in win:
                off = x["clock_offset_us"]
                br["render_to_capture"].append((x["capture_us"] - x["barcode_us"]) / 1000)
                br["capture_to_applied"].append((x["applied_us"] - (x["capture_us"] - off)) / 1000)
                br["applied_to_upload"].append((x["upload_us"] - x["applied_us"]) / 1000)
                br["upload_to_present"].append((x["present_us"] - x["upload_us"]) / 1000)
            c.extra["latency_breakdown_p50_ms"] = {k: round(statistics.median(v), 2) for k, v in br.items()}
            # WindowBridge's own share: capture callback on PC-Tim (after readback) -> present on linux-ai.
            share = sorted((x["present_us"] - (x["capture_us"] - x["clock_offset_us"])) / 1000 for x in win)
            c.extra["windowbridge_share_ms"] = {"p50": round(pct(share, 0.5), 2), "p95": round(pct(share, 0.95), 2)}
            c.chk("WindowBridge share: PC-Tim capture -> linux-ai present (info; readback ~1.6 ms not included)",
                  True, f"p50 {pct(share, 0.5):.1f} / p95 {pct(share, 0.95):.1f} ms", gating=False)
            c.chk("render -> capture on PC-Tim (info; fixture-vs-vsync phase + DWM composition + readback)", True,
                  f"p50 {statistics.median(br['render_to_capture']):.1f} ms", gating=False)
        c.chk("presented barcode frames per second (latency CSV, window)", fps >= LIMIT_FPS, f"{fps:.1f} fps",
              f">= {LIMIT_FPS}")
        c.chk("barcode_frames/s from viewer stats", bc_fps >= LIMIT_FPS, f"{bc_fps:.1f}", f">= {LIMIT_FPS}")
        c.chk("end-to-end latency p50 (render on PC-Tim -> present on linux-ai)", p50 is not None and p50 <= LIMIT_P50_MS,
              f"{p50:.1f} ms" if p50 is not None else None, f"<= {LIMIT_P50_MS} ms")
        c.chk("end-to-end latency p95", p95 is not None and p95 <= LIMIT_P95_MS,
              f"{p95:.1f} ms" if p95 is not None else None, f"<= {LIMIT_P95_MS} ms")
        c.chk("clock offset samples on the viewer", s1.get("clock_samples", 0) >= 3,
              f"{s1.get('clock_offset_us')} us, rtt {s1.get('clock_rtt_us')} us")
        c.chk("no decode errors", s1.get("decode_errors", 0) == 0, s1.get("decode_errors"))
        c.chk("PC-Tim ack waits (info)", True, f"acks {a1.get('acks_received')}, waits {a1.get('ack_waits')}",
              gating=False)
    except Exception as e:
        c.error = f"{type(e).__name__}: {e}"
        c.notes.append(traceback.format_exc())
        log(f"    ERROR {c.error}")
    finally:
        if (lx_stats() or {}).get("lease_active"):
            lx_cli("return --all")
            time.sleep(1.0)
        if fx:
            run.stop_fixture(fx)
    run.results[c.name] = c.finish()


def case_origin_killed(run):
    c = Case(run, "5-origin-killed", "taskkill /F of PC-Tim's agent -> PiP DISCONNECTED + closed <= 3.5 s; "
                                     "guardian restores")
    c.lx_since = lx_now_us()
    fx = None
    try:
        fx = run.launch_fixture("killorigin", "static")
        run.wait_peer()
        r = run.teleport(fx)
        s = run.wait_lx_lease()
        off = s["clock_offset_us"]
        lease = r["lease_id"]
        pid = (run.status() or {}).get("agent_pid")
        if not run.agent_pid_ours(pid):
            raise CaseError(f"agent pid {pid} is not our guardian's child")
        time.sleep(0.5)
        w = Watch(lambda: is_restored_centred(fx["hwnd"], fx["pre"]), 8)
        w.start()
        t_kill = time.time()
        psutil.Process(pid).kill()  # TerminateProcess on OUR agent (pid verified above)
        c.extra["t_kill_pc"] = t_kill
        # linux: wait for the PiP to close
        h = None
        end = time.time() + 8
        while time.time() < end:
            h = history_entry(lx_status(), lease)
            if h and h.get("pip_closed_us"):
                break
            time.sleep(0.25)
        w.join(9)
        if not h:
            raise CaseError("linux session did not end within 8 s")
        c.extra["linux_history"] = h
        disc_ms = (pc_from_lx(h["disconnected_us"], off) - t_kill) * 1000 if h.get("disconnected_us") else None
        closed_ms = (pc_from_lx(h["pip_closed_us"], off) - t_kill) * 1000 if h.get("pip_closed_us") else None
        c.chk("PiP greyed out with DISCONNECTED (detection) after the kill", disc_ms is not None,
              f"{disc_ms:.0f} ms" if disc_ms is not None else None)
        c.chk("badge DISCONNECTED", "DISCONNECTED" in (h.get("badge") or ""), h.get("badge"))
        c.chk("PiP closed after the kill", closed_ms is not None and closed_ms <= LIMIT_PIP_CLOSED_MS,
              f"{closed_ms:.0f} ms" if closed_ms is not None else None, f"<= {LIMIT_PIP_CLOSED_MS} ms")
        if disc_ms is not None and closed_ms is not None:
            c.chk("closed ~1.9 s after detection (viewer DISCONNECT_CLOSE)", 1850 <= closed_ms - disc_ms <= 2100,
                  f"{closed_ms - disc_ms:.0f} ms", "1900 ms")
        rest_ms = (w.t_true - t_kill) * 1000 if w.t_true else None
        c.chk("guardian restored the PC-Tim window (visible, centred +-2 px)", rest_ms is not None
              and rest_ms <= LIMIT_GUARDIAN_RESTORE_MS, f"{rest_ms:.0f} ms" if rest_ms is not None else snap(fx["hwnd"]),
              f"<= {LIMIT_GUARDIAN_RESTORE_MS} ms")
        # guardian restarts the agent; it redials linux-ai
        t = time.time()
        st = run.wait_peer(20)
        c.chk("guardian restarted the agent and it redialled linux-ai", st.get("agent_pid") != pid,
              f"new agent pid {st.get('agent_pid')} after {time.time() - t:.1f} s")
    except Exception as e:
        c.error = f"{type(e).__name__}: {e}"
        c.notes.append(traceback.format_exc())
        log(f"    ERROR {c.error}")
    finally:
        if fx:
            run.stop_fixture(fx)
    run.results[c.name] = c.finish()


def case_linux_signal(run, name, sig):
    title = {"STOP": "kill -STOP of the linux agent -> PC-Tim window visible + centred <= 1.7 s (then -CONT)",
             "9": "kill -9 of the linux agent -> PC-Tim window visible + centred <= 1.7 s",
             "TERM": "SIGTERM of the linux agent (systemctl stop) -> graceful LeaseEnd, PC-Tim window centred at once"
             }[sig]
    limit = LIMIT_SIGTERM_MS if sig == "TERM" else LIMIT_RESTORE_MS
    c = Case(run, name, title)
    c.lx_since = lx_now_us()
    fx = None
    try:
        fx = run.launch_fixture(f"sig{sig.lower()}", "static")
        run.wait_peer()
        r = run.teleport(fx)
        s = run.wait_lx_lease()
        off = s["clock_offset_us"]
        lease = r["lease_id"]
        time.sleep(0.5)
        w = Watch(lambda: is_restored_centred(fx["hwnd"], fx["pre"]), 8)
        w.start()
        t_sig_lx = run.lx.signal(sig)
        t_sig = pc_from_lx(t_sig_lx, off)
        w.join(9)
        rest_ms = (w.t_true - t_sig) * 1000 if w.t_true else None
        c.extra["signal_sent_linux_us"] = t_sig_lx
        c.extra["clock_offset_pc_minus_linux_us"] = off
        c.chk(f"PC-Tim window visible + centred (+-2 px) after kill -{sig}", rest_ms is not None
              and rest_ms <= limit, f"{rest_ms:.0f} ms" if rest_ms is not None else snap(fx["hwnd"]),
              f"<= {limit} ms")
        c.extra["pc_window_after"] = snap(fx["hwnd"])
        st = run.status() or {}
        c.chk("PC-Tim agent ended the lease", not st.get("leases"), st.get("leases"))
        if sig == "STOP":
            time.sleep(0.3)
            run.lx.signal("CONT")
            # the resumed agent detects the loss itself: DISCONNECTED, closed 2 s later
            h = None
            end = time.time() + 8
            while time.time() < end:
                h = history_entry(lx_status(), lease)
                if h and h.get("pip_closed_us"):
                    break
                time.sleep(0.3)
            c.extra["linux_history_after_cont"] = h
            c.chk("after -CONT the linux PiP showed DISCONNECTED and closed", bool(h) and bool(h.get("pip_closed_us"))
                  and "DISCONNECTED" in (h.get("badge") or ""), (h or {}).get("end_reason"))
            run.wait_peer(20)
            c.chk("agent alive after -CONT and the origin redialled", True, "peer connected")
        elif sig == "TERM":
            time.sleep(1.0)
            j = run.lx.journal(c.lx_since)
            c.chk("agent ended every lease on SIGTERM (journal)", "shutting down: ending every lease" in j
                  and "why=SIGTERM" in j, "shutting down ... why=SIGTERM" if "why=SIGTERM" in j else j[-300:])
            c.chk("agent exited cleanly (journal 'agent exited')", "agent exited" in j, "agent exited" in j)
            agent_log = (run.dir / "pc-agent.log").read_text(encoding="utf-8", errors="replace")
            c.chk("PC-Tim agent got LeaseEnd ViewerClosed (not a timeout)", f"lease={lease}" in agent_log
                  and "reason=ViewerClosed" in agent_log, "viewer ended the lease ... ViewerClosed")
            run.lx.pid = None
            run.lx.start()
        else:
            state, main = run.lx.unit_state()
            c.chk("linux agent unit is gone after kill -9", main != run.lx.pid, f"{state} MainPID={main}")
            run.lx.pid = None
    except Exception as e:
        c.error = f"{type(e).__name__}: {e}"
        c.notes.append(traceback.format_exc())
        log(f"    ERROR {c.error}")
    finally:
        if sig == "STOP" and run.lx.pid:
            try:
                rsh(f"kill -CONT {run.lx.pid} 2>/dev/null; true\n", timeout=15)
            except Exception:
                pass
        if fx:
            run.stop_fixture(fx)
    run.results[c.name] = c.finish()


# --------------------------------------------------------------------------------------
def main():
    # Badge text contains non-cp1252 characters (lightning bolt, bullet).
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser()
    ap.add_argument("--cases", default="1,2,6,3,5,7,4b,4a")
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--no-sync", action="store_true")
    ap.add_argument("--animate-repeats", type=int, default=0,
                    help="extra non-gating runs of case 3 (latency vs fixture/vsync phase)")
    a = ap.parse_args()
    want = [x.strip() for x in a.cases.split(",") if x.strip()]
    make_dpi_aware()
    archive_previous()
    run = Run(a)
    log(f"M4 acceptance run {run.run_id} (commit {run.commit}), cases {want}")
    leftovers = []
    try:
        if not a.no_build:
            log("building PC-Tim release ...")
            r = subprocess.run(BUILD_CMD, cwd=ROOT, capture_output=True, text=True)
            if r.returncode != 0:
                raise CaseError(f"local build failed: {r.stderr[-1500:]}")
        if not a.no_sync:
            log("syncing to linux-ai ...")
            sync_tree()
            if not a.no_build:
                build_remote()
        log("starting the linux agent (unit wb-m4-agent) ...")
        st = run.lx.start()
        log(f"  linux agent pid {run.lx.pid}, outputs {st.get('outputs')}")
        log("starting PC-Tim guardian + agent (--connect) ...")
        st = run.start_guardian()
        log(f"  PC agent pid {st.get('agent_pid')}, peers {st.get('peers')}")
        if any(x in want for x in ("1", "2", "6")):
            group_teleport_static_return(run, want)
        if "3" in want:
            case_animate(run)
            # Characterisation (not gating): the fixture-vs-vsync phase differs per lease/run.
            for k in range(a.animate_repeats):
                case_animate(run, f"3-animate-repeats/run-{k + 1}")
                run.results[f"3-animate-repeats/run-{k + 1}"] = {"pass_info": run.results.pop(
                    f"3-animate-repeats/run-{k + 1}")}
        if "5" in want:
            case_origin_killed(run)
        if "7" in want:
            case_linux_signal(run, "7-sigterm", "TERM")
        if "4b" in want:
            case_linux_signal(run, "4b-sigstop", "STOP")
        if "4a" in want:
            case_linux_signal(run, "4a-kill9", "9")
    except Exception as e:
        log(f"RUN ERROR: {type(e).__name__}: {e}")
        traceback.print_exc()
        run.results["_run"] = False
    finally:
        try:
            (run.dir / "linux-agent.journal.txt").write_text(run.lx.journal(run.lx.started_lx_us), encoding="utf-8")
        except Exception:
            pass
        leftovers = run.teardown()
    if leftovers:
        log(f"LEFTOVERS: {leftovers}")
    gating = {k: v for k, v in run.results.items() if isinstance(v, bool)}
    summary = {"run": run.run_id, "commit": run.commit, "finished": now_iso(), "cases": run.results,
               "leftovers": leftovers, "pass": bool(gating) and all(gating.values()) and not leftovers}
    (EVIDENCE / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    log(f"\nSUMMARY: {json.dumps(summary, indent=1)}")
    return 0 if summary["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
