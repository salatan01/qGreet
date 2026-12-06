#!/usr/bin/env bash
# The documented recovery recipe must kill a stuck greeter.
#
# We use decoy processes whose argv[0] is `qgreetd` / `qgreet-render`, so the
# documented `pkill -f` recipe matches exactly what a real stuck greeter would
# present. Before killing anything we assert that OUR decoys are the only
# processes matching; if not (e.g. a concurrent build has `crates/qgreetd` on a
# compiler command line), we skip rather than kill something unrelated.
set -euo pipefail

fail() { echo "FAIL: $*" >&2; exit 1; }
cleanup() {
  pkill -f 'qgreet-render' >/dev/null 2>&1 || true
  pkill -f 'qgreetd' >/dev/null 2>&1 || true
}
trap cleanup EXIT

setsid bash -c 'exec -a qgreetd sleep 300' & d=$!
setsid bash -c 'exec -a qgreet-render sleep 300' & r=$!
sleep 0.3
kill -0 "$d" 2>/dev/null || fail "qgreetd decoy did not start"
kill -0 "$r" 2>/dev/null || fail "qgreet-render decoy did not start"

# Safety: no unrelated qgreetd/qgreet-render processes (skip, don't kill them).
n_render=$(pgrep -fc 'qgreet-render' 2>/dev/null || echo 0)
n_greet=$(pgrep -fc 'qgreetd' 2>/dev/null || echo 0)
if [ "$n_render" != 1 ] || [ "$n_greet" != 1 ]; then
  echo "SKIP: unrelated qgreetd/qgreet-render processes present (greetd=$n_greet render=$n_render)"
  exit 0
fi

# The installed-system recovery recipe (the equivalent of `just panic`):
pkill -f 'qgreet-render' >/dev/null 2>&1 || true
pkill -f 'qgreetd' >/dev/null 2>&1 || true
sleep 0.5
kill -0 "$d" 2>/dev/null && fail "qgreetd survived the recovery recipe"
kill -0 "$r" 2>/dev/null && fail "qgreet-render survived the recovery recipe"
echo "PASS: the pkill recovery recipe clears a stuck greeter"
