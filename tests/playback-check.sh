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
#   * a repeat (`playback: 2` / `0`) is the same kind of switch: the same file is
#     preloaded with its first frame and blended from `duration - 200 ms`, never
#     a frozen frame on the poster or the last frame of the previous play;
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
#
# The headless rig renders with llvmpipe and occasionally starves the renderer
# until the supervisor's heartbeat watchdog fires (the same crash-loop happens
# on the unmodified tree). That is not the failure under test, so an unhealthy
# run is retried; a real error still fails the checks below.
run_once() { # log seconds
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

healthy() { ! grep -Eq "renderer failed three times|no heartbeat for|renderer crashed|restarting the renderer|renderer exited" "$1"; }

run() { # log seconds
  local attempt
  for attempt in 1 2 3 4; do
    run_once "$1" "$2"
    healthy "$1" && return 0
    echo "playback run hit a renderer crash-loop (attempt $attempt); retrying" >&2
  done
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

# ---------------------------------------------------------------------------
# Replay boundaries: `playback: 2` repeats a clip as a *switch*.
#
# The bug this guards against: a repeat used mpv `loop-file`, so mpv seeked
# internally, emitted no `EndFile`, and the last decoded frame stayed on screen
# until decoding resumed (measured: 256 ms for the 640x360 clip, 423 ms for a
# 1080p clip before the fix). A repeat must instead be treated like any switch:
# the same file is preloaded paused with its first frame, and the change starts
# at `duration - 200 ms` so both plays are still moving through the blend.
#
# Two 640x360 clips are used because the headless rig renders with llvmpipe and
# two 1080p players starve the worker. `playback: 0` (loop forever) must loop the
# same way.
echo
echo "== replay boundaries (playback: 2 / playback: 0)"

assert_eq() { [ "$1" = "$2" ] || fail "$3 (got '$1', want '$2')"; }
assert_ge() { awk -v a="$1" -v b="$2" 'BEGIN { exit !(a + 0 >= b + 0) }' || fail "$3 (got $1, want >= $2)"; }
assert_le() { awk -v a="$1" -v b="$2" 'BEGIN { exit !(a + 0 <= b + 0) }' || fail "$3 (got $1, want <= $2)"; }

replay_root="$work/replay"
single_dir="$replay_root/one"
pair_dir="$replay_root/two"
mkdir -p "$single_dir" "$pair_dir"
cp "$PWD/fixtures/videos/e_small.mp4" "$single_dir/"
cp "$PWD/fixtures/videos/e_small.mp4" "$PWD/fixtures/videos/f_small.mp4" "$pair_dir/"

replay_cfg() { # file dir playback
  cat > "$1" <<JSON
{
  "videoDirectory": ["$2"],
  "mode": "sequential",
  "playback": $3,
  "audio": false,
  "volume": null,
  "poster": false,
  "showTitle": true,
  "timeFormat": "%H:%M",
  "dateFormat": "%-d %B",
  "userName": "replay",
  "logLevel": "info"
}
JSON
}
replay_cfg "$work/replay-one.json"   "$single_dir" 2
replay_cfg "$work/replay-pair.json"  "$pair_dir"   2
replay_cfg "$work/replay-forever.json" "$single_dir" 0

run_replay_once() { # cfg log seconds
  local cfg=$1 log=$2 seconds=$3
  rm -rf "$work/replay-state"
  mkdir -p "$work/replay-state"
  timeout "$((seconds + 25))" scripts/headless.sh --size 640x360 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_CONFIG="$cfg" QGREET_DRY_VOLUME=1 \
    QGREET_FRAME_TRACE=1 RUST_LOG="info,qgreet_render::video=debug" \
    XDG_STATE_HOME="$work/replay-state" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
    bash -c '
      target/debug/qgreetd --windowed > "$1" 2>&1 &
      pid=$!
      sleep "$2"
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    ' _ "$log" "$seconds" || true
}

run_replay() { # cfg log seconds
  local attempt
  for attempt in 1 2 3 4; do
    run_replay_once "$1" "$2" "$3"
    healthy "$2" && return 0
    echo "replay run hit a renderer crash-loop (attempt $attempt); retrying" >&2
  done
}

# The frame trace is the picture: for a blend window it reports how far the
# incoming play had moved (`video_next_time_ms`) and whether a frame was
# actually shown (`video`), so a poster flash, an empty frame or a frozen repeat
# is visible here even when the worker logs look right.
trace_summary() { # log label
  awk -v LABEL="$2" '
    function field(line, key,   n, a, i) {
      n = split(line, a, " ")
      for (i = 1; i <= n; i++)
        if (a[i] ~ ("^" key "=")) { sub("^" key "=", "", a[i]); return a[i] }
      return ""
    }
    /frame trace/ {
      t = field($0, "elapsed_ms") + 0
      g = field($0, "video_frame") + 0
      v = field($0, "video")
      p = (field($0, "poster") == "true")
      mix = field($0, "video_mix") + 0
      nx = field($0, "video_next")
      nt = field($0, "video_next_time_ms") + 0
      hidden = field($0, "hidden")
      frames++
      if (hidden == "false") visible++
      if (v == "true" && !started) { started = 1 }
      if (started && hidden == "false" && v != "true") novid++
      if (started && hidden == "false" && p) post++
      if (started && g != lastg) {
        if (lastg != "" && t > lastt) { d = t - lastt; if (d > maxhold) maxhold = d }
        lastt = t; lastg = g
      }
      if (nx == "true") {
        if (!inb) { inb = 1; bs = t; bmin = nt; bmax = nt; bmid = 0; bgen = 0; bg0 = g }
        if (nt < bmin) bmin = nt
        if (nt > bmax) bmax = nt
        if (mix > 0 && mix < 1) bmid++
        if (g != bg0) { bg0 = g; bgen++ }
        be = t
      } else if (inb) {
        blends++
        if (bmid >= 1) blends_mid++
        if (bmin > nt_start_max) nt_start_max = bmin
        printf "  %s blend %d: %d..%d ms nt=%d..%d mid=%d gen_changes=%d\n",
          LABEL, blends, bs, be, bmin, bmax, bmid, bgen
        inb = 0
      }
    }
    END {
      printf "  %s summary: frames=%d visible=%d no_video=%d poster=%d blends=%d blends_mid=%d nt_start_max=%d maxhold=%d\n",
        LABEL, frames, visible, novid + 0, post + 0, blends + 0, blends_mid + 0, nt_start_max + 0, maxhold + 0
    }
  ' "$1"
}

# Check a run end to end. `want_ended` says whether the file must finish
# (`playback > 0`) or loop forever (`playback: 0`).
check_replay() { # log label min_repeats want_ended
  local log=$1 label=$2 min_repeats=$3 want_ended=$4
  grep -Eq "ERROR|video failed|could not decode|no video frames" "$log" && {
    grep -E "ERROR|video failed|could not decode|no video frames" "$log" | head -n 5 >&2
    fail "$label logged an error"
  }
  # The audio gate is applied once, at start. A repeat never re-gates the audio
  # (that would be a restart and a click).
  local gates
  gates="$(grep -c "audio gate applied" "$log" || true)"
  assert_le "$gates" 1 "$label re-applied the audio gate"

  # Log boundary table: every change, and whether both plays were moving.
  awk -v LABEL="$label" '
    /crossfade started/ {
      repeat = ""; out = ""; inb = ""
      for (i = 1; i <= NF; i++) {
        if ($i ~ /^repeat=/)      { sub(/^repeat=/, "", $i);      repeat = $i }
        if ($i ~ /^outgoing_ms=/) { sub(/^outgoing_ms=/, "", $i); out = $i }
        if ($i ~ /^incoming_ms=/) { sub(/^incoming_ms=/, "", $i); inb = $i }
      }
      n++
      printf "  %s boundary %d: repeat=%s outgoing_ms=%s incoming_ms=%s\n", LABEL, n, repeat, out, inb
      if (inb + 0 > 40) bad_in++
      if (repeat == "true" && (out + 0) < 2500) bad_out++
    }
    END { printf "  boundaries=%d bad_incoming=%d bad_outgoing=%d\n", n, bad_in + 0, bad_out + 0 }
  ' "$log" | tee "$work/$label-boundaries.txt"

  local bad_in bad_out
  bad_in="$(sed -n 's/.*bad_incoming=\([0-9]*\).*/\1/p' "$work/$label-boundaries.txt")"
  bad_out="$(sed -n 's/.*bad_outgoing=\([0-9]*\).*/\1/p' "$work/$label-boundaries.txt")"
  assert_eq "${bad_in:-x}" 0 "$label a blend started after the incoming play had moved"
  assert_eq "${bad_out:-x}" 0 "$label a repeat blended with the outgoing play already stopped"

  local summary
  summary="$(trace_summary "$log" "$label")"
  echo "$summary"
  local no_video poster blends blends_mid nt_start
  no_video="$(echo "$summary" | sed -n 's/.*no_video=\([0-9]*\).*/\1/p')"
  poster="$(echo "$summary" | sed -n 's/.* poster=\([0-9]*\).*/\1/p')"
  blends="$(echo "$summary" | sed -n 's/.*blends=\([0-9]*\).*/\1/p')"
  blends_mid="$(echo "$summary" | sed -n 's/.*blends_mid=\([0-9]*\).*/\1/p')"
  nt_start="$(echo "$summary" | sed -n 's/.*nt_start_max=\([0-9]*\).*/\1/p')"

  assert_eq "${no_video:-x}" 0 "$label showed a frame with no video after the first one"
  assert_eq "${poster:-x}" 0 "$label drew the poster after the first video frame"

  # The worker's own count is authoritative; the frame trace samples the UI and
  # can miss a blend on the software rasteriser, so it is only required to show
  # that at least one blend was actually drawn through its middle.
  local crossfades
  crossfades="$(grep -c "crossfade started" "$log" || true)"
  assert_ge "${crossfades:-0}" 2 "$label started too few crossfades"
  assert_ge "${blends:-0}" 1 "$label never drew a blend"
  assert_ge "${blends_mid:-0}" 1 "$label never blended through a mid-point (both plays moving)"
  # The replay's first frame is the file's first frame, not a stale one. The
  # authoritative check is `incoming_ms` in the log above; this is a second,
  # coarser one from the frame trace (the UI can miss the very start of a
  # blend on llvmpipe, so it allows up to one missed frame).
  assert_le "${nt_start:-999}" 400 "$label's replay started late in the file"

  local repeats switches
  repeats="$(grep "crossfade started" "$log" | grep -c "repeat=true" || true)"
  switches="$(grep "crossfade started" "$log" | grep -c "repeat=false" || true)"
  assert_ge "${repeats:-0}" "$min_repeats" "$label logged too few repeats"
  if [ "$want_ended" = 1 ]; then
    assert_ge "${switches:-0}" 1 "$label never advanced from one file to the next"
  fi

  # `ended` is sent exactly once per supervisor serial, even though each repeat
  # hands the same file to a new worker slot.
  awk -v LABEL="$label" '
    /qgreet_render::video::worker: video ended serial=/ {
      for (i = 1; i <= NF; i++)
        if ($i ~ /^serial=/) { sub(/^serial=/, "", $i); c[$i]++ }
    }
    END {
      bad = 0
      for (s in c) if (c[s] != 1) bad++
      printf "  %s ended serials=%d bad=%d\n", LABEL, length(c), bad
      exit !(bad == 0)
    }
  ' "$log" || fail "$label sent 'ended' more than once for a serial"

  if [ "$want_ended" = 1 ]; then
    local ended
    ended="$(grep -c "qgreet_render::video::worker: video ended serial=" "$log" || true)"
    assert_ge "${ended:-0}" 2 "$label did not finish advancing through serials"
  else
    local ended
    ended="$(grep -c "qgreet_render::video::worker: video ended serial=" "$log" || true)"
    assert_eq "${ended:-x}" 0 "$label ended a forever-looping file"
  fi

  local serials
  serials="$(grep -o "video started serial=[0-9]*" "$log" | sort -u | wc -l | tr -d ' ')"
  if [ "$want_ended" = 1 ]; then
    assert_ge "${serials:-0}" 2 "$label never advanced to a second serial"
  fi
  echo "  $label: repeats=$repeats switches=$switches crossfades=$crossfades serials=$serials gates=$gates"
}

run_replay "$work/replay-one.json" "$work/replay-one.log" 18
check_replay "$work/replay-one.log" one 2 1

run_replay "$work/replay-pair.json" "$work/replay-pair.log" 18
check_replay "$work/replay-pair.log" pair 2 1

run_replay "$work/replay-forever.json" "$work/replay-forever.log" 12
check_replay "$work/replay-forever.log" forever 2 0

echo "OK: repeats are seamless switches (no poster, no frozen repeat, first-frame replay, no audio re-gate)"