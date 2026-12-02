#!/usr/bin/env bash
# Unlock the greeter N times in a row and require exit 0 every time.
#
# Guards the pane teardown order (the EGL surface must be destroyed before its
# wl_surface) and the whole unlock exit path: a crash, a hang or a non-zero exit
# on any iteration fails the run.
#
#   scripts/unlock-loop.sh                                  # nested niri, 20 runs
#   scripts/unlock-loop.sh --compositor sway --runs 20      # sway headless
#   scripts/unlock-loop.sh --renderer ./target/debug/qgreet-render
#
# Each iteration gets a *fresh* compositor: nested niri does not hand keyboard
# focus to a second layer surface in the same session (the second renderer maps
# and focuses, but injected keys never arrive), and a fresh compositor is also
# the honest "log in, unlock, log in again" shape. Each run starts a standalone
# renderer (no --ipc-fd), waits for the first frame, injects Return with wtype
# and requires the process to exit 0 promptly. `wtype -s` matters under sway:
# the virtual keyboard's seat capability and the focus enter arrive
# asynchronously, so the key must wait for them.
set -euo pipefail

compositor=niri
runs=20
renderer=./target/debug/qgreet-render
run_label=""

usage() { sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; }

while [ $# -gt 0 ]; do
  case "$1" in
    --compositor) compositor="$2"; shift 2 ;;
    --runs) runs="$2"; shift 2 ;;
    --renderer) renderer="$2"; shift 2 ;;
    --run) run_label="$2"; shift 2 ;;   # internal: iteration number
    -h|--help) usage; exit 0 ;;
    *) echo "unlock-loop.sh: unknown argument '$1'" >&2; exit 2 ;;
  esac
done

case "$compositor" in
  niri|sway) ;;
  *) echo "unlock-loop.sh: unknown compositor '$compositor' (niri|sway)" >&2; exit 2 ;;
esac
case "$runs" in
  ''|*[!0-9]*) echo "unlock-loop.sh: --runs must be a positive integer" >&2; exit 2 ;;
esac
if [ "$runs" -lt 1 ]; then
  echo "unlock-loop.sh: --runs must be a positive integer" >&2
  exit 2
fi
if [ ! -x "$renderer" ]; then
  echo "unlock-loop.sh: renderer not executable: $renderer (cargo build -p qgreet-render)" >&2
  exit 2
fi
renderer=$(realpath "$renderer")

# Outer pass: one fresh compositor per iteration.
if [ -z "${QGREET_UNLOCK_LOOP_INNER:-}" ]; then
  case "$compositor" in
    niri) wrapper=(scripts/niri-nested.sh --) ;;
    sway) wrapper=(scripts/headless.sh --) ;;
  esac
  failed=0
  for i in $(seq 1 "$runs"); do
    if "${wrapper[@]}" env QGREET_UNLOCK_LOOP_INNER=1 \
        "$0" --compositor "$compositor" --runs "$runs" --renderer "$renderer" --run "$i"
    then
      echo "run $i: exit=0"
    else
      echo "run $i: FAILED" >&2
      failed=$((failed + 1))
    fi
  done
  if [ "$failed" -ne 0 ]; then
    echo "unlock-loop: $failed/$runs iterations failed ($compositor)" >&2
    exit 1
  fi
  echo "unlock-loop: $runs/$runs clean exits ($compositor)"
  exit 0
fi

# Inner pass: one renderer inside the compositor the wrapper just started.
label=${run_label:-1}
log=$(mktemp "${TMPDIR:-/tmp}/qgreet-unlock-XXXXXX.log")
trap 'rm -f "$log"' EXIT

"$renderer" >"$log" 2>&1 &
pid=$!

# Let the layer surface map and present before injecting input.
sleep 1.5
delay=()
if [ "$compositor" = sway ]; then
  delay=(-s 500)
fi
if ! wtype "${delay[@]}" -k Return; then
  echo "run $label: wtype failed to inject Return" >&2
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  exit 1
fi

# Unlock must take well under 5 s; poll for the exit.
for _ in $(seq 1 100); do
  kill -0 "$pid" 2>/dev/null || break
  sleep 0.05
done
if kill -0 "$pid" 2>/dev/null; then
  echo "run $label: still running 5 s after Return" >&2
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  tail -n 8 "$log" >&2 || true
  exit 1
fi

code=0
wait "$pid" || code=$?
if [ "$code" -ne 0 ]; then
  echo "run $label: exit=$code" >&2
  tail -n 12 "$log" >&2 || true
  exit 1
fi
exit 0
