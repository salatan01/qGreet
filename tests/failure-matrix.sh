#!/usr/bin/env bash
# Failure-matrix checks that need a real compositor or process tree.
#
# Rows from docs/ARCHITECTURE.md section 8 that the unit tests and the qgreetd
# integration tests cannot assert (they need a compositor or a real process
# partner):
#
#   * no layer-shell  -> the renderer exits 10, and the supervisor exits 0
#   * the compositor goes away -> the renderer exits 0
#   * no input device for 5 s  -> the renderer exits 0 (fail open)
#   * a protocol error on a live surface -> the renderer exits 70 quickly,
#     without spinning on the dead connection (needs --features fault-injection)
#
# Every other row is covered by `cargo nextest`; see docs/FAILURES.md. Run via
# `just failure-matrix`. No GPU is required (llvmpipe is enough).
set -euo pipefail

cd "$(dirname "$0")/.."

renderer=./target/debug/qgreet-render
supervisor=./target/debug/qgreetd
[ -x "$renderer" ] || { echo "failure-matrix: $renderer missing (cargo build -p qgreet-render)" >&2; exit 2; }
[ -x "$supervisor" ] || { echo "failure-matrix: $supervisor missing (cargo build -p qgreetd)" >&2; exit 2; }

keep="${QGREET_FAILMATRIX_KEEP:-0}"
work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-failmatrix-XXXXXX")"
cleanup() { [ "$keep" = 1 ] || rm -rf "$work"; }
trap cleanup EXIT
fails=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1" >&2; fails=$((fails + 1)); }

# --- no layer-shell: the renderer exits 10 --------------------------------
# weston headless has no zwlr_layer_shell_v1 (scripts/headless.sh).
code=0
timeout 25 scripts/headless.sh --compositor weston -- "$renderer" \
  > "$work/no-layer.log" 2>&1 || code=$?
if [ "$code" -eq 10 ]; then
  ok "no layer-shell: renderer exits 10"
else
  bad "no layer-shell: renderer exited $code (want 10)"; tail -8 "$work/no-layer.log" >&2
fi

# --- no layer-shell: the supervisor still exits 0 -------------------------
mkdir -p "$work/videos"
: > "$work/videos/a.mp4"
cfg="$work/config.json"
printf '{"videoDirectory": "%s", "mode": "random", "playback": 1, "audio": false, "logLevel": "info"}\n' \
  "$work/videos" > "$cfg"
code=0
timeout 25 scripts/headless.sh --compositor weston -- \
  env -u JOURNAL_STREAM QGREET_DRY_VOLUME=1 \
  XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache" XDG_CONFIG_HOME="$work/xdg" \
  "$supervisor" --render "$renderer" --config "$cfg" \
  > "$work/supervisor.log" 2>&1 || code=$?
if [ "$code" -eq 0 ]; then
  ok "no layer-shell: supervisor exits 0"
else
  bad "no layer-shell: supervisor exited $code (want 0)"; sed -n '1,20p' "$work/supervisor.log" >&2
fi

# --- the compositor goes away: the renderer exits 0 -----------------------
code=0
timeout 30 scripts/headless.sh --kill-after 4 -- "$renderer" \
  > "$work/compositor-gone.log" 2>&1 || code=$?
if [ "$code" -eq 0 ]; then
  ok "compositor gone: renderer exits 0"
else
  bad "compositor gone: renderer exited $code (want 0)"; tail -8 "$work/compositor-gone.log" >&2
fi

# --- no input device for 5 s: the renderer exits 0 (fail open) -------------
# headless sway sets WLR_LIBINPUT_NO_DEVICES=1, so no seat has an input
# capability and the renderer cannot be unlocked.
code=0
timeout 20 scripts/headless.sh -- "$renderer" > "$work/no-input.log" 2>&1 || code=$?
if [ "$code" -eq 0 ] && grep -q "no keyboard, pointer or touch capability" "$work/no-input.log"; then
  ok "no input device: renderer exits 0 (fail open)"
else
  bad "no input device: renderer exited $code (want 0 with the no-input warning)"; tail -8 "$work/no-input.log" >&2
fi

# --- a protocol error on a live surface: exit fast, no spin (item 4) --------
# `wl_surface.set_buffer_scale(0)` is a real server-side protocol error. The
# renderer must notice the dead connection and exit with the crash code (70)
# within ~1 s so the supervisor restarts it, never loop on the dead connection
# (the shipped bug wrote thousands of "Protocol error" lines and spun).
start=$(date +%s.%N)
code=0
timeout 20 scripts/headless.sh -- env QGREET_FAULT=protocol-error "$renderer" \
  > "$work/protocol-error.log" 2>&1 || code=$?
end=$(date +%s.%N)
el=$(awk -v a="$start" -v b="$end" 'BEGIN{printf "%.2f", b-a}')
if [ "$code" -eq 70 ] && awk -v e="$el" 'BEGIN{exit !(e<5)}'; then
  ok "protocol error: exit 70 in ${el}s (fast, no spin)"
else
  bad "protocol error: exit $code in ${el}s (want 70 in <5 s)"; tail -8 "$work/protocol-error.log" >&2
fi
lines=$(grep -c "Protocol error" "$work/protocol-error.log" || true)
if [ "$lines" -le 5 ]; then
  ok "protocol error: ${lines} protocol-error line(s) (no spin)"
else
  bad "protocol error: ${lines} protocol-error lines (looks like a spin)"
fi

if [ "$fails" -ne 0 ]; then
  echo "failure-matrix: $fails check(s) failed" >&2
  [ "$keep" = 1 ] && echo "failure-matrix: logs in $work" >&2
  exit 1
fi
[ "$keep" = 1 ] && echo "failure-matrix: logs kept in $work"
echo "PASS: failure-matrix scripted checks"
