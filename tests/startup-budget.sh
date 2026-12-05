#!/usr/bin/env bash
# Startup budget regression: the first compositor swap and the first live video.
#
#   tests/startup-budget.sh                 # run supervised headless-GPU sessions
#   tests/startup-budget.sh TRACE.log A.pam # check an existing run
#   tests/startup-budget.sh --selftest      # check the checker against fixtures
#
# Two separate budgets (`docs/superpowers/specs/2026-12-05-startup-critical-path-design.md`):
#
#   * first compositor swap  <= 150 ms from renderer start, and it is one solid
#     dark frame: no gradient, card, poster, still or video. The metric is the
#     renderer's own start (`first_frame_ms`, `docs/ARCHITECTURE.md` section 7),
#     matching `docs/PERF.md`; the shared-clock `t_ms` is reported next to it.
#   * first live video       <= the configured regression cap (best accepted
#     measurement + 50 ms). Unset means report only.
#
# The clean first frame is proved from the real framebuffer, not a log label: the
# renderer writes the first committed frame as an RGBA PAM
# (`QGREET_CAPTURE_FIRST_FRAME`), and this script reads its pixels back. The first
# `frame trace` line is also checked for forbidden poster/video flags, and `slot 1`
# must not appear until the first live frame has held at least the warm-up floor
# (`WARM_SLOT1_FLOOR`, 500 ms in `qgreet-render`).
#
# Timing is enforced on the BEST of N runs (default 5): the headless compositor's
# configure round-trip alone swings by hundreds of milliseconds with machine load
# (observed 45-320 ms), so a single run is not a stable gate. The non-timing
# checks (pixels, flags, deferral) are enforced on every run. Timing is reported
# but not enforced without a hardware render node or on a software rasteriser.
# Needs the devShell and fixtures.

set -euo pipefail
cd "$(dirname "$0")/.."

FIRST_SWAP_CAP_MS="${QGREET_FIRST_SWAP_CAP_MS:-150}"
# Live-video regression cap = the achieved best + 50 ms. The headless
# compositor's configure round-trip dominates the run-to-run swing (observed
# 278-736 ms, best-of-20 344 ms), so the cap is taken from the reliable best-of-N
# rather than a single lucky run; see docs/DECISIONS.md (2026-12-05, live-video
# cap). Unset means report only.
LIVE_VIDEO_CAP_MS="${QGREET_LIVE_VIDEO_CAP_MS:-400}"
BUDGET_RUNS="${QGREET_BUDGET_RUNS:-5}"
# A clean first swap is the dark clear; the gradient's darkest corner is ~20, so
# anything at or below this on every channel counts as dark.
DARK_MAX=40

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# The value of `key=<n>` from the first matching line in `file` (empty if none).
grab() { # file key
  grep -oE "$2=[0-9]+" "$1" 2>/dev/null | head -n1 | cut -d= -f2 || true
}

# Print complaints about the first frame's forbidden content; non-zero if any.
# Reads the first `frame trace` line (the clean first commit).
first_frame_flags() { # log
  local log=$1 line bad=0
  line="$(grep -m1 'frame trace' "$log" || true)"
  if [ -z "$line" ]; then
    echo "no 'frame trace' line; cannot prove the first frame is clean"
    return 1
  fi
  case "$line" in *poster=false*) ;; *) echo "first frame carried a poster"; bad=1 ;; esac
  case "$line" in *" video=false "*) ;; *) echo "first frame carried video"; bad=1 ;; esac
  case "$line" in *video_next=false*) ;; *) echo "first frame carried the next video"; bad=1 ;; esac
  case "$line" in *hidden=true*) ;; *) echo "first frame drew the UI scene (not the clean hidden draw)"; bad=1 ;; esac
  return "$bad"
}

# Print a report for the captured first-frame PAM; non-zero on any violation.
# Proves a uniform, dark, opaque frame from real pixels.
first_frame_pixels() { # pam
  local pam=$1
  [ -f "$pam" ] || {
    echo "no first-frame capture at $pam"
    return 1
  }
  local w h depth
  w="$(head -n 7 "$pam" | awk '/^WIDTH /{print $2}')"
  h="$(head -n 7 "$pam" | awk '/^HEIGHT /{print $2}')"
  depth="$(head -n 7 "$pam" | awk '/^DEPTH /{print $2}')"
  if [ -z "$w" ] || [ -z "$h" ] || [ "$depth" != 4 ]; then
    echo "not an RGBA PAM (WIDTH=$w HEIGHT=$h DEPTH=$depth)"
    return 1
  fi
  local size hdr
  size="$(stat -c %s "$pam")"
  hdr=$((size - w * h * 4))
  if [ "$hdr" -le 0 ]; then
    echo "PAM is shorter than its ${w}x${h} pixel region"
    return 1
  fi
  local first differing r g b a max bad=0
  rows() { tail -c "+$((hdr + 1))" "$pam" | od -An -tx1 -w4 -v; }
  first="$(rows | head -n1)"
  read -r r g b a <<<"$first"
  r=$((16#$r))
  g=$((16#$g))
  b=$((16#$b))
  a=$((16#$a))
  differing="$(rows | awk -v f="$first" 'NR==1{next} $0!=f{n++} END{print n+0}')"
  if [ "$differing" -ne 0 ]; then
    echo "first frame is not uniform: $differing pixel(s) differ from rgb=($r,$g,$b)"
    bad=1
  fi
  if [ "$a" -ne 255 ]; then
    echo "first frame is not opaque: alpha=$a"
    bad=1
  fi
  max=$r
  [ "$g" -gt "$max" ] && max=$g
  [ "$b" -gt "$max" ] && max=$b
  if [ "$max" -gt "$DARK_MAX" ]; then
    echo "first frame is not dark: max channel=$max (> $DARK_MAX)"
    bad=1
  fi
  if [ "$bad" -eq 0 ]; then
    echo "first frame: ${w}x${h} uniform rgb=($r,$g,$b) alpha=$a"
  fi
  return "$bad"
}

# Print the renderer's spawn latency in ms from the supervisor's monotonic
# origin; non-zero if it is missing or over 30 ms. Enforces the M6 box
# "renderer spawned <= 30 ms after supervisor start".
spawn_latency() { # log
  local log=$1 ms
  ms="$(grep -m1 'renderer spawned' "$log" | grep -oE 'elapsed_ms=[0-9]+' | cut -d= -f2)"
  if [ -z "$ms" ]; then
    echo "no 'renderer spawned' line; cannot check the spawn latency"
    return 1
  fi
  if [ "$ms" -gt 30 ]; then
    echo "renderer spawned ${ms} ms after supervisor start (cap 30 ms)"
    return 1
  fi
  echo "renderer spawned ${ms} ms after supervisor start"
  return 0
}

# Print complaints about the deferred slot 1 (design: created only once the
# worker reports the second player is needed and the first live frame has held at
# least `WARM_SLOT1_FLOOR`); non-zero if any. The floor is 500 ms in the
# renderer; 400 ms is the enforced lower bound with clock-rounding tolerance.
slot1_deferral() { # log
  local log=$1 live slot
  live="$(grep -m1 'first live video presented' "$log" | grep -oE 't_ms=[0-9]+' | cut -d= -f2)"
  slot="$(grep -m1 'slot 1 ready' "$log" | grep -oE 't_ms=[0-9]+' | cut -d= -f2)"
  if [ -z "$slot" ]; then
    echo "slot 1 was never created after the first live frame"
    return 1
  fi
  if [ -n "$live" ] && [ "$slot" -lt $((live + 400)) ]; then
    echo "slot 1 ready (t_ms=$slot) was not deferred past the first live frame (t_ms=$live) + 400 ms"
    return 1
  fi
  return 0
}

# Non-timing checks for one run: clean first frame + deferred slot 1. Prints the
# pixel report; non-zero on any violation.
checks() { # log pam
  local log=$1 pam=$2 bad=0 out rc
  local fft
  fft="$(grab "$log" first_frame_ms)"
  [ -n "$fft" ] || fail "no 'first frame presented' line in $log"
  rc=0
  out="$(first_frame_flags "$log")" || rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "$out" | sed 's/^/VIOLATION: /'
    bad=1
  fi
  rc=0
  out="$(first_frame_pixels "$pam")" || rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "$out" | sed 's/^/VIOLATION: /'
    bad=1
  else
    echo "  $out"
  fi
  rc=0
  out="$(slot1_deferral "$log")" || rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "$out" | sed 's/^/VIOLATION: /'
    bad=1
  fi
  rc=0
  out="$(spawn_latency "$log")" || rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "$out" | sed 's/^/VIOLATION: /'
    bad=1
  else
    echo "  $out"
  fi
  return "$bad"
}

# Enforce the timing budgets on one pair of measurements; non-zero on violation.
check_timing() { # swap_ms video_ms enforce(check|report) live_cap_ms
  local swap=$1 video=$2 enforce=$3 live_cap=$4 bad=0
  echo "  first compositor swap: ${swap} ms (cap ${FIRST_SWAP_CAP_MS} ms, $enforce)"
  if [ "$enforce" = check ] && [ "$swap" -gt "$FIRST_SWAP_CAP_MS" ]; then
    echo "VIOLATION: first compositor swap ${swap} ms over the ${FIRST_SWAP_CAP_MS} ms cap"
    bad=1
  fi
  if [ -z "$video" ]; then
    echo "VIOLATION: no 'first live video presented' line"
    bad=1
  else
    echo "  first live video:     ${video} ms (regression cap ${live_cap:--})"
    if [ -n "$live_cap" ] && [ "$video" -gt "$live_cap" ]; then
      echo "VIOLATION: first live video ${video} ms over the ${live_cap} ms regression cap"
      bad=1
    fi
  fi
  return "$bad"
}

# Full check of one run (single-run and self-test entry point).
evaluate() { # log pam enforce live_cap
  local log=$1 pam=$2 enforce=$3 live_cap=$4 bad=0
  checks "$log" "$pam" || bad=1
  check_timing "$(grab "$log" first_frame_ms)" "$(grab "$log" first_video_ms)" "$enforce" "$live_cap" || bad=1
  return "$bad"
}

# --- self test: every invalid fixture must fail for the right reason -----------

write_pam() { # path r g b a w h [paint_last_r]
  local path=$1 r=$2 g=$3 b=$4 a=$5 w=$6 h=$7 paint=${8:-}
  {
    printf 'P7\nWIDTH %s\nHEIGHT %s\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n' "$w" "$h"
    local px i n=$((w * h))
    printf -v px '\\x%02x\\x%02x\\x%02x\\x%02x' "$r" "$g" "$b" "$a"
    for ((i = 0; i < n; i++)); do printf '%b' "$px"; done
  } >"$path"
  if [ -n "$paint" ]; then
    local size
    size="$(stat -c %s "$path")"
    printf '\x40' | dd of="$path" bs=1 seek=$((size - 4)) conv=notrunc status=none
  fi
}

selftest() {
  local d out
  d="$(mktemp -d)"
  local good="$d/good.log"
  cat >"$good" <<'EOF'
 INFO qgreetd::supervise: renderer spawned pid=1 renderer=x elapsed_ms=3
 INFO qgreet_render::wl: frame trace elapsed_ms=400 serial=0 hidden=true poster=false poster_alpha=0.000 video=false video_next=false video_mix=0.000 video_alpha=0.000 dip_alpha=0.000 title_dip_alpha=0.000 video_frame=0 video_time_ms=-1 video_next_time_ms=-1
 INFO qgreet_render::wl: first frame presented first_frame_ms=120 t_ms=400
 INFO qgreet_render::wl: first live video presented first_video_ms=280 t_ms=560
 INFO qgreet_render::startup: startup stage="slot 1 ready" t_ms=1400
EOF
  write_pam "$d/good.pam" 0 0 0 255 8 8

  expect_ok() { # label log pam enforce cap
    if ! out="$(evaluate "$2" "$3" "$4" "$5" 2>&1)"; then
      echo "$out" >&2
      fail "selftest: $1 should have passed"
    fi
    echo "ok   $1"
  }
  expect_bad() { # label log pam enforce cap expect_substring
    if out="$(evaluate "$2" "$3" "$4" "$5" 2>&1)"; then
      fail "selftest: $1 should have failed"
    fi
    case "$out" in
      *"$6"*) echo "ok   $1 ($6)" ;;
      *)
        echo "$out" >&2
        fail "selftest: $1 failed for the wrong reason (want '$6')"
        ;;
    esac
  }

  expect_ok "clean dark first frame" "$good" "$d/good.pam" check 400

  sed 's/first_frame_ms=120/first_frame_ms=999/' "$good" >"$d/slow.log"
  expect_bad "first swap over the 150 ms cap" "$d/slow.log" "$d/good.pam" check 400 \
    "over the 150 ms cap"

  sed 's/poster=false/poster=true/' "$good" >"$d/poster.log"
  expect_bad "poster in the first frame" "$d/poster.log" "$d/good.pam" check 400 \
    "carried a poster"

  sed 's/video=false/video=true/' "$good" >"$d/video.log"
  expect_bad "video in the first frame" "$d/video.log" "$d/good.pam" check 400 "carried video"

  sed 's/hidden=true/hidden=false/' "$good" >"$d/visible.log"
  expect_bad "UI scene in the first frame" "$d/visible.log" "$d/good.pam" check 400 "not the clean hidden draw"

  write_pam "$d/bright.pam" 200 200 200 255 8 8
  expect_bad "non-dark first frame" "$good" "$d/bright.pam" check 400 "not dark"

  write_pam "$d/alpha.pam" 0 0 0 128 8 8
  expect_bad "transparent first frame" "$good" "$d/alpha.pam" check 400 "not opaque"

  write_pam "$d/nonuniform.pam" 0 0 0 255 8 8 paint
  expect_bad "non-uniform first frame" "$good" "$d/nonuniform.pam" check 400 "not uniform"

  expect_bad "first live video over the regression cap" "$good" "$d/good.pam" check 200 \
    "over the 200 ms regression cap"

  sed 's/slot 1 ready" t_ms=1400/slot 1 ready" t_ms=600/' "$good" >"$d/slot1.log"
  expect_bad "slot 1 not deferred" "$d/slot1.log" "$d/good.pam" check 400 "was not deferred"

  sed 's/elapsed_ms=3/elapsed_ms=99/' "$good" >"$d/slow-spawn.log"
  expect_bad "renderer spawned late" "$d/slow-spawn.log" "$d/good.pam" check 400 \
    "after supervisor start (cap 30 ms)"

  # With no cap configured the video latency is reported, not failed.
  expect_ok "live video report-only" "$good" "$d/good.pam" check ""

  rm -rf "$d"
  echo "PASS: startup-budget checker self test"
}

# --- a real supervised run ----------------------------------------------------

run_session() { # log pam
  local log=$1 pam=$2
  local work config rstate
  work="$(dirname "$log")"
  config="$work/config.json"
  rstate="$(dirname "$log")/state-$(basename "$log" .log)"
  mkdir -p "$rstate" "$work/cache" "$work/xdg"
  cat >"$config" <<JSON
{
  "videoDirectory": ["$PWD/fixtures/videos"],
  "mode": "random",
  "playback": 2,
  "audio": false,
  "volume": 20,
  "poster": true,
  "showTitle": true,
  "timeFormat": "%H:%M",
  "dateFormat": "%-d %B",
  "userName": "budget",
  "logLevel": "info"
}
JSON
  timeout 20s scripts/headless.sh --gpu --size 1920x1080 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_CONFIG="$config" QGREET_DRY_VOLUME=1 \
    QGREET_CAPTURE_FIRST_FRAME="$pam" QGREET_FRAME_TRACE=1 \
    XDG_STATE_HOME="$rstate" XDG_CACHE_HOME="$work/cache" XDG_CONFIG_HOME="$work/xdg" \
    RUST_LOG="info,qgreet_render::wl=debug" \
    bash -c '
      target/release/qgreetd > "$0" 2>&1 &
      pid=$!
      sleep 8
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    ' "$log" || true
  grep -q "first frame presented" "$log" || fail "no frame was presented in the run"
  grep -q "first live video presented" "$log" || fail "no live video was presented in the run"
}

main() {
  if [ "${1:-}" = --selftest ]; then
    selftest
    return
  fi
  for tool in od timeout stat awk dd sort; do
    command -v "$tool" >/dev/null || fail "$tool is missing; run inside the devShell"
  done

  local log pam work enforce=check
  if [ "$#" -eq 2 ]; then
    log="$1"
    pam="$2"
    if ! evaluate "$log" "$pam" check "$LIVE_VIDEO_CAP_MS"; then
      fail "startup budget regressed (log: $log)"
    fi
    echo "PASS: clean dark first swap within budget"
    return
  fi

  [ -x target/release/qgreetd ] || fail "build qgreetd (release) first"
  [ -x target/release/qgreet-render ] || fail "build qgreet-render (release) first"
  [ -f fixtures/videos/a_testsrc.mp4 ] || fail "run 'just fixtures' first"
  work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-budget-XXXXXX")"
  trap 'if [ -n "${QGREET_BUDGET_KEEP:-}" ]; then echo "logs kept in $work" >&2; else rm -rf "$work"; fi' EXIT

  echo "startup budget: $BUDGET_RUNS release supervised runs in the headless compositor"
  local -a swaps=() videos=()
  local i
  for i in $(seq 1 "$BUDGET_RUNS"); do
    log="$work/run-$i.log"
    pam="$work/first-$i.pam"
    run_session "$log" "$pam"
    if ! checks "$log" "$pam"; then
      fail "run $i failed the clean-frame checks (log: $log)"
    fi
    swaps+=("$(grab "$log" first_frame_ms)")
    videos+=("$(grab "$log" first_video_ms)")
  done

  # Timing is a hardware property: skip enforcement without a render node or on
  # a software rasteriser, but keep reporting and the pixel checks.
  if ! ls /dev/dri/renderD* >/dev/null 2>&1; then
    echo "note: no /dev/dri render node; timing reported, not enforced"
    enforce=report
  elif grep -Eq 'llvmpipe|softpipe|swrast' "$work/run-1.log"; then
    echo "note: software rasteriser detected; timing reported, not enforced"
    enforce=report
  fi

  local best_swap best_video
  best_swap="$(printf '%s\n' "${swaps[@]}" | sort -n | head -n1)"
  best_video="$(printf '%s\n' "${videos[@]}" | sort -n | head -n1)"
  echo "first compositor swap over $BUDGET_RUNS runs: ${swaps[*]} ms (best $best_swap)"
  echo "first live video over $BUDGET_RUNS runs:     ${videos[*]} ms (best $best_video)"
  if ! check_timing "$best_swap" "$best_video" "$enforce" "$LIVE_VIDEO_CAP_MS"; then
    fail "startup budget regressed (logs in $work)"
  fi
  echo "PASS: clean dark first swap within budget"
}

main "$@"
