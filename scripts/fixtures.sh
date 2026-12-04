#!/usr/bin/env bash
# Generates small deterministic test videos into fixtures/videos (gitignored).
# Needs ffmpeg (provided by the devShell). Safe to re-run.
set -euo pipefail
out="${1:-$(dirname "$0")/../fixtures/videos}"
mkdir -p "$out"
gen() { # name, lavfi source, seconds
  [ -f "$out/$1.mp4" ] && return 0
  ffmpeg -v error -y -f lavfi -i "$2" -f lavfi -i "sine=frequency=${4:-440}:sample_rate=48000" \
    -t "$3" -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 30 -c:a aac -shortest "$out/$1.mp4"
}
gen a_testsrc   "testsrc2=size=1920x1080:rate=30"        3 440
gen b_bars      "smptehdbars=size=1920x1080:rate=30"     3 660
gen c_gradient  "gradients=size=1920x1080:rate=30:speed=0.01" 3 330
gen d_checker   "testsrc=size=1280x720:rate=30"          3 880      # busy: proves the blur
# two 640x360 clips: small enough that the headless (llvmpipe) rig can run both
# players at once, for the replay/crossfade boundary checks
gen e_small     "testsrc2=size=640x360:rate=30"          3 440
gen f_small     "smptehdbars=size=640x360:rate=30"       3 660
# the same content at three frame rates, for the pacing/continuity check: the
# test derives every threshold from these files' real fps (read from mpv), never
# a hard-coded 60 Hz. 3 s and small, so the headless (llvmpipe) rig gets through
# several plays of each in the test's wall-clock window.
gen g_24fps     "testsrc2=size=640x360:rate=24"          3 220
gen h_30fps     "testsrc2=size=640x360:rate=30"          3 330
gen i_60fps     "testsrc2=size=640x360:rate=60"          3 550
# deliberately broken / odd inputs for failure tests
printf 'not a video' > "$out/zz_corrupt.mp4"
: > "$out/zz_empty.mkv"
echo "fixtures in $out"
