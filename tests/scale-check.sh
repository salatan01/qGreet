#!/usr/bin/env bash
# Output-scale matrix (docs/ARCHITECTURE.md section 5, docs/VERIFY-ON-HARDWARE.md).
#
#   tests/scale-check.sh
#
# Plays a real 1920x1080 clip through the shipping layer-shell greeter on a
# headless compositor at every output scale the owner asked about
# (1.0, 1.25, 1.5, 2.0) and at two output sizes (1920x1080, 2560x1440). For
# each case it verifies that the renderer survives, presents a first frame,
# renders at the compositor's scale and keeps the video FBO at the source size
# (native pixels, not the fallback), that grim captures a buffer equal to the
# physical output size, and that no panic or EGL failure was logged. It then
# changes the scale mid-run (1.25 -> 1.0) and runs two outputs with different
# scales (1.0 and 1.5).
#
# Needs the devShell (sway with fractional-scale, grim, jq, ImageMagick) and a
# real GPU; llvmpipe is far too slow for 2560x1440 at 60 fps and is skipped.

set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

for tool in ffmpeg grim jq magick awk timeout; do
  command -v "$tool" >/dev/null || fail "$tool is missing; run inside the devShell"
done
[ -x target/debug/qgreet-render ] || fail "build qgreet-render first"

if ! ls /dev/dri/renderD* >/dev/null 2>&1; then
  echo "SKIP: no /dev/dri render node; the scale matrix needs the real GPU" >&2
  exit 0
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-scale-XXXXXX")"
trap 'if [ -n "${QGREET_SCALE_KEEP:-}" ]; then echo "logs kept in $work" >&2; else rm -rf "$work"; fi' EXIT
mkdir -p "$work/cache"

# A real 1080p frame (the native size the FBO must keep) when the owner's clip
# is present; otherwise a synthetic testsrc2 frame at the same size.
heavy="${QGREET_HEAVY_CLIP:-$HOME/qSets/qGreet/shinano_sway.mp4}"
if [ -f "$heavy" ]; then
  ffmpeg -v error -y -ss 7 -i "$heavy" -frames:v 1 "$work/frame.png"
  echo "source: a real frame of $(basename "$heavy")"
else
  ffmpeg -v error -y -f lavfi -i "testsrc2=size=1920x1080:rate=30" -frames:v 1 "$work/frame.png"
  echo "source: synthetic testsrc2 (no heavy clip at $heavy)"
fi
ffmpeg -v error -y -loop 1 -i "$work/frame.png" -t 5 -r 60 \
  -c:v libx264 -preset veryfast -qp 0 -pix_fmt yuv420p "$work/still.mp4"
clip="$work/still.mp4"

# One layer-shell run; grim captures the output 3 s in, in the foreground so
# the file is complete. A headless sway seat has no keyboard capability, so the
# greeter fails open after its 5 s grace — the capture is inside that window.
run_case() { # size scale png log
  local size=$1 scale=$2 png=$3 log=$4
  timeout 25s scripts/headless.sh --gpu --size "$size" --scale "$scale" -- \
    env -u JOURNAL_STREAM QGREET_DRY_VOLUME=1 \
    RUST_LOG="info,qgreet_render::wl=debug,qgreet_render::video=debug" \
    XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache" \
    bash -c '
      target/debug/qgreet-render --video "$1" --loops 0 --cache-dir "$2" > "$3" 2>&1 &
      p=$!
      sleep 3
      grim "$4"
      sleep 1
      kill "$p" 2>/dev/null || true
      wait "$p" 2>/dev/null || true
    ' _ "$clip" "$work/cache" "$log" "$png" || true
}

check_log() { # log label expected_scale
  local log=$1 label=$2 expected=$3
  grep -q "first frame presented" "$log" || fail "$label: no frame was presented"
  if grep -qiE "panic|EGL draw failed|renderer failed" "$log"; then
    fail "$label: the renderer logged a panic or draw failure"
  fi
  grep -q "FBO pair created width=1920 height=1080" "$log" ||
    fail "$label: the video FBO was not the native 1920x1080"
  grep -q "scale=$expected" "$log" ||
    fail "$label: no frame rendered at scale $expected (saw $(grep -o 'scale=[0-9.]*' "$log" | sort -u | tr '\n' ' '))"
}

echo "scale matrix (layer-shell, real GPU)"
for size in 1920x1080 2560x1440; do
  for scale in 1.0 1.25 1.5 2.0; do
    label="$size@$scale"
    png="$work/shot-$size-$scale.png"
    log="$work/run-$size-$scale.log"
    run_case "$size" "$scale" "$png" "$log"
    check_log "$log" "$label" "$scale"
    [ -f "$png" ] || fail "$label: no screenshot was captured"
    gotten="$(magick identify -format '%wx%h' "$png")"
    [ "$gotten" = "$size" ] || fail "$label: the output buffer is $gotten, expected $size"
    if [ "$scale" != "1.0" ]; then
      grep -q "preferred fractional scale factor=$scale" "$log" ||
        fail "$label: the compositor's fractional scale $scale was not observed"
    fi
    echo "  $label: buffer $gotten, FBO 1920x1080 native, screenshot $png"
  done
done
echo "PASS: every output scale survives with a native-size video FBO at the physical buffer size"

echo
echo "mid-run scale change 1.25 -> 1.0"
mlog="$work/mid.log"
timeout 25s scripts/headless.sh --gpu --size 1920x1080 --scale 1.25 -- \
  env -u JOURNAL_STREAM QGREET_DRY_VOLUME=1 \
  RUST_LOG="info,qgreet_render::wl=debug,qgreet_render::video=debug" \
  XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache" \
  bash -c '
    target/debug/qgreet-render --video "$1" --loops 0 --cache-dir "$2" > "$3" 2>&1 &
    p=$!
    sleep 2
    swaymsg output "*" scale 1.0 >/dev/null 2>&1 || true
    sleep 2
    grim "$4"
    sleep 1
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  ' _ "$clip" "$work/cache" "$mlog" "$work/mid.png" || true
grep -q "scale=1.25" "$mlog" || fail "mid-run change: never rendered at the initial scale 1.25"
grep -q "scale=1.0" "$mlog" || fail "mid-run change: never followed the output to scale 1.0"
grep -qiE "panic|EGL draw failed" "$mlog" && fail "mid-run change: a panic or draw failure was logged"
msize="$(magick identify -format '%wx%h' "$work/mid.png")"
[ "$msize" = "1920x1080" ] || fail "mid-run change: the output buffer is $msize, expected 1920x1080"
echo "  rendered at 1.25 then 1.0, buffer $msize (screenshot $work/mid.png)"

echo
echo "two outputs with different scales (1.0 and 1.5)"
tlog="$work/two.log"
timeout 30s scripts/headless.sh --gpu --outputs 2 --size 1920x1080 --after 3 -- \
  env -u JOURNAL_STREAM QGREET_DRY_VOLUME=1 \
  RUST_LOG="info,qgreet_render::wl=debug,qgreet_render::video=debug" \
  XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache" \
  bash -c '
    outs="$(swaymsg -t get_outputs -r | jq -r ".[].name" | tr "\n" " ")"
    first="$(echo "$outs" | awk "{print \$1}")"
    second="$(echo "$outs" | awk "{print \$2}")"
    [ -n "$second" ] || { echo "only one output: $outs" >&2; exit 3; }
    swaymsg output "$first" scale 1.0 >/dev/null 2>&1
    swaymsg output "$second" scale 1.5 >/dev/null 2>&1
    target/debug/qgreet-render --video "$1" --loops 0 --cache-dir "$2" > "$3" 2>&1 &
    p=$!
    sleep 3
    grim -o "$first" "$4" 2>/dev/null || true
    grim -o "$second" "$5" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  ' _ "$clip" "$work/cache" "$tlog" "$work/two-a.png" "$work/two-b.png" || true
grep -q "preferred fractional scale factor=1.5" "$tlog" ||
  fail "two outputs: the 1.5 output was not observed"
grep -q "scale=1.0" "$tlog" || fail "two outputs: nothing rendered at scale 1.0"
grep -q "scale=1.5" "$tlog" || fail "two outputs: nothing rendered at scale 1.5"
grep -qiE "panic|EGL draw failed" "$tlog" && fail "two outputs: a panic or draw failure was logged"
for png in "$work/two-a.png" "$work/two-b.png"; do
  [ -f "$png" ] || fail "two outputs: $png was not captured"
  [ "$(magick identify -format '%wx%h' "$png")" = "1920x1080" ] || fail "two outputs: $png is not a full output"
done
echo "  two panes rendered at 1.0 and 1.5 (screenshots $work/two-a.png, $work/two-b.png)"

echo
echo "PASS: scale matrix, mid-run scale change and two mixed-scale outputs"
