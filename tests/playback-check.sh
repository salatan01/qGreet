#!/usr/bin/env bash
# Playback regression (pre-M6 latency pass).
#
#   tests/playback-check.sh
#
# Runs the real supervisor + renderer in the headless compositor with
# QGREET_FRAME_TRACE=1 over a three-clip playlist and checks the properties the
# video-worker refactor is responsible for:
#   * the pre-picked pending video is primed before the supervisor's first play;
#   * a video change is a crossfade, not a gradient dip: `video_next` is set and
#     `video_mix` rises through (0, 1) while both clips are drawn;
#   * there is never a visible frame with no video at all between clips (the old
#     frame stays published until the new one is fenced);
#   * playback still ends cleanly (started/ended for every clip, no error).
#
# Timing (`first_frame_ms`) is printed for the record but not asserted: this rig
# renders with llvmpipe, which is not representative of the owner's GPU.
#
# Needs the devShell (sway, jq) and `just fixtures`.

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

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-playback-XXXXXX")"
trap 'if [ -n "${QGREET_PLAYBACK_KEEP:-}" ]; then echo "logs kept in $work" >&2; else rm -rf "$work"; fi' EXIT

state="$work/state"
cache="$work/cache"
xdg="$work/xdg"
config="$work/config.json"
mkdir -p "$state" "$cache" "$xdg"

cat > "$config" <<JSON
{
  "videoDirectory": ["$PWD/fixtures/videos"],
  "mode": "random",
  "playback": 1,
  "audio": false,
  "volume": null,
  "poster": false,
  "showTitle": true,
  "timeFormat": "%H:%M",
  "dateFormat": "%-d %B",
  "userName": "playback",
  "logLevel": "info"
}
JSON

# Two runs share one XDG state: the first only establishes a `pending`, the
# second is the one analysed. `pending` is the video the supervisor is allowed
# to prime before its scan (`mode: random`, same source set, not played yet).
run() { # log seconds
  local log=$1 seconds=$2
  timeout "$((seconds + 20))" scripts/headless.sh --size 1280x720 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_CONFIG="$config" QGREET_DRY_VOLUME=1 \
    QGREET_FRAME_TRACE=1 RUST_LOG="info,qgreet_render::video=debug" \
    XDG_STATE_HOME="$state" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
    bash -c '
      target/debug/qgreetd --windowed > "$1" 2>&1 &
      pid=$!
      sleep "$2"
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    ' _ "$log" "$seconds" || true
}

run "$work/seed.log" 5
history="$state/qgreet/history.json"
[ -f "$history" ] || fail "the seed run did not persist history"
first="$(sed -n 's/.*sending play serial=[0-9]* path=\(.*\)$/\1/p' "$work/seed.log" | head -n 1)"
[ -n "$first" ] || fail "the seed run never sent a play"
jq --arg path "$first" '.pending = $path | .played = []' "$history" > "$history.tmp"
mv "$history.tmp" "$history"

log="$work/run.log"
run "$log" 22

# 1. The failure modes are loud and the run must be clean.
if grep -Eq "ERROR|video failed|could not decode|no video frames" "$log"; then
  grep -E "ERROR|video failed|could not decode|no video frames" "$log" | head -n 10 >&2
  fail "the run logged an error"
fi

grep -q "priming the first video" "$log" || fail "the first video was never primed"
grep -q "first frame presented" "$log" || fail "no first frame was presented"
grep -q "pending check" "$log" || fail "the supervisor never logged its pending check"

first_frame="$(grep -o 'first_frame_ms=[0-9]*' "$log" | tail -n 1 | cut -d= -f2)"
primed_at="$(grep -n "priming the first video" "$log" | head -n 1 | cut -d: -f1)"
started_at="$(grep -n "video started serial=1" "$log" | head -n 1 | cut -d: -f1)"
[ -n "$primed_at" ] || fail "the first video was never primed"
[ -n "$started_at" ] || fail "the first video never started"
[ "$primed_at" -lt "$started_at" ] ||
  fail "priming (line $primed_at) did not precede the first play (line $started_at)"

# 2. Every clip plays and ends.
started="$(grep -c "video started serial=" "$log" || true)"
ended="$(grep -c "video ended" "$log" || true)"
[ "$started" -ge 3 ] || fail "expected all three clips to start (started=$started)"
[ "$ended" -ge 3 ] || fail "expected all three clips to end (ended=$ended)"

# 3. The change itself: a rising crossfade with no gap.
grep -q "crossfade started" "$log" || fail "no crossfade was started"
crossfades="$(grep -c "crossfade started" "$log" || true)"
[ "$crossfades" -ge 2 ] || fail "expected a crossfade per change (crossfades=$crossfades)"

analysis="$(awk '
  function field(line, key,   n, a, i) {
    n = split(line, a, " ")
    for (i = 1; i <= n; i++)
      if (a[i] ~ ("^" key "=")) { sub("^" key "=", "", a[i]); return a[i] }
    return ""
  }
  /frame trace/ {
    hidden = field($0, "hidden")
    video  = field($0, "video")
    vnext  = field($0, "video_next")
    mix    = field($0, "video_mix") + 0
    tdip   = field($0, "title_dip_alpha") + 0
    if (tdip > max_tdip) max_tdip = tdip
    frames++
    if (hidden == "false") {
      visible++
      if (blend_started && video != "true") gap++
    }
    if (vnext == "true") {
      blend_started = 1
      if (mix > max_mix) max_mix = mix
      if (mix > 0 && mix < 1) rising++
    }
  }
  END {
    printf "frames=%d visible=%d gap=%d max_mix=%.3f rising=%d max_title_dip=%.3f\n",
      frames, visible, gap, max_mix, rising, max_tdip
  }
' "$log")"
echo "playback analysis: $analysis (first_frame_ms=$first_frame)"

frames="$(echo "$analysis" | sed -n 's/.*frames=\([0-9]*\).*/\1/p')"
visible="$(echo "$analysis" | sed -n 's/.*visible=\([0-9]*\).*/\1/p')"
gap="$(echo "$analysis" | sed -n 's/.*gap=\([0-9]*\).*/\1/p')"
max_mix="$(echo "$analysis" | sed -n 's/.*max_mix=\([0-9.]*\).*/\1/p')"
rising="$(echo "$analysis" | sed -n 's/.*rising=\([0-9]*\).*/\1/p')"
max_title_dip="$(echo "$analysis" | sed -n 's/.*max_title_dip=\([0-9.]*\).*/\1/p')"

[ "${frames:-0}" -ge 100 ] || fail "too few traced frames ($frames); did it render?"
[ "${visible:-0}" -ge 50 ] || fail "too few visible frames ($visible)"
[ "${gap:-0}" -eq 0 ] || fail "a visible frame had no video during a change (gap=$gap)"
[ "${rising:-0}" -ge 3 ] || fail "the crossfade never passed through mid-blend (rising=$rising)"
awk -v m="${max_mix:-0}" 'BEGIN { exit !(m >= 0.5) }' ||
  fail "the crossfade never progressed past the old frame (max_mix=$max_mix)"
awk -v d="${max_title_dip:-0}" 'BEGIN { exit !(d >= 0.5) }' ||
  fail "the title never faded around the change (max_title_dip=$max_title_dip)"

echo "OK: primed start, $crossfades crossfades, no gradient gap, all clips played and ended"