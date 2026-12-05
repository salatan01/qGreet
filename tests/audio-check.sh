#!/usr/bin/env bash
# Audio gate regression: the renderer must produce real, non-silent audio when
# the supervisor opens the gate.
#
#   tests/audio-check.sh
#
# The M6 silent-audio bug shipped because every check only looked at the gate
# log: the system volume changed, `audio gate applied` was logged, yet mpv had
# no audio output at all. This test watches the real PipeWire graph instead:
#
#   * it creates a temporary null sink (no sound on the owner's speakers);
#   * runs the real supervisor + renderer (headless compositor, llvmpipe) with
#     audio on and `QGREET_AUDIO_DEVICE` pointed at that sink;
#   * records the sink's monitor and asserts the output is non-silent;
#   * asserts an output stream existed and was running while playing;
#   * asserts there is no silence gap over 150 ms after the 400 ms ramp, over
#     several repeats/crossfades.
#
# `volume: null` so the test never touches the system sink. Needs the devShell
# (pipewire tools, jq, ffmpeg) and `just fixtures`. Skips (exit 0) when no
# PipeWire session is reachable, like the heavy-clip part of playback-quality.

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

for tool in jq pw-cli pw-cat pw-dump ffmpeg; do
  command -v "$tool" >/dev/null || skip "$tool is missing; run inside the devShell"
done
pw-dump >/dev/null 2>&1 || skip "no PipeWire session is reachable"
# scripts/headless.sh replaces XDG_RUNTIME_DIR with a private dir, which hides
# the real PipeWire socket from everything it runs (pw-dump: "Host is down",
# and mpv's PipeWire AO would silently fall back to the owner's default sink).
# PIPEWIRE_RUNTIME_DIR is checked first by the PipeWire client library, so
# pinning it lets the probe and the renderer reach the real (null) sink.
pipewire_runtime="${PIPEWIRE_RUNTIME_DIR:-${XDG_RUNTIME_DIR:-}}"
[ -n "$pipewire_runtime" ] || skip "neither PIPEWIRE_RUNTIME_DIR nor XDG_RUNTIME_DIR is set"
[ -x target/debug/qgreetd ] || fail "build qgreetd first"
[ -x target/debug/qgreet-render ] || fail "build qgreet-render first"
for clip in e_small f_small; do
  [ -f "fixtures/videos/$clip.mp4" ] || fail "run 'just fixtures' first"
done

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

# A null sink: real PipeWire route, no audible output.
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
ln -sf "$PWD/fixtures/videos/e_small.mp4" "$dir/"
ln -sf "$PWD/fixtures/videos/f_small.mp4" "$dir/"
config="$work/config.json"
cat > "$config" <<JSON
{
  "videoDirectory": ["$dir"],
  "mode": "sequential",
  "playback": 0,
  "audio": true,
  "volume": null,
  "poster": false,
  "showTitle": false,
  "hwdec": "no",
  "logLevel": "debug"
}
JSON

# Record the null sink's monitor. pw-cat writes the WAV header on exit.
pw-cat --record --target "$sink" --format s16 --rate 48000 --channels 2 \
  "$work/capture.wav" > "$work/record.log" 2>&1 &
rec_pid=$!
sleep 0.5

log="$work/run.log"
timeout 30s scripts/headless.sh --size 640x360 --after 0 -- \
  env -u QGREET_DRY_VOLUME QGREET_CONFIG="$config" \
  QGREET_AUDIO_DEVICE="pipewire/$sink" \
  PIPEWIRE_RUNTIME_DIR="$pipewire_runtime" \
  RUST_LOG="info,qgreet_render::video=debug" \
  XDG_STATE_HOME="$state" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
  bash -c '
    target/debug/qgreetd --windowed > "$1" 2>&1 &
    pid=$!
    sleep 5
    : > "$2"
    for _ in $(seq 1 24); do
      pw-dump 2>/dev/null | jq -r ".[] | select(.type==\"PipeWire:Interface:Node\")
        | select(.info.props[\"media.class\"]==\"Stream/Output/Audio\")
        | .info.state" >> "$2" || true
      sleep 0.25
    done
    sleep 1
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  ' _ "$log" "$work/streams.json" || true

kill -INT "$rec_pid" 2>/dev/null || true
wait "$rec_pid" 2>/dev/null || true
rec_pid=""

grep -q 'audio gate applied (400 ms ramp) enabled=true' "$log" ||
  { tail -30 "$log" >&2; fail "the audio gate was never applied"; }

# A real output stream existed and was driven while the video played. The bug
# shipped with *no* stream at all; a null AO consumes audio without ever
# touching PipeWire, so an absent node is the exact regression.
states="$(sort -u "$work/streams.json" 2>/dev/null | tr '\n' ' ')"
echo "pipewire output stream states sampled while playing: ${states:-<none>}"
[ -s "$work/streams.json" ] ||
  fail "the renderer opened no PipeWire output stream at all (states: ${states:-none})"
grep -qx running "$work/streams.json" ||
  fail "the output stream never ran (states: ${states:-none}); the gate opened but no audio was produced"

[ -s "$work/capture.wav" ] || fail "the null sink recorded nothing"
duration="$(ffmpeg -v error -i "$work/capture.wav" -f null - 2>&1 | grep -oE 'time=[0-9:.]+' | tail -1 || true)"
echo "recorded: $duration"

# Non-silent after the ramp (the fixture is a constant sine; muted or volume 0
# is digital silence). The null sink's monitor sits around -40 to -50 dBFS.
rms="$(ffmpeg -hide_banner -i "$work/capture.wav" \
  -af 'atrim=start=4,astats=metadata=1:reset=0' -f null - 2>&1 |
  grep -m1 'RMS level dB' | grep -oE -- '-?[0-9.]+$' || true)"
echo "audio RMS after the ramp: ${rms:-<none>} dBFS"
[ -n "$rms" ] || fail "could not measure the recorded audio"
awk -v r="$rms" 'BEGIN { exit !(r > -60) }' ||
  fail "audio is silent (RMS ${rms} dBFS <= -60): the gate opened but no sound reached the sink"

# Crossfades/repeats must not drop the sound. The tones are constant, so any
# gap over 150 ms after the ramp is a restart or a dead player.
if ffmpeg -hide_banner -i "$work/capture.wav" -ss 4 \
  -af 'silencedetect=noise=-60dB:d=0.15' -f null - 2>&1 |
  grep -q 'silence_start'; then
  ffmpeg -hide_banner -i "$work/capture.wav" -ss 4 \
    -af 'silencedetect=noise=-60dB:d=0.15' -f null - 2>&1 |
    grep -E 'silence_(start|end|duration)' >&2 || true
  fail "audio dropped out for over 150 ms across a repeat/crossfade"
fi

echo "PASS: real audio stream, non-silent capture, no gap over 150 ms"