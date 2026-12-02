#!/usr/bin/env bash
# Run a command against a headless Wayland compositor (weston) with software GL.
#   scripts/headless.sh -- cargo run -p qgreet-render -- --windowed
#   scripts/headless.sh --shot shots/t3.png --after 3 -- <cmd...>
# Exposes WAYLAND_DISPLAY to the command; optional grim screenshot after N seconds.
set -euo pipefail
shot=""; after=3
while [ $# -gt 0 ]; do
  case "$1" in
    --shot) shot="$2"; shift 2;;
    --after) after="$2"; shift 2;;
    --) shift; break;;
    *) break;;
  esac
done
sock="qgreet-test-$$"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-$(mktemp -d)}"
export LIBGL_ALWAYS_SOFTWARE=1
weston --backend=headless --socket="$sock" --width=1280 --height=720 --no-config \
  >"$XDG_RUNTIME_DIR/weston.log" 2>&1 &
wpid=$!
trap 'kill $wpid 2>/dev/null || true' EXIT
for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/$sock" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY="$sock"
if [ -n "$shot" ]; then
  mkdir -p "$(dirname "$shot")"
  ( sleep "$after"; grim "$shot" ) &
fi
"$@"
