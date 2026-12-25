#!/usr/bin/env python3
"""Build the WindowBridge release archives (Python 3.11+, stdlib only, run from Windows).

    python tools/package_release.py [--skip-windows-build] [--skip-linux-build] [--allow-missing-ui]
                                    [--installers-only] [--dist DIR] [--binaries-dir DIR] [--remote-base REL]

Steps
  1. version from the workspace Cargo.toml
  2. Windows: `cargo build --release -p wb-app -p wb-ui`          (skip: --skip-windows-build)
  3. Linux:   stream the source tree (git ls-files -co --exclude-standard, minus docs/evidence and target)
              to linux-ai:~/scratch/wb-release/src as a binary tar over ssh, `cargo build --release -p wb-app
              -p wb-ui` there, build the .tar.gz ON LINUX (so executable bits survive) and scp it back
                                                                   (skip: --skip-linux-build)
  4. dist/WindowBridge-<ver>-windows-x64.zip, -linux-x86_64.tar.gz and -all.zip (+ README.txt, SHA256SUMS.txt)
  5. dist/WindowBridge-Setup-<ver>-x64.exe   the Windows installer: `cargo build --release -p wb-setup` with the
     payload (both exes + documents) embedded via WB_SETUP_PAYLOAD (built even with --skip-windows-build,
     because the payload must match the binaries); verified by running `<exe> --list-payload` (no side effects)
  6. dist/WindowBridge-<ver>-x86_64.run      the Linux single-file installer: packaging/linux/run-header.sh + the
     staged package as tar.gz, assembled ON linux-ai; verified there with `--check` and `--extract-only`

Test options (they never touch the shared build outputs):
  --installers-only    only build the two installers (not the zip / tar.gz / all.zip)
  --dist DIR           write outputs to DIR instead of dist/
  --binaries-dir DIR   read windowbridge.exe / windowbridge-ui.exe from DIR instead of <target>/release
  --remote-base REL    linux-ai work folder (relative to $HOME) instead of scratch/wb-release; its target/release
                       must hold the Linux binaries when --skip-linux-build is used

Safety: this script never starts, stops or talks to a WindowBridge engine, never touches
~/scratch/wb-m7 on linux-ai (it only uses ~/scratch/wb-release) and uses no sudo.

--allow-missing-ui is a TEST flag: wb-ui is not built, and a placeholder file stands in for a missing
windowbridge-ui binary / INSTRUCTIONS.md. Archives made that way are named ...-TESTONLY... so they cannot be
mistaken for a release. Without the flag a missing binary or document is an error.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import os
import re
import shlex
import shutil
import struct
import subprocess
import sys
import tarfile
import time
import zipfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PKG = ROOT / "packaging"
DIST = ROOT / "dist"
SSH_HOST = "linux-ai"
REMOTE_BASE = "scratch/wb-release"  # relative to the remote $HOME; never touches scratch/wb-m7
PLACEHOLDER = b"PLACEHOLDER: the real wb-ui binary / document was not available. TEST ARCHIVE ONLY, do not distribute.\n"

DOCS = ["README.txt", "INSTRUCTIONS.md", "LICENSE.txt", "THIRD-PARTY-NOTICES.txt", "PRIVACY.txt", "CHANGELOG.txt"]
LINUX_FILES = ["install.sh", "uninstall.sh", "windowbridge.desktop", "windowbridge.svg"]
BINARIES_DIR: "Path | None" = None  # --binaries-dir
SETUP_PAYLOAD_MAGIC = b"WBSP"


def die(msg: str) -> "None":
    print(f"\nERROR: {msg}", file=sys.stderr)
    sys.exit(1)


def step(msg: str) -> None:
    print(f"\n=== {msg}", flush=True)


def env_with_cargo() -> dict:
    env = dict(os.environ)
    cargo_bin = str(Path(os.environ.get("USERPROFILE", str(Path.home()))) / ".cargo" / "bin")
    env["PATH"] = cargo_bin + os.pathsep + env.get("PATH", "")
    return env


def read_version() -> str:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    try:
        import tomllib
        return tomllib.loads(text)["workspace"]["package"]["version"]
    except Exception:
        m = re.search(r"\[workspace\.package\][^\[]*?\bversion\s*=\s*\"([^\"]+)\"", text, re.S)
        if not m:
            die("cannot read [workspace.package] version from Cargo.toml")
        return m.group(1)


def sha256(p: Path) -> str:
    h = hashlib.sha256()
    with p.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def human(n: int) -> str:
    return f"{n / 1048576:.2f} MiB" if n >= 1048576 else f"{n / 1024:.1f} KiB"


# ---------------------------------------------------------------------------------------- ssh helpers
SSH_OPTS = ["-o", "BatchMode=yes"]


def ssh_script(script: str, what: str) -> None:
    """Run a shell script on linux-ai via `ssh bash -s`, sent as bytes (LF endings, never text mode)."""
    data = script.replace("\r\n", "\n").encode("utf-8")
    r = subprocess.run(["ssh", *SSH_OPTS, SSH_HOST, "bash", "-s"], input=data)  # bytes in => binary stdin
    if r.returncode != 0:
        die(f"remote step failed ({what}), exit code {r.returncode}")


def ssh_capture(script: str, what: str) -> str:
    """Like ssh_script but returns stdout (text)."""
    data = script.replace("\r\n", "\n").encode("utf-8")
    r = subprocess.run(["ssh", *SSH_OPTS, SSH_HOST, "bash", "-s"], input=data, stdout=subprocess.PIPE)
    if r.returncode != 0:
        sys.stdout.write(r.stdout.decode("utf-8", "replace"))
        die(f"remote step failed ({what}), exit code {r.returncode}")
    return r.stdout.decode("utf-8", "replace")


def ssh_tar_upload(add_members, remote_cmd: str, what: str) -> None:
    """Stream a tar built by `add_members(tarfile)` into `ssh linux-ai <remote_cmd>` (binary pipe)."""
    # linux-ai's login shell may not be POSIX: always hand the command to bash explicitly.
    p = subprocess.Popen(["ssh", *SSH_OPTS, SSH_HOST, "bash -c " + shlex.quote(remote_cmd)], stdin=subprocess.PIPE)
    assert p.stdin is not None
    try:
        with tarfile.open(fileobj=p.stdin, mode="w|") as tf:
            add_members(tf)
    except BrokenPipeError:
        pass
    finally:
        try:
            p.stdin.close()
        except OSError:
            pass
    if p.wait() != 0:
        die(f"remote tar extraction failed ({what})")


def tar_info(name: str, size: int, mode: int) -> tarfile.TarInfo:
    ti = tarfile.TarInfo(name)
    ti.size, ti.mode, ti.mtime = size, mode, int(time.time())
    ti.uid = ti.gid = 0
    ti.uname = ti.gname = ""
    return ti


# ---------------------------------------------------------------------------------------------- steps
def release_env() -> dict:
    """Binary-only distribution: no symbols, and no local paths (user name, checkout location) baked
    into panic messages. Changing RUSTFLAGS rebuilds everything, so use a dedicated target dir."""
    env = env_with_cargo()
    home = os.environ.get("USERPROFILE", "")
    remaps = [f"--remap-path-prefix={ROOT}=windowbridge"]
    if home:
        remaps.append(f"--remap-path-prefix={home}=~")
    env["RUSTFLAGS"] = " ".join(remaps)
    env["CARGO_PROFILE_RELEASE_STRIP"] = "symbols"
    return env


def windows_build(allow_missing_ui: bool) -> None:
    step("Windows: cargo build --release")
    pkgs = ["-p", "wb-app"] if allow_missing_ui else ["-p", "wb-app", "-p", "wb-ui"]
    r = subprocess.run(["cargo", "build", "--release", *pkgs], cwd=ROOT, env=release_env())
    if r.returncode != 0:
        die("Windows cargo build failed")


def target_dir() -> Path:
    t = os.environ.get("CARGO_TARGET_DIR")
    return Path(t) if t else ROOT / "target"


def source_files() -> list[str]:
    out = subprocess.run(["git", "ls-files", "-co", "--exclude-standard", "-z"], cwd=ROOT, capture_output=True, check=True).stdout
    files = []
    for raw in out.split(b"\0"):
        if not raw:
            continue
        rel = raw.decode("utf-8")
        parts = rel.split("/")
        if rel.startswith("docs/evidence/") or "target" in parts[:-1] or rel.startswith("dist/"):
            continue
        if (ROOT / rel).is_file():  # tracked-but-deleted files are listed by git
            files.append(rel)
    return sorted(set(files))


def linux_sync_and_build(allow_missing_ui: bool, linux_arch: str = "x86_64") -> None:
    step("Linux: sync source tree to linux-ai")
    files = source_files()
    print(f"{len(files)} files")

    def add(tf: tarfile.TarFile) -> None:
        for rel in files:
            p = ROOT / rel
            data = p.read_bytes()  # binary: no CRLF translation
            mode = 0o755 if rel.endswith((".sh", ".py")) else 0o644
            tf.addfile(tar_info(rel, len(data), mode), io.BytesIO(data))

    remote_src = f'"$HOME/{REMOTE_BASE}/src"'
    ssh_tar_upload(add, f'set -e; rm -rf {remote_src}; mkdir -p {remote_src}; tar -xf - -C {remote_src}', "source sync")

    step(f"Linux ({linux_arch}): cargo build --release")
    pkgs = "-p wb-app" if allow_missing_ui else "-p wb-app -p wb-ui"
    target_triple = "aarch64-unknown-linux-gnu" if linux_arch == "aarch64" else "x86_64-unknown-linux-gnu"
    ssh_script(
        f"""set -eu
export PATH="$HOME/.cargo/bin:$PATH"
cd "$HOME/{REMOTE_BASE}/src"
export CARGO_TARGET_DIR="$HOME/{REMOTE_BASE}/target"
export RUSTFLAGS="--remap-path-prefix=$HOME=~ -C link-arg=-Wl,-rpath,\\$ORIGIN/lib"
export CARGO_PROFILE_RELEASE_STRIP=symbols
HOST_M=$(uname -m)
if [ "{linux_arch}" = "aarch64" ] && [ "$HOST_M" != "aarch64" ]; then
    rustup target add {target_triple}
    if command -v aarch64-linux-gnu-gcc >/dev/null 2>&1; then
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
    elif command -v zig >/dev/null 2>&1; then
        WRAP="$HOME/{REMOTE_BASE}/zig-cc-aarch64.sh"
        printf '#!/bin/sh\\nexec zig cc -target aarch64-linux-gnu.2.35 "$@"\\n' > "$WRAP"
        chmod 755 "$WRAP"
        export CC_aarch64_unknown_linux_gnu="$WRAP"
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$WRAP"
    elif command -v clang >/dev/null 2>&1; then
        export CC_aarch64_unknown_linux_gnu=clang
        export AR_aarch64_unknown_linux_gnu=llvm-ar
        export CFLAGS_aarch64_unknown_linux_gnu="--target=aarch64-unknown-linux-gnu -ffreestanding"
        if command -v ld.lld >/dev/null 2>&1; then
            WRAP="$HOME/{REMOTE_BASE}/clang-aarch64.sh"
            printf '#!/bin/sh\\nexec clang --target=aarch64-unknown-linux-gnu -fuse-ld=lld "$@"\\n' > "$WRAP"
            chmod 755 "$WRAP"
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$WRAP"
        fi
    fi
    cargo build --release --target {target_triple} {pkgs}
    ls -l "$CARGO_TARGET_DIR/{target_triple}/release/windowbridge"
else
    cargo build --release {pkgs}
    ls -l "$CARGO_TARGET_DIR/release/windowbridge"
fi
""",
        f"cargo build ({linux_arch})",
    )


def read_pkg(name: str, sub: str = "") -> bytes:
    p = PKG / sub / name if sub else PKG / name
    if not p.is_file():
        die(f"missing packaging file {p}")
    return p.read_bytes()


def common_docs(stage: Path, allow_missing_ui: bool) -> dict[str, bytes]:
    """name -> bytes of every shared document."""
    docs: dict[str, bytes] = {}
    for n in ("README.txt", "LICENSE.txt", "PRIVACY.txt", "CHANGELOG.txt"):
        docs[n] = read_pkg(n)
    instr = ROOT / "crates" / "wb-ui" / "assets" / "instructions.md"
    if instr.is_file():
        docs["INSTRUCTIONS.md"] = instr.read_bytes()
    elif allow_missing_ui:
        print("WARNING: crates/wb-ui/assets/instructions.md missing; placeholder used (TEST ONLY)")
        docs["INSTRUCTIONS.md"] = PLACEHOLDER
    else:
        die(f"{instr} is missing (the UI agent has not written it yet). Re-run when it exists.")
    stage.mkdir(parents=True, exist_ok=True)
    notices = stage / "THIRD-PARTY-NOTICES.txt"
    r = subprocess.run([sys.executable, str(ROOT / "tools" / "third_party_notices.py"), "--out", str(notices)], cwd=ROOT)
    if r.returncode != 0 or not notices.is_file():
        die("third_party_notices.py failed")
    docs["THIRD-PARTY-NOTICES.txt"] = notices.read_bytes()
    for n in DOCS:
        if n not in docs:
            die(f"internal: document {n} not assembled")
    return docs


def binary(path: Path, label: str, allow_missing_ui: bool, ui: bool) -> bytes:
    if path.is_file():
        return path.read_bytes()
    if ui and allow_missing_ui:
        print(f"WARNING: {label} missing at {path}; placeholder used (TEST ONLY)")
        return PLACEHOLDER
    die(f"{label} not found at {path}. Build it first (or drop --skip-*-build).")


def windows_program_files(docs: dict[str, bytes], allow_missing_ui: bool) -> dict[str, bytes]:
    """Both exes + the documents: what the zip and the installer payload share."""
    rel = BINARIES_DIR or (target_dir() / "release")
    return {
        "windowbridge-ui.exe": binary(rel / "windowbridge-ui.exe", "windowbridge-ui.exe", allow_missing_ui, True),
        "windowbridge.exe": binary(rel / "windowbridge.exe", "windowbridge.exe", allow_missing_ui, False),
        **docs,
    }


def build_windows_zip(out: Path, files: dict[str, bytes]) -> None:
    step(f"Assemble {out.name}")
    files = {**files, "Uninstall.cmd": read_pkg("Uninstall.cmd")}
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        for name, data in files.items():
            zi = zipfile.ZipInfo(f"WindowBridge/{name}", time.localtime()[:6])
            zi.compress_type = zipfile.ZIP_DEFLATED
            zi.external_attr = 0o644 << 16
            z.writestr(zi, data)


def build_linux_stage(docs: dict[str, bytes], allow_missing_ui: bool, linux_arch: str = "x86_64") -> None:
    """Upload the documents + scripts and add the binaries into linux-ai:<remote>/stage/WindowBridge."""
    step(f"Linux ({linux_arch}): stage the package (on linux-ai)")
    for n in LINUX_FILES:
        data = read_pkg(n, "linux")
        if n.endswith((".sh", ".desktop")) and b"\r" in data:
            die(f"packaging/linux/{n} contains CR characters (must be LF)")

    def add(tf: tarfile.TarFile) -> None:
        for name, data in docs.items():
            tf.addfile(tar_info(f"WindowBridge/{name}", len(data), 0o644), io.BytesIO(data))
        for n in LINUX_FILES:
            data = read_pkg(n, "linux")
            tf.addfile(tar_info(f"WindowBridge/{n}", len(data), 0o755 if n.endswith(".sh") else 0o644), io.BytesIO(data))

    stage = f'"$HOME/{REMOTE_BASE}/stage"'
    ssh_tar_upload(add, f'set -e; rm -rf {stage}; mkdir -p {stage}; tar -xf - -C {stage}', "stage upload")

    ui_step = (
        'if [ -f "$REL/windowbridge-ui" ]; then cp "$REL/windowbridge-ui" "$S/WindowBridge/windowbridge-ui";\n'
        + (
            '  else printf "%s\\n" "PLACEHOLDER: wb-ui not built. TEST ARCHIVE ONLY." > "$S/WindowBridge/windowbridge-ui"; echo "WARNING: windowbridge-ui missing, placeholder used"; fi\n'
            if allow_missing_ui
            else '  else echo "ERROR: windowbridge-ui not found at $REL" >&2; exit 3; fi\n'
        )
    )
    ff_dir = (
        "$HOME/scratch/wb-ffmpeg-lgpl-aarch64/install/lib"
        if linux_arch == "aarch64"
        else "$HOME/scratch/wb-ffmpeg-lgpl/install/lib"
    )
    rel_expr = (
        'if [ "$(uname -m)" != "aarch64" ]; then REL="$B/target/aarch64-unknown-linux-gnu/release"; else REL="$B/target/release"; fi'
        if linux_arch == "aarch64"
        else 'REL="$B/target/release"'
    )
    ssh_script(
        f"""set -eu
B="$HOME/{REMOTE_BASE}"
S="$B/stage"
{rel_expr}
OUT="$B/out"
[ -f "$REL/windowbridge" ] || {{ echo "ERROR: $REL/windowbridge not found (build it first)" >&2; exit 3; }}
cp "$REL/windowbridge" "$S/WindowBridge/windowbridge"
{ui_step}if [ -d "{ff_dir}" ]; then
    mkdir -p "$S/WindowBridge/lib"
    cp -L "{ff_dir}/libavcodec.so.63" "$S/WindowBridge/lib/libavcodec.so.63"
    cp -L "{ff_dir}/libavutil.so.61" "$S/WindowBridge/lib/libavutil.so.61"
    if [ -f "{ff_dir}/COPYING.LGPLv2.1" ]; then
        cp "{ff_dir}/COPYING.LGPLv2.1" "$S/WindowBridge/lib/COPYING.LGPLv2.1"
    fi
    chmod 755 "$S/WindowBridge/lib"/libav*.so.*
fi
chmod 755 "$S/WindowBridge/windowbridge" "$S/WindowBridge/windowbridge-ui" "$S/WindowBridge/install.sh" "$S/WindowBridge/uninstall.sh"
ls -l "$S/WindowBridge"
""",
        f"linux stage ({linux_arch})",
    )


def build_linux_tarball(out: Path) -> None:
    """Create the .tar.gz from the staged package on linux-ai and scp it back."""
    step(f"Assemble {out.name} (on linux-ai)")
    ssh_script(
        f"""set -eu
B="$HOME/{REMOTE_BASE}"
S="$B/stage"
OUT="$B/out"
rm -rf "$OUT"; mkdir -p "$OUT"
tar --owner=0 --group=0 --numeric-owner -C "$S" -czf "$OUT/{out.name}" WindowBridge
ls -l "$OUT/{out.name}"
""",
        "linux tarball",
    )
    DIST.mkdir(exist_ok=True)
    r = subprocess.run(["scp", *SSH_OPTS, f"{SSH_HOST}:{REMOTE_BASE}/out/{out.name}", "."], cwd=DIST)  # cwd-relative: "E:" would look like a host
    if r.returncode != 0 or not out.is_file():
        die("scp of the Linux tarball failed")


def verify_archives(win_zip: Path, lin_tar: Path) -> None:
    step("Verify archives")
    need_win = {"windowbridge-ui.exe", "windowbridge.exe", "Uninstall.cmd", *DOCS}
    with zipfile.ZipFile(win_zip) as z:
        have = {n.split("/", 1)[1] for n in z.namelist() if "/" in n}
        if z.testzip() is not None:
            die("windows zip failed integrity test")
    if need_win - have:
        die(f"windows zip is missing {sorted(need_win - have)}")
    need_lin = {"windowbridge-ui", "windowbridge", *LINUX_FILES, *DOCS}
    with tarfile.open(lin_tar, "r:gz") as tf:
        members = {m.name.split("/", 1)[1]: m for m in tf.getmembers() if m.isfile() and "/" in m.name}
    if need_lin - set(members):
        die(f"linux tarball is missing {sorted(need_lin - set(members))}")
    for n in ("windowbridge-ui", "windowbridge", "install.sh", "uninstall.sh"):
        if not members[n].mode & 0o111:
            die(f"{n} lost its executable bit in the Linux tarball")
    print("windows zip and linux tar.gz contain every expected file; executable bits intact")


# ------------------------------------------------------------------------------- installers
def make_setup_payload(files: dict[str, bytes]) -> bytes:
    """Payload blob embedded in the Windows installer (layout: crates/wb-setup/src/payload.rs).
    "WBSP" | u32 1 | sha256(raw) | zlib(raw);  raw = u32 count | n x (u16 len | name | u64 size | data)"""
    raw = struct.pack("<I", len(files))
    for name, data in files.items():
        nb = name.encode("utf-8")
        raw += struct.pack("<H", len(nb)) + nb + struct.pack("<Q", len(data)) + data
    return SETUP_PAYLOAD_MAGIC + struct.pack("<I", 1) + hashlib.sha256(raw).digest() + zlib.compress(raw, 9)


def build_setup_exe(out: Path, files: dict[str, bytes]) -> None:
    step(f"Build {out.name} (wb-setup with the payload embedded)")
    DIST.mkdir(exist_ok=True)
    payload = DIST / "setup.payload"
    payload.write_bytes(make_setup_payload(files))
    print(f"payload: {len(files)} files, {human(payload.stat().st_size)} compressed")
    env = release_env()
    env["WB_SETUP_PAYLOAD"] = str(payload.resolve())
    r = subprocess.run(["cargo", "build", "--release", "-p", "wb-setup"], cwd=ROOT, env=env)
    payload.unlink(missing_ok=True)
    if r.returncode != 0:
        die("cargo build -p wb-setup failed")
    built = target_dir() / "release" / "windowbridge-setup.exe"
    if not built.is_file():
        die(f"{built} not found after the build")
    shutil.copyfile(built, out)


def verify_setup_exe(exe: Path, expected: dict[str, bytes]) -> None:
    step("Verify the Windows installer")
    if not exe.is_file():
        die(f"{exe} was not created")
    # --list-payload only decodes the embedded payload and prints it: no install, no side effects.
    r = subprocess.run([str(exe), "--list-payload"], capture_output=True, timeout=120)
    if r.returncode != 0:
        die(f"{exe.name} --list-payload failed ({r.returncode}): {r.stderr.decode(errors='replace')}")
    listed = {}
    for line in r.stdout.decode("utf-8").splitlines():
        if line.strip():
            n, size = line.rsplit("\t", 1)
            listed[n] = int(size)
    want = {n: len(d) for n, d in expected.items()}
    if listed != want:
        die(f"installer manifest differs from the expected files: {sorted(set(listed) ^ set(want))} / sizes {[n for n in want if listed.get(n) != want[n]]}")
    if b"asInvoker" not in exe.read_bytes():
        die("the installer has no asInvoker manifest")
    print(f"embedded manifest OK: {len(listed)} files ({', '.join(sorted(listed))})")


def build_linux_run(out: Path, ver_label: str, linux_arch: str = "x86_64") -> None:
    """Assemble the self-extracting .run ON linux-ai from the staged package, check it, scp it back."""
    step(f"Assemble {out.name} (on linux-ai)")
    header = read_pkg("run-header.sh", "linux")
    if b"\r" in header:
        die("packaging/linux/run-header.sh contains CR characters (must be LF)")
    for token in (b"@PAYLOAD_SHA256@", b"@PAYLOAD_SIZE@", b"@HDRLEN@", b"@VERSION@", b"@ARCH@"):
        if token not in header:
            die(f"run-header.sh lacks the placeholder {token.decode()}")

    def add(tf: tarfile.TarFile) -> None:
        tf.addfile(tar_info("run-header.sh", len(header), 0o644), io.BytesIO(header))

    hdr_dir = f'"$HOME/{REMOTE_BASE}/runhdr"'
    ssh_tar_upload(add, f'set -e; rm -rf {hdr_dir}; mkdir -p {hdr_dir}; tar -xf - -C {hdr_dir}', "run header upload")
    listing = ssh_capture(
        f"""set -eu
B="$HOME/{REMOTE_BASE}"
S="$B/stage"
W="$B/runbuild"
OUT="$B/out"
NAME="{out.name}"
[ -f "$S/WindowBridge/windowbridge" ] || {{ echo "ERROR: package not staged in $S" >&2; exit 3; }}
rm -rf "$W"; mkdir -p "$W" "$OUT"
rm -f "$OUT/$NAME"
tar --owner=0 --group=0 --numeric-owner -C "$S" -czf "$W/payload.tgz" WindowBridge
SUM=$(sha256sum "$W/payload.tgz" | cut -d' ' -f1)
SIZE=$(wc -c < "$W/payload.tgz" | tr -d ' ')
sed -e "s/@PAYLOAD_SHA256@/$SUM/g" -e "s/@PAYLOAD_SIZE@/$SIZE/g" -e "s/@VERSION@/{ver_label}/g" -e "s/@ARCH@/{linux_arch}/g" "$B/runhdr/run-header.sh" > "$W/h1"
# the header length must be known before it is final: the placeholder has a fixed width of 8 characters
sed -e "s/@HDRLEN@/        /" "$W/h1" > "$W/h2"
LEN=$(wc -c < "$W/h2" | tr -d ' ')
PADDED=$(printf '%-8s' "$LEN")
sed -e "s/@HDRLEN@/$PADDED/" "$W/h1" > "$W/h3"
[ "$(wc -c < "$W/h3" | tr -d ' ')" = "$LEN" ]
cat "$W/h3" "$W/payload.tgz" > "$OUT/$NAME"
chmod 755 "$OUT/$NAME"
rm -rf "$W"
ls -l "$OUT/$NAME"
echo "== check"
sh "$OUT/$NAME" --check
echo "== extract"
X="$B/runverify"
rm -rf "$X"; mkdir -p "$X"
sh "$OUT/$NAME" --extract-only "$X"
(cd "$X/WindowBridge" && for f in *; do stat -c 'FILE %a %n' "$f"; done)
rm -rf "$X"
""",
        "linux .run assembly",
    )
    print(listing, end="")
    files = {}
    for line in listing.splitlines():
        if line.startswith("FILE "):
            _, mode, name = line.split(" ", 2)
            files[name] = int(mode, 8)
    need = {"windowbridge-ui", "windowbridge", *LINUX_FILES, *DOCS}
    actual_top = set(files) - {"lib"}
    if actual_top != need:
        die(f".run payload files differ from the expected list: {sorted(actual_top ^ need)}")
    for n in ("windowbridge-ui", "windowbridge", "install.sh", "uninstall.sh"):
        if not files[n] & 0o111:
            die(f"{n} is not executable inside the .run payload")
    if "OK: the installer file is intact." not in listing:
        die(".run --check did not report OK")
    DIST.mkdir(exist_ok=True)
    out.unlink(missing_ok=True)
    r = subprocess.run(["scp", *SSH_OPTS, f"{SSH_HOST}:{REMOTE_BASE}/out/{out.name}", "."], cwd=DIST)
    if r.returncode != 0 or not out.is_file():
        die("scp of the .run file failed")
    # Re-check the copy on this side: header numbers must describe the bytes we hold.
    data = out.read_bytes()
    m = {k: re.search(rb"^" + k + rb"=(\S+)", data[:4096], re.M) for k in (b"PAYLOAD_SHA256", b"PAYLOAD_SIZE", b"HEADER_BYTES")}
    if not all(m.values()):
        die("cannot read the header values from the copied .run")
    hdr, size = int(m[b"HEADER_BYTES"].group(1)), int(m[b"PAYLOAD_SIZE"].group(1))
    marker = b"__WINDOWBRIDGE_PAYLOAD_BELOW__\n"
    if data[hdr - len(marker):hdr] != marker or len(data) - hdr != size:
        die("the copied .run does not match its header (size/offset)")
    if hashlib.sha256(data[hdr:]).hexdigest().encode() != m[b"PAYLOAD_SHA256"].group(1):
        die("the copied .run does not match its checksum")
    print("copied .run matches its header (offset, size, SHA-256)")


ALL_README = """WindowBridge {ver} - download bundle
=====================================

This bundle contains the same program for two operating systems. You need BOTH, one for each PC:

  {win}   for the Windows PC (the PC whose windows you send)
  {lin}   for the Linux PC (KDE Plasma 6, Wayland; where the windows appear)

Unzip the Windows archive on the Windows PC. Unpack the Linux archive with
    tar xzf {lin}
and run install.sh inside the WindowBridge folder (optional but recommended).

Each archive contains a README.txt with the quick start. SHA256SUMS.txt lists the checksums of the two archives.
"""


def main() -> int:
    global DIST, REMOTE_BASE, BINARIES_DIR
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--skip-windows-build", action="store_true")
    ap.add_argument("--skip-linux-build", action="store_true")
    ap.add_argument("--allow-missing-ui", action="store_true", help="TEST ONLY: do not build wb-ui, use placeholders; archives are named TESTONLY")
    ap.add_argument("--installers-only", action="store_true", help="only build WindowBridge-Setup-*.exe and WindowBridge-*.run")
    ap.add_argument("--dist", help="output folder (default: dist/)")
    ap.add_argument("--binaries-dir", help="folder holding windowbridge.exe and windowbridge-ui.exe (default: <target>/release)")
    ap.add_argument("--remote-base", help="linux-ai work folder relative to $HOME (default: scratch/wb-release)")
    ap.add_argument("--linux-arch", choices=["x86_64", "aarch64"], default="x86_64", help="Linux target architecture (x86_64 or aarch64 / Raspberry Pi)")
    a = ap.parse_args()
    if a.dist:
        DIST = Path(a.dist).resolve()
    if a.remote_base:
        if ".." in a.remote_base or a.remote_base.startswith("/") or "wb-m7" in a.remote_base:
            die("--remote-base must be a plain relative folder")
        REMOTE_BASE = a.remote_base.strip("/")
    if a.binaries_dir:
        BINARIES_DIR = Path(a.binaries_dir).resolve()

    ver = read_version()
    label = f"{ver}-TESTONLY" if a.allow_missing_ui else ver
    print(f"WindowBridge version {ver}" + ("  [TEST-ONLY ARCHIVES]" if a.allow_missing_ui else ""))

    if not a.skip_windows_build:
        windows_build(a.allow_missing_ui)
    if not a.skip_linux_build:
        linux_sync_and_build(a.allow_missing_ui, a.linux_arch)

    DIST.mkdir(exist_ok=True)
    win_zip = DIST / f"WindowBridge-{label}-windows-x64.zip"
    lin_tar = DIST / f"WindowBridge-{label}-linux-{a.linux_arch}.tar.gz"
    all_zip = DIST / f"WindowBridge-{label}-all.zip"
    setup_exe = DIST / f"WindowBridge-Setup-{label}-x64.exe"
    run_file = DIST / f"WindowBridge-{label}-{a.linux_arch}.run"
    outputs = [setup_exe, run_file] if a.installers_only else [win_zip, lin_tar, all_zip, setup_exe, run_file]
    for p in outputs:
        p.unlink(missing_ok=True)

    stage = DIST / "stage"
    if stage.exists():
        shutil.rmtree(stage)
    docs = common_docs(stage, a.allow_missing_ui)
    win_files = windows_program_files(docs, a.allow_missing_ui)

    build_linux_stage(docs, a.allow_missing_ui, a.linux_arch)
    if not a.installers_only:
        build_windows_zip(win_zip, win_files)
        build_linux_tarball(lin_tar)
        verify_archives(win_zip, lin_tar)

    build_setup_exe(setup_exe, win_files)
    verify_setup_exe(setup_exe, win_files)
    build_linux_run(run_file, label, a.linux_arch)

    if not a.installers_only:
        step(f"Assemble {all_zip.name}")
        sums = "".join(f"{sha256(p)}  {p.name}\n" for p in (win_zip, lin_tar))
        with zipfile.ZipFile(all_zip, "w", zipfile.ZIP_STORED) as z:  # inner archives are already compressed
            z.write(win_zip, win_zip.name)
            z.write(lin_tar, lin_tar.name)
            z.writestr("README.txt", ALL_README.format(ver=label, win=win_zip.name, lin=lin_tar.name))
            z.writestr("SHA256SUMS.txt", sums)
    shutil.rmtree(stage, ignore_errors=True)

    step("Summary")
    for p in outputs:
        print(f"{p.stat().st_size:>12,d} B ({human(p.stat().st_size):>10})  {sha256(p)}  {p.name}")
    if a.allow_missing_ui:
        print("\nTEST-ONLY archives (placeholder UI). Do not distribute.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
