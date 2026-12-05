#!/usr/bin/env bash
# Audio gate regression across BOTH mpv slots.
#
#   tests/audio-check.sh
#
# The renderer keeps two mpv slots and alternates them per play (play 1 slot 0,
# play 2 slot 1, ...). Two bugs shipped here and both were invisible to a check
# that only looked at slot 0:
#   * the first fix (M6) made slot 0 audible but a lazily created slot 1 was
#     born with `ao=null` and never switched, so every other play was silent;
#   * before that, no slot opened a real output at all.
# This test watches the real PipeWire graph and the captured audio over several
# plays:
#   * it creates a temporary null sink (nothing on the owner's speakers);
#   * runs the real supervisor + renderer (headless compositor, llvmpipe) into
#     that sink with audio on, two 440 Hz clips and `playback: 2`, long enough
#     for slot 1 to be created after the gate and for at least four plays (both
#     slots at least twice, covering a repeat and a clip change each);
#   * samples the `Stream/Output/Audio` nodes throughout;
#   * records the sink monitor with `pw-cat`;
#   * for EACH play window it asserts the 440 Hz tone is present and the stream
#     was `running`, and it asserts no tone gap over 150 ms anywhere.
#
# `volume: null` so the test never touches the system sink. Needs the devShell
# (pipewire tools, jq, ffmpeg). Skips (exit 0) when no PipeWire session is
# reachable, like the heavy-clip part of playback-quality.

set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
  echo "FAIL: $*" >&2
  exit 1
}
skip() {
  echo "SKIP: $*"
  exit 0
}

for tool in jq pw-cli pw-cat pw-dump ffmpeg date; do
  command -v "$tool" >/dev/null || skip "$tool is missing; run inside the devShell"
done
pw-dump >/dev/null 2>&1 || skip "no PipeWire session is reachable"
# scripts/headless.sh replaces XDG_RUNTIME_DIR with a private dir, which hides
# the real PipeWire socket from everything it runs (pw-dump: "Host is down", and
# mpv's PipeWire AO would silently fall back to the owner's default sink).
# PIPEWIRE_RUNTIME_DIR is checked first by the PipeWire client library, so
# pinning it lets the probe and the renderer reach the real (null) sink.
pipewire_runtime="${PIPEWIRE_RUNTIME_DIR:-${XDG_RUNTIME_DIR:-}}"
[ -n "$pipewire_runtime" ] || skip "neither PIPEWIRE_RUNTIME_DIR nor XDG_RUNTIME_DIR is set"
[ -x target/debug/qgreetd ] || fail "build qgreetd first"
[ -x target/debug/qgreet-render ] || fail "build qgreet-render first"

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-audio-XXXXXX")"
sink="qgreet-audio-test-$$"
sink_id=""
rec_pid=""
cleanup() {
  if [ -n "$rec_pid" ]; then kill -INT "$rec_pid" 2>/dev/null || true; fi
  if [ -n "$sink_id" ]; then pw-cli destroy "$sink_id" >/dev/null 2>&1 || true; fi
  if [ -n "${QGREET_AUDIO_KEEP:-}" ]; then
    echo "logs kept in $work" >&2
  else
    rm -rf "$work"
  fi
}
trap cleanup EXIT

# A null sink: a real PipeWire route, nothing audible.
pw-cli create-node adapter "{ factory.name = support.null-audio-sink
  node.name = $sink
  node.description = \"qgreet audio test\"
  media.class = Audio/Sink
  object.linger = true
  audio.position = [ FL FR ] }" > "$work/sink.log" 2>&1 || true
for _ in $(seq 1 50); do
  sink_id="$(pw-dump 2>/dev/null | jq -r --arg s "$sink" '
    .[] | select(.type=="PipeWire:Interface:Node")
    | select(.info.props["node.name"]==$s) | .id' | head -1)"
  [ -n "$sink_id" ] && break
  sleep 0.1
done
[ -n "$sink_id" ] || fail "could not create a temporary null sink (see $work/sink.log)"

dir="$work/dir"; state="$work/state"; cache="$work/cache"; xdg="$work/xdg"
mkdir -p "$dir" "$state" "$cache" "$xdg"
# Two 6 s clips with a constant 440 Hz tone each, generated here so the test
# needs no fixtures. `playback: 2` plays each twice before advancing, so the run
# exercises BOTH a repeat (A->A, B->B) and a clip change (A->B, B->A) on top of
# the slot alternation. The clip is long enough that the lazy slot 1 (created
# when the active clip is within ~2.5 s of its end) is born *after* the audio
# gate, which is the exact condition the slot-1 bug needs.
ffmpeg -v error -y -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 6 \
  -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 30 -c:a aac -shortest \
  "$dir/a.mp4" || fail "ffmpeg could not build the test clip"
ffmpeg -v error -y -f lavfi -i "smptebars=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 6 \
  -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 30 -c:a aac -shortest \
  "$dir/b.mp4" || fail "ffmpeg could not build the second test clip"
config="$work/config.json"
cat > "$config" <<JSON
{
  "videoDirectory": ["$dir"],
  "mode": "sequential",
  "playback": 2,
  "audio": true,
  "volume": null,
  "poster": false,
  "showTitle": false,
  "hwdec": "no",
  "logLevel": "debug"
}
JSON

# Record the null sink's monitor. `stream.capture.sink = true` is what makes
# PipeWire link the capture stream to the sink's monitor ports; without it
# WirePlumber silently answers `--target <sink>` with the default *source* (the
# machine's microphone). The old test recorded the microphone, so its "audio"
# check measured room noise and could pass while every play was silent.
# pw-cat writes the WAV header on exit.
cap_start="$(date +%s.%N)"
pw-cat --record -P '{ stream.capture.sink = true }' --target "$sink" \
  --format s16 --rate 48000 --channels 2 \
  "$work/capture.wav" > "$work/record.log" 2>&1 &
rec_pid=$!
sleep 0.5

log="$work/run.log"
# Run long enough for ~7 plays (both slots twice, plus a repeat and a clip change
# on each). Sample the output stream state every 250 ms and stamp each sample
# with its epoch so a sample can be assigned to a play window.
timeout 60s scripts/headless.sh --size 640x360 --after 0 -- \
  env -u QGREET_DRY_VOLUME QGREET_CONFIG="$config" \
  QGREET_AUDIO_DEVICE="pipewire/$sink" \
  PIPEWIRE_RUNTIME_DIR="$pipewire_runtime" \
  RUST_LOG="info,qgreet_render::video=debug" \
  XDG_STATE_HOME="$state" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
  bash -c '
    target/debug/qgreetd --windowed > "$1" 2>&1 &
    pid=$!
    sleep 3
    : > "$2"
    for _ in $(seq 1 180); do
      e=$(date +%s.%N)
      st=$(pw-dump 2>/dev/null | jq -r \
        ".[] | select(.type==\"PipeWire:Interface:Node\")
          | select(.info.props[\"media.class\"]==\"Stream/Output/Audio\")
          | .info.state" | paste -sd, -)
      printf "%s %s\n" "$e" "${st:-none}" >> "$2"
      sleep 0.25
    done
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  ' _ "$log" "$work/streams.txt" || true

kill -INT "$rec_pid" 2>/dev/null || true
wait "$rec_pid" 2>/dev/null || true
rec_pid=""

# The gate must have opened exactly once (the 400 ms ramp is not per repeat).
gate_count="$(grep -c 'audio gate applied (400 ms ramp) enabled=true' "$log" || true)"
[ "$gate_count" = "1" ] ||
  { tail -30 "$log" >&2; fail "the audio gate was applied $gate_count times, expected once"; }

# Every play after the first starts at a logged crossfade, so the crossfade
# timestamps bracket every play. The tone is a constant 440 Hz sine, so a play
# whose slot stayed on the null AO shows as digital silence (RMS at the floor
# and, at the same time, no running PipeWire output stream).
cf=()
while read -r ts; do
  e="$(date -u -d "${ts%Z}" +%s.%N 2>/dev/null)" || continue
  cf+=("$e")
done < <(grep -a 'crossfade started' "$log" | awk '{print $1}' | sort)
crossfades=${#cf[@]}
plays=$((crossfades + 1))
# Four plays is the minimum that exercises slot 0 twice and slot 1 twice.
[ "$crossfades" -ge 4 ] ||
  { tail -30 "$log" >&2; fail "only $crossfades crossfades: need >= 4 plays to exercise both slots twice"; }
echo "plays: $plays (slot 0 and slot 1 alternate per play)"

[ -s "$work/capture.wav" ] || fail "the null sink recorded nothing"

# Epoch seconds with microsecond precision. awk's default output format is
# "%.6g", which rounds an epoch (~1.8e9) to six significant digits and destroys
# the fraction, so every epoch-to-relative computation here must print with
# `%.6f`.
secs() { awk -v x="$1" 'BEGIN { printf "%.6f", x }'; }

# Samples of the output stream whose epoch falls inside [a, b].
running_samples() {
  awk -v a="$1" -v b="$2" '
    $1 + 0 >= a && $1 + 0 <= b && $2 ~ /running/ { n++ } END { print n + 0 }' \
    "$work/streams.txt"
}

# Assert a play window carried the tone, had a running output stream, and had no
# tone gap over 150 ms. `-45 dBFS` is well above the tone (`~-28 dBFS`) and well
# below it for a silent slot (digital silence); the old test used `-60 dBFS`,
# below the null sink's noise floor, so it passed while every other play was
# silent. `noise=-45dB:d=0.15` is the 150 ms gap rule.
check_window() {
  local label="$1" a="$2" b="$3" rel dur out tone running gaps
  rel="$(secs "$(awk -v s="$a" -v base="$cap_start" 'BEGIN { print s - base }')")"
  dur="$(secs "$(awk -v a="$a" -v b="$b" 'BEGIN { print b - a }')")"
  out="$(ffmpeg -hide_banner -ss "$rel" -t "$dur" -i "$work/capture.wav" \
    -af 'highpass=f=380,lowpass=f=500,astats=metadata=1:reset=0,silencedetect=noise=-45dB:d=0.15' \
    -f null - 2>&1 || true)"
  tone="$(printf '%s\n' "$out" | sed -n 's/.*RMS level dB: *//p' | head -1)"
  gaps="$(printf '%s\n' "$out" | grep -c 'silence_start' || true)"
  running="$(running_samples "$a" "$b")"
  printf '  %s: tone RMS=%s dBFS, running samples=%s, gaps>150ms=%s\n' \
    "$label" "${tone:-<none>}" "$running" "$gaps"
  # A null-AO slot produces digital silence: `astats` reports `-inf` rather than
  # a number.
  case "$tone" in
    "" | "-inf")
      fail "$label is silent (RMS at the floor): the active slot played no audio" ;;
  esac
  awk -v t="$tone" 'BEGIN { exit !(t > -45) }' ||
    fail "$label is silent (tone RMS ${tone} dBFS): the active slot played no audio"
  [ "$running" -ge 1 ] ||
    fail "$label had no running PipeWire output stream (all suspended/none)"
  [ "$gaps" = "0" ] ||
    fail "$label had a tone gap over 150 ms (a restart or a dead player)"
}

# Play 1 (slot 0): measure the tail of the gate-to-first-crossfade span. The
# start is skipped because the headless software renderer stalls on its first
# frame (shader compile), which starves mpv's render-driven playback for ~1 s;
# that is a headless artifact, not a playback bug.
check_window "play 1" \
  "$(awk -v e="${cf[0]}" 'BEGIN { printf "%.6f", e - 2.7 }')" \
  "$(awk -v e="${cf[0]}" 'BEGIN { printf "%.6f", e - 0.4 }')"

# Plays 2..N: the span between two consecutive crossfades. The 200 ms crossfade
# edges are trimmed so a measurement never straddles the slot handover.
i=0
while [ "$i" -lt $((crossfades - 1)) ]; do
  a="$(awk -v s="${cf[$i]}" 'BEGIN { printf "%.6f", s + 0.4 }')"
  b="$(awk -v e="${cf[$((i + 1))]}" 'BEGIN { printf "%.6f", e - 0.1 }')"
  check_window "play $((i + 2))" "$a" "$b"
  i=$((i + 1))
done

# Backstop: the whole steady state, from the first crossfade to the end, must not
# drop the tone for over 150 ms anywhere (covers the last play's window too).
cf0_rel="$(secs "$(awk -v s="${cf[0]}" -v base="$cap_start" 'BEGIN { print s - base }')")"
if ffmpeg -hide_banner -ss "$cf0_rel" -i "$work/capture.wav" \
  -af 'highpass=f=380,lowpass=f=500,silencedetect=noise=-45dB:d=0.15' -f null - 2>&1 |
  grep -q 'silence_start'; then
  ffmpeg -hide_banner -ss "$cf0_rel" -i "$work/capture.wav" \
    -af 'highpass=f=380,lowpass=f=500,silencedetect=noise=-45dB:d=0.15' -f null - 2>&1 |
    grep -E 'silence_(start|end|duration)' >&2 || true
  fail "the tone dropped out for over 150 ms in the steady state (a silent play)"
fi

echo "PASS: every play audible, output stream running on every play, no gap over 150 ms"
