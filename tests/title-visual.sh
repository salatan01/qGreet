#!/usr/bin/env bash
# Title pixel evidence (pre-M6 UI pass).
#
#   tests/title-visual.sh [--screens DIR]
#
# Renders the same lossless single-frame video twice in the headless compositor,
# once with `--no-title` and once with the title on, at scale 1 and 1.25. The
# title is a separate scene layer, so every pixel outside the title bounds and
# the card must stay bit-identical between the two runs; inside the title bounds
# the titled run must differ. The output uses a long filename so the screenshot
# also shows the 40 %-width ellipsis.
#
# With `--screens DIR`, writes the four stable screenshots into DIR (normally
# docs/screens). Needs ffmpeg, grim and ImageMagick (devShell).

set -euo pipefail
cd "$(dirname "$0")/.."

screens=""
while [ $# -gt 0 ]; do
  case "$1" in
    --screens) screens="$2"; shift 2 ;;
    -h|--help) sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "title-visual.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done

for tool in ffmpeg grim magick; do
  command -v "$tool" >/dev/null || {
    echo "title-visual.sh: $tool is missing; run inside the devShell" >&2
    exit 2
  }
done
[ -x target/debug/qgreet-render ] || {
  echo "title-visual.sh: build the renderer first (cargo build -p qgreet-render)" >&2
  exit 2
}
[ -f fixtures/videos/d_checker.mp4 ] || {
  echo "title-visual.sh: run 'just fixtures' first" >&2
  exit 2
}

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-title-XXXXXX")"
trap 'rm -rf "$work"' EXIT

ffmpeg -v error -y -i fixtures/videos/d_checker.mp4 -frames:v 1 "$work/frame.png"
ffmpeg -v error -y -loop 1 -i "$work/frame.png" -t 2 -r 30 \
  -c:v libx264 -preset veryfast -qp 0 -pix_fmt yuv420p \
  "$work/A_quiet_morning_by_the_lake_with_a_very_long_name_that_should_be_ellipsized_because_the_title_must_never_occupy_more_than_forty_percent_of_the_output_width_test.mp4"

export QGREET_TITLE_WORK="$work"

# Run both variants inside one compositor per scale. The 1.25 output is 1600x900
# so the 1280x720 logical window has a native 1.25 buffer (no overscan).
#
# Mask coordinates are screenshot pixels (y grows down). They cover the title
# bounds (bottom-left, 0.03*height margin, 40 % width) and the card bottom-right,
# with enough slack for the soft shadow. Outside them only the video is visible.
run_scale() {
  local size=$1 scale=$2 suffix=$3 title_mask=$4 card_mask=$5
  QGREET_TITLE_SIZE="$size" QGREET_TITLE_SCALE="$scale" \
  QGREET_TITLE_SUFFIX="$suffix" QGREET_TITLE_MASK="$title_mask" \
  QGREET_CARD_MASK="$card_mask" \
  scripts/headless.sh --size "$size" --after 0 -- bash -c '
    set -euo pipefail
    work="$QGREET_TITLE_WORK"
    if [ "$QGREET_TITLE_SCALE" != "1" ]; then
      swaymsg output HEADLESS-1 scale "$QGREET_TITLE_SCALE" >/dev/null
    fi
    cap() { # out, extra flags
      local out=$1 extra=${2:-}
      # shellcheck disable=SC2086
      target/debug/qgreet-render --windowed --video "$work"/A_quiet_*.mp4 --loops 100 $extra \
        > "$work/$(basename "$out").log" 2>&1 &
      local pid=$!
      sleep 6
      grim "$out"
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    }
    cap "$work/title-$QGREET_TITLE_SUFFIX.png"
    cap "$work/notitle-$QGREET_TITLE_SUFFIX.png" --no-title
  '
}

run_scale 1280x720 1 1x "rectangle 0,640 620,719" "rectangle 900,430 1279,719"
run_scale 1600x900 1.25 125 "rectangle 0,800 760,899" "rectangle 1120,540 1599,899"

# Compare each pair: outside the title+card masks must be bit-identical, inside
# the title mask must have changed.
check_pair() {
  local suffix=$1 title_crop=$2 title_mask=$3 card_mask=$4
  local title="$work/title-$suffix.png" notitle="$work/notitle-$suffix.png"
  [ -s "$title" ] && [ -s "$notitle" ] || {
    echo "FAIL: $suffix capture missing" >&2
    return 1
  }
  magick "$title" "$notitle" -compose difference -composite "$work/diff-$suffix.png"
  magick "$work/diff-$suffix.png" \
    -fill black -draw "$title_mask" -draw "$card_mask" "$work/masked-$suffix.png"
  local outside
  outside="$(magick "$work/masked-$suffix.png" -format "%[fx:maxima]" info:)"
  if [ "$outside" != "0" ]; then
    echo "FAIL: $suffix pixels outside the title/card differ (max $outside); see $work/diff-$suffix.png" >&2
    return 1
  fi
  local inside
  inside="$(magick "$work/diff-$suffix.png" -crop "$title_crop" +repage -format "%[fx:mean]" info:)"
  awk -v v="$inside" -v s="$suffix" 'BEGIN {
    if (v <= 0) { print "FAIL: the " s " title region is identical to the no-title run"; exit 1 }
    printf "PASS %s: outside title+card max difference 0; title region mean difference %.4f\n", s, v;
  }'
  if ! grep -q "dev visual flags active no_ui=false no_blur=false no_title=true" "$work/notitle-$suffix.png.log"; then
    echo "FAIL: $suffix --no-title run did not activate the flag" >&2
    return 1
  fi
}

check_pair 1x "620x79+0+640" "rectangle 0,640 620,719" "rectangle 900,430 1279,719"
check_pair 125 "760x99+0+800" "rectangle 0,800 760,899" "rectangle 1120,540 1599,899"

if [ -n "$screens" ]; then
  mkdir -p "$screens"
  cp "$work/title-1x.png" "$screens/title-1x.png"
  cp "$work/notitle-1x.png" "$screens/title-1x-no-title.png"
  cp "$work/title-125.png" "$screens/title-1.25.png"
  cp "$work/notitle-125.png" "$screens/title-1.25-no-title.png"
  echo "screens written to $screens"
fi
