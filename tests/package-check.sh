#!/usr/bin/env bash
# M7: the built package exists and its wrappers carry the environment the
# installed greeter needs. Static checks only; the renderer is never run.
set -euo pipefail

root="${1:-result}"
fail() { echo "FAIL: $*" >&2; exit 1; }

[ -x "$root/bin/qgreetd" ]        || fail "no $root/bin/qgreetd"
[ -x "$root/bin/qgreet-render" ]  || fail "no $root/bin/qgreet-render"
[ ! -e "$root/bin/qgreet-fake-render" ] \
  || fail "test double qgreet-fake-render was shipped"

# qgreetd must find its renderer and wpctl.
grep -q 'QGREET_RENDER' "$root/bin/qgreetd"        || fail "qgreetd wrapper does not set QGREET_RENDER"
grep -q 'wireplumber'   "$root/bin/qgreetd"        || fail "qgreetd PATH has no wireplumber (wpctl)"

# qgreet-render must reach the runtime libs and the host GPU driver.
grep -q 'LD_LIBRARY_PATH'        "$root/bin/qgreet-render" || fail "qgreet-render wrapper has no LD_LIBRARY_PATH"
grep -q '/run/opengl-driver/lib' "$root/bin/qgreet-render" || fail "qgreet-render wrapper has no host driver dir"
grep -q 'LIBVA_DRIVERS_PATH'     "$root/bin/qgreet-render" || fail "qgreet-render wrapper has no LIBVA_DRIVERS_PATH"
grep -q '/run/opengl-driver/lib/dri' "$root/bin/qgreet-render" || fail "qgreet-render wrapper has no LIBVA driver dir"

# The LIBVA default must be guarded (--set-default), so an explicit user value wins.
# makeWrapper renders it as: export LIBVA_DRIVERS_PATH=${LIBVA_DRIVERS_PATH-'/run/opengl-driver/lib/dri'}
grep -Eq 'LIBVA_DRIVERS_PATH=\$\{LIBVA_DRIVERS_PATH[-:]' "$root/bin/qgreet-render" \
  || grep -Eq 'if \[ -z .*LIBVA_DRIVERS_PATH' "$root/bin/qgreet-render" \
  || fail "LIBVA_DRIVERS_PATH default is not guarded (--set-default)"

# Dev-only variables must never be set by the wrapper scripts. (The wrapped ELF
# binaries legitimately contain these names as literals in their string tables,
# because the code reads them; only an exported value in the wrapper is a leak.)
if grep -E 'QGREET_DRY_VOLUME|QGREET_WPCTL|QGREET_CONFIG|QGREET_WINDOWED|QGREET_FRAME_STATS|LIBGL_ALWAYS_SOFTWARE' \
     "$root/bin/qgreetd" "$root/bin/qgreet-render" >/dev/null; then
  fail "dev-only variables leaked into the package wrappers"
fi

echo "PASS: package is present and wrapped (renderer env, wpctl on PATH, guarded LIBVA default, no dev vars)"
