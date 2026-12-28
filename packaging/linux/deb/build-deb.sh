#!/usr/bin/env bash
# Build a Debian/Ubuntu .deb package for WindowBridge (run on Linux with dpkg-deb).
#
# Usage:
#   packaging/linux/deb/build-deb.sh [--arch amd64|arm64] [--binaries-dir DIR]
#                                    [--ffmpeg-lib-dir DIR] [--out-dir DIR] [--skip-build]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
ARCH=""
BINARIES_DIR=""
FFMPEG_LIB_DIR="${WB_FFMPEG_LIB_DIR:-}"
OUT_DIR="$ROOT/dist"
SKIP_BUILD=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --arch) [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }; ARCH="$2"; shift 2 ;;
        --binaries-dir) [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }; BINARIES_DIR="$2"; shift 2 ;;
        --ffmpeg-lib-dir) [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }; FFMPEG_LIB_DIR="$2"; shift 2 ;;
        --out-dir) [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }; OUT_DIR="$2"; shift 2 ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        -h|--help)
            sed -n '2,8p' "$0"
            exit 0
            ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

if [ -z "$ARCH" ]; then
    case "$(uname -m)" in
        x86_64|amd64) ARCH="amd64" ;;
        aarch64|arm64) ARCH="arm64" ;;
        *) echo "unsupported host arch $(uname -m); pass --arch amd64|arm64" >&2; exit 1 ;;
    esac
fi

VERSION="$(python3 -c 'import pathlib, sys, tomllib; print(tomllib.loads(pathlib.Path(sys.argv[1]).read_text())["workspace"]["package"]["version"])' "$ROOT/Cargo.toml")"
if [ "$SKIP_BUILD" = 0 ] && [ -z "$BINARIES_DIR" ]; then
    export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$ROOT=windowbridge --remap-path-prefix=$HOME=~ -C link-arg=-Wl,-rpath,\$ORIGIN/lib"
    export CARGO_PROFILE_RELEASE_STRIP=symbols
    (cd "$ROOT" && cargo build --release --locked -p wb-app -p wb-ui)
fi

REL="${BINARIES_DIR:-${CARGO_TARGET_DIR:-$ROOT/target}/release}"
for b in windowbridge windowbridge-ui; do
    if [ ! -f "$REL/$b" ]; then
        echo "ERROR: $REL/$b not found (build first or pass --binaries-dir)" >&2
        exit 1
    fi
done

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/wb-deb.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT

PKG="$STAGE/pkg"
install -d "$PKG/DEBIAN" \
    "$PKG/usr/bin" \
    "$PKG/usr/lib/windowbridge" \
    "$PKG/usr/lib/systemd/user" \
    "$PKG/usr/share/applications" \
    "$PKG/usr/share/icons/hicolor/scalable/apps" \
    "$PKG/usr/share/doc/windowbridge"

# Binaries live in /usr/lib/windowbridge/ with symlinks in /usr/bin/ so `$ORIGIN/lib`
# and wb-codec's canonicalize(current_exe)/lib resolve `/usr/lib/windowbridge/lib`.
install -m 0755 "$REL/windowbridge" "$PKG/usr/lib/windowbridge/windowbridge"
install -m 0755 "$REL/windowbridge-ui" "$PKG/usr/lib/windowbridge/windowbridge-ui"
ln -sf ../lib/windowbridge/windowbridge "$PKG/usr/bin/windowbridge"
ln -sf ../lib/windowbridge/windowbridge-ui "$PKG/usr/bin/windowbridge-ui"

if [ -n "$FFMPEG_LIB_DIR" ]; then
    install -d "$PKG/usr/lib/windowbridge/lib"
    for so in libavcodec.so.63 libavutil.so.61; do
        if [ ! -e "$FFMPEG_LIB_DIR/$so" ]; then
            echo "ERROR: bundled FFmpeg library missing: $FFMPEG_LIB_DIR/$so" >&2
            exit 1
        fi
        cp -L "$FFMPEG_LIB_DIR/$so" "$PKG/usr/lib/windowbridge/lib/$so"
        chmod 0755 "$PKG/usr/lib/windowbridge/lib/$so"
    done
    if [ ! -f "$FFMPEG_LIB_DIR/COPYING.LGPLv2.1" ]; then
        echo "ERROR: $FFMPEG_LIB_DIR/COPYING.LGPLv2.1 is required when bundling FFmpeg" >&2
        exit 1
    fi
    install -m 0644 "$FFMPEG_LIB_DIR/COPYING.LGPLv2.1" "$PKG/usr/lib/windowbridge/lib/COPYING.LGPLv2.1"
    install -m 0644 "$FFMPEG_LIB_DIR/COPYING.LGPLv2.1" "$PKG/usr/share/doc/windowbridge/COPYING.LGPLv2.1"
fi

# Desktop entry, icon, systemd user unit
sed -e 's|^Exec=.*|Exec=/usr/bin/windowbridge-ui|' \
    -e 's|^Icon=.*|Icon=windowbridge|' \
    "$ROOT/packaging/linux/windowbridge.desktop" | tr -d '\r' > "$PKG/usr/share/applications/windowbridge.desktop"
chmod 0644 "$PKG/usr/share/applications/windowbridge.desktop"
install -m 0644 "$ROOT/packaging/linux/windowbridge.svg" "$PKG/usr/share/icons/hicolor/scalable/apps/windowbridge.svg"
install -m 0644 "$ROOT/packaging/linux/windowbridge.service" "$PKG/usr/lib/systemd/user/windowbridge.service"

# Licenses, notices, and docs
install -m 0644 "$ROOT/packaging/linux/deb/copyright" "$PKG/usr/share/doc/windowbridge/copyright"
install -m 0644 "$ROOT/LICENSE" "$PKG/usr/share/doc/windowbridge/LICENSE"
install -m 0644 "$ROOT/LICENSE-MIT" "$PKG/usr/share/doc/windowbridge/LICENSE-MIT"
install -m 0644 "$ROOT/LICENSE-APACHE" "$PKG/usr/share/doc/windowbridge/LICENSE-APACHE"
install -m 0644 "$ROOT/packaging/linux/FFMPEG-LGPL-NOTICE.txt" "$PKG/usr/share/doc/windowbridge/FFMPEG-LGPL-NOTICE.txt"
install -m 0644 "$ROOT/packaging/PRIVACY.txt" "$PKG/usr/share/doc/windowbridge/PRIVACY.txt"
install -m 0644 "$ROOT/packaging/CHANGELOG.txt" "$PKG/usr/share/doc/windowbridge/CHANGELOG.txt"
install -m 0644 "$ROOT/packaging/README.txt" "$PKG/usr/share/doc/windowbridge/README.txt"
python3 "$ROOT/tools/third_party_notices.py" --root "$ROOT" --out "$PKG/usr/share/doc/windowbridge/THIRD-PARTY-NOTICES.txt"
chmod 0644 "$PKG/usr/share/doc/windowbridge/THIRD-PARTY-NOTICES.txt"

INSTALLED_SIZE="$(du -sk "$PKG/usr" | awk '{print $1}')"
sed -e "s/@VERSION@/$VERSION/g" \
    -e "s/@ARCH@/$ARCH/g" \
    -e "s/@INSTALLED_SIZE@/$INSTALLED_SIZE/g" \
    "$ROOT/packaging/linux/deb/control.in" > "$PKG/DEBIAN/control"
install -m 0755 "$ROOT/packaging/linux/deb/postinst" "$PKG/DEBIAN/postinst"
install -m 0755 "$ROOT/packaging/linux/deb/postrm" "$PKG/DEBIAN/postrm"

mkdir -p "$OUT_DIR"
OUT_DEB="$OUT_DIR/windowbridge_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "$PKG" "$OUT_DEB"
echo "Built $OUT_DEB"
dpkg-deb --info "$OUT_DEB"
