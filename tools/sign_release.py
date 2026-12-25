#!/usr/bin/env python3
"""Phase 7 release signing & manifest generator (`dist/manifest.json` + `dist/SHA256SUMS.txt`).

    python tools/sign_release.py [--dist DIR] [--manifest-only] [--verify]

Capabilities:
  1. Authenticode signing on Windows (`signtool.exe`) when either:
     - `WB_AZURE_SIGNING_METADATA` + `WB_AZURE_SIGNING_DLIB` (Azure Trusted Signing), or
     - `WB_SIGN_CERT_THUMBPRINT` (local/hardware token certificate in Cert:\\CurrentUser\\My)
     is set in the environment. Without signing credentials (or with `--manifest-only`), skips
     Authenticode signing cleanly and reports unsigned status honestly.
  2. Writes deterministic `dist/SHA256SUMS.txt` and `dist/manifest.json` (schema 1, consumed by
     `crates/wb-ui/src/updater.rs`) for every `WindowBridge-*` release archive and installer in
     `dist/`.
  3. `--verify`: verifies every artifact listed in `dist/manifest.json` against disk size and
     SHA-256 checksum (and runs `signtool verify /pa` when `--require-authenticode` is passed).
"""
from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def read_version() -> str:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r"\[workspace\.package\][^\[]*?\bversion\s*=\s*\"([^\"]+)\"", text, re.S)
    if not m:
        raise SystemExit("ERROR: cannot read workspace version from Cargo.toml")
    return m.group(1)


def classify_artifact(name: str) -> tuple[str, str] | None:
    if name.endswith("-windows-x64.zip") or (name.startswith("WindowBridge-Setup-") and name.endswith("-x64.exe")):
        return ("windows", "x86_64")
    if name.endswith("-linux-x86_64.tar.gz") or name.endswith("-x86_64.run"):
        return ("linux", "x86_64")
    if name.endswith("-linux-aarch64.tar.gz") or name.endswith("-aarch64.run"):
        return ("linux", "aarch64")
    if name.endswith("-all.zip"):
        return ("multi", "multi")
    return None


def find_signtool() -> str | None:
    if p := shutil.which("signtool.exe"):
        return p
    kits = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / "Windows Kits" / "10" / "bin"
    if kits.is_dir():
        cands = sorted(kits.glob("10.*/x64/signtool.exe"), reverse=True)
        if cands:
            return str(cands[0])
    return None


def sign_windows_pe(exe: Path, timestamp_url: str) -> bool:
    az_meta = os.environ.get("WB_AZURE_SIGNING_METADATA")
    az_dlib = os.environ.get("WB_AZURE_SIGNING_DLIB")
    thumb = os.environ.get("WB_SIGN_CERT_THUMBPRINT")
    if not ((az_meta and az_dlib) or thumb):
        print(f"note: no WB_SIGN_CERT_THUMBPRINT or WB_AZURE_SIGNING_METADATA set; leaving {exe.name} unsigned")
        return False
    signtool = find_signtool()
    if not signtool:
        raise SystemExit("ERROR: signing credentials configured, but signtool.exe was not found")
    cmd = [signtool, "sign", "/fd", "SHA256", "/td", "SHA256", "/tr", timestamp_url]
    if az_meta and az_dlib:
        cmd += ["/dlib", az_dlib, "/dmdf", az_meta]
    else:
        cmd += ["/sha1", thumb]
    cmd.append(str(exe))
    r = subprocess.run(cmd)
    if r.returncode != 0:
        raise SystemExit(f"ERROR: signtool failed on {exe.name} (exit {r.returncode})")
    print(f"signed: {exe.name}")
    return True


def verify_manifest(dist: Path, require_authenticode: bool) -> int:
    mpath = dist / "manifest.json"
    if not mpath.is_file():
        print(f"ERROR: {mpath} does not exist", file=sys.stderr)
        return 1
    manifest = json.loads(mpath.read_text(encoding="utf-8"))
    if manifest.get("schema") != 1:
        print("ERROR: unsupported manifest schema", file=sys.stderr)
        return 1
    for art in manifest.get("artifacts", []):
        p = dist / art["name"]
        if not p.is_file():
            print(f"ERROR: missing artifact {p}", file=sys.stderr)
            return 1
        sz = p.stat().st_size
        if sz != art["size"]:
            print(f"ERROR: size mismatch for {p.name}: expected {art['size']}, found {sz}", file=sys.stderr)
            return 1
        digest = sha256_file(p)
        if digest != art["sha256"]:
            print(f"ERROR: sha256 mismatch for {p.name}", file=sys.stderr)
            return 1
        if require_authenticode and p.suffix.lower() == ".exe":
            signtool = find_signtool()
            if not signtool:
                print("ERROR: signtool.exe not found for --require-authenticode", file=sys.stderr)
                return 1
            if subprocess.run([signtool, "verify", "/pa", str(p)]).returncode != 0:
                print(f"ERROR: Authenticode verification failed for {p.name}", file=sys.stderr)
                return 1
        print(f"OK  {sz:>12,d} B  {digest}  {p.name}")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--dist", default=str(ROOT / "dist"), help="release output directory (default: dist/)")
    ap.add_argument("--manifest-only", action="store_true", help="skip Authenticode signing and only write manifest.json + SHA256SUMS.txt")
    ap.add_argument("--verify", action="store_true", help="verify existing dist/manifest.json against artifacts")
    ap.add_argument("--require-authenticode", action="store_true", help="with --verify: also require valid Windows Authenticode signatures")
    ap.add_argument("--ed25519-key", default=os.environ.get("WB_RELEASE_ED25519_KEY"), help="optional Ed25519 seed file to sign dist/manifest.json.sig")
    ap.add_argument("--timestamp-url", default="http://timestamp.acs.microsoft.com", help="RFC 3161 timestamp server")
    a = ap.parse_args()
    dist = Path(a.dist).resolve()

    if a.verify:
        return verify_manifest(dist, a.require_authenticode)

    if not dist.is_dir():
        raise SystemExit(f"ERROR: dist directory {dist} does not exist")

    ver = read_version()
    candidates = sorted(
        p
        for p in dist.iterdir()
        if p.is_file()
        and (p.name.startswith(f"WindowBridge-{ver}-") or p.name.startswith(f"WindowBridge-Setup-{ver}-"))
    )
    if not candidates:
        raise SystemExit(f"ERROR: no WindowBridge-* release files found in {dist}")

    if not a.manifest_only and sys.platform == "win32":
        for p in candidates:
            if p.suffix.lower() == ".exe":
                sign_windows_pe(p, a.timestamp_url)

    artifacts = []
    sums_lines = []
    for p in candidates:
        cls = classify_artifact(p.name)
        if cls is None:
            continue
        os_name, arch = cls
        digest = sha256_file(p)
        size = p.stat().st_size
        artifacts.append(
            {
                "name": p.name,
                "os": os_name,
                "arch": arch,
                "size": size,
                "sha256": digest,
            }
        )
        sums_lines.append(f"{digest}  {p.name}\n")

    manifest = {
        "schema": 1,
        "version": ver,
        "released_utc": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "artifacts": artifacts,
    }
    (dist / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    (dist / "SHA256SUMS.txt").write_text("".join(sums_lines), encoding="utf-8")
    print(f"Wrote {dist / 'manifest.json'} and {dist / 'SHA256SUMS.txt'} ({len(artifacts)} artifacts, v{ver})")
    if a.ed25519_key:
        ui_exe = ROOT / "target" / "release" / ("windowbridge-ui.exe" if sys.platform == "win32" else "windowbridge-ui")
        if not ui_exe.is_file():
            raise SystemExit(f"ERROR: {ui_exe} not found for --ed25519-key")
        r = subprocess.run([str(ui_exe), "--sign-manifest", a.ed25519_key, str(dist / "manifest.json")])
        if r.returncode != 0:
            raise SystemExit(f"ERROR: Ed25519 manifest signing failed (exit {r.returncode})")
    return verify_manifest(dist, False)


if __name__ == "__main__":
    sys.exit(main())
