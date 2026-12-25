#!/usr/bin/env bash
# Smoke test for wb-testpattern on Linux (run on linux-ai from the repo root, e.g.
#   ssh linux-ai 'bash -s' < tools/smoke_testpattern_linux.sh   -- or locally: bash tools/smoke_testpattern_linux.sh
# Each case runs inside the user's graphical session via `systemd-run --user`, because SSH sessions
# have no Wayland/X11 environment (spec 06 §2). Fixture windows appear briefly on screen.
# Writes docs/evidence/M0/linux-smoke/result.json; exits non-zero on any failed assertion.
set -u
cd "${WB_REPO:-$HOME/src/windowbridge}" || exit 2
BIN="$PWD/target/release/wb-testpattern"
[ -x "$BIN" ] || cargo build --release -p wb-testkit >/dev/null 2>&1 || { echo "build failed"; exit 2; }
OUT=docs/evidence/M0/linux-smoke; mkdir -p "$OUT"
STARTED=$(date -Is); ASSERTS=(); FAILS=0

assert() { # name expected actual
  local ok=false; [ "$2" = "$3" ] && ok=true || FAILS=$((FAILS + 1))
  ASSERTS+=("{\"name\":\"$1\",\"expected\":\"$2\",\"actual\":\"$3\",\"pass\":$ok}")
  printf '  [%s] %s: expected=%s actual=%s\n' "$([ $ok = true ] && echo PASS || echo FAIL)" "$1" "$2" "$3"
}
in_range() { [ "$1" -ge "$2" ] && [ "$1" -le "$3" ] && echo yes || echo "no($1)"; }
field() { sed -n "s/.*\"$2\":\([0-9]*\).*/\1/p" <<<"$1" | head -n1; }

run() { # name env-spec args... ; sets RC, READY, EXITL
  local name=$1 envs=$2; shift 2
  local out
  out=$(systemd-run --user --quiet --pipe --wait --collect --unit="wb-smoke-$name-$$" $envs -- "$BIN" "$@" 2>&1)
  RC=$?
  READY=$(grep -m1 '"event":"ready"' <<<"$out"); EXITL=$(grep -m1 '"event":"exit"' <<<"$out")
  echo "=== $name (exit $RC)"
}

run static "" --backend gpu --static --exit-after 3
assert "static: exit code" 0 "$RC"; assert "static: ready line" yes "$([ -n "$READY" ] && echo yes || echo no)"
assert "static: frames_rendered" 1 "$(field "$EXITL" frames_rendered)"
assert "static: presents <= 3 (no self-driven redraws)" yes "$(in_range "$(field "$EXITL" paints)" 1 3)"

run animate "" --backend gpu --animate 60 --barcode --exit-after 5
assert "animate60: exit code" 0 "$RC"
assert "animate60: frames within 300 +/-15%" yes "$(in_range "$(field "$EXITL" frames_rendered)" 255 345)"

run video "" --backend gpu --video --exit-after 3
assert "video: exit code" 0 "$RC"
assert "video: frames within 180 +/-15%" yes "$(in_range "$(field "$EXITL" frames_rendered)" 153 207)"

run caret "" --backend gpu --caret --exit-after 3
assert "caret: exit code" 0 "$RC"; assert "caret: frames_rendered" 1 "$(field "$EXITL" frames_rendered)"
assert "caret: 4..9 presents in 3 s (530 ms blink)" yes "$(in_range "$(field "$EXITL" paints)" 4 9)"

LOG=$(mktemp /tmp/wb-input-XXXX.jsonl); rm -f "$LOG"
run inputlog "" --backend gpu --static --input-log "$LOG" --exit-after 3
assert "inputlog: exit code" 0 "$RC"; assert "inputlog: file created" yes "$([ -f "$LOG" ] && echo yes || echo no)"
rm -f "$LOG"

run xwayland "-E WAYLAND_DISPLAY=" --backend gpu --animate 30 --exit-after 3
assert "xwayland: exit code" 0 "$RC"
assert "xwayland: frames within 90 +/-15%" yes "$(in_range "$(field "$EXITL" frames_rendered)" 76 104)"

out=$("$BIN" --backend gdi --static --exit-after 1 2>&1); RC=$?
assert "gdi backend rejected on Linux (exit 2)" 2 "$RC"

PASS=$([ $FAILS -eq 0 ] && echo true || echo false)
{
  printf '{"test":"testpattern-smoke-linux","milestone":"M0","commit":"%s","machines":["linux-ai"],' "$(git rev-parse --short HEAD 2>/dev/null)"
  printf '"started":"%s","finished":"%s","pass":%s,"assertions":[' "$STARTED" "$(date -Is)" "$PASS"
  (IFS=,; printf '%s' "${ASSERTS[*]}"); printf ']}\n'
} > "$OUT/result.json"
echo "$([ "$PASS" = true ] && echo PASS || echo FAIL): $(( ${#ASSERTS[@]} - FAILS ))/${#ASSERTS[@]} assertions -> $OUT/result.json"
[ "$PASS" = true ]
