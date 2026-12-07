#!/usr/bin/env bash
# Boot-race regression (docs/FAILURES.md: "no output at boot / late output").
#
# At a real boot niri has no output for several seconds. The renderer used to
# create EGL immediately (settling on llvmpipe), then draw a hot-plugged pane
# before its initial configure, which the compositor answers with a
# layer-surface protocol error and, in a second defect, a dead-connection spin.
#
# This runs the renderer against headless sway with zero outputs, brings one up
# after a delay (and, in the churn variant, adds a second and unplugs the
# first), and asserts:
#   * EGL is created only AFTER an output exists (item 3). With software GL
#     forced by the harness this cannot prove a hardware pick, but it proves the
#     deferral that makes the hardware pick possible at boot;
#   * no layer-surface protocol error (`has never been configured` /
#     `must ack the initial configure`) and no protocol-error spin (item 2/4).
#
# Skips (exit 0) when sway/swaymsg/wtype are unavailable.
set -euo pipefail

bin="${1:-target/debug/qgreet-render}"
[ -x "$bin" ] || { echo "SKIP: $bin not built (run 'cargo build -p qgreet-render')"; exit 0; }
command -v sway >/dev/null 2>&1 || { echo "SKIP: sway is not installed"; exit 0; }
command -v swaymsg >/dev/null 2>&1 || { echo "SKIP: swaymsg is not installed"; exit 0; }
command -v wtype >/dev/null 2>&1 || { echo "SKIP: wtype is not installed"; exit 0; }

fail() { echo "FAIL: $*" >&2; exit 1; }

bin="$(readlink -f "$bin")"
work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-late-XXXXXX")"
cleanup() { rm -rf "$work"; }
trap cleanup EXIT

run_variant() {
  local name="$1" delay="$2" churn="$3" hold="$4"
  echo "== $name: 0 outputs, add after ${delay}s$([ "$churn" = 1 ] && echo ' (+ churn)') =="
  local log="$work/$name.log"
  local churn_flag=()
  [ "$churn" = 1 ] && churn_flag=(--late-churn)

  # headless sway has no seat device; hold a virtual keyboard *inside the
  # compositor's environment* so the renderer sees a seat capability and does
  # not fail open with NoInput at 5 s. `timeout` bounds the run so the log is
  # complete and the compositor is torn down.
  scripts/headless.sh --outputs 0 --late-output "$delay" "${churn_flag[@]}" \
    -- timeout "$hold" bash -c \
       'wtype -d 60000 -k a >/dev/null 2>&1 & exec "$1"' _ "$bin" >"$log" 2>&1 || true

  grep -q "EGL created after the compositor had an output" "$log" \
    || { sed -n '1,80p' "$log" >&2; fail "$name: EGL was not deferred until an output existed"; }
  ! grep -q "Protocol error" "$log" \
    || { grep -m3 "Protocol error" "$log" >&2; fail "$name: protocol-error spin"; }
  ! grep -qiE "has never been configured|must ack the initial configure" "$log" \
    || fail "$name: drew before the initial configure"
  ! grep -q "renderer exiting code=10" "$log" \
    || fail "$name: exited NO_RETRY (EGL/layer-shell wrongly reported unsupported)"

  local egl_line mapped_line
  egl_line="$(grep -n "EGL created after the compositor had an output" "$log" | head -1 | cut -d: -f1)"
  mapped_line="$(grep -n 'stage="mapped"' "$log" | head -1 | cut -d: -f1)"
  [ "${egl_line:-0}" -gt "${mapped_line:-0}" ] \
    || fail "$name: EGL ($egl_line) was not created after startup finished ($mapped_line)"
  echo "  ok: EGL after startup (line $egl_line > $mapped_line), no protocol error, no spin"
}

run_variant add 6 0 16
run_variant churn 6 1 22

echo "PASS: the late-output boot race defers EGL and never draws before configure"
