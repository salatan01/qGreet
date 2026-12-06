#!/usr/bin/env bash
# The documented recovery recipe must kill a stuck greeter.
#
# We use decoy processes whose command line is a path ending in `qgreetd` /
# `qgreet-render`, so the documented `pkill -f` recipe matches exactly what a
# real stuck greeter would present. Before killing anything we assert that OUR
# decoys are the only processes matching; if not (e.g. a concurrent build has
# `crates/qgreetd` on a compiler command line), we skip rather than kill
# something unrelated.
#
# The decoys are tiny scripts invoked by path (not `exec -a`): in the nix
# devshell `sleep` is a coreutils multi-call binary that dispatches on argv[0],
# so `exec -a qgreetd sleep` fails with "unknown program 'qgreetd'".
set -euo pipefail

fail() { echo "FAIL: $*" >&2; exit 1; }
tmp="$(mktemp -d)"
cleanup() {
  # Never use the broad recovery recipe here: this trap also runs on SKIP/error
  # paths, where it could kill the unrelated process that caused the skip.
  kill "${d:-}" "${r:-}" 2>/dev/null || true
  wait "${d:-}" "${r:-}" 2>/dev/null || true
  rm -rf "$tmp"
}
trap cleanup EXIT

for name in qgreetd qgreet-render; do
  printf '#!/bin/sh\nwhile :; do sleep 1; done\n' > "$tmp/$name"
  chmod +x "$tmp/$name"
done

"$tmp/qgreetd" & d=$!
"$tmp/qgreet-render" & r=$!
sleep 0.4
kill -0 "$d" 2>/dev/null || fail "qgreetd decoy did not start"
kill -0 "$r" 2>/dev/null || fail "qgreet-render decoy did not start"

# Safety: refuse to run if a qgreet build is in flight, because the documented
# `pkill -f` would then match compiler command lines like `... crates/qgreetd/src/...`.
if pgrep -f 'crates/qgreet' >/dev/null 2>&1; then
  echo "SKIP: a qgreet build appears to be running"
  exit 0
fi
# Safety: only our decoys may carry the greeter names (checked by process name,
# `-x`, so the test harness's own command line cannot be a false positive).
n_greet=$(pgrep -xc qgreetd 2>/dev/null || echo 0)
n_render=$(pgrep -xc qgreet-render 2>/dev/null || echo 0)
if [ "$n_greet" != 1 ] || [ "$n_render" != 1 ]; then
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
