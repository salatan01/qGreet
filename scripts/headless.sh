#!/usr/bin/env bash
# Run a command against a headless Wayland compositor with software GL.
#
#   scripts/headless.sh -- cargo run -p qgreet-render -- --windowed
#   scripts/headless.sh --shot shots/t3.png --after 3 -- <cmd...>
#   scripts/headless.sh --outputs 2 -- <cmd...>
#   scripts/headless.sh --size 1920x1080 --scale 1.25 -- <cmd...>  # fractional output scale
#   scripts/headless.sh --compositor weston -- wayland-info
#   scripts/headless.sh --gpu -- <cmd...>          # real GPU, not llvmpipe
#   scripts/headless.sh --outputs 0 --late-output 6 -- <cmd...>   # boot race: output appears late
#   scripts/headless.sh --outputs 0 --late-output 6 --late-churn -- <cmd...>
#
# Default compositor: sway (headless backend). It is the only one in the devShell that
# implements zwlr_layer_shell_v1 *and* exposes a wl_seat, so it carries the layer-shell
# and input tests (docs/ARCHITECTURE.md section 9).
# weston is kept as the negative case: it has no layer-shell global and no seat, which is
# exactly what the "no layer-shell -> exit 10" test needs.
#
# Exposes WAYLAND_DISPLAY (and SWAYSOCK for sway) to the command. With --shot, grim takes a
# screenshot after N seconds in the background.
set -euo pipefail

compositor="sway"
shot=""
after=3
outputs=1
size="1280x720"
scale=""
gpu=0
kill_after=""
late_output=""
late_churn=0

usage() {
  sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
  case "$1" in
    --compositor) compositor="$2"; shift 2 ;;
    --shot) shot="$2"; shift 2 ;;
    --after) after="$2"; shift 2 ;;
    --outputs) outputs="$2"; shift 2 ;;
    --size) size="$2"; shift 2 ;;
    --scale) scale="$2"; shift 2 ;;
    --gpu) gpu=1; shift 1 ;;
    --kill-after) kill_after="$2"; shift 2 ;;   # tests: make the compositor die under the command
    --late-output) late_output="$2"; shift 2 ;;  # tests: create an output N seconds in (sway)
    --late-churn) late_churn=1; shift 1 ;;       # tests: then add a 2nd output and unplug the first
    -h|--help) usage; exit 0 ;;
    --) shift; break ;;
    *) break ;;
  esac
done

if [ $# -eq 0 ]; then
  echo "headless.sh: no command given (use -- <cmd...>)" >&2
  exit 2
fi

width="${size%x*}"
height="${size#*x}"

# A private runtime dir makes the compositor's socket unambiguous.
runtime="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-headless-XXXXXX")"
export XDG_RUNTIME_DIR="$runtime"
# Never inherit the owner's real session.
unset WAYLAND_DISPLAY SWAYSOCK
if [ "$gpu" -eq 1 ]; then
  # Let Mesa pick the real render node (iris on the reference machine).
  unset LIBGL_ALWAYS_SOFTWARE
else
  export LIBGL_ALWAYS_SOFTWARE=1
fi

cpid=""
cleanup() {
  if [ -n "$cpid" ]; then
    kill "$cpid" 2>/dev/null || true
    wait "$cpid" 2>/dev/null || true
  fi
  rm -rf "$runtime"
}
trap cleanup EXIT

wait_for_socket() {
  local sock="$1"
  for _ in $(seq 100); do
    [ -S "$runtime/$sock" ] && return 0
    if [ -n "$cpid" ] && ! kill -0 "$cpid" 2>/dev/null; then
      echo "headless.sh: $compositor exited during startup:" >&2
      cat "$runtime/$compositor.log" >&2 || true
      return 1
    fi
    sleep 0.1
  done
  echo "headless.sh: timed out waiting for $compositor socket $sock" >&2
  cat "$runtime/$compositor.log" >&2 || true
  return 1
}

case "$compositor" in
  sway)
    # No physical input devices; a seat (seat0) still exists, and wtype/uinput can inject.
    export WLR_BACKENDS=headless
    export WLR_LIBINPUT_NO_DEVICES=1
    export WLR_RENDERER_ALLOW_SOFTWARE=1
    export WLR_RENDERER=gles2
    export WLR_HEADLESS_OUTPUTS="$outputs"
    cat > "$runtime/sway.conf" <<EOF
output * resolution $size
gaps inner 0
gaps outer 0
default_border none
focus_follows_mouse no
EOF
    if [ -n "$scale" ]; then
      echo "output * scale $scale" >> "$runtime/sway.conf"
    fi
    sway -c "$runtime/sway.conf" > "$runtime/sway.log" 2>&1 &
    cpid=$!
    # sway lets the Wayland library pick the socket name; with a fresh runtime dir the only
    # wayland-* socket is ours.
    sock=""
    for _ in $(seq 100); do
      for s in "$runtime"/wayland-*; do
        case "$s" in *.lock) continue ;; esac
        [ -S "$s" ] || continue
        sock="${s##*/}"
        break
      done
      [ -n "$sock" ] && break
      sleep 0.1
    done
    if [ -z "$sock" ]; then
      echo "headless.sh: sway did not create a Wayland socket" >&2
      cat "$runtime/sway.log" >&2 || true
      exit 1
    fi
    wait_for_socket "$sock"
    export WAYLAND_DISPLAY="$sock"
    for s in "$runtime"/sway-ipc.*.sock; do
      [ -S "$s" ] && export SWAYSOCK="$s" && break
    done
    ;;
  weston)
    # Negative case only: no zwlr_layer_shell_v1, no wl_seat.
    weston --backend=headless --socket="qgreet-test-$$" \
      --width="$width" --height="$height" --no-config \
      > "$runtime/weston.log" 2>&1 &
    cpid=$!
    wait_for_socket "qgreet-test-$$"
    export WAYLAND_DISPLAY="qgreet-test-$$"
    ;;
  *)
    echo "headless.sh: unknown compositor '$compositor' (sway|weston)" >&2
    exit 2
    ;;
esac

if [ -n "$kill_after" ]; then
  # Failure-matrix "compositor goes away": kill the compositor after N seconds so
  # the command observes a dead connection. The subshell only signals; cleanup
  # still owns the wait.
  ( sleep "$kill_after"; kill "$cpid" 2>/dev/null || true ) &
fi

if [ -n "$late_output" ] && [ "$compositor" = sway ]; then
  # The boot race (docs/FAILURES.md): the compositor has no output when the
  # greeter starts, then brings one up late. `--late-churn` also adds a second
  # output and unplugs the first, exercising the hotplug remove path without
  # dropping to zero outputs (which is a clean exit, not a hotplug test).
  (
    sleep "$late_output"
    swaymsg create_output >/dev/null 2>&1 || true
    if [ "$late_churn" -eq 1 ]; then
      sleep 4
      swaymsg create_output >/dev/null 2>&1 || true
      sleep 2
      first="$(swaymsg -t get_outputs -r 2>/dev/null | grep '"name"' | head -1 | sed 's/.*: "//;s/".*//')"
      [ -n "$first" ] && swaymsg output "$first" unplug >/dev/null 2>&1 || true
    fi
  ) &
fi

if [ -n "$shot" ]; then
  mkdir -p "$(dirname "$shot")"
  ( sleep "$after"; grim "$shot" ) &
fi

"$@"