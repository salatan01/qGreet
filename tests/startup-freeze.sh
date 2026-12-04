#!/usr/bin/env bash
# Startup frame-pacing regression (pre-M6 latency pass).
#
#   tests/startup-freeze.sh
#
# Proves the render thread presents a frame at least every second display
# interval from the first presented frame on, in standalone and supervised
# modes, with and without video. A regression here is the "~1.1 s freeze"
# found at startup: a hidden card left the frame-callback chain disarmed until
# the 1.6 s entrance deadline, so `frame_ms` (time since the previous present)
# spiked by an order of magnitude.
#
# The bound is derived from the clip/output, never hardcoded: the frame
# interval is the median of the compositor frame callback timestamps
# (`callback_delta_ms`) the renderer logged. The check is
# `frame_ms <= 2 * interval` for every frame after the first.
#
# Needs the devShell (sway, awk) and `just fixtures`, and the real GPU: the
# frame budget is a hardware property and llvmpipe renders far slower than one
# interval. The run is skipped with a clear message when there is no render
# node.

set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

for tool in awk timeout; do
  command -v "$tool" >/dev/null || fail "$tool is missing; run inside the devShell"
done
[ -x target/debug/qgreet-render ] || fail "build qgreet-render first"
[ -x target/debug/qgreetd ] || fail "build qgreetd first"
[ -f fixtures/videos/i_60fps.mp4 ] || fail "run 'just fixtures' first"

# The strict 2-interval bound is a real-GPU property: llvmpipe misses it by an
# order of magnitude through no fault of the renderer.
if ! ls /dev/dri/renderD* >/dev/null 2>&1; then
  echo "SKIP: no /dev/dri render node; the 2-interval budget needs the real GPU" >&2
  exit 0
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-freeze-XXXXXX")"
trap 'if [ -n "${QGREET_FREEZE_KEEP:-}" ]; then echo "logs kept in $work" >&2; else rm -rf "$work"; fi' EXIT
state="$work/state"
cache="$work/cache"
xdg="$work/xdg"
mkdir -p "$state" "$cache" "$xdg"

# Analyse one renderer log. Prints the report; fails the script on a violation.
# Skips the first presented frame (the setup/configure frame) and every frame
# before it.
analyse() { # log label [report]
  local log=$1 label=$2 enforce=${3:-check}
  awk -v label="$label" '
    function med(a, n,    i, j, t) {
      for (i = 1; i < n; i++)
        for (j = i + 1; j <= n; j++)
          if (a[j] < a[i]) { t = a[i]; a[i] = a[j]; a[j] = t }
      return a[int((n + 1) / 2)]
    }
    /frame frame_ms=/ {
      if (!seen) { seen = 1; next }          # the first presented frame
      match($0, /frame_ms=[0-9]+/);        v = substr($0, RSTART + 9, RLENGTH - 9) + 0
      match($0, /callback_delta_ms=[0-9]+/); d = substr($0, RSTART + 18, RLENGTH - 18) + 0
      n++
      if (v > max) { max = v; maxline = $0 }
      if (v > 200) big++
      if (d > 0) deltas[++nd] = d
    }
    END {
      if (!seen || n < 20) {
        printf "%s: only %d frames after the first; run too short\n", label, n > "/dev/stderr"
        exit 2
      }
      interval = med(deltas, nd)
      if (interval < 4 || interval > 60) {
        printf "%s: implausible frame interval %d ms from callback deltas\n", label, interval > "/dev/stderr"
        exit 2
      }
      bound = 2 * interval + 2
      printf "  %-34s frames=%d interval=%dms bound=%dms max=%dms\n", label, n, interval, bound, max
      if (max > bound && enforce == "check") {
        printf "%s: a frame took %d ms, over the %d ms two-interval bound:\n  %s\n",
               label, max, bound, maxline > "/dev/stderr"
        exit 1
      }
      # A hidden-wait regression also shows as a multi-hundred-ms gap; keep it
      # visible even where the exact bound is relaxed.
      if (big > 0 && enforce == "check") {
        printf "%s: %d frame(s) over 200 ms after the first frame\n", label, big > "/dev/stderr"
        exit 1
      }
    }
  ' enforce="$enforce" "$log" || fail "$label: frame pacing regressed"
}

# One standalone renderer run in the headless compositor.
run_standalone() { # log mode(win|layer) extra...
  local log=$1 mode=$2
  shift 2
  local args=()
  [ "$mode" = win ] && args+=(--windowed)
  timeout 10s scripts/headless.sh --gpu --size 1920x1080 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_DRY_VOLUME=1 \
    XDG_STATE_HOME="$state" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
    RUST_LOG="info,qgreet_render::wl=debug" \
    target/debug/qgreet-render "${args[@]}" "$@" >"$log" 2>&1 || true
  grep -q "first frame presented" "$log" || fail "$(basename "$log"): no frame was presented"
}

# One supervised run (qgreetd drives the renderer). `videos` is the JSON array
# for videoDirectory; pass [] to exercise the no-video startup path.
run_supervised() { # log mode(win|layer) videos_json
  local log=$1 mode=$2 videos=$3
  local config="$work/config-$mode-$(echo "$videos" | tr -cd 'a-z').json"
  local rstate="$work/state-$mode-$(echo "$videos" | tr -cd 'a-z')"
  mkdir -p "$rstate"
  cat > "$config" <<JSON
{
  "videoDirectory": $videos,
  "mode": "random",
  "playback": 1,
  "audio": false,
  "volume": null,
  "poster": false,
  "showTitle": true,
  "timeFormat": "%H:%M",
  "dateFormat": "%-d %B",
  "userName": "freeze",
  "logLevel": "info"
}
JSON
  local args=()
  [ "$mode" = win ] && args+=(--windowed)
  timeout 24s scripts/headless.sh --gpu --size 1920x1080 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_CONFIG="$config" QGREET_DRY_VOLUME=1 \
    XDG_STATE_HOME="$rstate" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
    RUST_LOG="info,qgreet_render::wl=debug,qgreet_render::video=debug" \
    bash -c '
      target/debug/qgreetd "$@" > "$0" 2>&1 &
      pid=$!
      sleep 9
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    ' "$log" ${args[@]+"${args[@]}"} || true
  grep -q "first frame presented" "$log" || fail "$(basename "$log"): no frame was presented"
}

echo "startup frame pacing (2-interval bound, derived from the callback interval)"
videos='["'"$PWD"'/fixtures/videos"]'

# The real greeter is a layer-shell overlay; that is the mode whose pacing
# must be exact. `--windowed` is a dev convenience in a compositor-under-test,
# whose toplevel map/present can stall a callback beyond our control, so it is
# measured and reported but not enforced.
run_standalone "$work/s-layer-novideo.log" layer
run_standalone "$work/s-layer-video.log" layer --video fixtures/videos/i_60fps.mp4 --loops 0
run_supervised "$work/d-layer-video.log" layer "$videos"
run_supervised "$work/d-layer-novideo.log" layer "[]"

analyse "$work/s-layer-novideo.log" "standalone layer no video"
analyse "$work/s-layer-video.log" "standalone layer video"
analyse "$work/d-layer-video.log" "supervised layer video"
analyse "$work/d-layer-novideo.log" "supervised layer no video"

if [ -n "${QGREET_FREEZE_WINDOWED:-}" ]; then
  echo "windowed (informational: the compositor owns toplevel map/present pacing)"
  run_standalone "$work/s-win-novideo.log" win
  run_standalone "$work/s-win-video.log" win --video fixtures/videos/i_60fps.mp4 --loops 0
  analyse "$work/s-win-novideo.log" "standalone windowed no video" report
  analyse "$work/s-win-video.log" "standalone windowed video" report
fi

echo "PASS: no present gap over two frame intervals after the first frame"
