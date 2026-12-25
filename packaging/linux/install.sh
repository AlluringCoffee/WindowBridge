#!/bin/sh
# WindowBridge installer (Linux). Installs for the current user only: no root, no package manager.
# This is the ONE installer implementation: the single-file .run installer unpacks the same files and
# runs this script, and the plain .tar.gz archive contains it too.
#
# Usage: install.sh [--yes] [--no-launch] [--help]
#   --yes        do not ask any question
#   --no-launch  do not start the control panel afterwards
#
# POSIX sh (works with dash and busybox); no bashisms.
set -eu

usage() {
    cat <<'EOF'
WindowBridge installer (Linux, for your user only; no administrator rights needed)

  install.sh [--yes] [--no-launch]

  --yes         do not ask any question
  --no-launch   do not start WindowBridge when the installation is finished
  --help        show this text

Installs into ${XDG_DATA_HOME:-~/.local/share}/WindowBridge, adds launchers in ~/.local/bin and an
entry in your application menu. Remove it again with the uninstall.sh that is installed with it.
EOF
}

YES=0
LAUNCH=1
for a in "$@"; do
    case "$a" in
        --yes | -y) YES=1 ;;
        --no-launch) LAUNCH=0 ;;
        --help | -h) usage; exit 0 ;;
        *) printf 'install.sh: unknown option %s\n\n' "$a" >&2; usage >&2; exit 2 ;;
    esac
done

if [ -z "${HOME:-}" ] || [ ! -d "$HOME" ]; then
    echo "error: your home folder (HOME) is not set, so WindowBridge cannot be installed for you." >&2
    exit 1
fi

HERE="$(cd "$(dirname "$0")" && pwd)"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
APP="$DATA/WindowBridge"
BIN="$HOME/.local/bin"
APPS="$DATA/applications"
ICONS="$DATA/icons/hicolor/scalable/apps"
DESKTOP="$APPS/windowbridge.desktop"
ICON="$ICONS/windowbridge.svg"

for f in windowbridge windowbridge-ui windowbridge.desktop windowbridge.svg uninstall.sh; do
    if [ ! -f "$HERE/$f" ]; then
        echo "error: $f not found next to install.sh; the package is incomplete." >&2
        exit 1
    fi
done

notify() {
    # Started from a file manager there is no terminal: say it with a desktop notification.
    if [ ! -t 1 ] && [ -z "${WB_NO_NOTIFY:-}" ] && command -v notify-send >/dev/null 2>&1; then
        notify-send "WindowBridge" "$1" >/dev/null 2>&1 || true
    fi
}

UPDATING=0
[ -e "$APP/windowbridge-ui" ] && UPDATING=1

if [ "$YES" = 0 ] && [ -t 0 ] && [ -t 1 ]; then
    if [ "$UPDATING" = 1 ]; then
        printf 'WindowBridge is already installed. Update it now? [Y/n] '
    else
        printf 'Install WindowBridge for your user account now? [Y/n] '
    fi
    ans=""
    read -r ans || ans=""
    case "$ans" in
        [nN]*) echo "Nothing was changed."; exit 0 ;;
    esac
fi

# put SRC DEST MODE: copy next to the target, then rename over it. Replacing a program that is
# running works this way (a plain copy over a running program fails with "text file busy").
put() {
    _tmp="$2.new.$$"
    if cp "$1" "$_tmp" && chmod "$3" "$_tmp" && mv -f "$_tmp" "$2"; then
        return 0
    fi
    rm -f "$_tmp"
    echo "error: could not write $2" >&2
    return 1
}

if [ "$UPDATING" = 1 ]; then
    echo "[1/5] Updating the program files in $APP"
else
    echo "[1/5] Copying the program files to $APP"
fi
mkdir -p "$APP" "$BIN" "$APPS" "$ICONS"
put "$HERE/windowbridge" "$APP/windowbridge" 755
put "$HERE/windowbridge-ui" "$APP/windowbridge-ui" 755
if [ -d "$HERE/lib" ]; then
    mkdir -p "$APP/lib"
    for lf in "$HERE/lib"/*; do
        [ -e "$lf" ] || continue
        _bn="$(basename "$lf")"
        case "$_bn" in
            *.so | *.so.*) put "$lf" "$APP/lib/$_bn" 755 ;;
            *) put "$lf" "$APP/lib/$_bn" 644 ;;
        esac
    done
fi
for d in README.txt INSTRUCTIONS.md LICENSE.txt THIRD-PARTY-NOTICES.txt PRIVACY.txt CHANGELOG.txt; do
    if [ -f "$HERE/$d" ]; then put "$HERE/$d" "$APP/$d" 644; fi
done
put "$HERE/uninstall.sh" "$APP/uninstall.sh" 755

echo "[2/5] Adding the commands windowbridge and windowbridge-ui to $BIN"
for f in windowbridge windowbridge-ui; do
    ln -sf "$APP/$f" "$BIN/$f"
done

echo "[3/5] Adding WindowBridge to your application menu"
put "$HERE/windowbridge.svg" "$ICON" 644
# Exec in a .desktop file: quote when the path has a space; a literal % must be doubled.
_exec="$(printf '%s' "$APP/windowbridge-ui" | sed 's/%/%%/g')"
case "$_exec" in
    *" "*) _exec="\"$_exec\"" ;;
esac
_tmp="$DESKTOP.new.$$"
while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
        Exec=*) printf 'Exec=%s\n' "$_exec" ;;
        Icon=*) printf 'Icon=%s\n' "$ICON" ;;
        *) printf '%s\n' "$line" ;;
    esac
done <"$HERE/windowbridge.desktop" >"$_tmp"
chmod 644 "$_tmp"
mv -f "$_tmp" "$DESKTOP"

echo "[4/5] Refreshing the menu"
if command -v update-desktop-database >/dev/null 2>&1; then update-desktop-database "$APPS" >/dev/null 2>&1 || true; fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then gtk-update-icon-cache -q -t "$DATA/icons/hicolor" >/dev/null 2>&1 || true; fi

echo "[5/5] Checking your system"
warn=0
if [ ! -f "$APP/lib/libavcodec.so.63" ]; then
    LDC="$(command -v ldconfig 2>/dev/null || true)"
    if [ -z "$LDC" ] && [ -x /sbin/ldconfig ]; then LDC=/sbin/ldconfig; fi
    if [ -n "$LDC" ]; then
        if ! "$LDC" -p 2>/dev/null | grep -q 'libavcodec\.so\.63'; then
            warn=1
            echo
            echo "WARNING: FFmpeg 9 (libavcodec.so.63) was not found. WindowBridge needs it to"
            echo "         show video. Install your distribution's ffmpeg package (version 9),"
            echo "         e.g. 'sudo pacman -S ffmpeg' on Arch/CachyOS."
        fi
    else
        echo "note: ldconfig not found, could not check for FFmpeg (libavcodec.so.63)."
    fi
fi

# Warn only when a Wayland session is positively detected and it is not KDE Plasma; X11 sessions
# (XFCE, GNOME on Xorg, Cinnamon, MATE, KDE X11) and KDE Wayland are supported directly.
_unsup_wl=0
if [ "${XDG_SESSION_TYPE:-}" = "wayland" ] && [ -n "${XDG_CURRENT_DESKTOP:-}" ]; then
    if ! printf '%s' "$XDG_CURRENT_DESKTOP" | grep -qi 'kde'; then _unsup_wl=1; fi
fi
if [ "$_unsup_wl" = 1 ]; then
    warn=1
    echo
    echo "WARNING: this Wayland session does not appear to be KDE Plasma"
    echo "         (XDG_SESSION_TYPE='${XDG_SESSION_TYPE:-}', XDG_CURRENT_DESKTOP='${XDG_CURRENT_DESKTOP:-}')."
    echo "         On Wayland, automatic window placement needs KDE's window manager (KWin);"
    echo "         X11 sessions (such as XFCE) and KDE Plasma Wayland are fully supported."
fi

case ":${PATH:-}:" in
    *":$BIN:"*) ;;
    *) echo; echo "note: $BIN is not on your PATH; use the menu entry or the full path." ;;
esac

echo
echo "WindowBridge is installed:"
echo "  programs : $APP"
echo "  commands : $BIN/windowbridge, $BIN/windowbridge-ui"
echo "  menu     : WindowBridge (application menu; may need a re-login to appear)"
echo "  remove   : $APP/uninstall.sh"
echo
# Information only (never sets the warning flag): shown when an active firewall is detected.
_fw=0
if command -v systemctl >/dev/null 2>&1; then
    if systemctl is-active --quiet ufw >/dev/null 2>&1 || systemctl is-active --quiet firewalld >/dev/null 2>&1; then _fw=1; fi
fi
if [ "$_fw" = 1 ]; then
    echo "Firewall: this PC receives the link on UDP port 49200. Your firewall is active, so"
    echo "          allow it from the Windows PC, e.g."
    echo "          sudo ufw allow from <windows-ip> to any port 49200 proto udp"
fi
if [ "$warn" != 0 ]; then echo "Fix the warnings above, then start WindowBridge."; fi

if [ "$LAUNCH" = 1 ]; then
    if [ -n "${WAYLAND_DISPLAY:-}${DISPLAY:-}" ]; then
        echo "Starting WindowBridge..."
        if command -v setsid >/dev/null 2>&1; then
            setsid "$APP/windowbridge-ui" >/dev/null 2>&1 </dev/null &
        else
            nohup "$APP/windowbridge-ui" >/dev/null 2>&1 </dev/null &
        fi
    else
        echo "No desktop session found; start it later from the application menu or with: windowbridge-ui"
    fi
else
    echo "Start it from the application menu or run: windowbridge-ui"
fi
notify "WindowBridge is installed. Open it from your application menu."
exit 0
