#!/usr/bin/env bash
# Late-output audio regression (docs/FAILURES.md: "no output at boot / late
# output" + "greeter video silent after a late output").
#
# At a real boot the compositor has no output for several seconds, so the
# renderer defers EGL/mpv until one appears (item 3). The supervisor, meanwhile,
# sends its config and its `audio { enabled: true }` gate as soon as it can -
# before mpv exists. The renderer used to drop those messages because it only
# forwarded them to an existing `Video`, so mpv was born on `ao=null` with the
# gate closed and the greeter played its video *silently* (the volume was still
# applied at unlock, because that path is the supervisor's).
#
# This runs the real supervisor + renderer against headless sway with ZERO
# outputs, brings one up after a delay, and asserts the gate opened anyway:
#   * the audio gate is applied exactly once (`audio gate applied ... enabled=true`);
#   * an mpv `Stream/Output/Audio` node is observed `running` after the output;
#   * the recorded null-sink monitor carries the 440 Hz tone (above the floor).
#
# `volume: null` so the test never touches the system sink, and everything is
# routed to a temporary null sink (nothing on the owner's speakers). Skips
# (exit 0) when the devShell tools or a PipeWire session are unavailable.

set -euo pipefail
cd "$(dirname "$0")/.."

fail() { echo "FAIL: $*" >&2; exit 1; }
skip() { echo "SKIP: $*"; exit 0; }

for tool in jq pw-cli pw-cat pw-dump ffmpeg date wtype sway swaymsg; do
  command -v "$tool" >/dev/null || skip "$tool is missing; run inside the devShell"
done
pw-dump >/dev/null 2>&1 || skip "no PipeWire session is reachable"
# scripts/headless.sh replaces XDG_RUNTIME_DIR with a private dir, which hides
# the real PipeWire socket. PIPEWIRE_RUNTIME_DIR is checked first by the PipeWire
# client library, so pinning it lets the probe, mpv and pw-cat reach the sink.
pipewire_runtime="${PIPEWIRE_RUNTIME_DIR:-${XDG_RUNTIME_DIR:-}}"
[ -n "$pipewire_runtime" ] || skip "neither PIPEWIRE_RUNTIME_DIR nor XDG_RUNTIME_DIR is set"
[ -x target/debug/qgreetd ] || fail "build qgreetd first"
[ -x target/debug/qgreet-render ] || fail "build qgreet-render first"

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-late-audio-XXXXXX")"
sink="qgreet-late-audio-$$"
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
  node.description = \"qgreet late audio test\"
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
# An 8 s loop with a constant 440 Hz tone. `playback: 0` loops for ever, so once
# the late output appears the tone is steady to the end of the run.
ffmpeg -v error -y -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 8 \
  -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 30 -c:a aac -shortest \
  "$dir/a.mp4" || fail "ffmpeg could not build the test clip"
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

# Record the null sink's monitor (`stream.capture.sink = true` is what links the
# capture to the sink; without it WirePlumber silently records the microphone).
cap_start="$(date +%s.%N)"
pw-cat --record -P '{ stream.capture.sink = true }' --target "$sink" \
  --format s16 --rate 48000 --channels 2 \
  "$work/capture.wav" > "$work/record.log" 2>&1 &
rec_pid=$!
sleep 0.5

log="$work/run.log"
# 0 outputs, one brought up after 6 s. headless sway has no seat device; hold a
# virtual keyboard *inside the compositor's environment* so the renderer (a
# layer-shell surface here, not `--windowed`) sees a seat and does not fail open
# with NoInput at 5 s. Sample mpv's output node state every 250 ms.
timeout 45s scripts/headless.sh --size 640x360 --outputs 0 --late-output 6 -- \
  env -u QGREET_DRY_VOLUME QGREET_CONFIG="$config" \
  QGREET_AUDIO_DEVICE="pipewire/$sink" \
  PIPEWIRE_RUNTIME_DIR="$pipewire_runtime" \
  RUST_LOG="info,qgreet_render::video=debug" \
  XDG_STATE_HOME="$state" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
  bash -c '
    wtype -d 60000 -k a >/dev/null 2>&1 &
    target/debug/qgreetd > "$1" 2>&1 &
    pid=$!
    sleep 2
    : > "$2"
    for _ in $(seq 1 140); do
      e=$(date +%s.%N)
      st=$(pw-dump 2>/dev/null | jq -r \
        ".[] | select(.type==\"PipeWire:Interface:Node\")
          | select(.info.props[\"media.class\"]==\"Stream/Output/Audio\")
          | select((.info.props[\"application.name\"]//\"\") as \$a | \$a==\"mpv\" or \$a==\"libmpv\")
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

# 1. The gate must have opened exactly once despite the late output. Before the
#    fix this was 0 (the message was dropped before mpv existed).
gate_count="$(grep -c 'audio gate applied (400 ms ramp) enabled=true' "$log" || true)"
[ "$gate_count" = "1" ] ||
  { tail -40 "$log" >&2; fail "the audio gate was applied $gate_count times, expected once (late output dropped it?)"; }

# 2. The deferral still happened (the output was late) and EGL waited for it.
grep -q "EGL created after the compositor had an output" "$log" ||
  { tail -40 "$log" >&2; fail "EGL was not deferred until the late output existed"; }

# 3. An mpv output stream must be running at some point after the gate.
running="$(grep -c 'running' "$work/streams.txt" || true)"
[ "$running" -ge 1 ] ||
  { tail -40 "$log" >&2; cat "$work/streams.txt" >&2; fail "no running mpv output stream: the gate opened but no audio left mpv"; }
echo "mpv running output-stream samples: $running"

# 4. The sink monitor must carry the 440 Hz tone. `-45 dBFS` is well above the
#    tone (~-28 dBFS) and well below it for digital silence (no AO => -inf).
[ -s "$work/capture.wav" ] || fail "the null sink recorded nothing"
out="$(ffmpeg -hide_banner -i "$work/capture.wav" \
  -af 'highpass=f=380,lowpass=f=500,volumedetect' -f null - 2>&1 || true)"
max="$(printf '%s\n' "$out" | sed -n 's/.*max_volume: *\([^ ]*\).*/\1/p' | head -1)"
echo "captured tone max_volume: ${max:-<none>} dBFS"
case "$max" in
  "" | "-inf") fail "the capture was silent: the late-output video played no audio" ;;
esac
awk -v m="$max" 'BEGIN { exit !(m > -45) }' ||
  fail "the capture was silent (max ${max} dBFS): the late-output video played no audio"

echo "PASS: late output still applies the audio gate once, opens an mpv stream and plays a tone"
