#!/usr/bin/env bash
# Read-only environment discovery for WindowBridge (Linux side, linux-ai).
# Prints a Markdown section to stdout. Only queries; never changes state.
# Run over SSH from PC-Tim:
#   ssh linux-ai 'bash -s' < tools/discover.sh
# Not using -e on purpose: every probe must continue on failure.
set -u

have() { command -v "$1" >/dev/null 2>&1; }
strip_ansi() { sed -r 's/\x1B\[[0-9;?]*[A-Za-z]//g'; }
prop() { printf '%s\n' "$1" | sed -n "s/^$2=//p"; }

# ---- Graphical session environment (SSH sessions lack it) ----
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
WL_SOCK=$(ls "$XDG_RUNTIME_DIR" 2>/dev/null | grep -E '^wayland-[0-9]+$' | head -n1)
if [ -n "$WL_SOCK" ]; then export WAYLAND_DISPLAY="$WL_SOCK"; fi

SESSION_ID=""; SESSION_TYPE="unknown"; SESSION_DESKTOP="unknown"
if have loginctl; then
    for id in $(loginctl list-sessions --no-legend 2>/dev/null | awk '{print $1}'); do
        props=$(loginctl show-session "$id" -p Type -p Desktop -p Remote -p State 2>/dev/null)
        if [ "$(prop "$props" Remote)" = "no" ] && [ "$(prop "$props" State)" = "active" ]; then
            t=$(prop "$props" Type)
            if [ "$t" = "wayland" ] || [ "$t" = "x11" ]; then
                SESSION_ID=$id
                SESSION_TYPE=$t
                SESSION_DESKTOP=$(prop "$props" Desktop)
                break
            fi
        fi
    done
fi

echo "## $(hostname) (Linux)"
echo
echo "- Hostname: $(hostname)"
echo "- OS: $( (. /etc/os-release && echo "$PRETTY_NAME") 2>/dev/null || echo unavailable)"
echo "- Kernel: $(uname -r 2>/dev/null || echo unavailable)"
echo "- Graphical session: id ${SESSION_ID:-none}, Type $SESSION_TYPE, Desktop $SESSION_DESKTOP (authoritative Wayland-vs-X11 answer)"
echo "- Wayland socket: ${WL_SOCK:-none found in $XDG_RUNTIME_DIR}"

echo
echo "### KDE Plasma and KWin"
echo
echo "- plasmashell: $(plasmashell --version 2>/dev/null | head -n1 || true)"
[ -n "$(plasmashell --version 2>/dev/null)" ] || echo "- plasmashell: unavailable"
if have kwin_wayland; then
    echo "- kwin: $(kwin_wayland --version 2>/dev/null | head -n1 || true)"
elif have kwin_x11; then
    echo "- kwin: $(kwin_x11 --version 2>/dev/null | head -n1 || true)"
else
    echo "- kwin: unavailable (no kwin_wayland or kwin_x11)"
fi
if have qdbus6; then QDBUS=qdbus6; elif have qdbus; then QDBUS=qdbus; else QDBUS=""; fi
if [ -n "$QDBUS" ]; then
    echo
    echo '```'
    $QDBUS org.kde.KWin /KWin supportInformation 2>&1 | head -40 | strip_ansi || echo "unavailable"
    echo '```'
else
    echo "- KWin supportInformation: unavailable (no qdbus6 or qdbus)"
fi

echo
echo "### Displays"
echo
if have kscreen-doctor; then
    echo '```'
    kscreen-doctor -o 2>&1 | strip_ansi || echo "unavailable"
    echo '```'
else
    echo "- unavailable (kscreen-doctor not found)"
fi

echo
echo "### GPU"
echo
if have nvidia-smi; then
    echo '```'
    nvidia-smi --query-gpu=name,driver_version,memory.total --format=csv,noheader 2>&1 || echo "unavailable"
    echo '```'
else
    echo "- nvidia-smi: not found"
fi

echo
echo "### Network"
echo
echo '```'
ip -br addr 2>&1 || echo "unavailable"
echo '```'
echo
echo "Link speeds (up interfaces):"
for dev in /sys/class/net/*; do
    name=$(basename "$dev")
    state=$(cat "$dev/operstate" 2>/dev/null || echo unknown)
    if [ "$state" = "up" ]; then
        speed=$(cat "$dev/speed" 2>/dev/null || echo unknown)
        echo "- $name: link speed ${speed} Mb/s"
    fi
done
echo
echo "- Default route: $(ip route show default 2>/dev/null | head -n1 || true)"
[ -n "$(ip route show default 2>/dev/null)" ] || echo "- Default route: none or unavailable"

echo
echo "### KVM (Barrier / Input Leap / Deskflow / Synergy)"
echo
echo '```'
pgrep -a -f 'barrier|input-leap|deskflow|synergy' 2>/dev/null || echo "no matching processes"
echo '```'
echo
for bin in barrierc barriers input-leapc input-leaps deskflow-client deskflow-server; do
    if have "$bin"; then
        echo "- $bin --version: $(timeout 5 "$bin" --version 2>&1 | head -n1 || true)"
    fi
done
echo
echo "Config files (paths only):"
found=0
for d in "$HOME/.config/Debauchee" "$HOME/.config/barrier" "$HOME/.config/InputLeap" "$HOME/.config/input-leap" "$HOME/.config/Deskflow"; do
    if [ -d "$d" ]; then
        find "$d" -maxdepth 3 -type f 2>/dev/null | sed 's/^/- /'
        found=1
    fi
done
[ "$found" = 1 ] || echo "- none found under ~/.config"

echo
echo "### Relevant packages"
echo
for pkg in pipewire libpipewire wireplumber xdg-desktop-portal xdg-desktop-portal-kde libei wayland wayland-protocols plasma-wayland-protocols libxkbcommon ffmpeg clang base-devel pkgconf rustup sshfs; do
    ver=$(pacman -Q "$pkg" 2>/dev/null | awk '{print $2}')
    echo "- $pkg: ${ver:-missing}"
done

echo
echo "### Toolchains"
echo
echo "- rustc: $(rustc --version 2>/dev/null || echo unavailable)"
echo "- cargo: $(cargo --version 2>/dev/null || echo unavailable)"
echo "- rustup: $(rustup --version 2>/dev/null | head -n1 || echo unavailable)"
echo "- git: $(git --version 2>/dev/null || echo unavailable)"
echo "- clang: $(clang --version 2>/dev/null | head -n1 || echo unavailable)"

echo
echo "### SSHFS mounts"
echo
mounts=$(findmnt -t fuse.sshfs -o TARGET,SOURCE 2>/dev/null)
if [ -n "$mounts" ]; then
    echo '```'
    echo "$mounts"
    echo '```'
else
    echo "- none (or findmnt unavailable)"
fi

echo
echo "### Privilege"
echo
if sudo -n true >/dev/null 2>&1; then
    echo "- Passwordless sudo: yes"
else
    echo "- Passwordless sudo: no"
fi

echo
echo "_Generated $(date -Iseconds) by tools/discover.sh_"
