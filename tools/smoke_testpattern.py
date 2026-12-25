#!/usr/bin/env python3
"""Smoke test for the wb-testpattern fixture (Windows only; stdlib + ctypes).

Launches the release (preferred) or debug binary for each case, reads the `ready` line,
asserts exit code 0, an `exit` line and case-specific checks, and writes
docs/evidence/M0/testpattern-smoke/result.json. Exits non-zero on any failure.

Usage: python tools/smoke_testpattern.py [--bin PATH]
"""

import argparse
import ctypes
import json
import queue
import subprocess
import sys
import tempfile
import threading
import time
from ctypes import wintypes
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EVIDENCE = ROOT / "docs" / "evidence" / "M0" / "testpattern-smoke"

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.PostMessageW.restype = wintypes.BOOL
user32.ClientToScreen.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.POINT)]
user32.ClientToScreen.restype = wintypes.BOOL
user32.IsWindow.argtypes = [wintypes.HWND]
user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
ENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
user32.EnumChildWindows.argtypes = [wintypes.HWND, ENUMPROC, wintypes.LPARAM]

WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP = 0x0200, 0x0201, 0x0202
WM_CHAR, WM_MOUSEWHEEL = 0x0102, 0x020A


def now_iso():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


class Results:
    def __init__(self):
        self.assertions = []

    def check(self, name, expected, actual, ok=None):
        if ok is None:
            ok = expected == actual
        self.assertions.append(
            {"name": name, "expected": expected, "actual": actual, "pass": bool(ok)}
        )
        print(f"  [{'PASS' if ok else 'FAIL'}] {name}: expected={expected!r} actual={actual!r}")
        return ok


def find_binary(explicit):
    if explicit:
        return Path(explicit)
    cands = [ROOT / "target" / d / "wb-testpattern.exe" for d in ("release", "debug")]
    existing = [c for c in cands if c.exists()]
    if not existing:
        sys.exit("wb-testpattern.exe not found; run `cargo build -p wb-testkit [--release]`")
    return max(existing, key=lambda p: p.stat().st_mtime)


class Run:
    """One fixture process with line-buffered stdout reading."""

    def __init__(self, binary, args):
        self.proc = subprocess.Popen(
            [str(binary), *args],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
        )
        self.lines = queue.Queue()
        threading.Thread(target=self._pump, daemon=True).start()
        self.stderr = []
        threading.Thread(target=lambda: self.stderr.append(self.proc.stderr.read()), daemon=True).start()
        self.all_lines = []

    def _pump(self):
        for line in self.proc.stdout:
            self.lines.put(line.strip())
        self.lines.put(None)

    def next_json(self, timeout):
        try:
            line = self.lines.get(timeout=timeout)
        except queue.Empty:
            return None
        if line is None:
            return None
        self.all_lines.append(line)
        try:
            return json.loads(line)
        except json.JSONDecodeError:
            return {"_raw": line}

    def finish(self, timeout):
        """Wait for exit; kill if still alive. Returns (exit_code, exit_event, killed)."""
        killed = False
        deadline = time.time() + timeout
        exit_event = None
        while time.time() < deadline:
            ev = self.next_json(0.2)
            if ev and ev.get("event") == "exit":
                exit_event = ev
            if self.proc.poll() is not None:
                break
        if self.proc.poll() is None:
            killed = True
            self.proc.kill()
        code = self.proc.wait(timeout=10)
        while True:  # drain remaining output
            try:
                line = self.lines.get(timeout=0.3)
            except queue.Empty:
                break
            if line is None:
                break
            try:
                ev = json.loads(line)
            except json.JSONDecodeError:
                continue
            if ev.get("event") == "exit":
                exit_event = ev
        return code, exit_event, killed


def child_classes(hwnd):
    out = []

    def cb(h, _lp):
        buf = ctypes.create_unicode_buffer(64)
        user32.GetClassNameW(h, buf, 64)
        out.append(buf.value)
        return True

    user32.EnumChildWindows(hwnd, ENUMPROC(cb), 0)
    return out


def run_case(res, binary, name, args, secs, extra=None):
    print(f"== {name}: wb-testpattern {' '.join(args)}")
    run = Run(binary, args + ["--exit-after", str(secs)])
    ready = run.next_json(30)
    ok_ready = bool(ready and ready.get("event") == "ready")
    res.check(f"{name}: ready line", "event=ready", ready, ok_ready)
    info = {}
    if ok_ready:
        info = ready
        res.check(f"{name}: ready has pid/hwnd", True, bool(ready.get("pid") and ready.get("hwnd")))
        if extra:
            extra(run, ready)
    code, exit_ev, killed = run.finish(secs + 20)
    res.check(f"{name}: not killed (exited on its own)", False, killed)
    res.check(f"{name}: exit code", 0, code)
    res.check(f"{name}: exit line present", True, bool(exit_ev), bool(exit_ev))
    if not exit_ev:
        print("   stderr:", "".join(run.stderr)[:500])
    return info, exit_ev or {}


def within(actual, expected, tol):
    return abs(actual - expected) <= tol * expected


def check_input_log(res, log_path, screen):
    recs = []
    try:
        for line in Path(log_path).read_text(encoding="utf-8").splitlines():
            if line.strip():
                recs.append(json.loads(line))
    except (OSError, json.JSONDecodeError) as e:
        res.check("input: log readable", "valid JSONL", str(e), False)
        return
    res.check("input: log readable", "valid JSONL", f"{len(recs)} records", bool(recs))

    def find(pred):
        return next((r for r in recs if pred(r)), None)

    mm = find(lambda r: r["kind"] == "mouse_move" and r.get("x") == 100 and r.get("y") == 200)
    res.check("input: mouse_move at (100,200)", {"x": 100, "y": 200}, mm and {"x": mm["x"], "y": mm["y"]}, bool(mm))
    for pressed in (True, False):
        b = find(lambda r: r["kind"] == "button" and r.get("button") == "left"
                 and r.get("pressed") is pressed and r.get("x") == 100 and r.get("y") == 200)
        res.check(f"input: left button pressed={pressed} at (100,200)", True, bool(b))
    ch = find(lambda r: r["kind"] == "char" and r.get("ch") == "é")
    res.check("input: WM_CHAR e-acute", "é", ch and ch["ch"], bool(ch))
    wh = find(lambda r: r["kind"] == "wheel")
    exp = {"screen_x": screen[0], "screen_y": screen[1], "x": 100, "y": 200, "delta": 120}
    act = wh and {k: wh.get(k) for k in exp}
    res.check("input: wheel screen+client coords", exp, act, bool(wh) and act == exp)
    if mm:
        res.check("input: records carry mods + target", True,
                  isinstance(mm.get("mods"), dict) and mm.get("target") == "WbTestPattern",
                  isinstance(mm.get("mods"), dict) and mm.get("target") == "WbTestPattern")
    kinds = [r["kind"] for r in recs]
    res.check("input: all records have t_us", True, all("t_us" in r for r in recs))
    print("   kinds:", kinds)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin")
    args = ap.parse_args()
    binary = find_binary(args.bin)
    run_case.binary = binary
    print(f"binary: {binary}")
    res = Results()
    started = now_iso()

    # gdi --static
    _, ev = run_case(res, binary, "gdi static", ["--backend", "gdi", "--static"], 3)
    res.check("gdi static: frames_rendered", 1, ev.get("frames_rendered"))
    res.check("gdi static: paints >= 1", True, (ev.get("paints") or 0) >= 1)

    # gdi --caret
    _, ev = run_case(res, binary, "gdi caret", ["--backend", "gdi", "--caret"], 3)
    res.check("gdi caret: frames_rendered", 1, ev.get("frames_rendered"))
    paints = ev.get("paints") or 0
    res.check("gdi caret: paints >= 4 (caret toggled ~5x in 3 s)", ">=4", paints, paints >= 4)

    # gdi --animate 60
    _, ev = run_case(res, binary, "gdi animate", ["--backend", "gdi", "--animate", "60"], 5)
    fr = ev.get("frames_rendered") or 0
    res.check("gdi animate: frames_rendered within +/-15% of 300", "255..345", fr, within(fr, 300, 0.15))

    # gdi --video
    _, ev = run_case(res, binary, "gdi video", ["--backend", "gdi", "--video"], 3)
    fr = ev.get("frames_rendered") or 0
    res.check("gdi video: frames_rendered >= 70% of 180", ">=126", fr, fr >= 126)

    # gdi --nested
    def nested_extra(run, ready):
        time.sleep(0.5)
        classes = child_classes(ready["hwnd"])
        want = {"Button", "Edit", "SysListView32", "ScrollBar"}
        got = {c for c in classes if c in want}
        res.check("gdi nested: child control classes", sorted(want), sorted(got), got == want)

    _, ev = run_case(res, binary, "gdi nested", ["--backend", "gdi", "--nested", "--static"], 3, nested_extra)
    res.check("gdi nested: frames_rendered", 1, ev.get("frames_rendered"))

    # gpu --static
    _, ev = run_case(res, binary, "gpu static", ["--backend", "gpu", "--static"], 3)
    res.check("gpu static: frames_rendered", 1, ev.get("frames_rendered"))

    # gpu --animate 60
    _, ev = run_case(res, binary, "gpu animate", ["--backend", "gpu", "--animate", "60"], 5)
    fr = ev.get("frames_rendered") or 0
    res.check("gpu animate: frames_rendered within +/-15% of 300", "255..345", fr, within(fr, 300, 0.15))

    # gdi --static --input-log (posted messages)
    with tempfile.TemporaryDirectory() as td:
        log_path = Path(td) / "input.jsonl"
        holder = {}

        def extra(run, ready):
            hwnd = ready["hwnd"]
            time.sleep(0.7)
            res.check("input: window exists", True, bool(user32.IsWindow(hwnd)))
            pt = wintypes.POINT(100, 200)
            user32.ClientToScreen(hwnd, ctypes.byref(pt))
            holder["screen"] = (pt.x, pt.y)
            lp_client = (200 << 16) | 100
            lp_screen = ((pt.y & 0xFFFF) << 16) | (pt.x & 0xFFFF)
            post = lambda m, w, l: user32.PostMessageW(hwnd, m, w, l)
            post(WM_MOUSEMOVE, 0, lp_client)
            post(WM_LBUTTONDOWN, 0x0001, lp_client)
            post(WM_LBUTTONUP, 0, lp_client)
            post(WM_CHAR, 0x00E9, 0)
            post(WM_MOUSEWHEEL, 120 << 16, lp_screen)
            time.sleep(0.5)

        _, ev = run_case(
            res, binary, "gdi input-log",
            ["--backend", "gdi", "--static", "--input-log", str(log_path)], 3, extra,
        )
        res.check("gdi input-log: frames_rendered", 1, ev.get("frames_rendered"))
        check_input_log(res, log_path, holder.get("screen", (None, None)))

    finished = now_iso()
    ok = all(a["pass"] for a in res.assertions)
    EVIDENCE.mkdir(parents=True, exist_ok=True)
    result = {
        "test": "testpattern-smoke",
        "milestone": "M0",
        "commit": None,
        "machines": ["PC-Tim"],
        "started": started,
        "finished": finished,
        "pass": ok,
        "assertions": res.assertions,
    }
    (EVIDENCE / "result.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    failed = [a["name"] for a in res.assertions if not a["pass"]]
    print(f"\n{'PASS' if ok else 'FAIL'}: {len(res.assertions) - len(failed)}/{len(res.assertions)} assertions")
    for f in failed:
        print("  failed:", f)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
