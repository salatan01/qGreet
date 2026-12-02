#!/usr/bin/env bash
# Run a command inside a *nested* niri compositor (a window on the current Wayland
# session) with software GL. This is the primary test rig on the owner's machine:
# it is the same compositor as the real login, so layer-shell, overlay layering,
# exclusive keyboard and cursor behaviour are tested against niri itself.
#
#   scripts/niri-nested.sh -- cargo run -p qgreet-render -- --windowed
#   scripts/niri-nested.sh --shot shots/t4.png --after 4 -- cargo run -p qgreet-render
#   scripts/niri-nested.sh --gpu --scale 1.25 -- cargo run -p qgreet-render -- --windowed
#
# `--gpu` leaves the parent GPU in use instead of forcing llvmpipe (frame-pacing
# evidence); `--scale` sets the nested output's scale (default: niri's own).
# The dev window is given the full output width by the generated config.
# What it does NOT touch: the real niri session/config (it starts niri with its own
# private XDG_RUNTIME_DIR, config, state and cache, and exports its own NIRI_SOCKET),
# and it never writes below ~/.local/state/niri or ~/.config/niri.
#
# The nested output is a window sized by the *parent* compositor, so there is no fixed
# 1280x720; tests read the real output size (`niri msg outputs` or wl_output).
#
# Screenshots use niri's own `niri msg action screenshot-screen` (no extra protocol).
# Input injection: `wtype` (zwp_virtual_keyboard_manager_v1) for keys, `wlrctl`
# (zwlr_virtual_pointer_manager_v1) for pointer; both globals are exported by niri.
#
# Without a display (sandbox/CI) use scripts/headless.sh instead (sway headless).
set -euo pipefail

shot=""
after=3
size=""
scale=""
gpu=0

usage() { sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'; }

while [ $# -gt 0 ]; do
  case "$1" in
    --shot) shot="$2"; shift 2 ;;
    --after) after="$2"; shift 2 ;;
    --size) size="$2"; shift 2 ;;   # accepted for CLI parity; ignored (see header)
    --scale) scale="$2"; shift 2 ;; # niri output scale for the nested output
    --gpu) gpu=1; shift ;;          # do not force llvmpipe (measure the real GPU)
    -h|--help) usage; exit 0 ;;
    --) shift; break ;;
    *) break ;;
  esac
done

if [ $# -eq 0 ]; then
  echo "niri-nested.sh: no command given (use -- <cmd...>)" >&2
  exit 2
fi

if [ -z "${WAYLAND_DISPLAY:-}" ]; then
  echo "niri-nested.sh: no WAYLAND_DISPLAY; run inside a Wayland session or use scripts/headless.sh" >&2
  exit 2
fi

parent_rt="${XDG_RUNTIME_DIR:?XDG_RUNTIME_DIR is not set}"
case "$WAYLAND_DISPLAY" in
  /*) parent_display="$WAYLAND_DISPLAY" ;;
  *) parent_display="$parent_rt/$WAYLAND_DISPLAY" ;;
esac
if [ ! -S "$parent_display" ]; then
  echo "niri-nested.sh: parent Wayland socket not found: $parent_display" >&2
  exit 2
fi

if [ -n "$size" ]; then
  echo "niri-nested.sh: --size ignored; the nested output follows the parent window size" >&2
fi

runtime="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-niri-XXXXXX")"
chmod 700 "$runtime"
mkdir -p "$runtime/home/state" "$runtime/home/cache" "$runtime/home/config" "$runtime/shots"

# Everything the nested compositor and its clients might write stays in $runtime.
export XDG_RUNTIME_DIR="$runtime"
export XDG_STATE_HOME="$runtime/home/state"
export XDG_CACHE_HOME="$runtime/home/cache"
export XDG_CONFIG_HOME="$runtime/home/config"
export MESA_SHADER_CACHE_DIR="$runtime/mesa-cache"
if [ "$gpu" -eq 0 ]; then
  export LIBGL_ALWAYS_SOFTWARE=1
else
  unset LIBGL_ALWAYS_SOFTWARE
fi
export WAYLAND_DISPLAY="$parent_display"

screenshot_path="$runtime/shots/shot.png"
scale_config=""
if [ -n "$scale" ]; then
  scale_config="output \"winit\" {
    scale $scale
}"
fi
cat > "$runtime/config.kdl" <<EOF
input {
    keyboard {
        xkb {
            layout "us"
        }
    }
}

layout {
    gaps 0
    border {
        off
    }
    default-column-width {
        proportion 1.0
    }
}

hotkey-overlay {
    skip-at-startup
}

$scale_config

screenshot-path "$screenshot_path"
EOF

cpid=""
cleanup() {
  if [ -n "$cpid" ]; then
    kill "$cpid" 2>/dev/null || true
    wait "$cpid" 2>/dev/null || true
  fi
  rm -rf "$runtime"
}
trap cleanup EXIT

niri -c "$runtime/config.kdl" > "$runtime/niri.log" 2>&1 &
cpid=$!

# Wait for the nested compositor's own Wayland socket (it is created in our private
# runtime dir, so it is unambiguous) and its IPC socket.
sock=""
for _ in $(seq 150); do
  if ! kill -0 "$cpid" 2>/dev/null; then
    echo "niri-nested.sh: niri exited during startup:" >&2
    tail -n 30 "$runtime/niri.log" >&2 || true
    exit 1
  fi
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
  echo "niri-nested.sh: timed out waiting for the nested Wayland socket" >&2
  tail -n 30 "$runtime/niri.log" >&2 || true
  exit 1
fi

niri_sock=""
for _ in $(seq 150); do
  for s in "$runtime"/niri.*.sock; do
    [ -S "$s" ] || continue
    niri_sock="$s"
    break
  done
  [ -n "$niri_sock" ] && break
  sleep 0.1
done
if [ -z "$niri_sock" ]; then
  echo "niri-nested.sh: timed out waiting for the nested niri IPC socket" >&2
  tail -n 30 "$runtime/niri.log" >&2 || true
  exit 1
fi

export WAYLAND_DISPLAY="$sock"
export NIRI_SOCKET="$niri_sock"

if [ -n "$shot" ]; then
  mkdir -p "$(dirname "$shot")"
  (
    sleep "$after"
    rm -f "$screenshot_path"
    if ! niri msg action screenshot-screen >/dev/null 2>&1; then
      echo "niri-nested.sh: screenshot-screen failed, trying grim" >&2
      grim "$shot" 2>/dev/null || echo "niri-nested.sh: grim failed too" >&2
      exit 0
    fi
    for _ in $(seq 50); do
      [ -s "$screenshot_path" ] && break
      sleep 0.1
    done
    if [ -s "$screenshot_path" ]; then
      mv "$screenshot_path" "$shot"
    else
      echo "niri-nested.sh: niri did not write $screenshot_path" >&2
    fi
  ) &
fi

"$@"