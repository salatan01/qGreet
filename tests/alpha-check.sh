#!/usr/bin/env bash
# Opaque-window alpha regression (pre-M6 UI fix).
#
#   tests/alpha-check.sh
#
# Runs the real supervisor + renderer in the headless compositor with
# QGREET_ALPHA_CHECK=1 and fails if any sampled default-framebuffer pixel is not
# opaque. The run covers the states that used to leak the desktop through the
# card: the poster-to-video dissolve, a video-change dip, steady playback and a
# minute rollover with `timeFormat "%H:%M:%S"`. A final short run forces the
# 8-bit-alpha EGL fallback (QGREET_ALPHA_EGL8=1) so the colour-mask path is
# exercised even on drivers that offer an opaque config.
#
# Needs the devShell (weston/sway, jq) and `just fixtures`.

set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

for tool in jq; do
  command -v "$tool" >/dev/null || fail "$tool is missing; run inside the devShell"
done
[ -x target/debug/qgreetd ] || fail "build qgreetd first"
[ -x target/debug/qgreet-render ] || fail "build qgreet-render first"
[ -f fixtures/videos/a_testsrc.mp4 ] || fail "run 'just fixtures' first"

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-alpha-XXXXXX")"
trap 'if [ -n "${QGREET_ALPHA_KEEP:-}" ]; then echo "logs kept in $work" >&2; else rm -rf "$work"; fi' EXIT

state="$work/state"
cache="$work/cache"
xdg="$work/xdg"
config="$work/config.json"
mkdir -p "$state" "$cache" "$xdg"

write_config() {
  local playback=$1
  cat > "$config" <<JSON
{
  "videoDirectory": ["$PWD/fixtures/videos"],
  "mode": "sequential",
  "playback": $playback,
  "audio": false,
  "volume": null,
  "poster": true,
  "timeFormat": "%H:%M:%S",
  "dateFormat": "%-d %B",
  "userName": "alpha",
  "logLevel": "info"
}
JSON
}

run() { # log seconds [extra env...]
  local log=$1 seconds=$2
  shift 2
  timeout "$((seconds + 15))" scripts/headless.sh --size 1280x720 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_CONFIG="$config" QGREET_DRY_VOLUME=1 RUST_LOG=info \
    XDG_STATE_HOME="$state" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
    "$@" bash -c '
      target/debug/qgreetd --windowed > "$1" 2>&1 &
      pid=$!
      sleep "$2"
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    ' _ "$log" "$seconds"
}

clean() { # log label
  local log=$1 label=$2
  if grep -q "window alpha is not opaque" "$log"; then
    grep "window alpha is not opaque" "$log" | head -n 10 >&2
    fail "$label: the window framebuffer is not opaque"
  fi
  if grep "min_alpha=" "$log" | grep -Ev "min_alpha=255$" | grep -q .; then
    grep "min_alpha=" "$log" | grep -Ev "min_alpha=255$" | head -n 10 >&2
    fail "$label: an alpha summary saw a non-opaque pixel"
  fi
}

# 1. One looping video so exactly one poster is captured. Streaming the first
#    video is enough to prove the plain steady state.
write_config 0
run "$work/run1.log" 6 QGREET_ALPHA_CHECK=1
clean "$work/run1.log" "steady state"
grep -q "sending play" "$work/run1.log" || fail "run1 never started a video"
grep -q "poster captured" "$work/run1.log" || fail "run1 never captured a poster"

first="$(sed -n 's/.*sending play serial=[0-9]* path=\(.*\)$/\1/p' "$work/run1.log" | head -n 1)"
[ -n "$first" ] || fail "run1 did not log the video path"
history="$state/qgreet/history.json"
[ -f "$history" ] || fail "run1 did not persist history"
jq --arg path "$first" '.pending = $path | .played = []' "$history" > "$history.tmp"
mv "$history.tmp" "$history"

# 2. The poster belongs to `pending`, so this run logs `poster loaded` and
#    dissolves it into the first live frame. One playback each gives a video
#    change (and its gradient dip) every few seconds. Start just before a minute
#    boundary so the `%H:%M:%S` clock rolls over during the run.
while [ "$(date +%S)" -lt 55 ]; do
  sleep 1
done
minute_before="$(date +%M)"
write_config 1
run "$work/run2.log" 16 QGREET_ALPHA_CHECK=1
minute_after="$(date +%M)"
clean "$work/run2.log" "poster/dip/rollover"
grep -q "poster loaded" "$work/run2.log" || fail "run2 never loaded the poster"
started="$(grep -c "video started" "$work/run2.log")"
[ "$started" -ge 2 ] || fail "run2 did not change video (started=$started)"
grep -q "alpha check summary" "$work/run2.log" || fail "run2 produced no alpha summary"
[ "$minute_before" != "$minute_after" ] || fail "run2 did not cross a minute boundary"

# 3. Force the alpha-8 fallback: this is the path where the colour mask and the
#    opaque region are the only thing keeping the window opaque.
jq --arg path "$first" '.pending = $path' "$history" > "$history.tmp"
mv "$history.tmp" "$history"
run "$work/run3.log" 12 QGREET_ALPHA_CHECK=1 QGREET_ALPHA_EGL8=1
clean "$work/run3.log" "alpha-8 fallback"
grep -q "forcing an 8-bit alpha EGL config" "$work/run3.log" || fail "run3 did not force the fallback"
grep -q "EGL config alpha_size=8" "$work/run3.log" || fail "run3 did not use an 8-bit alpha config"
grep -q "poster loaded" "$work/run3.log" || fail "run3 never loaded the poster"
grep -q "alpha check summary" "$work/run3.log" || fail "run3 produced no alpha summary"

echo "OK: opaque in steady state, poster dissolve, video-change dip, minute rollover and the alpha-8 fallback"