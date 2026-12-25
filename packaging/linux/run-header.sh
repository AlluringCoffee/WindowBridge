#!/bin/sh
# WindowBridge @VERSION@ - single-file installer for Linux (@ARCH@).
# A POSIX shell header (works with dash and busybox) followed by a tar.gz payload.
# Run it by double-clicking it, or from a terminal:  sh WindowBridge-@VERSION@-@ARCH@.run
#
# The numbers below are filled in by tools/package_release.py when the file is assembled.
PAYLOAD_SHA256=@PAYLOAD_SHA256@
PAYLOAD_SIZE=@PAYLOAD_SIZE@
HEADER_BYTES=@HDRLEN@
VERSION=@VERSION@
TARGET_ARCH=@ARCH@

say() { printf '%s\n' "$*"; }

fail() {
    printf 'WindowBridge setup: %s\n' "$*" >&2
    if [ ! -t 1 ] && [ -z "${WB_NO_NOTIFY:-}" ] && command -v notify-send >/dev/null 2>&1; then
        notify-send "WindowBridge setup" "$*" >/dev/null 2>&1 || true
    fi
    exit 1
}

usage() {
    cat <<EOF
WindowBridge $VERSION installer (Linux $TARGET_ARCH)

  sh WindowBridge-$VERSION-$TARGET_ARCH.run [options]

  (no options)         install for your user (no root needed) and start WindowBridge;
                       asks one question only when run from a terminal
  --yes                do not ask any question
  --no-launch          do not start WindowBridge afterwards
  --uninstall          remove WindowBridge (asks before deleting your settings; --yes keeps them)
  --purge              with --uninstall: also delete your settings, without asking
  --extract-only DIR   only unpack the files into DIR/WindowBridge, install nothing
  --check              only verify that this file is intact
  --help               this text
EOF
}

sha_of_payload() {
    # prints the SHA-256 of the payload bytes
    if command -v sha256sum >/dev/null 2>&1; then
        tail -c +"$START" "$SELF" | sha256sum | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        tail -c +"$START" "$SELF" | shasum -a 256 | cut -d' ' -f1
    elif command -v openssl >/dev/null 2>&1; then
        tail -c +"$START" "$SELF" | openssl dgst -sha256 | sed 's/^.*= *//'
    else
        return 1
    fi
}

verify() {
    say "Checking that the installer file is intact..."
    total=$(wc -c <"$SELF" | tr -d ' ')
    have=$((total - HEADER_BYTES))
    if [ "$have" -ne "$PAYLOAD_SIZE" ]; then
        fail "this file is damaged or incomplete (expected $PAYLOAD_SIZE bytes of data, found $have). Download it again."
    fi
    if got=$(sha_of_payload); then
        if [ "$got" != "$PAYLOAD_SHA256" ]; then
            fail "this file is damaged (checksum does not match). Download it again."
        fi
    else
        say "note: no sha256sum/shasum/openssl found; only the file size was checked."
    fi
}

main() {
    SELF=$0
    case "$SELF" in
        */*) ;;
        *) SELF=$(command -v "$SELF" 2>/dev/null || printf '%s' "$SELF") ;;
    esac
    [ -f "$SELF" ] || fail "cannot find this installer file ($SELF)."
    START=$((HEADER_BYTES + 1))

    MODE=install
    EXTRACT_DIR=""
    FWD=""
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --help | -h) usage; return 0 ;;
            --check) MODE=check ;;
            --uninstall) MODE=uninstall ;;
            --extract-only)
                [ "$#" -ge 2 ] || fail "--extract-only needs a folder."
                MODE=extract
                EXTRACT_DIR=$2
                shift
                ;;
            --extract-only=*) MODE=extract; EXTRACT_DIR=${1#--extract-only=} ;;
            --yes | -y) FWD="$FWD --yes" ;;
            --no-launch) FWD="$FWD --no-launch" ;;
            --purge) FWD="$FWD --purge" ;;
            *) printf 'Unknown option %s\n\n' "$1" >&2; usage >&2; return 2 ;;
        esac
        shift
    done

    for t in tar gzip tail wc mktemp cut tr; do
        command -v "$t" >/dev/null 2>&1 || fail "the program '$t' is missing on this computer, so the installer cannot unpack itself."
    done

    verify
    if [ "$MODE" = check ]; then
        say "OK: the installer file is intact."
        return 0
    fi

    if [ "$MODE" = extract ]; then
        [ -n "$EXTRACT_DIR" ] || fail "--extract-only needs a folder."
        mkdir -p "$EXTRACT_DIR" || fail "cannot create $EXTRACT_DIR."
        tail -c +"$START" "$SELF" | tar -xzf - -C "$EXTRACT_DIR" || fail "could not unpack the files."
        say "Unpacked into $EXTRACT_DIR/WindowBridge"
        return 0
    fi

    if [ "$MODE" = install ]; then
        HOST_ARCH=$(uname -m 2>/dev/null || printf 'unknown')
        case "$TARGET_ARCH:$HOST_ARCH" in
            x86_64:x86_64 | x86_64:amd64 | aarch64:aarch64 | aarch64:arm64) ;;
            *) fail "this installer is built for $TARGET_ARCH, while this computer is $HOST_ARCH. Download the $HOST_ARCH installer instead." ;;
        esac
    fi

    TMP=$(mktemp -d "${TMPDIR:-/tmp}/windowbridge-setup.XXXXXX") || fail "cannot create a temporary folder."
    say "Unpacking..."
    tail -c +"$START" "$SELF" | tar -xzf - -C "$TMP" || fail "could not unpack the files."
    PKG="$TMP/WindowBridge"
    [ -f "$PKG/install.sh" ] && [ -f "$PKG/uninstall.sh" ] || fail "the unpacked files are incomplete."

    # shellcheck disable=SC2086
    if [ "$MODE" = uninstall ]; then
        sh "$PKG/uninstall.sh" $FWD
    else
        sh "$PKG/install.sh" $FWD
    fi
}

cleanup() { [ -n "${TMP:-}" ] && rm -rf "$TMP"; }
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

main "$@"
exit $?
__WINDOWBRIDGE_PAYLOAD_BELOW__
