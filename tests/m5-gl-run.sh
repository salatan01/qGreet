#!/usr/bin/env bash
# PLAN M5: no GL errors in a 2-minute run (headless compositor, software GL).
#
#   tests/m5-gl-run.sh [SECONDS]
#
# Plays the busy checker in a loop for two minutes, then fails if the renderer
# exited early or the log contains a `GL error`. The renderer is killed with
# SIGTERM at the end, so a 143 exit is expected; the log's `leaving the
# greeter`/error lines are what matter.
set -euo pipefail
cd "$(dirname "$0")/.."

seconds="${1:-125}"
command -v grim >/dev/null || {
  echo "m5-gl-run.sh: grim is missing; run inside the devShell" >&2
  exit 2
}
[ -x target/debug/qgreet-render ] || {
  echo "m5-gl-run.sh: build the renderer first (cargo build -p qgreet-render)" >&2
  exit 2
}
[ -f fixtures/videos/d_checker.mp4 ] || {
  echo "m5-gl-run.sh: run 'just fixtures' first" >&2
  exit 2
}

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-m5-gl-XXXXXX")"
trap 'rm -rf "$work"' EXIT
export QGREET_M5_GL_WORK="$work"

scripts/headless.sh --after 0 -- bash -c '
  set -euo pipefail
  work="$QGREET_M5_GL_WORK"
  target/debug/qgreet-render --windowed --video fixtures/videos/d_checker.mp4 --loops 100 \
    > "$work/run.log" 2>&1 &
  pid=$!
  sleep "'"$seconds"'"
  if kill -0 "$pid" 2>/dev/null; then
    echo "alive=yes"
  else
    echo "alive=no"
  fi
  grim "$work/end.png" 2>/dev/null || true
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
' > "$work/inner.out" 2>&1

frames="$(grep -c 'frame frame_ms' "$work/run.log" || true)"
errors="$(grep -c 'GL error' "$work/run.log" || true)"
echo "seconds=$seconds frames=$frames gl_errors=$errors"

if [ "$frames" -lt 1 ]; then
  echo "FAIL: no frames were drawn; see $work/run.log" >&2
  exit 1
fi
if [ "$errors" != "0" ]; then
  echo "FAIL: GL errors were logged:" >&2
  grep 'GL error' "$work/run.log" >&2
  exit 1
fi
if grep -q 'alive=no' "$work/inner.out"; then
  echo "FAIL: the renderer exited during the run; see $work/run.log" >&2
  exit 1
fi
echo "PASS: $frames frames in $seconds s with no GL errors"