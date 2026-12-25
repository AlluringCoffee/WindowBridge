#!/usr/bin/env python3
"""M7 (W4): cross-PC acceptance of "several windows per peer" (PC-Tim origin, linux-ai viewer, one PiP per lease).

Runs on PC-Tim; drives linux-ai over ssh. Reuses the M4/M5 harness helpers by import (m5_acceptance, m4_acceptance) with
their module globals redirected to the M7 worktree (remote dir ~/scratch/wb-m7-multi, unit wb-m7-multi-agent).

Cases:
  video-smoke   (W3) a 1920x1080 fixture with full-frame animation + barcode, teleported, animating ~5 s then still:
                  the origin enters MOTION and sends hardware video (nvenc-hevc), linux-ai decodes (nvdec) and shows it,
                  then settles back to lossless tiles (VerifyHashes bit-exact). Records fps shown, video kbps,
                  encode/decode p50/p95, latency p50/p95, settle time.
  multi-window  A three fixtures teleported to one peer at the same spot: 3 leases / 3 PiPs (distinct app_id, KWin uuid,
                  cascaded geometry), all animating, all parked on PC-Tim.
                B returned one by one by three different paths: PiP Return button (input click), `return --lease`,
                  linux return shortcut (simulated KWin Report); each restores its own window at its pre-teleport rect.
                C --max-leases 2: the third teleport is refused (error names the cap, counter 1, window untouched).
                D kill of OUR agent with 3 leases: guardian restores all 3 windows, linux closes all 3 PiPs, agent redialled.
  regress-m4    m4_acceptance cases 1,2,6 into docs/evidence/M7/regression/m4
  regress-m5    m5_acceptance cases clicks,return-button,pip-resize into docs/evidence/M7/regression/m5
  regress-m2    M2 loopback on PC-Tim (no decoder on the Windows viewer -> tiles) into docs/evidence/M7/regression/m2
  video-1080    (W5) 1:1 PiP, 1920x1080 animation: >= 58 fps, bitrate <= cap, latency p95 <= 50 ms
  video-settle  (W5) motion 5 s then still, x5: settle <= 350 ms, VerifyHashes bit-exact, NVENC back to idle <= 1 s
  video-colour  (W5) flat patches in MOTION video within 3/255 (viewer debug command `video-pixels`)
  video-chrome-scroll (W5) throwaway Chrome scrolled by wheel events: MOTION video, then settle bit-exact
  big-window    (W5) 3169x2000 fixture, PiP ~1600 px: video vs --no-video (tiles)

# ======================================================================================
# HARD SAFETY RULES (both machines are the user's working PCs)
#  * PC-Tim: only windows this script launched are teleported (fixtures via launch_fixture, --teleport-allow
#    wb-testpattern.exe only); only pids we started are killed (the agent kill is gated on run.agent_pid_ours, never by
#    name). No SetForegroundWindow / SendInput / cursor / clipboard; WB_NO_ACTIVATE=1; --no-hotkey.
#  * linux-ai: build only in ~/scratch/<remote>; the agent runs as the transient user unit <remote>-agent; no
#    input is injected on its desktop, only the `input` debug command and the D-Bus Report simulation. No sudo.
#  * Evidence never contains window titles/captions (scrub()); docs/evidence/M0..M5 are never written.
#  * finally: return --all, shutdown, recover --all, no journal left, no window parked/off-screen, linux unit stopped.
# ======================================================================================

Usage: python tools/m7_acceptance.py [--cases video-smoke,multi-window,regress-m4,regress-m5] [--no-build] [--no-sync]
                                     [--remote wb-m7]
Exit code 0 iff every requested case passes.
"""

import argparse
import json
import subprocess
import sys
import time
import traceback
from pathlib import Path

import psutil

sys.path.insert(0, str(Path(__file__).resolve().parent))
import m4_acceptance as m4  # noqa: E402
import m5_acceptance as m5  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
EVIDENCE = ROOT / "docs" / "evidence" / "M7"

# redirect both harnesses to the M7 tree before anything uses them (they look the names up at call time).
# W4 ran in ~/scratch/wb-m7-multi (unit wb-m7-multi-agent); the main checkout uses ~/scratch/wb-m7 (--remote).
REMOTE = "wb-m7"


def set_remote(name):
    global REMOTE
    REMOTE = name
    m5.REMOTE_DIR = m4.REMOTE_DIR = f"~/scratch/{name}"
    m5.REMOTE_BIN = m4.REMOTE_BIN = f"$HOME/scratch/{name}/target/release/windowbridge"
    m4.REMOTE_LAT_DIR = f"$HOME/scratch/{name}/latency"
    m5.UNIT = m4.UNIT = f"{name}-agent"


set_remote(REMOTE)
m5.TITLE_PREFIX = "wb-m7-"
m4.TITLE_PREFIX = "wb-m7-m4-"
m5.EVIDENCE = EVIDENCE


def _m4_verify_pid(self, pid):
    """m4's LinuxAgent.verify_pid with the M7 binary path (m4 hard-codes ~/scratch/wb-m4): the unit's MainPID AND
    /proc/<pid>/exe must both be ours before any status/signal is trusted."""
    _, main = self.unit_state()
    _, exe, _ = m4.rsh(f"readlink /proc/{pid}/exe\n", timeout=15)
    want = f"/home/{self.user()}/scratch/{REMOTE}/target/release/windowbridge"
    if main != pid or exe.strip() != want:
        raise m4.CaseError(f"refusing: pid {pid} is not our unit's agent (MainPID {main}, exe {exe.strip()!r})")


# only cases 1,2,6 are re-run: they use verify_pid; m4's signal() (cases 4a/4b/7) keeps its wb-m4 path and is not used
m4.LinuxAgent.verify_pid = _m4_verify_pid

REDACT_KEYS = {"title", "caption", "prev_active", "active_window", "active_after", "foreground", "pip_created"}
LINUX = m5.LINUX
log = m5.log


def scrub(o):
    if isinstance(o, dict):
        return {k: ("<redacted>" if k in REDACT_KEYS else scrub(v)) for k, v in o.items()}
    if isinstance(o, list):
        return [scrub(v) for v in o]
    return o


def _redacted_strings(o, under=False, out=None):
    """Every string found below a REDACT_KEYS key (titles, captions, focus records)."""
    out = set() if out is None else out
    if isinstance(o, dict):
        for k, v in o.items():
            _redacted_strings(v, under or k in REDACT_KEYS, out)
    elif isinstance(o, list):
        for v in o:
            _redacted_strings(v, under, out)
    elif under and isinstance(o, str) and len(o) >= 4 and o != "<redacted>":
        out.add(o)
    return out


def scrub_tree(root):
    """Regression evidence is written by the M4/M5 harnesses in their own format (which records captions, e.g. linux-ai's
    active window for the focus check): rewrite every JSON file through scrub() and remove the same strings from every
    other text file (notes, logs)."""
    files = [p for p in Path(root).rglob("*") if p.is_file()]
    secrets, objs = set(), {}
    for p in files:  # pass 1: collect the strings, structurally scrub the JSON
        if p.suffix == ".json":
            try:
                obj = json.loads(p.read_text(encoding="utf-8"))
            except (ValueError, OSError):
                continue
            _redacted_strings(obj, out=secrets)
            objs[p] = scrub(obj)
    secrets = sorted(secrets, key=len, reverse=True)

    def clean(s):
        for x in secrets:
            s = s.replace(x, "<redacted>").replace(json.dumps(x, ensure_ascii=False)[1:-1], "<redacted>")
        return s

    def clean_obj(o):  # pass 2 on JSON: the same strings inside other values (e.g. assertion texts)
        if isinstance(o, dict):
            return {k: clean_obj(v) for k, v in o.items()}
        if isinstance(o, list):
            return [clean_obj(v) for v in o]
        return clean(o) if isinstance(o, str) else o

    for p, obj in objs.items():
        p.write_text(json.dumps(clean_obj(obj), indent=2, default=str, ensure_ascii=False), encoding="utf-8")
    for p in files:
        if p.suffix not in (".md", ".txt", ".log", ".csv", ".jsonl"):
            continue
        try:
            s = p.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        s2 = clean(s)
        if s2 != s:
            p.write_text(s2, encoding="utf-8")
    return len(secrets)


class M7Case(m5.Case):
    """m5.Case with scrubbed JSON output and milestone M7."""

    def save(self, name, obj):
        if isinstance(obj, str):
            (self.dir / name).write_text(obj, encoding="utf-8")
        else:
            (self.dir / name).write_text(json.dumps(scrub(obj), indent=2, default=str, ensure_ascii=False), encoding="utf-8")

    def finish(self):
        titles = [t.title for t in self.run.targets if getattr(t, "title", None)]

        def clean(s):
            for t in titles:
                s = s.replace(t, "<title>")
            return s

        if self.error:
            self.error = clean(self.error)
        for a in self.assertions:
            for k in ("actual", "expected"):
                if isinstance(a[k], str):
                    a[k] = clean(a[k])
        self.notes = [clean(n) for n in self.notes]
        ok = super().finish()
        rp = self.dir / "result.json"
        res = json.loads(rp.read_text(encoding="utf-8"))
        res["milestone"] = "M7"
        rp.write_text(json.dumps(scrub(res), indent=2, default=str, ensure_ascii=False), encoding="utf-8")
        npth = self.dir / "notes.md"
        npth.write_text(npth.read_text(encoding="utf-8").replace("# M5 ", "# M7 ", 1), encoding="utf-8")
        return ok


# --------------------------------------------------------------------------------------
# small helpers
# --------------------------------------------------------------------------------------
def poll(fn, timeout, step=0.2):
    end = time.time() + timeout
    v = None
    while time.time() < end:
        v = fn()
        if v:
            return v
        time.sleep(step)
    return v if v else None


def leases_of(st):
    return (st or {}).get("leases", [])


def lease_ids(st):
    return [l.get("lease_id") for l in leases_of(st)]


def idle_peer(st):
    return any(p.get("name") == LINUX and p.get("lease") is None and not p.get("retired") for p in (st or {}).get("peers", []))


def wait_idle(run, timeout=8):
    """The agent dials a fresh connection after each teleport; wait until one is idle again."""
    st = poll(lambda: (lambda s: s if s and idle_peer(s) else None)(run.status()), timeout)
    if not st:
        log("    note: no idle linux-ai connection yet")
    return st


def lx_lease_sessions(lst):
    return [s for s in (lst or {}).get("sessions", []) if s.get("state") == "lease"]


def lx_live_ids(lst):
    return {s.get("lease_id") for s in lx_lease_sessions(lst)}


def history_entry(lst, lease):
    for h in (lst or {}).get("history", []):
        if h.get("lease_id") == lease:
            return h
    return None


def visible_ok(h):
    return bool(m5.user32.IsWindow(h)) and bool(m5.user32.IsWindowVisible(h)) and not m5.looks_parked(h) and m5.on_screen(h)


def stop_all(ts):
    for t in ts:
        try:
            t.proc.stop()
        except Exception:
            pass


def save_journal(c, run):
    try:
        j = run.lx.journal(run.lx.started_lx_us) or ""
    except Exception as e:  # noqa: BLE001
        j = f"journal unavailable: {e}"
    keys = ("placing PiP", "PiP placed", "Return clicked", "UserReturn", "hotkey", "session")
    c.save("linux-journal-tail.txt", "\n".join(ln for ln in j.splitlines() if any(k in ln for k in keys))[-20000:])


def launch_many(run, tags, mode):
    ts = []
    for tag in tags:
        ts.append(m5.launch_fixture(run, tag, mode))
    return ts


def teleport_all(run, ts):
    for i, t in enumerate(ts):
        t.teleport()
        if i < len(ts) - 1:
            wait_idle(run)


# --------------------------------------------------------------------------------------
# case multi-window
# --------------------------------------------------------------------------------------
def part_a(run, c, ts, pres):
    t1, t2, t3 = ts
    teleport_all(run, ts)
    wait_idle(run, 5)
    st = poll(lambda: (lambda s: s if s and len(leases_of(s)) == 3 else None)(run.status()), 5) or run.status()
    ls = leases_of(st)
    c.chk("A1 agent: 3 leases, all via peer linux-ai", len(ls) == 3 and all(l.get("peer") == LINUX for l in ls),
          [l.get("peer") for l in ls], ["linux-ai"] * 3)
    c.chk("A1 leases_per_peer[linux-ai] == 3", (st or {}).get("leases_per_peer", {}).get(LINUX) == 3,
          (st or {}).get("leases_per_peer"))
    c.chk("A1 every fixture hwnd is a lease", {t.hwnd for t in ts} == {l.get("hwnd") for l in ls},
          sorted(l.get("hwnd") for l in ls), sorted(t.hwnd for t in ts))
    c.chk("A1 an idle (unleased, not retired) linux-ai connection is ready", bool(poll(lambda: idle_peer(run.status()), 5)),
          [(p.get("lease"), p.get("retired")) for p in (run.status() or {}).get("peers", [])])

    def lx_ready():
        s = m5.lx_status()
        ss = lx_lease_sessions(s)
        return s if s and s.get("leases_live") == 3 and len(ss) == 3 and all((x.get("kwin") or {}).get("geometry") for x in ss) else None

    lst = poll(lx_ready, 6) or m5.lx_status()
    ss = lx_lease_sessions(lst)
    kw = [x.get("kwin") or {} for x in ss]
    c.chk("A2 linux leases_live == 3 with 3 lease sessions", (lst or {}).get("leases_live") == 3 and len(ss) == 3,
          {"leases_live": (lst or {}).get("leases_live"), "sessions": len(ss)})
    c.chk("A2 3 distinct app_id", len({x.get("app_id") for x in ss}) == 3, [x.get("app_id") for x in ss])
    c.chk("A2 3 distinct kwin.uuid, no kwin.error", len({k.get("uuid") for k in kw}) == 3 and not any(k.get("error") for k in kw),
          [k.get("uuid") or k.get("error") for k in kw])
    tl = [(k["geometry"]["x"], k["geometry"]["y"]) for k in kw if k.get("geometry")]
    c.chk("A2 geometry top-left points pairwise distinct (cascade, no exact overlap)", len(tl) == 3 and len(set(tl)) == 3, tl)
    srt = sorted(tl, key=lambda p: (p[1], p[0]))
    c.chk("A2 info: y/x offsets between consecutive PiPs (expected dy 28)",
          True, [(b[0] - a[0], b[1] - a[1]) for a, b in zip(srt, srt[1:])], gating=False)

    # A3 all animating
    l1, a1 = (m5.lx_stats() or {}).get("lease_stats", []), run.status()
    time.sleep(2.0)
    l2, a2 = (m5.lx_stats() or {}).get("lease_stats", []), run.status()
    f1 = {x["lease_id"]: x.get("frames_presented", 0) for x in l1}
    f2 = {x["lease_id"]: x.get("frames_presented", 0) for x in l2}
    # Frames the origin sent: tile batches, plus (M7 W3) hardware video frames while the lease is in MOTION.
    def sent(l):
        s = l.get("stats") or {}
        return s.get("batches_sent", 0) + s.get("video_frames", 0)

    b1 = {l["lease_id"]: sent(l) for l in leases_of(a1)}
    b2 = {l["lease_id"]: sent(l) for l in leases_of(a2)}
    v2 = {l["lease_id"]: l.get("stats") or {} for l in leases_of(a2)}
    for i, t in enumerate(ts, 1):
        d = f2.get(t.lease, 0) - f1.get(t.lease, 0)
        c.chk(f"A3 fixture {i}: linux frames_presented grows >= 15 in 2 s", t.lease in f1 and d >= 15, d, ">= 15")
        db = b2.get(t.lease, 0) - b1.get(t.lease, 0)
        c.chk(f"A3 fixture {i}: agent frames sent (tile batches + video frames) grow", t.lease in b1 and db > 0, db, "> 0")
        s = v2.get(t.lease, {})
        c.chk(f"A3 info: fixture {i} video", True, {k: s.get(k) for k in ("video_backend", "codec_state", "video_frames",
                                                                         "video_size", "encode_ms_p50", "video_fallbacks")},
              gating=False)
    for i, t in enumerate(ts, 1):
        c.chk(f"A4 fixture {i} parked on PC-Tim", m5.looks_parked(t.hwnd) or not m5.on_screen(t.hwnd), m5.snap_win(t.hwnd))

    # A5 the linux pull shortcut (D-Bus Report simulation) while 3 PiPs are shown: M7 removed the linux "peer already shows
    # a lease" gate, so the request reaches PC-Tim, which teleports nothing new here: the foreground is a parked fixture
    # (no-op, already teleported) or a window that is not allow-listed (refused; --teleport-allow wb-testpattern.exe).
    # Skipped when someone else's wb-testpattern window is in front (it would be allow-listed but is not ours).
    fg = m5.pc_foreground()
    if (fg.get("exe") or "").lower() == "wb-testpattern.exe" and fg.get("hwnd") not in {t.hwnd for t in ts}:
        c.note("A5 skipped: a wb-testpattern window we did not teleport is the foreground window")
    else:
        st0 = run.status() or {}
        rc, out = m5.lx_report_hotkey(m5.kwin_hotkey("Left", "teleport"))
        ok = m5.wait_status(lambda: (run.status() or {}).get("peer_teleport_requests", 0) > st0.get("peer_teleport_requests", 0), 8, 0.1)
        st1 = run.status() or {}
        lh = (((m5.lx_status() or {}).get("last_hotkey") or {}).get("result")) or {}
        res = ((st1.get("last_peer_teleport") or {}).get("result")) or {}
        c.chk("A5 pull while 3 PiPs are shown: linux-ai sends the request (no one-PiP gate)", rc == 0 and lh.get("outcome") == "requested", lh)
        c.chk("A5 PC-Tim got it and teleported nothing new (noop on a parked fixture, or refused: not allow-listed)",
              bool(ok) and res.get("outcome") in ("noop", "refused") and len(leases_of(st1)) == 3,
              {"outcome": res.get("outcome"), "reason": res.get("reason"), "leases": len(leases_of(st1)),
               "already_teleported": st1.get("already_teleported"), "refused": st1.get("peer_teleport_refused")})
    c.save("status-3-leases.json", {"agent_status": a2, "linux_status": lst, "agent_stats": run.pc_stats(),
                                   "linux_stats": m5.lx_stats()})


def restored(run, t, pre, timeout=8):
    """Wait until t's lease is gone from the agent status and the window is back at its pre rect."""
    post, gone = None, False
    end = time.time() + timeout
    while time.time() < end:
        gone = t.lease not in lease_ids(run.status())
        post = m5.snap_win(t.hwnd)
        if gone and m5.rect_close(post["rect"], pre["rect"]) and not m5.looks_parked(t.hwnd):
            break
        time.sleep(0.2)
    return gone, post


def chk_returned(c, run, label, t, pre, others, timeout=8):
    gone, post = restored(run, t, pre, timeout)
    c.chk(f"{label}: lease gone at the origin", gone, gone)
    c.chk(f"{label}: window restored at pre rect (+-2 px), visible, not parked",
          m5.rect_close(post["rect"], pre["rect"]) and post["visible"] and not m5.looks_parked(t.hwnd),
          {"pre": pre["rect"], "post": post["rect"], "visible": post["visible"]})
    st = run.status()
    c.chk(f"{label}: other leases still listed", all(o.lease in lease_ids(st) for o in others),
          len(leases_of(st)), len(others))
    want = {o.lease for o in others}
    lst = poll(lambda: (lambda s: s if s and lx_live_ids(s) == want else None)(m5.lx_status()), timeout)
    c.chk(f"{label}: linux live lease sessions == the other leases", bool(lst),
          sorted(lx_live_ids(m5.lx_status()))[:3])


def part_b(run, c, ts, pres):
    t1, t2, t3 = ts
    p1, p2, p3 = pres
    # B1 PiP Return button
    info = t1.info()
    bx, by, bw, bh = info["button"]
    cx, cy = bx + bw / 2, by + bh / 2
    r = m5.lx_input(t1.lease, {"batch": [{"button": "left", "pressed": True, "at": [cx, cy], "delay_ms": 30},
                                         {"button": "left", "pressed": False, "delay_ms": 60}]})
    c.chk("B1 input click on the Return button reports return_click", r.get("return_click") is True,
          {k: r.get(k) for k in ("ok", "return_click", "error")})
    chk_returned(c, run, "B1 (PiP Return button)", t1, p1, [t2, t3])
    c.extra["returned_by"] = {"fixture1": "pip-return-button"}
    # B2 agent return path
    r = run.cli(["return", "--lease", t2.lease])
    c.chk("B2 `return --lease` ok", r.get("ok") is True, r.get("ok") if r.get("ok") else r.get("error"))
    chk_returned(c, run, "B2 (return --lease)", t2, p2, [t3])
    c.extra["returned_by"]["fixture2"] = "agent-cli-return-lease"
    # B3 linux return shortcut
    rc, out = m5.lx_report_hotkey(m5.kwin_hotkey("Right", "return"))
    c.chk("B3 D-Bus Report(hotkey return) rc 0", rc == 0, f"rc={rc} {out[:120]}")
    hk = poll(lambda: (lambda s: s if (((s or {}).get("last_hotkey") or {}).get("result") or {}).get("outcome") == "returned" else None)(m5.lx_status()), 8)
    res = (((hk or {}).get("last_hotkey") or {}).get("result")) or {}
    c.chk("B3 linux last_hotkey outcome returned for fixture 3's lease", res.get("outcome") == "returned" and res.get("lease_id") == t3.lease,
          {"outcome": res.get("outcome"), "lease_id_match": res.get("lease_id") == t3.lease})
    gone, post = restored(run, t3, p3)
    st = run.status()
    c.chk("B3 agent has 0 leases", len(leases_of(st)) == 0 and gone, len(leases_of(st)), 0)
    c.chk("B3 window restored at pre rect, visible, not parked",
          m5.rect_close(post["rect"], p3["rect"]) and post["visible"] and not m5.looks_parked(t3.hwnd),
          {"pre": p3["rect"], "post": post["rect"]})
    c.extra["returned_by"]["fixture3"] = "linux-return-shortcut"
    run.wait_peer(15)


def part_c(run, c):
    ts = []
    try:
        run.agent_extra = ["--max-leases", "2"]
        run.fresh_agent()
        c.chk("C max_leases == 2 in agent status", (run.status() or {}).get("max_leases") == 2, (run.status() or {}).get("max_leases"), 2)
        ts = launch_many(run, ["cap1", "cap2", "cap3"], ["--static"])
        ts[0].teleport()
        wait_idle(run)
        ts[1].teleport()
        t = ts[2]
        r = run.cli(["teleport", "--title", t.title, "--peer", LINUX], timeout=30)
        c.chk("C third teleport refused with the cap in the error", r.get("ok") is False and "--max-leases 2" in str(r.get("error")),
              {"ok": r.get("ok"), "error": str(r.get("error"))[:200]})
        st = run.status()
        c.chk("C max_leases_refused == 1", (st or {}).get("max_leases_refused") == 1, (st or {}).get("max_leases_refused"), 1)
        c.chk("C still 2 leases", len(leases_of(st)) == 2, len(leases_of(st)), 2)
        c.chk("C refused window untouched (not parked, on screen)", not m5.looks_parked(t.hwnd) and m5.on_screen(t.hwnd),
              m5.snap_win(t.hwnd))
    finally:
        try:
            run.cli(["return", "--all"], timeout=15)
        except Exception:
            pass
        stop_all(ts)
        try:
            run.agent_extra = []
            run.fresh_agent()
        except Exception as e:  # noqa: BLE001
            c.error = c.error or f"C: agent reset failed: {e}"
            traceback.print_exc()


def part_d(run, c):
    ts = []
    try:
        ts = launch_many(run, ["k1", "k2", "k3"], ["--static"])
        pres = [m5.snap_win(t.hwnd) for t in ts]
        teleport_all(run, ts)
        st = run.status()
        c.chk("D 3 leases before the kill", len(leases_of(st)) == 3, len(leases_of(st)), 3)
        pid = (st or {}).get("agent_pid")
        if not run.agent_pid_ours(pid):
            c.chk("D agent pid is our guardian's child (kill gate)", False, pid, "ours")
            return
        time.sleep(0.5)
        t_kill = time.time()
        psutil.Process(pid).kill()  # TerminateProcess on OUR agent only (verified above)
        seen = {}
        end = time.time() + 10
        while time.time() < end and len(seen) < 3:
            for t in ts:
                if t.tag not in seen and visible_ok(t.hwnd):
                    seen[t.tag] = round(time.time() - t_kill, 2)
            time.sleep(0.05)
        c.extra["restore_s"] = seen
        for t in ts:
            c.chk(f"D {t.tag}: restored (visible, not parked, on screen) <= 10 s after the kill", t.tag in seen,
                  seen.get(t.tag, m5.snap_win(t.hwnd)))
        c.extra["pre_rects"] = {t.tag: p["rect"] for t, p in zip(ts, pres)}
        c.extra["post_rects"] = {t.tag: m5.win_rect(t.hwnd) for t in ts}
        want = [t.lease for t in ts]

        def closed():
            s = m5.lx_status()
            hs = [history_entry(s, x) for x in want]
            return s if all(h and h.get("pip_closed_us", 0) > 0 for h in hs) else None

        lst = poll(closed, 8, 0.25)
        lst = lst or m5.lx_status()
        hs = [history_entry(lst, x) for x in want]
        c.chk("D linux: all 3 leases in history with pip_closed_us > 0", all(h and h.get("pip_closed_us", 0) > 0 for h in hs),
              [bool(h and h.get("pip_closed_us", 0) > 0) for h in hs])
        c.chk("D info: history badges contain DISCONNECTED", all("DISCONNECTED" in ((h or {}).get("badge") or "") for h in hs),
              [(h or {}).get("end_reason") for h in hs], gating=False)
        c.save("linux-history-kill.json", {"history": hs})
        st = run.wait_peer(25)
        c.chk("D guardian restarted the agent (new pid) and it redialled linux-ai", st.get("agent_pid") != pid,
              {"old": pid, "new": st.get("agent_pid")})
    finally:
        stop_all(ts)


def case_multi_window(run):
    c = M7Case(run, "multi-window", "several windows per peer: 3 simultaneous PiPs, individual returns, --max-leases cap, agent kill")
    ts = []
    try:
        run.allow_override = ["wb-testpattern.exe"]
        run.lx.start()
        run.start_guardian()
        try:  # A + B
            ts = launch_many(run, ["mw1", "mw2", "mw3"], ["--animate", "30"])  # same size/pos on purpose: PiPs must cascade
            pres = [m5.snap_win(t.hwnd) for t in ts]
            c.save("pre-snapshots.json", {t.tag: p for t, p in zip(ts, pres)})
            part_a(run, c, ts, pres)
            part_b(run, c, ts, pres)
        except Exception as e:  # noqa: BLE001
            c.chk("A/B completed without harness error", False, f"{type(e).__name__}: {e}")
            traceback.print_exc()
        finally:
            stop_all(ts)
        for name, fn in (("C", part_c), ("D", part_d)):
            try:
                fn(run, c)
            except Exception as e:  # noqa: BLE001
                c.chk(f"{name} completed without harness error", False, f"{type(e).__name__}: {e}")
                traceback.print_exc()
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        save_journal(c, run)
        left = []
        try:
            left = run.teardown()
        except Exception as e:  # noqa: BLE001
            left = [f"teardown failed: {e}"]
        c.chk("teardown: no leftovers (journals, parked windows)", not left, left, [])
    return c.finish()


# --------------------------------------------------------------------------------------
# case video-smoke (W3)
# --------------------------------------------------------------------------------------
VS_SIZE = "1920x1080"
VS_POS = "40,960"
VS_ANIMATE_FOR = 7.0  # s from the fixture's start: ~2 s go to launch + teleport, ~5 s of motion on the PiP
VS_KEYS = ("video_backend", "video_size", "view_size", "video_frames", "video_bytes", "video_kbps", "video_keyframes",
           "video_skipped_backpressure", "encode_ms_p50", "encode_ms_p95", "motion_episodes", "settles", "settle_ms_last",
           "video_fallbacks", "video_errors", "keyframe_requests", "keyframes_forced", "codec_state", "capture_width",
           "capture_height", "batches_sent", "tiles_sent", "frames_arrived", "acks_received", "verify_sent")
VL_KEYS = ("decoder_backend", "decode_ms_p50", "decode_ms_p95", "video_frames_received", "video_frames_decoded",
           "video_frames_shown", "video_decode_errors", "keyframe_requests", "showing", "frames_presented", "fps",
           "latency_us_p50", "latency_us_p95", "latency_samples", "verify_ok", "verify_mismatch", "batches_received",
           "tiles_received", "payload_bytes_rx", "decode_errors")


def ag_lease(run, lease):
    for l in leases_of(run.status()):
        if l.get("lease_id") == lease:
            return dict(l.get("stats") or {}, _t=time.time())
    return {"_t": time.time()}


def lx_lease(lease):
    for x in (m5.lx_stats() or {}).get("lease_stats", []):
        if x.get("lease_id") == lease:
            return dict(x, _t=time.time())
    return {"_t": time.time()}


def pick(d, keys):
    return {k: d.get(k) for k in keys}


def rate(a, b, key):
    dt = b["_t"] - a["_t"]
    return round((b.get(key, 0) - a.get(key, 0)) / dt, 1) if dt > 0 else None


def case_video_smoke(run):
    c = M7Case(run, "video-smoke", "motion video: 1920x1080 full-frame animation ~5 s, then still: settle to lossless tiles")
    ts = []
    try:
        run.allow_override = ["wb-testpattern.exe"]
        run.agent_extra = ["--verify"]
        run.lx.start()
        run.start_guardian()
        t = m5.launch_fixture(run, "vs", ["--animate", "60", "--barcode", "--animate-for", str(VS_ANIMATE_FOR)],
                              size=VS_SIZE, pos=VS_POS)
        ts.append(t)
        ready_t = next((e["_t"] for e in t.proc.events if e.get("event") == "ready"), time.time())
        t.teleport()
        lease = t.lease
        c.chk("teleport: video negotiated with linux-ai (nvenc-hevc)", (t.reply or {}).get("video") == "nvenc-hevc",
              (t.reply or {}).get("video"), "nvenc-hevc")
        # --- motion: two samples 2 s apart while the fixture animates
        time.sleep(0.6)
        a1, l1 = ag_lease(run, lease), lx_lease(lease)
        time.sleep(2.0)
        a2, l2 = ag_lease(run, lease), lx_lease(lease)
        motion_left = ready_t + VS_ANIMATE_FOR - time.time()
        c.extra["motion_on_pip_s"] = round(ready_t + VS_ANIMATE_FOR - (t.reply or {}).get("_t", ready_t + 2.0), 2) \
            if isinstance(t.reply, dict) and "_t" in t.reply else None
        fps_shown = rate(l1, l2, "frames_presented")
        vfps_sent = rate(a1, a2, "video_frames")
        vshown_fps = rate(l1, l2, "video_frames_shown")
        c.chk("motion: origin codec_state MOTION", a2.get("codec_state") == "MOTION", a2.get("codec_state"), "MOTION")
        c.chk("motion: origin video backend nvenc-hevc", a2.get("video_backend") == "nvenc-hevc", a2.get("video_backend"))
        c.chk("motion: linux decoder backend nvdec", l2.get("decoder_backend") == "nvdec", l2.get("decoder_backend"), "nvdec")
        c.chk("motion: linux showing video", l2.get("showing") == "video", l2.get("showing"), "video")
        c.chk("motion: video frames flow (sent and shown grow)", (vfps_sent or 0) > 20 and (vshown_fps or 0) > 20,
              {"video_fps_sent": vfps_sent, "video_fps_shown": vshown_fps})
        c.chk("info: PiP frames presented per second during motion (acceptance >= 58)", True, fps_shown, gating=False)
        c.save("stats-motion.json", {"agent_lease": [pick(a1, VS_KEYS), pick(a2, VS_KEYS)],
                                     "linux_lease": [pick(l1, VL_KEYS), pick(l2, VL_KEYS)],
                                     "fps_shown": fps_shown, "video_fps_sent": vfps_sent, "video_fps_shown": vshown_fps})
        # --- still: the fixture stops re-rendering; the origin settles back to tiles
        if motion_left > 0:
            time.sleep(motion_left)
        t_still = time.time()

        def settled():
            a, l = ag_lease(run, lease), lx_lease(lease)
            ok = (a.get("settles", 0) >= 1 and a.get("codec_state") == "FROZEN" and l.get("showing") == "tiles"
                  and l.get("verify_ok", 0) >= 1 and a.get("settle_ms_last", 0) > 0)
            return (a, l) if ok else None

        r = poll(settled, 8, 0.1)
        settle_seen_s = round(time.time() - t_still, 2)
        a3, l3 = r if r else (ag_lease(run, lease), lx_lease(lease))
        time.sleep(1.0)  # a late VerifyHashes would show up as a mismatch here
        a4, l4 = ag_lease(run, lease), lx_lease(lease)
        c.chk("still: origin settled (settles >= 1, codec_state FROZEN)", a4.get("settles", 0) >= 1 and a4.get("codec_state") == "FROZEN",
              pick(a4, ("settles", "codec_state", "motion_episodes")))
        c.chk("still: linux showing tiles again", l4.get("showing") == "tiles", l4.get("showing"), "tiles")
        c.chk("still: VerifyHashes bit-exact (verify_ok >= 1, verify_mismatch == 0)",
              l4.get("verify_ok", 0) >= 1 and l4.get("verify_mismatch", 0) == 0,
              pick(l4, ("verify_ok", "verify_mismatch")))
        c.chk("totals: video_frames > 200", a4.get("video_frames", 0) > 200, a4.get("video_frames"), "> 200")
        c.chk("totals: no encoder fallback, no decode error", a4.get("video_fallbacks", 0) == 0 and l4.get("video_decode_errors", 0) == 0,
              {"video_fallbacks": a4.get("video_fallbacks"), "video_errors": a4.get("video_errors"),
               "video_decode_errors": l4.get("video_decode_errors"), "keyframe_requests": l4.get("keyframe_requests")})
        c.chk("info: settle_ms_last (last change -> settle batch acked; acceptance <= 350)", True, a4.get("settle_ms_last"), gating=False)
        c.extra.update({
            "fps_shown_during_motion": fps_shown, "video_fps_sent": vfps_sent, "video_fps_shown": vshown_fps,
            "video_kbps": a4.get("video_kbps"), "video_size": a4.get("video_size"), "view_size": a4.get("view_size"),
            "encode_ms_p50": a4.get("encode_ms_p50"), "encode_ms_p95": a4.get("encode_ms_p95"),
            "decode_ms_p50": l4.get("decode_ms_p50"), "decode_ms_p95": l4.get("decode_ms_p95"),
            "latency_us_p50": l4.get("latency_us_p50"), "latency_us_p95": l4.get("latency_us_p95"),
            "latency_samples": l4.get("latency_samples"), "settle_ms_last": a4.get("settle_ms_last"),
            "settle_observed_by_harness_s": settle_seen_s, "video_frames": a4.get("video_frames"),
            "video_skipped_backpressure": a4.get("video_skipped_backpressure"), "video_keyframes": a4.get("video_keyframes"),
            "motion_episodes": a4.get("motion_episodes"), "video_backend": a4.get("video_backend"),
            "decoder_backend": l4.get("decoder_backend"),
        })
        c.save("stats-settled.json", {"agent_lease": [pick(a3, VS_KEYS), pick(a4, VS_KEYS)],
                                      "linux_lease": [pick(l3, VL_KEYS), pick(l4, VL_KEYS)],
                                      "agent_stats": run.pc_stats(), "linux_stats": m5.lx_stats()})
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        try:
            j = run.lx.journal(run.lx.started_lx_us) or ""
        except Exception as e:  # noqa: BLE001
            j = f"journal unavailable: {e}"
        keys = ("video", "decoder", "KeyframeRequest", "ViewSize", "session", "lease started", "verify")
        c.save("linux-journal-tail.txt", "\n".join(ln for ln in j.splitlines() if any(k in ln for k in keys))[-20000:])
        stop_all(ts)
        left = []
        try:
            left = run.teardown()
        except Exception as e:  # noqa: BLE001
            left = [f"teardown failed: {e}"]
        run.agent_extra = []
        c.chk("teardown: no leftovers (journals, parked windows)", not left, left, [])
    return c.finish()


# --------------------------------------------------------------------------------------
# W5 acceptance cases: video-1080, video-settle, video-colour, video-chrome-scroll, big-window
# --------------------------------------------------------------------------------------
VIDEO_MAX_MBPS = 80  # --video-max-mbps (agent default); the cap the bitrate checks use
NVSMI = ["nvidia-smi", "--query-gpu=utilization.encoder", "--format=csv,noheader,nounits", "-lms", "100"]


class NvencSampler:
    """PC-Tim `nvidia-smi --query-gpu=utilization.encoder -lms 100`, every line stamped with time.time()."""

    def __init__(self):
        import threading
        self.samples = []  # (t, percent)
        self.proc = subprocess.Popen(NVSMI, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
                                     creationflags=m5.CREATE_NO_WINDOW)
        self.th = threading.Thread(target=self._read, daemon=True)
        self.th.start()

    def _read(self):
        for line in self.proc.stdout:
            line = line.strip()
            if line.isdigit():
                self.samples.append((time.time(), int(line)))

    def window(self, t0, t1):
        return [v for t, v in self.samples if t0 <= t < t1]

    def stop(self):
        try:
            self.proc.terminate()  # our own nvidia-smi child only
        except Exception:
            pass


def med(v):
    s = sorted(v)
    return s[len(s) // 2] if s else None


def base_extra(verify=False, no_video=False):
    x = ["--video-max-mbps", str(VIDEO_MAX_MBPS)]
    if verify:
        x.append("--verify")
    if no_video:
        x.append("--no-video")
    return x


def video_case(run, name, desc, body, agent_extra):
    c = M7Case(run, name, desc)
    ts = []
    try:
        run.allow_override = ["wb-testpattern.exe"]
        run.agent_extra = list(agent_extra)
        run.lx.start()
        run.start_guardian()
        body(run, c, ts)
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        try:
            j = run.lx.journal(run.lx.started_lx_us) or ""
        except Exception as e:  # noqa: BLE001
            j = f"journal unavailable: {e}"
        keys = ("video", "decoder", "KeyframeRequest", "ViewSize", "session", "lease started", "verify")
        c.save("linux-journal-tail.txt", "\n".join(ln for ln in j.splitlines() if any(k in ln for k in keys))[-20000:])
        stop_all(ts)
        left = []
        try:
            left = run.teardown()
        except Exception as e:  # noqa: BLE001
            left = [f"teardown failed: {e}"]
        run.agent_extra = []
        c.chk("teardown: no leftovers (journals, parked windows)", not left, left, [])
    return c.finish()


def set_picture(c, run, t, w=None, h=None, tag="", scale=None):
    """Size the PiP picture (viewer-only zoom) to w x h, or to `scale` x the capture size (1.0 = 1:1), and wait until the
    origin knows (ViewSize). Returns the pip-size reply (`picture`, `src`)."""
    arg = f"--scale {scale}" if scale is not None else f"--size {w}x{h}"
    r = m5.lx_cli(f"pip-size --lease {t.lease} {arg}", timeout=30)
    got = tuple(r.get("picture") or (0, 0))
    want = got if scale is not None else (w, h)
    if scale is not None:
        src = tuple(r.get("src") or (0, 0))
        want = (round(src[0] * scale), round(src[1] * scale))
    c.chk(f"{tag}: PiP picture is {want[0]}x{want[1]}", bool(r.get("ok")) and got == want,
          {"ok": r.get("ok"), "picture": got, "src": r.get("src"), "pip": r.get("pip"), "error": r.get("error")}, f"{want[0]}x{want[1]}")
    poll(lambda: ag_lease(run, t.lease).get("view_size") == f"{got[0]}x{got[1]}", 6, 0.25)
    return r


def measure(run, lease, secs):
    """Counter deltas over ~secs: fps shown, video / wire Mbit/s, origin CPU. Latency/encode/decode are the rolling
    (last 512 samples ~ 8.5 s) percentiles at the end of the window."""
    st = run.status() or {}
    pid = st.get("agent_pid")
    proc = None
    try:
        proc = psutil.Process(pid) if run.agent_pid_ours(pid) else None
        if proc:
            proc.cpu_percent(None)
    except psutil.Error:
        proc = None
    a1, l1 = ag_lease(run, lease), lx_lease(lease)
    time.sleep(secs)
    a2, l2 = ag_lease(run, lease), lx_lease(lease)
    cpu = None
    try:
        cpu = proc.cpu_percent(None) if proc else None
    except psutil.Error:
        pass
    dta, dtl = a2["_t"] - a1["_t"], l2["_t"] - l1["_t"]

    def d(a, b, k):
        return b.get(k, 0) - a.get(k, 0)

    out = {
        "window_s": round((dta + dtl) / 2, 2),
        "fps_shown": round(d(l1, l2, "frames_presented") / dtl, 1),
        "video_fps_sent": round(d(a1, a2, "video_frames") / dta, 1),
        "video_mbit_s": round(d(a1, a2, "video_bytes") * 8 / dta / 1e6, 2),
        "wire_mbit_s": round(d(a1, a2, "socket_bytes_tx") * 8 / dta / 1e6, 2),
        "tile_payload_mbit_s": round(d(a1, a2, "payload_bytes") * 8 / dta / 1e6, 2),
        "skipped_backpressure": d(a1, a2, "video_skipped_backpressure"),
        "video_frames": d(a1, a2, "video_frames"),
        "latency_ms_p50": round((l2.get("latency_us_p50") or 0) / 1000, 2),
        "latency_ms_p95": round((l2.get("latency_us_p95") or 0) / 1000, 2),
        "latency_samples": l2.get("latency_samples"),
        "encode_ms_p50": a2.get("encode_ms_p50"), "encode_ms_p95": a2.get("encode_ms_p95"),
        "decode_ms_p50": l2.get("decode_ms_p50"), "decode_ms_p95": l2.get("decode_ms_p95"),
        "video_kbps_last_s": a2.get("video_kbps"),
        "video_size": a2.get("video_size"), "view_size": a2.get("view_size"),
        "capture": [a2.get("capture_width"), a2.get("capture_height")],
        "codec_state": a2.get("codec_state"), "showing": l2.get("showing"),
        "video_backend": a2.get("video_backend"), "decoder_backend": l2.get("decoder_backend"),
        "video_decode_errors": l2.get("video_decode_errors"), "keyframe_requests_viewer": l2.get("keyframe_requests"),
        "video_errors": a2.get("video_errors"), "video_fallbacks": a2.get("video_fallbacks"),
        "origin_cpu_pct_of_one_core": cpu,
        "origin_cpu_pct_of_machine": round(cpu / (psutil.cpu_count() or 1), 2) if cpu is not None else None,
    }
    return out, (a1, a2, l1, l2)


# ---- video-1080
def case_video_1080(run):
    def body(run, c, ts):
        t = m5.launch_fixture(run, "v1080", ["--animate", "60", "--barcode"], size="1920x1080", pos="40,960")
        ts.append(t)
        t.teleport()
        c.chk("teleport: video negotiated (nvenc-hevc)", (t.reply or {}).get("video") == "nvenc-hevc", (t.reply or {}).get("video"))
        r = set_picture(c, run, t, tag="1:1", scale=1.0)  # picture = capture size (client 1920x1080 + the window frame)
        time.sleep(3.0)  # warm-up: encoder reconfigured to the PiP size, IDR, steady state
        m, _ = measure(run, t.lease, 12.0)
        m["pip_picture"] = r.get("picture")
        c.save("measure.json", m)
        c.extra["measure"] = m
        cap = f"{m['capture'][0]}x{m['capture'][1]}"
        c.chk("encoded size == capture size (1:1, never smaller than 1920x1080)",
              m["video_size"] == cap and m["capture"][0] >= 1920 and m["capture"][1] >= 1080, m["video_size"], cap)
        c.chk("MOTION, video shown by the viewer, nvenc-hevc -> nvdec",
              m["codec_state"] == "MOTION" and m["showing"] == "video" and m["decoder_backend"] == "nvdec",
              {k: m[k] for k in ("codec_state", "showing", "video_backend", "decoder_backend")})
        c.chk(">= 10 s of motion measured", m["window_s"] >= 10.0, m["window_s"], ">= 10")
        c.chk("fps shown >= 58", m["fps_shown"] >= 58.0, m["fps_shown"], ">= 58")
        c.chk(f"video bitrate <= cap ({VIDEO_MAX_MBPS} Mbit/s)", m["video_mbit_s"] <= VIDEO_MAX_MBPS, m["video_mbit_s"], f"<= {VIDEO_MAX_MBPS}")
        c.chk("capture->present latency p95 <= 50 ms", 0 < m["latency_ms_p95"] <= 50.0, m["latency_ms_p95"], "<= 50")
        c.chk("no decode errors, no encoder fallback", not m["video_decode_errors"] and not m["video_fallbacks"],
              {k: m[k] for k in ("video_decode_errors", "video_fallbacks", "video_errors", "keyframe_requests_viewer")})
        c.chk("info: encode p50/p95 ms, decode p50/p95 ms, skipped by backpressure", True,
              {k: m[k] for k in ("encode_ms_p50", "encode_ms_p95", "decode_ms_p50", "decode_ms_p95", "skipped_backpressure",
                                 "latency_ms_p50", "video_fps_sent")}, gating=False)
        # Diagnostic (not gating): why was encode ~6 ms in the 926x536 smoke run but ~2.3 ms here? Same stream, scaled PiP.
        gpu = lambda: subprocess.run(["nvidia-smi", "--query-gpu=utilization.gpu,clocks.sm,clocks.max.sm,pstate,power.draw",  # noqa: E731
                                      "--format=csv,noheader"], capture_output=True, text=True, creationflags=m5.CREATE_NO_WINDOW).stdout.strip()
        diag = {"gpu_at_1to1": gpu()}
        for sc in (0.75, 0.48):
            set_picture(c, run, t, tag=f"diag x{sc}", scale=sc)
            time.sleep(3.0)
            m2, _ = measure(run, t.lease, 6.0)
            diag[f"x{sc}"] = {k: m2[k] for k in ("video_size", "fps_shown", "encode_ms_p50", "encode_ms_p95", "decode_ms_p50",
                                                  "latency_ms_p50", "latency_ms_p95", "skipped_backpressure", "video_mbit_s")}
            diag[f"x{sc}"]["gpu"] = gpu()
        c.extra["diag_scaled"] = diag
        c.chk("info: scaled-PiP encode times (diagnostic)", True, diag, gating=False)
    return video_case(run, "video-1080", "1920x1080 full-frame animation at 1:1 PiP: >= 58 fps, bitrate <= cap, latency p95 <= 50 ms",
                      body, base_extra())


# ---- video-settle
SETTLE_REPEATS = 5
SETTLE_ANIMATE_FOR = 9.0  # s from the fixture's start (launch + teleport + sizing ~3-4 s, then >= 5 s of motion on the PiP)


def case_video_settle(run):
    def body(run, c, ts):
        sampler = NvencSampler()
        try:
            time.sleep(2.0)
            base = sampler.window(time.time() - 2.0, time.time())
            c.extra["nvenc_idle_baseline_pct"] = {"samples": len(base), "median": med(base), "max": max(base) if base else None}
            rows = []
            for i in range(SETTLE_REPEATS):
                t = m5.launch_fixture(run, f"st{i}", ["--animate", "60", "--barcode", "--animate-for", str(SETTLE_ANIMATE_FOR)],
                                      size="1920x1080", pos="40,960")
                ts.append(t)
                ready_t = next((e["_t"] for e in t.proc.events if e.get("event") == "ready"), time.time())
                t.teleport()
                lease = t.lease
                set_picture(c, run, t, 960, 540, f"rep{i + 1} sizing")
                t_stop = ready_t + SETTLE_ANIMATE_FOR  # the fixture's last re-render
                motion_s = t_stop - time.time()
                time.sleep(max(0.0, t_stop - time.time() - 0.3))
                am = ag_lease(run, lease)  # last sample in motion
                time.sleep(max(0.0, t_stop - time.time()) + 0.05)

                def settled():
                    a, l = ag_lease(run, lease), lx_lease(lease)
                    ok = (a.get("settles", 0) >= 1 and a.get("codec_state") == "FROZEN" and l.get("showing") == "tiles"
                          and l.get("verify_ok", 0) >= 1 and a.get("settle_ms_last", 0) > 0)
                    return (a, l) if ok else None

                r = poll(settled, 8, 0.05)
                t_seen = time.time()
                time.sleep(1.0)  # a late VerifyHashes mismatch would show here
                a, l = ag_lease(run, lease), lx_lease(lease)
                t_end = time.time()
                w = sampler.window(t_stop + 1.0, min(t_end, t_stop + 2.0))
                row = {"rep": i + 1, "motion_on_pip_s": round(motion_s, 2), "motion_state_before_stop": am.get("codec_state"),
                       "video_frames": a.get("video_frames"), "settle_ms_last": a.get("settle_ms_last"),
                       "harness_seen_after_stop_s": round(t_seen - t_stop, 2), "settled_seen": bool(r),
                       "verify_ok": l.get("verify_ok"), "verify_mismatch": l.get("verify_mismatch"), "showing": l.get("showing"),
                       "nvenc_pct_t+1..2s": w, "nvenc_median": med(w), "nvenc_max": max(w) if w else None,
                       "nvenc_peak_during_motion": max(sampler.window(t_stop - 3.0, t_stop) or [None])}
                rows.append(row)
                c.chk(f"rep {i + 1}: >= 4 s of motion on the PiP before the stop", motion_s >= 4.0, round(motion_s, 2), ">= 4")
                c.chk(f"rep {i + 1}: lease was in MOTION with video before the stop",
                      am.get("codec_state") == "MOTION" and (a.get("video_frames") or 0) > 100,
                      {"state": am.get("codec_state"), "video_frames": a.get("video_frames")})
                c.chk(f"rep {i + 1}: settle (last change -> settle batch acked) <= 350 ms", 0 < (a.get("settle_ms_last") or 0) <= 350,
                      a.get("settle_ms_last"), "<= 350")
                c.chk(f"rep {i + 1}: VerifyHashes bit-exact, viewer back to tiles",
                      (l.get("verify_ok") or 0) >= 1 and (l.get("verify_mismatch") or 0) == 0 and l.get("showing") == "tiles",
                      {k: l.get(k) for k in ("verify_ok", "verify_mismatch", "showing")})
                bmax = max(base) if base else 0
                c.chk(f"rep {i + 1}: NVENC utilisation back to the idle baseline within 1 s (median of t+1..2 s <= baseline max + 1)",
                      bool(w) and med(w) <= bmax + 1, {"samples": w, "baseline_max": bmax}, f"<= {bmax + 1}")
                c.chk(f"rep {i + 1}: info: NVENC absolute % at t+1..2 s", True, {"median": med(w), "min": min(w) if w else None}, gating=False)
                t.close()
                t.proc.stop()
                ts.remove(t)
                wait_idle(run, 8)
            c.extra["settle_ms_per_rep"] = [r_["settle_ms_last"] for r_ in rows]
            c.extra["reps"] = rows
            c.save("reps.json", rows)
        finally:
            sampler.stop()
            c.save("nvenc-samples.json", [(round(t_, 3), v) for t_, v in sampler.samples])
    return video_case(run, "video-settle", "motion 5 s then still, x5: settle <= 350 ms, VerifyHashes bit-exact, NVENC back to idle <= 1 s",
                      body, base_extra(verify=True))


# ---- video-colour
def case_video_colour(run):
    colors = [(0, 0, 0), (255, 255, 255), (128, 128, 128), (255, 0, 0), (0, 255, 0), (0, 0, 255), (200, 120, 40), (40, 160, 200)]
    names = ["black", "white", "grey50", "red", "green", "blue", "c200_120_40", "c40_160_200"]
    pts = [(450, 110 + 120 * i) for i in range(8)]  # centres of the --patches squares (wb-testkit pattern.rs)

    def body(run, c, ts):
        t = m5.launch_fixture(run, "vc", ["--animate", "60", "--patches"], size="1920x1080", pos="40,960")
        ts.append(t)
        t.teleport()
        worst_all = 0
        ox_, oy_ = t.client_off  # patch coordinates are client pixels; the capture includes the window frame
        pts_src = [(x + ox_, y + oy_) for x, y in pts]
        arg = ";".join(f"{x},{y}" for x, y in pts_src)
        for tag, sc in (("1:1", 1.0), ("half", 0.5)):
            set_picture(c, run, t, tag=tag, scale=sc)
            time.sleep(2.0)
            for k in range(3):
                a = ag_lease(run, t.lease)
                r = m5.lx_cli(f"video-pixels --lease {t.lease} --points '{arg}'", timeout=40)
                if not r.get("ok"):
                    c.chk(f"{tag} probe {k + 1}: video-pixels ok", False, r.get("error"))
                    continue
                rgb = r["rgb"]
                errs = [max(abs(int(p[i]) - col[i]) for i in range(3)) for p, col in zip(rgb, colors)]
                worst = max(errs)
                worst_all = max(worst_all, worst)
                c.extra.setdefault("probes", []).append({"picture": tag, "video": r.get("video"), "src": r.get("src"),
                                                          "full_range": r.get("full_range"), "lease_state": a.get("codec_state"),
                                                          "rgb": dict(zip(names, rgb)), "max_err_per_patch": dict(zip(names, errs))})
                c.chk(f"{tag} probe {k + 1}: decoded video {r.get('video')} at the patch centres within 3/255 of the source (lease MOTION)",
                      worst <= 3 and a.get("codec_state") == "MOTION",
                      {"worst": worst, "errs": dict(zip(names, errs)), "state": a.get("codec_state")}, "<= 3")
        c.extra["worst_error_255"] = worst_all
        c.chk("motion held throughout (viewer showing video)", lx_lease(t.lease).get("showing") == "video",
              lx_lease(t.lease).get("showing"), "video")
    return video_case(run, "video-colour", "flat colour patches in the decoded video (lease in MOTION) within 3/255 of the source",
                      body, base_extra())


# ---- video-chrome-scroll
def case_video_chrome_scroll(run):
    import threading
    c = M7Case(run, "video-chrome-scroll",
               "throwaway Chrome (own profile, tools/m7_page: dense text + colour bars): continuous wheel scroll ~3 s -> MOTION video; still -> settle, VerifyHashes bit-exact")
    t = None
    try:
        exe = m5.CHROME
        if not exe.exists():
            c.chk("chrome installed", False, str(exe))
            return c.finish()
        run.allow_override = ["chrome.exe"]
        run.agent_extra = base_extra(verify=True)
        run.lx.start()
        run.start_guardian()
        prof = run.tmp / "wb-m7-chrome-scroll"
        uid = f"vcs{run.run_id[-6:]}"
        title_sub = f"WB-M5-{uid}"
        args = [f"--user-data-dir={prof}", "--no-first-run", "--no-default-browser-check", "--disable-sync",
                "--window-size=1280,900", "--window-position=60,60", "--new-window", (ROOT / "tools" / "m7_page" / "index.html").as_uri() + "?" + uid]
        c.extra["launch_args"] = [x if "user-data-dir" not in x else "--user-data-dir=<temp>" for x in args]
        p, h, pid = m5.launch_app_window(run, "chrome-scroll", exe, args, title_sub, marker=prof.name)
        t = m5.Target(run, "chrome", h, pid, title_sub, proc=p)
        run.targets.append(t)
        geo = poll(lambda: m5.browser_geometry(t), 15, 0.4)
        c.chk("render child found", geo is not None, geo)
        if not geo:
            raise m5.CaseError("no Chrome_RenderWidgetHostHWND child")
        run.wait_peer()
        t.teleport()
        time.sleep(1.5)
        info = t.info()
        ox, oy = geo["page_src"]
        a0, l0 = ag_lease(run, t.lease), lx_lease(t.lease)
        c.chk("before scrolling: no video yet", (a0.get("video_frames") or 0) == 0, a0.get("video_frames"), 0)
        samples = []
        done = threading.Event()

        def sampler():
            while not done.is_set():
                samples.append((ag_lease(run, t.lease), lx_lease(t.lease)))

        th = threading.Thread(target=sampler, daemon=True)
        th.start()
        t_s = time.time()
        r = t.wheel(info, ox + 600, oy + 400, -1, n=50, gap=60)  # ~3 s of notches, one batch on the viewer's thread
        t_e = time.time()
        done.set()
        th.join(timeout=10)
        c.chk("wheel batch delivered", r.get("ok") is True, r.get("error") if not r.get("ok") else r.get("count"))
        tt = m5.win_text(t.hwnd)
        scrolled = int(tt.split("WB-SCROLL:")[1].split(":")[0]) if "WB-SCROLL:" in tt else 0
        c.chk("page scrolled (scrollY > 1000)", scrolled > 1000, scrolled, "> 1000")
        a1, l1 = ag_lease(run, t.lease), lx_lease(t.lease)
        c.extra["scroll_s"] = round(t_e - t_s, 2)
        c.extra["motion_samples"] = [{"codec_state": s[0].get("codec_state"), "showing": s[1].get("showing"),
                                      "video_frames": s[0].get("video_frames")} for s in samples[::max(1, len(samples) // 8)]]
        c.chk("MOTION entered while scrolling", any(s[0].get("codec_state") == "MOTION" for s in samples) or (a1.get("motion_episodes") or 0) >= 1,
              {"episodes": a1.get("motion_episodes"), "states": sorted({str(s[0].get("codec_state")) for s in samples})})
        c.chk("video sent and shown (video_frames > 30)", (a1.get("video_frames") or 0) > 30 and (l1.get("video_frames_shown") or 0) > 30,
              {"video_frames": a1.get("video_frames"), "shown": l1.get("video_frames_shown")})
        c.chk("no decode errors, no keyframe requests, no encoder errors",
              not l1.get("video_decode_errors") and not l1.get("keyframe_requests") and not a1.get("video_errors") and not a1.get("video_fallbacks"),
              {"decode_errors": l1.get("video_decode_errors"), "keyframe_requests": l1.get("keyframe_requests"),
               "video_errors": a1.get("video_errors"), "video_fallbacks": a1.get("video_fallbacks")})
        t_still = time.time()

        def settled():
            a, l = ag_lease(run, t.lease), lx_lease(t.lease)
            ok = (a.get("settles", 0) >= 1 and a.get("codec_state") == "FROZEN" and l.get("showing") == "tiles"
                  and l.get("verify_ok", 0) >= 1 and a.get("settle_ms_last", 0) > 0)
            return (a, l) if ok else None

        poll(settled, 10, 0.1)
        time.sleep(1.0)
        a2, l2 = ag_lease(run, t.lease), lx_lease(t.lease)
        c.extra["settle_ms_last"] = a2.get("settle_ms_last")
        c.extra["harness_settle_seen_s"] = round(time.time() - t_still, 2)
        c.chk("still: settled (settles >= 1, FROZEN), viewer back to tiles",
              a2.get("settles", 0) >= 1 and a2.get("codec_state") == "FROZEN" and l2.get("showing") == "tiles",
              {"settles": a2.get("settles"), "state": a2.get("codec_state"), "showing": l2.get("showing")})
        c.chk("still: VerifyHashes bit-exact (text sharp)", (l2.get("verify_ok") or 0) >= 1 and (l2.get("verify_mismatch") or 0) == 0,
              {"verify_ok": l2.get("verify_ok"), "verify_mismatch": l2.get("verify_mismatch")})
        c.chk("info: settle_ms_last", True, a2.get("settle_ms_last"), gating=False)
        c.save("stats.json", {"agent_lease": pick(a2, VS_KEYS), "linux_lease": pick(l2, VL_KEYS)})
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        if t:
            try:
                t.close()
                t.proc.stop()
            except Exception:
                pass
        left = []
        try:
            left = run.teardown()
        except Exception as e:  # noqa: BLE001
            left = [f"teardown failed: {e}"]
        run.agent_extra = []
        c.chk("teardown: no leftovers (journals, parked windows)", not left, left, [])
    return c.finish()


# ---- big-window
BIG_SIZE = (3169, 2000)
BIG_PIP_W = 1600  # picture ~1600 px wide, capture aspect


def case_big_window(run):
    c = M7Case(run, "big-window", "the user's WoW complaint: 3169x2000 animated fixture, PiP ~1600 px wide: video vs tiles (--no-video)")
    ts = []
    results = {}
    try:
        run.allow_override = ["wb-testpattern.exe"]
        run.lx.start()
        for mode in ("video", "tiles"):
            run.agent_extra = base_extra(no_video=(mode == "tiles"))
            if mode == "video":
                run.start_guardian()
            else:
                run.fresh_agent()
            t = m5.launch_fixture(run, f"big-{mode}", ["--animate", "60", "--barcode"], size=f"{BIG_SIZE[0]}x{BIG_SIZE[1]}", pos="40,40")
            ts.append(t)
            t.teleport()
            c.chk(f"{mode}: negotiated video = {'nvenc-hevc' if mode == 'video' else 'none'}",
                  ((t.reply or {}).get("video") == "nvenc-hevc") == (mode == "video"), (t.reply or {}).get("video"))
            ca = ag_lease(run, t.lease)
            capw, caph = ca.get("capture_width") or BIG_SIZE[0], ca.get("capture_height") or BIG_SIZE[1]
            set_picture(c, run, t, BIG_PIP_W, round(BIG_PIP_W * caph / capw), mode)
            time.sleep(4.0)
            m, _ = measure(run, t.lease, 12.0)
            results[mode] = m
            c.save(f"measure-{mode}.json", m)
            if mode == "video":
                c.chk("video: MOTION with video shown (nvenc-hevc -> nvdec)", m["codec_state"] == "MOTION" and m["showing"] == "video",
                      {k: m[k] for k in ("codec_state", "showing", "video_size")})
                c.chk("video: no decode errors, no fallback", not m["video_decode_errors"] and not m["video_fallbacks"],
                      {k: m[k] for k in ("video_decode_errors", "video_fallbacks", "video_errors")})
            else:
                c.chk("tiles: no video frames sent", m["video_frames"] == 0, m["video_frames"], 0)
            c.chk(f"{mode}: info: fps shown / latency / Mbit/s on the wire / origin CPU", True,
                  {k: m[k] for k in ("fps_shown", "latency_ms_p50", "latency_ms_p95", "wire_mbit_s", "origin_cpu_pct_of_one_core",
                                     "encode_ms_p50", "encode_ms_p95", "skipped_backpressure", "capture")}, gating=False)
            t.close()
            t.proc.stop()
            ts.remove(t)
        v, tl = results.get("video", {}), results.get("tiles", {})
        c.chk("video beats tiles: more fps shown", v.get("fps_shown", 0) > tl.get("fps_shown", 0),
              {"video": v.get("fps_shown"), "tiles": tl.get("fps_shown")})
        c.extra["video"], c.extra["tiles"] = v, tl
    except Exception as e:  # noqa: BLE001
        c.error = f"{type(e).__name__}: {e}"
        traceback.print_exc()
    finally:
        stop_all(ts)
        left = []
        try:
            left = run.teardown()
        except Exception as e:  # noqa: BLE001
            left = [f"teardown failed: {e}"]
        run.agent_extra = []
        c.chk("teardown: no leftovers (journals, parked windows)", not left, left, [])
    return c.finish()


def regress_m2():
    """M2 loopback on PC-Tim only (the Windows viewer has no decoder -> tiles). Evidence goes to M7/regression/m2."""
    out = EVIDENCE / "regression" / "m2"
    out.mkdir(parents=True, exist_ok=True)
    r = subprocess.run([sys.executable, str(ROOT / "tools" / "m2_acceptance.py"), "--no-build", "--evidence-dir", str(out)],
                       cwd=ROOT, capture_output=True, text=True, encoding="utf-8", errors="replace")
    (out / "run.log").write_text((r.stdout + r.stderr)[-20000:], encoding="utf-8")
    log(f"  m2 loopback rc={r.returncode}")
    return r.returncode == 0


# --------------------------------------------------------------------------------------
# regressions + main
# --------------------------------------------------------------------------------------
def regress_m4():
    m4.EVIDENCE = EVIDENCE / "regression" / "m4"
    m4.EVIDENCE.mkdir(parents=True, exist_ok=True)
    sys.argv = ["m4_acceptance.py", "--cases", "1,2,6", "--no-build", "--no-sync"]
    try:
        return m4.main() == 0
    finally:
        log(f"  regression evidence scrubbed ({scrub_tree(m4.EVIDENCE)} title/caption strings)")


def regress_m5():
    sys.argv = ["m5_acceptance.py", "--cases", "clicks,return-button,pip-resize", "--no-build", "--no-sync",
                "--evidence-dir", str(EVIDENCE / "regression" / "m5")]
    try:
        return m5.main() == 0  # m5.main returns 0 (pass) / 1 (fail); it does not sys.exit itself
    finally:
        log(f"  regression evidence scrubbed ({scrub_tree(EVIDENCE / 'regression' / 'm5')} title/caption strings)")


def main():
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser()
    ap.add_argument("--cases", default="multi-window")
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--no-sync", action="store_true")
    ap.add_argument("--remote", default=REMOTE, help="linux-ai tree ~/scratch/<remote>, unit <remote>-agent")
    ap.add_argument("--video-max-mbps", type=int, default=80, help="agent --video-max-mbps and the cap the bitrate checks use")
    ap.add_argument("--evidence-dir", default=None,
                    help="write case evidence, logs and summary.json here instead of docs/evidence/M7 (e.g. a re-run "
                         "that must not replace earlier evidence)")
    a = ap.parse_args()
    set_remote(a.remote)
    global VIDEO_MAX_MBPS
    VIDEO_MAX_MBPS = a.video_max_mbps
    out_dir = Path(a.evidence_dir).resolve() if a.evidence_dir else EVIDENCE
    want = [x.strip() for x in a.cases.split(",") if x.strip()]
    bad = [x for x in want if x not in ("video-smoke", "multi-window", "regress-m4", "regress-m5", "regress-m2", "video-1080",
                                        "video-settle", "video-colour", "video-chrome-scroll", "big-window")]
    if bad:
        ap.error(f"unknown cases {bad}")
    m5.make_dpi_aware()
    results = {}
    try:
        if not a.no_build:
            log("building PC-Tim release ...")
            r = subprocess.run(m5.BUILD_CMD, cwd=ROOT, capture_output=True, text=True)
            if r.returncode != 0:
                raise m5.CaseError(f"local build failed: {r.stderr[-1500:]}")
        if not a.no_sync:
            log("syncing to linux-ai ...")
            m5.sync_tree()
            if not a.no_build:
                m5.build_remote()
    except Exception as e:  # noqa: BLE001
        log(f"SETUP ERROR: {type(e).__name__}: {e}")
        traceback.print_exc()
        return 1
    for name, fn in (("video-smoke", case_video_smoke), ("video-1080", case_video_1080), ("video-settle", case_video_settle),
                     ("video-colour", case_video_colour), ("video-chrome-scroll", case_video_chrome_scroll),
                     ("big-window", case_big_window), ("multi-window", case_multi_window)):
        if name not in want:
            continue
        try:
            run = m5.Run(argparse.Namespace(evidence_dir=a.evidence_dir, suffix=""))
            log(f"M7 acceptance run {run.run_id} (commit {run.commit}), evidence {run.evidence}")
            results[name] = fn(run)
        except Exception as e:  # noqa: BLE001
            log(f"CASE {name} harness error {type(e).__name__}: {e}")
            traceback.print_exc()
            results[name] = False
    for name, fn in (("regress-m4", regress_m4), ("regress-m5", regress_m5), ("regress-m2", regress_m2)):
        if name in want:
            try:
                results[name] = bool(fn())
            except SystemExit as e:
                results[name] = e.code in (0, None)
            except Exception as e:  # noqa: BLE001
                log(f"{name} error {type(e).__name__}: {e}")
                traceback.print_exc()
                results[name] = False
    out_dir.mkdir(parents=True, exist_ok=True)
    prev = {}
    try:  # merge into an existing summary: cases run in separate invocations accumulate
        prev = json.loads((out_dir / "summary.json").read_text(encoding="utf-8")).get("cases", {})
    except (OSError, ValueError):
        pass
    merged = {**prev, **results}
    summary = {"milestone": "M7", "finished": m5.now_iso(), "cases": merged, "pass": bool(merged) and all(merged.values())}
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    log(f"\nSUMMARY: {json.dumps(summary, indent=1)}")
    return 0 if summary["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
