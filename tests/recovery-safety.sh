#!/usr/bin/env bash
# M7 regression: recovery-check must not kill a build process on a SKIP path.
# Execute the destructive pkill regression inside a private PID namespace so
# even the pre-fix script cannot affect processes on the host.
set -euo pipefail

fail() { echo "FAIL: $*" >&2; exit 1; }
repo=$(cd "$(dirname "$0")/.." && pwd)
command -v unshare >/dev/null 2>&1 || { echo "SKIP: unshare is unavailable"; exit 0; }
unshare -rpf --mount-proc true 2>/dev/null \
  || { echo "SKIP: private PID namespace unavailable"; exit 0; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# The helper process presents a rustc-like command line without embedding the
# match string in the test driver's argv (which would make pgrep self-match).
cat >"$tmp/compiler" <<'EOF'
#!/bin/sh
exec /bin/sh -c 'while :; do sleep 1; done' rustc crates/qgreetd/src/main.rs
EOF
chmod +x "$tmp/compiler"

cat >"$tmp/driver" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
compiler=$1
recovery=$2
"$compiler" & compiler_pid=$!
trap 'kill "$compiler_pid" 2>/dev/null || true; wait "$compiler_pid" 2>/dev/null || true' EXIT
sleep 0.3
kill -0 "$compiler_pid" 2>/dev/null || { echo 'FAIL: compiler fixture did not start'; exit 1; }
"$recovery"
if kill -0 "$compiler_pid" 2>/dev/null; then
  echo 'PASS: a recovery-check SKIP leaves the unrelated compiler alive'
else
  echo 'FAIL: recovery-check killed the compiler on its SKIP cleanup path'
  exit 1
fi
EOF
chmod +x "$tmp/driver"

unshare -rpf --mount-proc "$tmp/driver" "$tmp/compiler" "$repo/tests/recovery.sh"
