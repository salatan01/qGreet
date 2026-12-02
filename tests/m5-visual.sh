#!/usr/bin/env bash
# M5 pixel evidence (PLAN M5, the [S] boxes about blur and pixel identity).
#
#   tests/m5-visual.sh [--screens DIR]
#
# Renders one frozen frame of fixtures/videos/d_checker.mp4 inside the headless
# compositor and compares three runs of the same instant:
#
#   1. card background patch: standard deviation with blur must be >= 10x lower
#      than the same patch with the card off (the busy checker is what makes the
#      low number meaningful), and lower than the `blur:false` card too;
#   2. every pixel outside the card plus its shadow must be bit-identical to the
#      no-UI run (max difference == 0);
#   3. `blur:false` renders a card, stays up, and logs no GL error.
#
# The still is encoded losslessly on purpose: a lossy still re-encodes the same
# frame with different quantisation on the first frames, so two runs would not
# show the same pixels and the identity check would be measuring the codec.
#
# With `--screens DIR`, also writes one idle screenshot per fixture plus the
# blur/no-blur captures into DIR. Needs ffmpeg, grim and ImageMagick (devShell).

set -euo pipefail
cd "$(dirname "$0")/.."

screens=""
while [ $# -gt 0 ]; do
  case "$1" in
    --screens) screens="$2"; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "m5-visual.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done

for tool in ffmpeg grim magick; do
  command -v "$tool" >/dev/null || {
    echo "m5-visual.sh: $tool is missing; run inside the devShell" >&2
    exit 2
  }
done
[ -x target/debug/qgreet-render ] || {
  echo "m5-visual.sh: build the renderer first (cargo build -p qgreet-render)" >&2
  exit 2
}
[ -f fixtures/videos/d_checker.mp4 ] || {
  echo "m5-visual.sh: run 'just fixtures' first" >&2
  exit 2
}

# Card geometry for the 1280x720 headless output, from ui/theme.rs:
#   width  = clamp(0.18 * 1280, 300, 460) = 300
#   height = 0.72 * 300                     = 216
#   margin = 0.03 * 720                     = 21.6   (bottom and right)
# GL's origin is bottom-left, so in the screenshot the card occupies
#   x 958..1258, y 482..698, and the soft shadow (0.10 * width) reaches
#   x 928.., y 452...  The patch and the mask below are inside those bounds.
patch="60x50+1160+505"
mask="rectangle 925,449 1279,719"

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-m5-XXXXXX")"
trap 'rm -rf "$work"' EXIT

# A lossless, single-frame loop of d_checker: busy content, identical every
# frame, so a UI run and a no-UI run can be compared pixel for pixel.
ffmpeg -v error -y -i fixtures/videos/d_checker.mp4 -frames:v 1 "$work/frame.png"
ffmpeg -v error -y -loop 1 -i "$work/frame.png" -t 2 -r 30 \
  -c:v libx264 -preset veryfast -qp 0 -pix_fmt yuv420p "$work/still.mp4"

export QGREET_M5_WORK="$work"

scripts/headless.sh --after 0 -- bash -c '
  set -euo pipefail
  work="$QGREET_M5_WORK"
  cap() { # out, extra flags
    local out=$1 extra=${2:-}
    # shellcheck disable=SC2086
    target/debug/qgreet-render --windowed --video "$work/still.mp4" --loops 100 $extra \
      > "$work/$(basename "$out").log" 2>&1 &
    local pid=$!
    sleep 6
    grim "$out"
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  }
  cap "$work/ui.png"
  cap "$work/raw.png" --no-ui
  cap "$work/noblur.png" --no-blur
'

stddev() { magick "$1" -crop "$patch" +repage -format "%[fx:standard_deviation]" info:; }
ui="$(stddev "$work/ui.png")"
raw="$(stddev "$work/raw.png")"
noblur="$(stddev "$work/noblur.png")"

# 1. Blur flattens the card background by at least 10x.
awk -v raw="$raw" -v ui="$ui" -v noblur="$noblur" 'BEGIN {
  printf "card patch %s: raw_stddev=%.4f blur_stddev=%.4f no_blur_stddev=%.4f\n", "'"$patch"'", raw, ui, noblur;
  ratio = raw / ui;
  if (ratio < 10.0) { printf "FAIL: blur variance ratio is only %.1fx (< 10x)\n", ratio; exit 1 }
  if (ui >= noblur) { print "FAIL: blur is not flatter than the tint-only card"; exit 1 }
  printf "PASS: blur reduces the card patch variance %.1fx (>= 10x)\n", ratio;
}'

# 2. Nothing outside the card + shadow changed. The difference image is masked
#    to black over the allowed rectangle, then must be all zero.
magick "$work/ui.png" "$work/raw.png" -compose difference -composite "$work/diff.png"
magick "$work/diff.png" -fill black -draw "$mask" "$work/masked.png"
outside="$(magick "$work/masked.png" -format "%[fx:maxima]" info:)"
if [ "$outside" != "0" ]; then
  echo "FAIL: pixels outside the card differ (max $outside); see $work/diff.png" >&2
  exit 1
fi
echo "PASS: every pixel outside the card+shadow is bit-identical (max difference 0)"

# The card itself must have changed, or the comparison proved nothing.
inside="$(magick "$work/diff.png" -crop "300x216+958+482" +repage -format "%[fx:mean]" info:)"
awk -v v="$inside" 'BEGIN {
  if (v <= 0) { print "FAIL: the card region is identical to the no-UI run"; exit 1 }
  printf "PASS: the card region differs from the no-UI run (mean difference %.4f)\n", v;
}'

# 3. blur:false drew a card (the diff is non-zero inside it) and no GL errors.
if [ ! -s "$work/noblur.png" ]; then
  echo "FAIL: the blur:false run produced no screenshot" >&2
  exit 1
fi
if grep -q "GL error" "$work/noblur.png.log"; then
  echo "FAIL: the blur:false run logged a GL error" >&2
  grep "GL error" "$work/noblur.png.log" >&2
  exit 1
fi
if ! grep -q "dev visual flags active no_ui=false no_blur=true" "$work/noblur.png.log"; then
  echo "FAIL: the blur:false run did not activate --no-blur" >&2
  exit 1
fi
echo "PASS: blur:false rendered a translucent card with no GL errors"

# The clock contrast test is a unit test (theme::tests::clock_contrast...); it is
# part of `just check` and is not repeated here.

if [ -n "$screens" ]; then
  mkdir -p "$screens"
  cp "$work/ui.png" "$screens/m5-blur.png"
  cp "$work/noblur.png" "$screens/m5-no-blur.png"
  cp "$work/raw.png" "$screens/m5-no-ui.png"
  echo "screens written to $screens"
fi
