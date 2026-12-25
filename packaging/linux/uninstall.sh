#!/bin/sh
# WindowBridge uninstaller (Linux). No root needed. Removes everything install.sh created.
# POSIX sh (works with dash and busybox); no bashisms.
#
# Usage: uninstall.sh [--yes] [--purge] [--help]
#   --yes    do not ask questions (your settings are kept)
#   --purge  also delete your identity, settings and journal, without asking
set -eu

usage() {
    cat <<'EOF'
WindowBridge uninstaller (Linux)

  uninstall.sh [--yes] [--purge]

  --yes     do not ask any question; your identity and settings are kept
  --purge   also delete your identity, settings and journal (no question)
  --help    show this text
EOF
}

main() {
    YES=0
    PURGE=0
    for a in "$@"; do
        case "$a" in
            --yes | -y) YES=1 ;;
            --purge) PURGE=1 ;;
            --help | -h) usage; return 0 ;;
            *) printf 'uninstall.sh: unknown option %s\n\n' "$a" >&2; usage >&2; return 2 ;;
        esac
    done
    if [ -z "${HOME:-}" ]; then
        echo "error: HOME is not set." >&2
        return 1
    fi

    DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
    APP="$DATA/WindowBridge"
    LEGACY_DOCS="$DATA/windowbridge"
    BIN="$HOME/.local/bin"
    CONFDIR="${XDG_CONFIG_HOME:-$HOME/.config}"
    CONF="$CONFDIR/WindowBridge"
    STATE="${XDG_STATE_HOME:-$HOME/.local/state}/windowbridge"
    HERE="$(cd "$(dirname "$0")" && pwd)"

    # Never delete a folder that is not clearly ours.
    case "$APP" in
        */WindowBridge) ;;
        *) echo "error: unexpected install location $APP; nothing was removed." >&2; return 1 ;;
    esac

    # Ask the control panel to stop the engine, restore parked windows and remove autostart.
    UI=""
    if [ -x "$APP/windowbridge-ui" ]; then UI="$APP/windowbridge-ui"
    elif [ -x "$BIN/windowbridge-ui" ] && [ ! -L "$BIN/windowbridge-ui" ]; then UI="$BIN/windowbridge-ui"
    elif [ -x "$HERE/windowbridge-ui" ]; then UI="$HERE/windowbridge-ui"
    fi
    if [ -n "$UI" ]; then
        echo "[1/4] Stopping WindowBridge and cleaning up..."
        "$UI" --do uninstall-cleanup >/dev/null 2>&1 || echo "note: the clean-up step reported a problem; continuing."
    else
        echo "[1/4] WindowBridge programs not found; skipping the clean-up step."
    fi

    echo "[2/4] Removing the commands, the menu entry and start-at-login"
    for f in windowbridge windowbridge-ui; do
        if [ -L "$BIN/$f" ]; then
            case "$(readlink "$BIN/$f" 2>/dev/null || true)" in
                "$APP"/*) rm -f "$BIN/$f" ;;
            esac
        elif [ -f "$BIN/$f" ] && [ -d "$LEGACY_DOCS" ]; then
            rm -f "$BIN/$f" # copy left by the older installer
        fi
    done
    rm -rf "$LEGACY_DOCS"
    rm -f "$DATA/applications/windowbridge.desktop"
    rm -f "$DATA/icons/hicolor/scalable/apps/windowbridge.svg"
    rm -f "$CONFDIR/autostart/windowbridge.desktop"
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$DATA/applications" >/dev/null 2>&1 || true
    fi

    echo "[3/4] Removing the program files"
    rm -rf "$APP"

    echo "[4/4] Your settings"
    if [ "$PURGE" = 0 ] && [ "$YES" = 0 ] && [ -t 0 ] && [ -t 1 ] && { [ -d "$CONF" ] || [ -d "$STATE" ]; }; then
        printf 'Also delete your WindowBridge identity and settings (%s)? [y/N] ' "$CONF"
        ans=""
        read -r ans || ans=""
        case "$ans" in
            [yY]*) PURGE=1 ;;
        esac
    fi
    if [ "$PURGE" = 1 ]; then
        rm -rf "$CONF" "$STATE"
        echo "Identity, settings and journal removed."
    else
        echo "Kept your identity and settings (run again with --purge to delete them):"
        echo "  $CONF"
        echo "  $STATE"
    fi
    echo "WindowBridge has been removed."
    return 0
}

main "$@"
exit $?
