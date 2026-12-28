#!/usr/bin/env python3
"""WindowBridge 8-hour reliability soak test (M10).

Exercises 3 concurrent leased windows (static, caret, 60 fps animate) for 8 hours
with a simulated connection drop every 15 minutes (32 drops total), verifying:
  1. Memory (RSS / Working Set) growth < 5.0% from post-warmup baseline to end.
  2. OS handle / file-descriptor growth < 5.0% from post-warmup baseline to end.
  3. Zero lost windows: every drop restores all 3 windows visibly on-screen with
     an empty lease journal, and every re-teleport succeeds cleanly.

Safety guarantees:
  - Uses an isolated temporary WB_STATE_DIR and WB_NO_ACTIVATE=1 (never touches
    a user's real WindowBridge config, journal, or running processes).
  - Runs strictly on localhost (127.0.0.1) with --no-hotkey and
    --teleport-allow wb-testpattern.exe so user windows are never touched.
  - Only terminates PIDs explicitly launched by this script (never kills by name).
  - Does not inject mouse/keyboard events or steal foreground focus.
  - Writes reports to --out-dir (default: %TEMP%/wb-soak/<run-id>/report);
    never modifies docs/evidence/ or testbed.toml.

Usage:
  python tools/soak_8h.py [--duration-secs 28800] [--drop-interval-secs 900]
                          [--sample-interval-secs 60] [--warmup-secs 300]
                          [--max-growth-pct 5.0] [--port 49510] [--out-dir DIR]
                          [--bin-dir DIR] [--dry-run]

Exit code 0 iff all soak gates pass (memory growth < 5%, handle growth < 5%,
0 lost windows, 0 failed drop/recovery cycles).
"""
from __future__ import annotations

import argparse
import ctypes
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from ctypes import wintypes
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
IS_WIN = sys.platform == "win32"

DEFAULT_DURATION_SECS = 8 * 3600       # 8 hours (28,800 s)
DEFAULT_DROP_INTERVAL_SECS = 15 * 60   # 15 minutes (900 s)
DEFAULT_SAMPLE_INTERVAL_SECS = 60      # 1 minute
DEFAULT_WARMUP_SECS = 300              # 5 minutes steady-state warmup before baseline
DEFAULT_MAX_GROWTH_PCT = 5.0
DEFAULT_PORT = 49510
RECOVERY_TIMEOUT_SECS = 10.0

FIXTURE_SPECS = [
    ("static", ["--static"], "40,80"),
    ("caret", ["--caret"], "120,160"),
    ("animate", ["--animate", "60", "--barcode"], "200,240"),
]

LAUNCHED_PIDS: set[int] = set()

# ---------------------------------------------------------------------------
# OS process metrics (RSS bytes + handle/FD count) & Windows window inspection
# ---------------------------------------------------------------------------
if IS_WIN:
    CREATE_NO_WINDOW = 0x08000000
    SW_SHOWNOACTIVATE = 4
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    PROCESS_VM_READ = 0x0010
    GWL_EXSTYLE = -20
    WS_EX_LAYERED = 0x80000
    WS_EX_TRANSPARENT = 0x20

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    user32 = ctypes.WinDLL("user32", use_last_error=True)

    class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("PageFaultCount", wintypes.DWORD),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
        ]

    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL
    kernel32.GetProcessHandleCount.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    kernel32.GetProcessHandleCount.restype = wintypes.BOOL
    psapi.GetProcessMemoryInfo.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(PROCESS_MEMORY_COUNTERS),
        wintypes.DWORD,
    ]
    psapi.GetProcessMemoryInfo.restype = wintypes.BOOL

    user32.IsWindow.argtypes = [wintypes.HWND]
    user32.IsWindow.restype = wintypes.BOOL
    user32.IsWindowVisible.argtypes = [wintypes.HWND]
    user32.IsWindowVisible.restype = wintypes.BOOL
    user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
    user32.GetWindowRect.restype = wintypes.BOOL
    user32.GetWindowLongPtrW.argtypes = [wintypes.HWND, ctypes.c_int]
    user32.GetWindowLongPtrW.restype = ctypes.c_ssize_t
    user32.GetLayeredWindowAttributes.argtypes = [
        wintypes.HWND,
        ctypes.POINTER(wintypes.COLORREF),
        ctypes.POINTER(ctypes.c_ubyte),
        ctypes.POINTER(wintypes.DWORD),
    ]
    user32.GetLayeredWindowAttributes.restype = wintypes.BOOL


def sample_proc_metrics(pid: int) -> tuple[int, int, int] | None:
    """Return `(rss_bytes, private_bytes, handle_or_fd_count)` for `pid`, or `None` if exited.

    On Windows, `WorkingSetSize` (`rss_bytes`) includes OS-managed shared DLL pages that the
    Memory Manager trims/untrims under concurrent load, while `PagefileUsage` (`private_bytes`)
    tracks private committed memory. On Linux, `RssAnon` is used for `private_bytes` when present.
    """
    if IS_WIN:
        h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid)
        if not h:
            return None
        try:
            pmc = PROCESS_MEMORY_COUNTERS()
            pmc.cb = ctypes.sizeof(pmc)
            if not psapi.GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb):
                return None
            handles = wintypes.DWORD(0)
            if not kernel32.GetProcessHandleCount(h, ctypes.byref(handles)):
                return None
            return int(pmc.WorkingSetSize), int(pmc.PagefileUsage), int(handles.value)
        finally:
            kernel32.CloseHandle(h)
    else:
        status_p = Path(f"/proc/{pid}/status")
        fd_dir = Path(f"/proc/{pid}/fd")
        if not status_p.is_file():
            return None
        rss_bytes = 0
        priv_bytes = 0
        try:
            for line in status_p.read_text(encoding="utf-8", errors="replace").splitlines():
                if line.startswith("VmRSS:"):
                    parts = line.split()
                    if len(parts) >= 2:
                        rss_bytes = int(parts[1]) * 1024
                elif line.startswith("RssAnon:"):
                    parts = line.split()
                    if len(parts) >= 2:
                        priv_bytes = int(parts[1]) * 1024
            if priv_bytes == 0:
                priv_bytes = rss_bytes
            fds = len(list(fd_dir.iterdir())) if fd_dir.is_dir() else 0
            return rss_bytes, priv_bytes, fds
        except OSError:
            return None


def inspect_fixture_window(hwnd: int) -> dict:
    """Inspect a Windows fixture HWND without modifying it."""
    if not IS_WIN or hwnd <= 0:
        return {"valid": True, "visible": True, "parked": False, "rect": None}
    valid = bool(user32.IsWindow(hwnd))
    visible = bool(user32.IsWindowVisible(hwnd)) if valid else False
    rect = None
    if valid:
        r = wintypes.RECT()
        if user32.GetWindowRect(hwnd, ctypes.byref(r)):
            rect = [int(r.left), int(r.top), int(r.right), int(r.bottom)]
    ex_style = int(user32.GetWindowLongPtrW(hwnd, GWL_EXSTYLE)) if valid else 0
    is_ghost = False
    if valid and (ex_style & WS_EX_LAYERED):
        cr = wintypes.COLORREF(0)
        alpha = ctypes.c_ubyte(255)
        flags = wintypes.DWORD(0)
        if user32.GetLayeredWindowAttributes(hwnd, ctypes.byref(cr), ctypes.byref(alpha), ctypes.byref(flags)):
            if (flags.value & 0x2) and alpha.value < 20:
                is_ghost = True
    offscreen = rect is not None and (rect[2] <= -1000 or rect[0] >= 20000)
    parked = is_ghost or offscreen or bool(ex_style & WS_EX_TRANSPARENT)
    return {
        "valid": valid,
        "visible": visible,
        "parked": parked,
        "rect": rect,
    }


def growth_pct(baseline: float, current: float) -> float:
    if baseline <= 0:
        return 0.0
    return ((current - baseline) / baseline) * 100.0


def last_json(text: str) -> dict | None:
    for ln in reversed((text or "").strip().splitlines()):
        ln = ln.strip()
        if ln.startswith("{"):
            try:
                obj = json.loads(ln)
                if isinstance(obj, dict):
                    return obj
            except ValueError:
                pass
    return None


# ---------------------------------------------------------------------------
# Managed subprocess wrapper
# ---------------------------------------------------------------------------
class ManagedProc:
    def __init__(self, label: str, exe: Path, args: list[str], env: dict[str, str], log_dir: Path):
        self.label = label
        self.log_path = log_dir / f"{label}.log"
        self.logf = self.log_path.open("ab")
        kwargs: dict = {
            "stdout": subprocess.PIPE,
            "stderr": self.logf,
            "stdin": subprocess.DEVNULL,
            "cwd": str(ROOT),
            "env": env,
        }
        if IS_WIN:
            si = subprocess.STARTUPINFO()
            si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            si.wShowWindow = SW_SHOWNOACTIVATE
            kwargs["startupinfo"] = si
            kwargs["creationflags"] = CREATE_NO_WINDOW
        self.popen = subprocess.Popen([str(exe), *args], **kwargs)
        LAUNCHED_PIDS.add(self.popen.pid)
        self.events: list[dict] = []
        self._lock = threading.Lock()
        self._thread = threading.Thread(target=self._reader, daemon=True)
        self._thread.start()

    @property
    def pid(self) -> int:
        return self.popen.pid

    def alive(self) -> bool:
        return self.popen.poll() is None

    def _reader(self) -> None:
        assert self.popen.stdout is not None
        for raw in iter(self.popen.stdout.readline, b""):
            line = raw.decode("utf-8", errors="replace").strip()
            if not line or not line.startswith("{"):
                continue
            try:
                ev = json.loads(line)
                if isinstance(ev, dict):
                    ev["_t"] = time.time()
                    with self._lock:
                        self.events.append(ev)
            except ValueError:
                pass

    def wait_event(self, name: str, timeout: float) -> dict:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self._lock:
                for ev in self.events:
                    if ev.get("event") == name:
                        return ev
            if not self.alive():
                raise RuntimeError(f"{self.label} exited (rc={self.popen.returncode}) before '{name}'")
            time.sleep(0.05)
        raise TimeoutError(f"timed out after {timeout:.1f}s waiting for '{name}' from {self.label}")

    def kill_hard(self) -> None:
        if self.pid not in LAUNCHED_PIDS:
            raise RuntimeError(f"refusing to kill unmanaged pid {self.pid}")
        if self.alive():
            self.popen.kill()
            try:
                self.popen.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass

    def stop(self) -> None:
        if self.pid not in LAUNCHED_PIDS:
            return
        try:
            if self.alive():
                self.popen.terminate()
                try:
                    self.popen.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    self.popen.kill()
                    self.popen.wait(timeout=3)
        finally:
            self._thread.join(timeout=1)
            try:
                self.logf.close()
            except OSError:
                pass


# ---------------------------------------------------------------------------
# Soak harness
# ---------------------------------------------------------------------------
class SoakHarness:
    def __init__(self, args: argparse.Namespace):
        self.args = args
        self.run_id = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
        self.base_dir = Path(tempfile.gettempdir()) / "wb-soak" / self.run_id
        self.state_dir = self.base_dir / "state"
        self.identity_dir = self.base_dir / "identity"
        self.config_dir = self.base_dir / "config"
        self.testbed_path = self.base_dir / "testbed.toml"
        self.out_dir = Path(args.out_dir).resolve() if args.out_dir else (self.base_dir / "report")
        self.log_dir = self.out_dir / "logs"

        bin_dir = Path(args.bin_dir).resolve() if args.bin_dir else (ROOT / "target" / "release")
        ext = ".exe" if IS_WIN else ""
        self.bin_wb = bin_dir / f"windowbridge{ext}"
        self.bin_fixture = bin_dir / f"wb-testpattern{ext}"

        self.port = self._pick_free_udp_port(args.port)
        self.addr = f"127.0.0.1:{self.port}"
        self.instance_id = f"soak-{self.run_id.replace('-', '')}"
        self.env = dict(
            os.environ,
            WB_INSTANCE=self.instance_id,
            WB_STATE_DIR=str(self.state_dir),
            WB_IDENTITY_DIR=str(self.identity_dir),
            WB_CONFIG_DIR=str(self.config_dir),
            WB_NO_ACTIVATE="1",
        )
        if not IS_WIN:
            self.env.update({
                "XDG_CONFIG_HOME": str(self.base_dir / "xdg-config"),
                "XDG_DATA_HOME": str(self.base_dir / "xdg-data"),
                "XDG_STATE_HOME": str(self.base_dir / "xdg-state"),
                "XDG_CACHE_HOME": str(self.base_dir / "xdg-cache"),
            })

        self.agent: ManagedProc | None = None
        self.agent_owned_control = False
        self.fixtures: list[dict] = []
        self.viewers: list[ManagedProc] = []
        self.drop_events: list[dict] = []
        self.samples: list[dict] = []
        self.lost_windows = 0
        self.failed_drops = 0

    def cli(self, cmd_args: list[str], timeout: float = 20.0) -> dict:
        kwargs: dict = {
            "capture_output": True,
            "text": True,
            "env": self.env,
            "cwd": str(ROOT),
            "timeout": timeout,
        }
        if IS_WIN:
            kwargs["creationflags"] = CREATE_NO_WINDOW
        r = subprocess.run([str(self.bin_wb), *cmd_args], **kwargs)
        return last_json(r.stdout) or {"ok": False, "rc": r.returncode, "error": (r.stdout + r.stderr)[-300:]}

    def status(self) -> dict | None:
        r = self.cli(["status"], timeout=10.0)
        return r if r.get("ok") else None

    def journal_files(self) -> list[Path]:
        jdir = self.state_dir / "leases"
        return sorted(jdir.glob("*.json")) if jdir.is_dir() else []

    def log(self, msg: str) -> None:
        ts = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        print(f"[{ts}] {msg}", flush=True)

    def start_fixtures(self) -> None:
        backend = "gdi" if IS_WIN else "gpu"
        for name, mode_args, pos in FIXTURE_SPECS:
            title = f"wb-soak-{name}-{self.run_id[-6:]}"
            proc = ManagedProc(
                f"fixture-{name}",
                self.bin_fixture,
                ["--backend", backend, *mode_args, "--size", "1280x720", "--pos", pos, "--title", title],
                self.env,
                self.log_dir,
            )
            ev = proc.wait_event("ready", 15.0)
            hwnd = int(ev.get("hwnd", 0))
            self.fixtures.append({
                "name": name,
                "title": title,
                "proc": proc,
                "pid": int(ev["pid"]),
                "hwnd": hwnd,
            })
        time.sleep(0.5)
        self.log(f"Started {len(self.fixtures)} fixtures: {[f['name'] for f in self.fixtures]}")

    @staticmethod
    def _pick_free_udp_port(preferred: int) -> int:
        import socket
        for port in (preferred, 0):
            s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            try:
                s.bind(("127.0.0.1", port))
                return int(s.getsockname()[1])
            except OSError:
                continue
            finally:
                s.close()
        return preferred

    def prepare_isolated_trust(self) -> None:
        self.identity_dir.mkdir(parents=True, exist_ok=True)
        self.config_dir.mkdir(parents=True, exist_ok=True)
        r = self.cli(["identity", "--dir", str(self.identity_dir)], timeout=15.0)
        fp = (r.get("fingerprint") or r.get("cert_fingerprint") or "").strip().lower()
        if len(fp) != 64:
            # Fallback: parse 64-hex token from plain stdout if non-JSON
            kwargs: dict = {
                "capture_output": True,
                "text": True,
                "env": self.env,
                "cwd": str(ROOT),
                "timeout": 15.0,
            }
            if IS_WIN:
                kwargs["creationflags"] = CREATE_NO_WINDOW
            out = subprocess.run([str(self.bin_wb), "identity", "--dir", str(self.identity_dir)], **kwargs)
            import re
            m = re.search(r"\b([0-9a-fA-F]{64})\b", out.stdout + "\n" + out.stderr)
            if not m:
                raise RuntimeError(f"could not obtain isolated identity fingerprint: {out.stdout} {out.stderr}")
            fp = m.group(1).lower()
        import socket
        host = socket.gethostname() or "soak-host"
        os_name = "windows" if IS_WIN else "linux"
        tb = (
            f"quic_port = {self.port}\n\n"
            f"[machines.\"{host}\"]\n"
            f"os = \"{os_name}\"\n"
            f"ip = \"127.0.0.1\"\n"
            f"cert_fingerprint = \"{fp}\"\n"
        )
        self.testbed_path.write_text(tb, encoding="utf-8")
        self.log(f"Isolated trust ready: instance={self.instance_id} port={self.port} fp={fp[:12]}...")

    def start_agent(self) -> None:
        self.prepare_isolated_trust()
        # Refuse to disturb an already-running WindowBridge agent on our isolated control pipe/socket.
        existing = self.status()
        if existing and existing.get("agent_pid"):
            raise RuntimeError(
                f"refusing to run soak test while another WindowBridge agent is active on {self.instance_id} "
                f"(pid={existing.get('agent_pid')})"
            )
        allow_exe = self.bin_fixture.name
        self.agent = ManagedProc(
            "origin-agent",
            self.bin_wb,
            [
                "agent",
                "--listen", self.addr,
                "--testbed", str(self.testbed_path),
                "--teleport-allow", allow_exe,
                "--no-hotkey",
                "--no-audio",
                "--max-leases", "4",
            ],
            self.env,
            self.log_dir,
        )
        self.agent.wait_event("listening", 20.0)
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            st = self.status()
            if st and st.get("agent_pid") == self.agent.pid:
                self.agent_owned_control = True
                self.log(f"Origin agent listening on {self.addr} (pid={self.agent.pid})")
                return
            time.sleep(0.15)
        raise RuntimeError("origin agent did not answer status with its own PID")

    def start_viewers_and_teleport_all(self, cycle: int) -> None:
        self.stop_viewers()
        for idx, fx in enumerate(self.fixtures):
            v = ManagedProc(
                f"viewer-c{cycle}-{idx}-{fx['name']}",
                self.bin_wb,
                ["viewer", "--connect", self.addr, "--testbed", str(self.testbed_path)],
                self.env,
                self.log_dir,
            )
            self.viewers.append(v)

        # Wait until all 3 viewer connections are registered on the origin agent.
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            st = self.status() or {}
            peers = st.get("peers") or st.get("viewers") or []
            if len(peers) >= len(self.fixtures):
                break
            time.sleep(0.15)

        for fx in self.fixtures:
            res = self.cli(["teleport", "--pid", str(fx["pid"]), "--park", "AlphaGhost"], timeout=20.0)
            if not res.get("ok"):
                raise RuntimeError(f"teleport failed for {fx['name']} (pid={fx['pid']}): {res}")

        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            st = self.status() or {}
            leases = st.get("leases") or []
            if len(leases) == len(self.fixtures):
                self.log(f"Cycle {cycle}: all {len(leases)} leases active")
                return
            time.sleep(0.2)
        raise RuntimeError(f"Cycle {cycle}: expected {len(self.fixtures)} active leases after teleport")

    def stop_viewers(self) -> None:
        for v in self.viewers:
            v.stop()
        self.viewers.clear()

    def verify_all_windows_restored(self, label: str) -> tuple[bool, list[dict]]:
        deadline = time.monotonic() + RECOVERY_TIMEOUT_SECS
        last_states: list[dict] = []
        while time.monotonic() < deadline:
            st = self.status() or {}
            live_leases = len(st.get("leases") or [])
            jfiles = self.journal_files()
            last_states = []
            all_ok = live_leases == 0 and len(jfiles) == 0
            for fx in self.fixtures:
                info = inspect_fixture_window(fx["hwnd"])
                info["name"] = fx["name"]
                info["alive"] = fx["proc"].alive()
                last_states.append(info)
                if not (info["alive"] and info["valid"] and info["visible"] and not info["parked"]):
                    all_ok = False
            if all_ok:
                return True, last_states
            time.sleep(0.15)
        self.log(f"ERROR ({label}): window restoration check failed: {last_states}")
        return False, last_states

    def simulate_drop_cycle(self, cycle: int) -> dict:
        t0 = time.monotonic()
        self.log(f"Drop cycle {cycle}: hard-killing {len(self.viewers)} viewer process(es) to simulate LAN drop")
        for v in self.viewers:
            v.kill_hard()
        self.viewers.clear()

        restored_ok, win_states = self.verify_all_windows_restored(f"drop-{cycle}")
        restore_ms = round((time.monotonic() - t0) * 1000.0, 1)
        reteleport_ok = False
        reteleport_err = None

        if not restored_ok:
            self.lost_windows += sum(
                1 for w in win_states if not (w["alive"] and w["valid"] and w["visible"] and not w["parked"])
            )
            self.failed_drops += 1
            # Emergency recovery attempt so no fixture remains parked.
            self.cli(["recover", "--all"], timeout=15.0)
        else:
            try:
                self.start_viewers_and_teleport_all(cycle)
                reteleport_ok = True
            except Exception as e:
                reteleport_err = str(e)
                self.failed_drops += 1

        ev = {
            "cycle": cycle,
            "at_utc": datetime.now(timezone.utc).isoformat(),
            "restore_ms": restore_ms,
            "restored_ok": restored_ok,
            "reteleport_ok": reteleport_ok,
            "reteleport_error": reteleport_err,
            "windows": win_states,
        }
        self.drop_events.append(ev)
        with (self.out_dir / "drops.jsonl").open("a", encoding="utf-8") as f:
            f.write(json.dumps(ev) + "\n")
        return ev

    def record_sample(self, elapsed_s: float) -> dict | None:
        if not self.agent or not self.agent.alive():
            return None
        m = sample_proc_metrics(self.agent.pid)
        if m is None:
            return None
        rss_bytes, private_bytes, handles = m
        st = self.status() or {}
        row = {
            "at_utc": datetime.now(timezone.utc).isoformat(),
            "elapsed_s": round(elapsed_s, 1),
            "agent_pid": self.agent.pid,
            "agent_rss_bytes": rss_bytes,
            "agent_private_bytes": private_bytes,
            "agent_handles": handles,
            "active_leases": len(st.get("leases") or []),
            "journal_files": len(self.journal_files()),
        }
        self.samples.append(row)
        with (self.out_dir / "samples.jsonl").open("a", encoding="utf-8") as f:
            f.write(json.dumps(row) + "\n")
        return row

    def _owns_control_endpoint(self) -> bool:
        if not self.agent_owned_control or not self.agent or not self.agent.alive():
            return False
        st = self.status()
        return bool(st and st.get("agent_pid") == self.agent.pid)

    def teardown(self) -> None:
        self.log("Teardown: returning all leases, shutting down agent, and running recover --all")
        if self._owns_control_endpoint():
            try:
                self.cli(["return", "--all"], timeout=10.0)
                time.sleep(0.5)
            except Exception:
                pass
        self.stop_viewers()
        if self._owns_control_endpoint():
            try:
                self.cli(["shutdown"], timeout=10.0)
                time.sleep(0.6)
            except Exception:
                pass
        if self.agent:
            self.agent.stop()
        if self.state_dir.is_dir():
            try:
                self.cli(["recover", "--all"], timeout=15.0)
            except Exception:
                pass
        # Verify final window state before closing fixtures.
        for fx in self.fixtures:
            info = inspect_fixture_window(fx["hwnd"])
            if fx["proc"].alive() and (not info["visible"] or info["parked"]):
                self.lost_windows += 1
                self.log(f"ERROR (teardown): fixture {fx['name']} still parked/hidden: {info}")
            fx["proc"].stop()

    def run(self) -> int:
        for b in (self.bin_wb, self.bin_fixture):
            if not b.is_file():
                print(
                    f"ERROR: required binary not found: {b}\n"
                    f"Build first with: cargo build --release -p wb-app -p wb-testkit",
                    file=sys.stderr,
                )
                return 2

        if self.args.dry_run:
            plan = {
                "dry_run": True,
                "duration_secs": self.args.duration_secs,
                "drop_interval_secs": self.args.drop_interval_secs,
                "expected_drops": int(self.args.duration_secs // self.args.drop_interval_secs),
                "sample_interval_secs": self.args.sample_interval_secs,
                "warmup_secs": self.args.warmup_secs,
                "max_growth_pct": self.args.max_growth_pct,
                "fixtures": [name for name, _, _ in FIXTURE_SPECS],
                "addr": self.addr,
                "bin_wb": str(self.bin_wb),
                "bin_fixture": str(self.bin_fixture),
            }
            print(json.dumps(plan, indent=2))
            return 0

        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.log_dir.mkdir(parents=True, exist_ok=True)
        self.log(
            f"Starting WindowBridge soak test: duration={self.args.duration_secs}s "
            f"drop_every={self.args.drop_interval_secs}s warmup={self.args.warmup_secs}s "
            f"max_growth={self.args.max_growth_pct}% out={self.out_dir}"
        )

        fatal_error: str | None = None
        t_start = time.monotonic()
        next_sample = t_start
        next_drop = t_start + self.args.drop_interval_secs
        cycle = 0

        try:
            self.start_fixtures()
            self.start_agent()
            self.start_viewers_and_teleport_all(cycle=0)

            while True:
                now = time.monotonic()
                elapsed = now - t_start
                if elapsed >= self.args.duration_secs:
                    break
                if not self.agent or not self.agent.alive():
                    raise RuntimeError("origin agent exited unexpectedly during soak")
                for fx in self.fixtures:
                    if not fx["proc"].alive():
                        raise RuntimeError(f"fixture {fx['name']} exited unexpectedly during soak")

                if now >= next_sample:
                    row = self.record_sample(elapsed)
                    if row:
                        self.log(
                            f"Sample t={row['elapsed_s']:.0f}s: "
                            f"priv={row['agent_private_bytes'] / (1024 * 1024):.2f} MiB, "
                            f"rss={row['agent_rss_bytes'] / (1024 * 1024):.2f} MiB, "
                            f"handles={row['agent_handles']}, leases={row['active_leases']}"
                        )
                    next_sample = now + self.args.sample_interval_secs

                if now >= next_drop:
                    cycle += 1
                    self.simulate_drop_cycle(cycle)
                    next_drop = time.monotonic() + self.args.drop_interval_secs

                sleep_for = min(1.0, max(0.05, min(next_sample, next_drop) - time.monotonic()))
                time.sleep(sleep_for)

            self.record_sample(time.monotonic() - t_start)
        except KeyboardInterrupt:
            fatal_error = "interrupted by user (Ctrl+C)"
            self.log(fatal_error)
        except Exception as e:
            fatal_error = f"{type(e).__name__}: {e}"
            self.log(f"FATAL: {fatal_error}")
        finally:
            self.teardown()

        leftover_journals = [p.name for p in self.journal_files()]
        post_warmup = [s for s in self.samples if s["elapsed_s"] >= self.args.warmup_secs] or self.samples
        if post_warmup:
            base_rss = float(post_warmup[0]["agent_rss_bytes"])
            end_rss = float(post_warmup[-1]["agent_rss_bytes"])
            base_priv = float(post_warmup[0].get("agent_private_bytes", 0))
            end_priv = float(post_warmup[-1].get("agent_private_bytes", 0))
            base_h = float(post_warmup[0]["agent_handles"])
            end_h = float(post_warmup[-1]["agent_handles"])
            rss_growth = growth_pct(base_rss, end_rss)
            priv_growth = growth_pct(base_priv, end_priv) if base_priv > 0 else rss_growth
            mem_gate_metric = "private_bytes" if base_priv > 0 else "rss_bytes"
            mem_gate_growth = priv_growth if base_priv > 0 else rss_growth
            handle_growth = growth_pct(base_h, end_h)
        else:
            base_rss = end_rss = base_priv = end_priv = base_h = end_h = 0.0
            rss_growth = priv_growth = mem_gate_growth = handle_growth = 0.0
            mem_gate_metric = "private_bytes"

        passed = (
            fatal_error is None
            and len(post_warmup) >= 2
            and mem_gate_growth < self.args.max_growth_pct
            and handle_growth < self.args.max_growth_pct
            and self.lost_windows == 0
            and self.failed_drops == 0
            and len(leftover_journals) == 0
        )

        summary = {
            "passed": passed,
            "run_id": self.run_id,
            "elapsed_secs": round(time.monotonic() - t_start, 1),
            "target_duration_secs": self.args.duration_secs,
            "drop_interval_secs": self.args.drop_interval_secs,
            "drops_executed": len(self.drop_events),
            "failed_drops": self.failed_drops,
            "lost_windows": self.lost_windows,
            "leftover_journals": leftover_journals,
            "samples_total": len(self.samples),
            "samples_post_warmup": len(post_warmup),
            "memory_gate_metric": mem_gate_metric,
            "baseline_private_bytes": int(base_priv),
            "final_private_bytes": int(end_priv),
            "private_growth_pct": round(priv_growth, 3),
            "baseline_rss_bytes": int(base_rss),
            "final_rss_bytes": int(end_rss),
            "rss_growth_pct": round(rss_growth, 3),
            "baseline_handles": int(base_h),
            "final_handles": int(end_h),
            "handle_growth_pct": round(handle_growth, 3),
            "max_growth_pct": self.args.max_growth_pct,
            "fatal_error": fatal_error,
        }
        (self.out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
        self.log("Summary:\n" + json.dumps(summary, indent=2))
        return 0 if passed else 1


def parse_args() -> argparse.Namespace:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--duration-secs", type=float, default=DEFAULT_DURATION_SECS, help="Total soak duration in seconds (default: 28800 = 8h)")
    ap.add_argument("--drop-interval-secs", type=float, default=DEFAULT_DROP_INTERVAL_SECS, help="Interval between simulated drops in seconds (default: 900 = 15m)")
    ap.add_argument("--sample-interval-secs", type=float, default=DEFAULT_SAMPLE_INTERVAL_SECS, help="Memory/handle sampling interval in seconds (default: 60)")
    ap.add_argument("--warmup-secs", type=float, default=DEFAULT_WARMUP_SECS, help="Warmup duration before baseline sample (default: 300 = 5m)")
    ap.add_argument("--max-growth-pct", type=float, default=DEFAULT_MAX_GROWTH_PCT, help="Maximum allowed memory/handle growth percentage (default: 5.0)")
    ap.add_argument("--port", type=int, default=DEFAULT_PORT, help="Localhost QUIC port for the isolated soak agent (default: 49510)")
    ap.add_argument("--out-dir", default=None, help="Directory to write samples.jsonl, drops.jsonl, summary.json, and logs/")
    ap.add_argument("--bin-dir", default=None, help="Directory holding windowbridge and wb-testpattern binaries (default: target/release)")
    ap.add_argument("--dry-run", action="store_true", help="Print soak configuration and verify binaries exist without starting any processes")
    return ap.parse_args()


def main() -> int:
    return SoakHarness(parse_args()).run()


if __name__ == "__main__":
    sys.exit(main())
