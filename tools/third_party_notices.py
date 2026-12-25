#!/usr/bin/env python3
"""Generate THIRD-PARTY-NOTICES.txt for the WindowBridge release (stdlib only).

Dependency closure of `wb-app` and `wb-ui` (normal + build dependencies, no dev-dependencies, no
workspace crates), resolved with `cargo metadata --filter-platform` for the Windows and Linux
targets and unioned. For each crate: name, version, licence expression, repository and the text of
its LICENSE*/COPYING*/NOTICE* files (identical texts are printed once and referenced by number).
Appended: egui's bundled fonts, FFmpeg, and the NVIDIA Video Codec interface.

If `wb-ui` does not exist yet the script just covers `wb-app` (re-run it later).

    python tools/third_party_notices.py [--out PATH] [--root DIR]

Prints licence findings to stderr (crates whose licence is not in deny.toml's allow list, crates with
no licence text found). Exit code 0 even when there are findings; they are warnings for the owner.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

TARGETS = ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"]
ROOT_CRATES = ["wb-app", "wb-ui"]
LICENSE_RE = re.compile(r"^(licen[cs]e|copying|notice|unlicense|copyright)", re.I)
SKIP_EXT = {".rs", ".toml", ".json", ".yml", ".yaml", ".lock", ".png", ".jpg", ".svg"}


STANDARD: dict[str, str] = {}
MIT_TEXT = """MIT License (standard text; the copyright holders are the authors named in the crate entry)

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
associated documentation files (the "Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the
following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial
portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO
EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
USE OR OTHER DEALINGS IN THE SOFTWARE."""


def cargo_env() -> dict:
    env = dict(os.environ)
    cargo_bin = str(Path(os.environ.get("USERPROFILE", str(Path.home()))) / ".cargo" / "bin")
    env["PATH"] = cargo_bin + os.pathsep + env.get("PATH", "")
    return env


def metadata(root: Path, target: str) -> dict:
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target],
        cwd=root, env=cargo_env(), capture_output=True, check=True,
    ).stdout
    return json.loads(out)


def closure(md: dict) -> tuple[dict, set, list]:
    """Return (id -> package, ids in closure, root crates found)."""
    pkgs = {p["id"]: p for p in md["packages"]}
    nodes = {n["id"]: n for n in md["resolve"]["nodes"]}
    workspace = set(md["workspace_members"])
    roots = [i for i in workspace if pkgs[i]["name"] in ROOT_CRATES]
    seen: set = set()
    stack = list(roots)
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        for d in nodes[cur]["deps"]:
            kinds = {k.get("kind") for k in d.get("dep_kinds", [])}
            if kinds <= {"dev"}:  # dev-only edge
                continue
            stack.append(d["pkg"])
    return pkgs, seen - workspace, [pkgs[i]["name"] for i in roots]


def read_text(p: Path) -> str:
    return p.read_bytes().decode("utf-8", errors="replace").replace("\r\n", "\n").strip("\n")


def license_files(manifest: Path) -> list[Path]:
    d = manifest.parent
    out = []
    for f in sorted(d.iterdir()):
        if f.is_file() and LICENSE_RE.match(f.name) and f.suffix.lower() not in SKIP_EXT:
            out.append(f)
    for sub in sorted(d.iterdir()):  # a `licenses/` style folder
        if sub.is_dir() and re.match(r"^licen[cs]es?$", sub.name, re.I):
            out += [f for f in sorted(sub.iterdir()) if f.is_file()]
    return out


def deny_allowed(root: Path) -> tuple[set, dict]:
    allow, exceptions = set(), {}
    txt = (root / "deny.toml").read_text(encoding="utf-8")
    m = re.search(r"\[licenses\](.*?)(?=\n\[\[?|\Z)", txt, re.S)
    if m:
        a = re.search(r"allow\s*=\s*\[(.*?)\]", m.group(1), re.S)
        if a:
            allow = set(re.findall(r'"([^"]+)"', a.group(1)))
    for em in re.finditer(r"\[\[licenses\.exceptions\]\]\s*crate\s*=\s*\"([^\"]+)\"\s*allow\s*=\s*\[(.*?)\]", txt, re.S):
        exceptions[em.group(1)] = set(re.findall(r'"([^"]+)"', em.group(2)))
    return allow, exceptions


def expr_ok(expr: str, allowed: set) -> bool:
    """True if the SPDX expression can be satisfied using only allowed licences."""
    expr = expr.replace("/", " OR ")
    # `X WITH Y` stays one token; AND/OR are operators.
    toks = re.findall(r"\(|\)|\bAND\b|\bOR\b|[A-Za-z0-9.\-+]+(?:\s+WITH\s+[A-Za-z0-9.\-+]+)?", expr)
    pos = 0

    def parse_or():
        nonlocal pos
        v = parse_and()
        while pos < len(toks) and toks[pos] == "OR":
            pos += 1
            r = parse_and()
            v = v or r
        return v

    def parse_and():
        nonlocal pos
        v = parse_atom()
        while pos < len(toks) and toks[pos] == "AND":
            pos += 1
            r = parse_atom()
            v = v and r
        return v

    def parse_atom():
        nonlocal pos
        t = toks[pos]
        pos += 1
        if t == "(":
            v = parse_or()
            pos += 1  # ')'
            return v
        return " ".join(t.split()) in allowed

    try:
        return parse_or()
    except IndexError:
        return False


def find_registry_crate(pkgs: dict, name: str) -> Path | None:
    for p in pkgs.values():
        if p["name"] == name:
            return Path(p["manifest_path"]).parent
    return None


def main() -> int:
    ap = argparse.ArgumentParser()
    here = Path(__file__).resolve().parent.parent
    ap.add_argument("--root", default=str(here), help="workspace root")
    ap.add_argument("--out", default=None, help="output file (default: <root>/dist/THIRD-PARTY-NOTICES.txt)")
    a = ap.parse_args()
    root = Path(a.root)
    out_path = Path(a.out) if a.out else root / "dist" / "THIRD-PARTY-NOTICES.txt"

    union: dict[str, dict] = {}  # pkg id -> package
    roots_found: set = set()
    all_pkgs: dict = {}
    for t in TARGETS:
        md = metadata(root, t)
        pkgs, ids, rf = closure(md)
        all_pkgs.update(pkgs)
        roots_found.update(rf)
        for i in ids:
            union[i] = pkgs[i]
    missing_roots = [r for r in ROOT_CRATES if r not in roots_found]
    if "wb-app" in missing_roots:
        print("error: wb-app not found in the workspace", file=sys.stderr)
        return 1
    if missing_roots:
        print(f"note: {', '.join(missing_roots)} not in the workspace yet; notices cover {sorted(roots_found)} only", file=sys.stderr)

    allow, exceptions = deny_allowed(root)
    crates = sorted(union.values(), key=lambda p: (p["name"].lower(), p["version"]))

    texts: dict[str, int] = {}  # sha -> number
    bodies: list[str] = []

    def ref(text: str) -> int:
        h = hashlib.sha256(text.encode("utf-8")).hexdigest()
        if h not in texts:
            texts[h] = len(texts) + 1
            bodies.append(text)
        return texts[h]

    for p in crates:
        f = Path(p["manifest_path"]).parent / "LICENSE-APACHE"
        if p["name"] in ("serde", "serde_json", "anyhow") and f.exists():
            STANDARD["Apache-2.0"] = read_text(f)
            break
    else:
        STANDARD["Apache-2.0"] = "(standard Apache-2.0 text: see https://www.apache.org/licenses/LICENSE-2.0)"
    STANDARD["MIT"] = MIT_TEXT
    not_allowed, no_text = [], []
    lines: list[str] = []
    for p in crates:
        lic = p.get("license") or ""
        if not lic and p.get("license_file"):
            lic = f"see {p['license_file']}"
        files = license_files(Path(p["manifest_path"]))
        nums = []
        for f in files:
            try:
                nums.append((f.name, ref(read_text(f))))
            except OSError:
                pass
        ok = expr_ok(lic, allow) or (p["name"] in exceptions) if lic else False
        if not ok:
            not_allowed.append(f"{p['name']} {p['version']}: {lic or '(none declared)'}")
        if not nums:
            no_text.append(f"{p['name']} {p['version']}")
        lines.append(f"{p['name']} {p['version']}")
        lines.append(f"    License: {lic or '(not declared)'}")
        if p.get("repository"):
            lines.append(f"    Repository: {p['repository']}")
        if p.get("authors"):
            lines.append(f"    Authors: {', '.join(p['authors'])[:300]}")
        if nums:
            lines.append("    License text: " + ", ".join(f"{n} (file {name})" for name, n in nums))
        else:
            std = [f"[{ref(STANDARD[k])}] ({k})" for k in ("Apache-2.0", "MIT") if re.search(r"\b" + re.escape(k) + r"\b", lic)]
            lines.append("    License text: no licence file in the published crate; standard text(s) "
                         + (", ".join(std) if std else "of the licence named above")
                         + (" apply, copyright held by the authors named above" if std else ""))
        lines.append("")

    # ---- extra sections -------------------------------------------------------------------
    extra: list[str] = []

    fonts_dir = None
    d = find_registry_crate(all_pkgs, "epaint_default_fonts")
    if d:
        fonts_dir = d / "fonts"
    extra.append("EGUI BUNDLED FONTS (crate epaint_default_fonts)")
    extra.append("=" * 48)
    extra.append(
        "The control panel (windowbridge-ui) is built with egui, which bundles these fonts:\n"
        "  - Hack Regular (Hack licence = MIT + Bitstream Vera licence)\n"
        "  - Noto Emoji Regular, Ubuntu-Light, and the egui icon font (SIL Open Font License 1.1\n"
        "    for Noto Emoji / egui icons; Ubuntu Font Licence 1.0 for Ubuntu-Light)\n"
        "  - emoji-icon-font (MIT)\n"
        "The licence texts shipped with those fonts follow, verbatim."
    )
    extra.append("")
    if fonts_dir and fonts_dir.is_dir():
        for f in sorted(fonts_dir.glob("*.txt")):
            extra.append(f"--- {f.name} ---")
            extra.append(read_text(f))
            extra.append("")
        ofl = (fonts_dir / "OFL.txt").exists()
        ufl = (fonts_dir / "UFL.txt").exists()
        if not (ofl and ufl):
            print("warning: OFL.txt / UFL.txt not both found in epaint_default_fonts", file=sys.stderr)
    else:
        extra.append("(epaint_default_fonts is not in the dependency closure of this build)")
        extra.append("")

    extra.append("FFMPEG")
    extra.append("=" * 6)
    extra.append(
        "The Linux build of WindowBridge uses the FFmpeg libraries (libavcodec, libavformat and their\n"
        "dependencies, https://ffmpeg.org) to decode video. FFmpeg is NOT included in this package. The program\n"
        "links dynamically against the FFmpeg shared libraries installed on your Linux system\n"
        "(libavcodec.so.63) and is not itself part of FFmpeg. FFmpeg is licensed under the LGPL 2.1 or later\n"
        "(or GPL 2 or later, depending on how your distribution built it); see the licence information shipped\n"
        "by your distribution's ffmpeg package. The Rust bindings crates ffmpeg-next and ffmpeg-sys-next\n"
        "(listed above) are WTFPL / MIT licensed and are used as interfaces only.\n"
        "The Windows build does not use FFmpeg."
    )
    extra.append("")

    extra.append("NVIDIA VIDEO CODEC INTERFACE (NVENC)")
    extra.append("=" * 35)
    sys_rs = root / "crates" / "wb-win32" / "src" / "nvenc" / "sys.rs"
    prov = []
    if sys_rs.exists():
        for line in sys_rs.read_text(encoding="utf-8", errors="replace").splitlines():
            if not line.startswith("//"):
                break
            prov.append(line)
    extra.append(
        "The Windows build encodes video with NVIDIA's NVENC hardware encoder. WindowBridge contains Rust\n"
        "declarations of the NVENC API (types, GUIDs and version constants of NVIDIA Video Codec SDK 12.1's\n"
        "nvEncodeAPI.h). They were taken from the open-source crate nvidia-video-codec-sdk 0.4.0 (MIT, which\n"
        "generated them with rust-bindgen from NVIDIA's header) and modified mechanically. No NVIDIA library or\n"
        "SDK file is shipped or linked: the two entry points are loaded at run time from the NVIDIA display\n"
        "driver (nvEncodeAPI64.dll) that is installed on your PC. The licence notices carried in the source\n"
        "file, for the bindings crate and for NVIDIA's header (both MIT), are reproduced here:"
    )
    extra.append("")
    if prov:
        extra.extend(l[3:] if l.startswith("// ") else l[2:] for l in prov)
    else:
        extra.append("(crates/wb-win32/src/nvenc/sys.rs not found)")
    extra.append("")
    extra.append("NVIDIA and NVENC are trademarks of NVIDIA Corporation. WindowBridge is not affiliated with NVIDIA.")
    extra.append("")

    # ---- assemble -------------------------------------------------------------------------
    head = [
        "WINDOWBRIDGE - THIRD-PARTY NOTICES",
        "=" * 34,
        "",
        "WindowBridge includes the open-source software listed below. Each component is used under its own",
        "licence. Licence texts that appear identically in several components are printed once in the",
        "\"LICENSE TEXTS\" section and referenced by number.",
        "",
        f"Components of: {', '.join(sorted(roots_found))}",
        f"Number of third-party crates: {len(crates)}",
        "",
        "SECTION 1: RUST CRATES",
        "=" * 22,
        "",
    ]
    tail = ["", "SECTION 2: LICENSE TEXTS", "=" * 24, ""]
    for n, body in enumerate(bodies, 1):
        tail += [f"----- [{n}] -----", body, ""]
    tail += ["SECTION 3: OTHER COMPONENTS", "=" * 27, ""]
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text("\n".join(head + lines + tail + extra) + "\n", encoding="utf-8", newline="\n")
    print(f"wrote {out_path} ({len(crates)} crates, {len(bodies)} distinct licence texts)")

    if not_allowed:
        print("\nLICENCE FINDINGS: not satisfiable from the deny.toml allow list:", file=sys.stderr)
        for s in not_allowed:
            print("  " + s, file=sys.stderr)
    else:
        print("all licences are within the deny.toml allow list (or its exceptions)", file=sys.stderr)
    if no_text:
        print(f"\ncrates without a licence file in their source ({len(no_text)}):", file=sys.stderr)
        for s in no_text:
            print("  " + s, file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
