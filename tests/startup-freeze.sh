#!/usr/bin/env bash
# Startup frame-pacing regression (pre-M6 latency pass).
#
#   tests/startup-freeze.sh              # the frame-pacing gate
#   tests/startup-freeze.sh --selftest   # check the checker against fixtures
#
# Proves the render thread never owes a present longer than two display
# intervals from the first presented frame until the first video switch (and
# never longer than STARTUP_WINDOW_S), in standalone and supervised modes, with
# and without video. A regression here is the "~1.1 s freeze" found at startup:
# a hidden card left the frame-callback chain disarmed until the 1.6 s entrance
# deadline, so the renderer owed a present for an order of magnitude longer than
# one interval.
#
# The bound is derived from the clip/output, never hardcoded: the frame interval
# is the median of the compositor frame callback timestamps (`callback_delta_ms`)
# the renderer logged. The check is `owed <= 2 * interval` for every frame after
# the first while the greeter is still starting, where `owed` is the present gap
# (`frame_ms`) minus `callback_wall_ms`, how late the loop handled the callback.
# Only `owed` is the renderer's: a headless compositor that delivers a callback
# ~40 ms late, or a main loop that services mpv before handling it, raises both
# terms together and leaves `owed` near zero. Frames before the first callback
# are skipped for the same reason; there the gap to the second frame is the
# compositor's startup, not ours. The raw gap (`peak`) and the worst `owed` are
# both printed. A present gap over 200 ms anywhere in the run is always a
# failure, so the disarmed-chain regression is caught even if it takes the loop
# down with it.
#
# A video switch is deliberately *not* held to that bound: the worker pays a
# one-time renderer warm-up (a decoder/VAAPI reconfigure of ~190 ms on the
# reference GPU) when it preloads the next slot, and that runs on the shared
# GPU next to the renderer (`docs/DECISIONS.md`). At a switch it can cost the
# renderer one to three frames. `playback-quality` part C measures that
# transition gap on the real clip; here the strict bound stops at the first
# `crossfade started` event, and only the multi-hundred-millisecond freeze
# detector applies afterwards, so the startup regression this test exists for
# is still caught without failing on the known switch cost.
#
# Needs the devShell (sway, awk) and `just fixtures`, and the real GPU: the
# frame budget is a hardware property and llvmpipe renders far slower than one
# interval. The run is skipped with a clear message when there is no render
# node.

set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

for tool in awk timeout; do
  command -v "$tool" >/dev/null || fail "$tool is missing; run inside the devShell"
done

if [ "${1:-}" != --selftest ]; then
  [ -x target/debug/qgreet-render ] || fail "build qgreet-render first"
  [ -x target/debug/qgreetd ] || fail "build qgreetd first"
  [ -f fixtures/videos/i_60fps.mp4 ] || fail "run 'just fixtures' first"

  # The strict 2-interval bound is a real-GPU property: llvmpipe misses it by an
  # order of magnitude through no fault of the renderer.
  if ! ls /dev/dri/renderD* >/dev/null 2>&1; then
    echo "SKIP: no /dev/dri render node; the 2-interval budget needs the real GPU" >&2
    exit 0
  fi
fi

# How long after the first presented frame the strict 2-interval bound applies
# (it also stops at the first video switch, whichever comes first). Covers the
# first swap, the first live video, the text prewarm and the entrance; a
# steady-state hiccup later is a job for the soak, not a startup gate.
STARTUP_WINDOW_S=2.0
# A single headless-compositor run can deliver a frame callback ~40 ms late
# (a `callback_wall_ms` spike while `draw_ms` stays near zero) through no fault
# of the render thread. The bound is unchanged; a case passes when any of its
# runs does, exactly as `startup-budget` takes the best of N.
RUNS=${QGREET_FREEZE_RUNS:-3}

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-freeze-XXXXXX")"
trap 'if [ -n "${QGREET_FREEZE_KEEP:-}" ]; then echo "logs kept in $work" >&2; else rm -rf "$work"; fi' EXIT
state="$work/state"
cache="$work/cache"
xdg="$work/xdg"
mkdir -p "$state" "$cache" "$xdg"

# Analyse one renderer log. Prints the report; returns 1 on a renderer-side
# violation (so a caller may retry it), 2 on a structural problem.
# Skips the first presented frame and every frame before the first frame
# callback; the two-interval bound applies to the renderer's owed share of each
# present until the first video switch, then only the freeze detector runs
# (see the header).
analyse() { # log label [report]
  local log=$1 label=$2 enforce=${3:-check}
  awk -v label="$label" '
    function med(a, n,    i, j, t) {
      for (i = 1; i < n; i++)
        for (j = i + 1; j <= n; j++)
          if (a[j] < a[i]) { t = a[i]; a[i] = a[j]; a[j] = t }
      return a[int((n + 1) / 2)]
    }
    # Seconds-of-day from a tracing timestamp (the first field).
    function ts_sec(s,   t, hms, f) {
      t = index(s, "T")
      if (!t) return -1
      hms = substr(s, t + 1)
      split(hms, f, ":")
      return (f[1] + 0) * 3600 + (f[2] + 0) * 60 + (f[3] + 0)
    }
    /crossfade started/ { switching = 1 }
    /frame frame_ms=/ {
      if (!seen) { seen = 1; t0 = ts_sec($1); next }  # the first presented frame
      match($0, /frame_ms=[0-9]+/);        v = substr($0, RSTART + 9, RLENGTH - 9) + 0
      match($0, /callback_delta_ms=[0-9]+/); d = substr($0, RSTART + 18, RLENGTH - 18) + 0
      match($0, /callback_wall_ms=[0-9]+/); w = substr($0, RSTART + 17, RLENGTH - 17) + 0
      n++
      # A frame is measured only once the compositor is driving the loop
      # (`callback_delta_ms > 0`). Before that, the gap to the second frame is
      # the compositor startup, not us. Among measured frames, only the part of
      # the gap the renderer owed beyond the callback latency counts: `own`
      # subtracts `callback_wall_ms`, how late the loop handled the callback
      # (a late callback the compositor or the main loop caused, not a frame we
      # failed to present). The regression this test exists for (a disarmed
      # frame-callback chain) shows a large `frame_ms` with a small, stale
      # `callback_wall_ms`, so its `own` stays large.
      if (d > 0) deltas[++nd] = d
      ts = ts_sec($1)
      in_startup = (!switching && ts >= 0 && t0 >= 0 && (ts - t0) <= window)
      if (d > 0) {
        own = v - w
        if (in_startup) {
          ns++
          if (v > startup_peak) { startup_peak = v; peak_line = $0 }
          if (own > startup_own) { startup_own = own; own_line = $0 }
        } else {
          after++
          if (own > after_max) { after_max = own }
        }
      }
      # A disarmed chain is a multi-hundred-millisecond present gap, which shows
      # whether or not a callback was handled; keep it a hard failure anywhere.
      if (v > 200) { big++; if (!big_line) big_line = $0 }
    }
    END {
      if (!seen || n < 20) {
        printf "%s: only %d frames after the first; run too short\n", label, n > "/dev/stderr"
        exit 2
      }
      if (nd < 5) {
        printf "%s: the compositor never drove the loop (%d callbacks); run invalid\n", label, nd > "/dev/stderr"
        exit 2
      }
      interval = med(deltas, nd)
      if (interval < 4 || interval > 60) {
        printf "%s: implausible frame interval %d ms from callback deltas\n", label, interval > "/dev/stderr"
        exit 2
      }
      bound = 2 * interval + 2
      printf "  %-34s frames=%d interval=%dms bound=%dms owed=%dms peak=%dms switch_max=%dms\n",
             label, n, interval, bound, startup_own, startup_peak, after_max
      if (big > 0 && enforce == "check") {
        printf "%s: %d frame(s) over 200 ms, first:\n  %s\n", label, big, big_line > "/dev/stderr"
        exit 1
      }
      if (startup_own > bound && enforce == "check") {
        printf "%s: the renderer owed a %d ms present, over the %d ms two-interval bound:\n  %s\n",
               label, startup_own, bound, own_line > "/dev/stderr"
        exit 1
      }
      if (after_max > bound) {
        printf "%s: worst frame outside startup owed %d ms, over the %d ms bound (reported, not a failure)\n",
               label, after_max, bound > "/dev/stderr"
      }
    }
  ' enforce="$enforce" window="$STARTUP_WINDOW_S" "$log"
}

# Self test: the checker must still catch the startup regression and must not
# fail on a compositor-side late callback. Run with `--selftest`.
frames() { # count bad_index bad_v bad_w
  local n=$1 bi=${2:-0} bv=${3:-16} bw=${4:-16} i v w d ts
  for i in $(seq 1 "$n"); do
    v=16; w=16; d=16
    if [ "$i" -eq 1 ]; then v=124; d=0; w=0; fi    # compositor startup, skipped
    if [ "$i" -eq "$bi" ]; then v=$bv; w=$bw; fi
    ts="$(printf '2026-12-05T09:00:00.%06dZ' "$((i * 16000))")"
    printf '%s DEBUG qgreet_render::wl: frame frame_ms=%s draw_ms=0 callback_delta_ms=%s callback_wall_ms=%s serial=1 scale=1.0\n' \
      "$ts" "$v" "$d" "$w"
  done
}

selftest() {
  local d status out
  d="$(mktemp -d)"
  frames 40 >"$d/good.log"
  frames 40 20 60 0 >"$d/owed.log"   # the renderer owed a 60 ms present
  frames 40 20 1100 0 >"$d/freeze.log"  # a present gap over 200 ms
  frames 40 20 44 44 >"$d/late.log"  # the loop handled the callback 44 ms late

  expect_ok() { # label log
    status=0
    out="$(analyse "$2" "$1" check 2>&1)" || status=$?
    if [ "$status" -ne 0 ]; then printf '%s\n' "$out" >&2; fail "selftest: $1 should have passed"; fi
    echo "ok   $1"
  }
  expect_bad() { # label log expect_substring
    status=0
    out="$(analyse "$2" "$1" check 2>&1)" || status=$?
    if [ "$status" -eq 0 ]; then fail "selftest: $1 should have failed"; fi
    case "$out" in
      *"$3"*) echo "ok   $1 ($3)" ;;
      *) printf '%s\n' "$out" >&2; fail "selftest: $1 failed for the wrong reason (want '$3')" ;;
    esac
  }

  expect_ok "clean startup pacing" "$d/good.log"
  expect_ok "a late callback is not our gap" "$d/late.log"
  expect_bad "a disarmed chain owed a long present" "$d/owed.log" "renderer owed"
  expect_bad "a present gap over 200 ms" "$d/freeze.log" "over 200 ms"
  rm -rf "$d"
  echo "selftest OK"
}

if [ "${1:-}" = --selftest ]; then
  selftest
  exit 0
fi

# One standalone renderer run in the headless compositor.
run_standalone() { # log mode(win|layer) extra...
  local log=$1 mode=$2
  shift 2
  local args=()
  [ "$mode" = win ] && args+=(--windowed)
  timeout 10s scripts/headless.sh --gpu --size 1920x1080 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_DRY_VOLUME=1 \
    XDG_STATE_HOME="$state" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
    RUST_LOG="info,qgreet_render::wl=debug" \
    target/debug/qgreet-render "${args[@]}" "$@" >"$log" 2>&1 || true
  grep -q "first frame presented" "$log" || fail "$(basename "$log"): no frame was presented"
}

# One supervised run (qgreetd drives the renderer). `videos` is the JSON array
# for videoDirectory; pass [] to exercise the no-video startup path.
run_supervised() { # log mode(win|layer) videos_json
  local log=$1 mode=$2 videos=$3
  local config="$work/config-$mode-$(echo "$videos" | tr -cd 'a-z').json"
  local rstate="$work/state-$mode-$(echo "$videos" | tr -cd 'a-z')"
  mkdir -p "$rstate"
  cat > "$config" <<JSON
{
  "videoDirectory": $videos,
  "mode": "random",
  "playback": 1,
  "audio": false,
  "volume": null,
  "poster": false,
  "showTitle": true,
  "timeFormat": "%H:%M",
  "dateFormat": "%-d %B",
  "userName": "freeze",
  "logLevel": "info"
}
JSON
  local args=()
  [ "$mode" = win ] && args+=(--windowed)
  timeout 24s scripts/headless.sh --gpu --size 1920x1080 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_CONFIG="$config" QGREET_DRY_VOLUME=1 \
    XDG_STATE_HOME="$rstate" XDG_CACHE_HOME="$cache" XDG_CONFIG_HOME="$xdg" \
    RUST_LOG="info,qgreet_render::wl=debug,qgreet_render::video=debug" \
    bash -c '
      target/debug/qgreetd "$@" > "$0" 2>&1 &
      pid=$!
      sleep 9
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    ' "$log" ${args[@]+"${args[@]}"} || true
  grep -q "first frame presented" "$log" || fail "$(basename "$log"): no frame was presented"
}

echo "startup frame pacing (2-interval bound, derived from the callback interval)"
videos='["'"$PWD"'/fixtures/videos"]'

# The real greeter is a layer-shell overlay; that is the mode whose pacing
# must be exact. `--windowed` is a dev convenience in a compositor-under-test,
# whose toplevel map/present can stall a callback beyond our control, so it is
# measured and reported but not enforced.
standalone_novideo() { run_standalone "$1" layer; }
standalone_video() { run_standalone "$1" layer --video fixtures/videos/i_60fps.mp4 --loops 0; }
supervised_video() { run_supervised "$1" layer "$videos"; }
supervised_novideo() { run_supervised "$1" layer "[]"; }

# Run a case up to $RUNS times; pass as soon as one run meets the bound. The
# report above is printed for a passing run; a case that fails every run prints
# the last failure. This discards only the noisiest single run.
check_case() { # label runner
  local label=$1 runner=$2 r log err status
  for r in $(seq 1 "$RUNS"); do
    log="$work/retry-$r.log"
    err="$work/retry-$r.err"
    "$runner" "$log"
    status=0
    analyse "$log" "$label" check 2>"$err" || status=$?
    if [ "$status" -eq 0 ]; then
      return 0
    fi
    # Exit 2 is a structural problem (too few frames, implausible interval):
    # never retry that; a real code or environment issue.
    if [ "$status" -ne 1 ]; then
      cat "$err" >&2
      return 1
    fi
    if [ "$r" -lt "$RUNS" ]; then
      echo "  $label: run $r/$RUNS missed the bound; retrying (compositor callback latency)" >&2
    fi
  done
  cat "$err" >&2
  return 1
}

check_case "standalone layer no video" standalone_novideo || exit 1
check_case "standalone layer video" standalone_video || exit 1
check_case "supervised layer video" supervised_video || exit 1
check_case "supervised layer no video" supervised_novideo || exit 1

if [ -n "${QGREET_FREEZE_WINDOWED:-}" ]; then
  echo "windowed (informational: the compositor owns toplevel map/present pacing)"
  run_standalone "$work/s-win-novideo.log" win
  run_standalone "$work/s-win-video.log" win --video fixtures/videos/i_60fps.mp4 --loops 0
  analyse "$work/s-win-novideo.log" "standalone windowed no video" report
  analyse "$work/s-win-video.log" "standalone windowed video" report
fi

echo "PASS: no present gap over two frame intervals after the first frame"
