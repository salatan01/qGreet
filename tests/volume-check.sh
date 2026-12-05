#!/usr/bin/env bash
# Startup-volume check (M6).
#
#   tests/volume-check.sh
#
# Drives the real qgreetd against qgreet-fake-render and a fake `wpctl` that
# records the default sink's volume and mute state before and after, and proves:
#
#   * when `volume` is set, the sink is set to exactly that value at launch and
#     never louder (no blast); the fake logs every command, so an accidental
#     100% set is caught;
#   * `unmuteOnStart: true` unmutes a muted sink; `false` leaves the mute state
#     alone;
#   * audio is only enabled after the volume has been read back;
#   * `volume: null` never invokes `wpctl` and enables audio immediately;
#   * `QGREET_DRY_VOLUME=1` never invokes `wpctl` and stays muted.
#
# No compositor is needed: qgreetd talks to the fake renderer over a socketpair
# and the fake `wpctl` is a shell script in a temp dir, so this is CI-safe and
# never touches the developer's real PipeWire.

set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

for tool in awk timeout; do
  command -v "$tool" >/dev/null || fail "$tool is missing; run inside the devShell"
done
[ -x target/debug/qgreetd ] || fail "build qgreetd first (cargo build -p qgreetd)"
[ -x target/debug/qgreet-fake-render ] || fail "build qgreet-fake-render first"

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-volume-XXXXXX")"
trap 'if [ -n "${QGREET_VOLUME_KEEP:-}" ]; then echo "logs kept in $work" >&2; else rm -rf "$work"; fi' EXIT

# A fake `wpctl` backed by files. It models the sink as a volume percentage and a
# mute flag, records every invocation in `calls`, and prints `get-volume` output
# the way the real tool does (`Volume: 0.20` / `Volume: 0.20 [MUTED]`).
fake_wpctl() { # dir
  local dir=$1
  cat > "$dir/wpctl" <<SH
#!/bin/sh
echo "\$*" >> '$dir/calls'
case "\$1" in
  set-volume) printf '%s' "\$5" | tr -d '%' > '$dir/volume' ;;
  set-mute) printf '%s' "\$3" > '$dir/mute' ;;
  get-volume)
    v=\$(cat '$dir/volume' 2>/dev/null || echo 0)
    m=\$(cat '$dir/mute' 2>/dev/null || echo 0)
    suffix=''
    if [ "\$m" = 1 ]; then suffix=' [MUTED]'; fi
    printf 'Volume: %d.%02d%s\n' \$((v / 100)) \$((v % 100)) "\$suffix" ;;
esac
exit 0
SH
  chmod +x "$dir/wpctl"
}

# Read the fake sink state directly (same shape as `wpctl get-volume`, but it
# does not touch `calls`, so `calls` shows only what qgreetd did).
read_state() { # dir
  local dir=$1 v m
  v=$(cat "$dir/volume" 2>/dev/null || echo 0)
  m=$(cat "$dir/mute" 2>/dev/null || echo 0)
  if [ "$m" = 1 ]; then
    printf 'Volume: %d.%02d [MUTED]\n' $((v / 100)) $((v % 100))
  else
    printf 'Volume: %d.%02d\n' $((v / 100)) $((v % 100))
  fi
}

# Run one supervisor case and print the before/after sink state.
#
#   run_case NAME START_PCT START_MUTE VOLUME_JSON UNMUTE AUDIO DRY
#
# VOLUME_JSON is `20` or `null`. Leaves the log in $work/<NAME>.log and the fake
# sink state under $work/<NAME>/.
run_case() { # name start_pct start_mute volume_json unmute audio dry
  local name=$1 start_pct=$2 start_mute=$3 volume_json=$4 unmute=$5 audio=$6 dry=$7
  local dir="$work/$name"
  mkdir -p "$dir"
  printf '%s' "$start_pct" > "$dir/volume"
  printf '%s' "$start_mute" > "$dir/mute"
  fake_wpctl "$dir"

  local videos="$dir/videos"
  mkdir -p "$videos"
  printf '\032\105\337\243' > "$videos/clip.mp4" # a fake video; only needs to exist

  cat > "$dir/config.json" <<JSON
{
  "videoDirectory": ["$videos"],
  "mode": "random",
  "playback": 1,
  "volume": $volume_json,
  "unmuteOnStart": $unmute,
  "audio": $audio,
  "poster": false,
  "maxLifetimeSec": 0
}
JSON

  local before
  before="$(read_state "$dir")"
  echo "  [$name] before: $before (start ${start_pct}% mute=$start_mute)"
  : > "$dir/calls" # only qgreetd's calls from here on

  # `hang` makes the fake renderer send Hello and then sleep forever, so the
  # supervisor runs until we stop it (instead of exiting on the fake unlock).
  env -u JOURNAL_STREAM QGREET_CONFIG="$dir/config.json" \
      QGREET_RENDER="$PWD/target/debug/qgreet-fake-render" \
      QGREET_WPCTL="$dir/wpctl" \
      QGREET_FAKE_MODES=hang \
      QGREET_DRY_VOLUME="$dry" \
      XDG_STATE_HOME="$dir/state" XDG_CACHE_HOME="$dir/cache" \
      RUST_LOG="qgreetd=debug" \
      target/debug/qgreetd --windowed >"$dir/log" 2>&1 &
  local pid=$!

  # Wait for the volume/audio decision before stopping the supervisor.
  local deadline=$((SECONDS + 8))
  while [ "$SECONDS" -lt "$deadline" ]; do
    if grep -qE "volume verified by read-back|audio enabled|audio stays muted|dry-run" "$dir/log" 2>/dev/null; then
      break
    fi
    sleep 0.1
  done
  sleep 0.4 # let the read-back and the enable land
  kill -TERM "$pid" 2>/dev/null || true
  local waited=0
  while kill -0 "$pid" 2>/dev/null && [ "$waited" -lt 20 ]; do
    sleep 0.1
    waited=$((waited + 1))
  done
  kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true

  local after
  after="$(read_state "$dir")"
  echo "  [$name] after:  $after"
  echo "  [$name] wpctl calls: $(tr '\n' ';' < "$dir/calls")"
}

echo "== startup volume: fake wpctl, real qgreetd =="

# 1. The headline case: a loud, unmuted desktop; volume 20 must be exact and unmuted.
run_case exact 65 0 20 true true 0
final="$(read_state "$work/exact")"
case "$final" in
  "Volume: 0.20") ;;
  *) fail "volume 20: sink reads '$final', expected 'Volume: 0.20'" ;;
esac
grep -q "set-volume -l 1.0 @DEFAULT_AUDIO_SINK@ 20%" "$work/exact/calls" \
  || fail "volume 20: did not set the sink to 20%"
grep -q "set-mute @DEFAULT_AUDIO_SINK@ 0" "$work/exact/calls" \
  || fail "volume 20: did not unmute"
# Never blast: no set-volume value above 20%.
if awk '{ for (i = 1; i <= NF; i++) if ($i ~ /^[0-9]+%$/ && ($i + 0) > 20) bad = 1 } END { exit !bad }' "$work/exact/calls"; then
  fail "volume 20: a set-volume call was louder than 20%"
fi
grep -q "audio enabled after volume read-back" "$work/exact/log" \
  || fail "volume 20: audio was not enabled after read-back"

# 2. A muted desktop, unmuteOnStart true -> ends unmuted at exactly 20.
run_case unmute 50 1 20 true true 0
final="$(read_state "$work/unmute")"
case "$final" in
  "Volume: 0.20") ;;
  *) fail "unmuteOnStart true: sink reads '$final', expected 'Volume: 0.20'" ;;
esac

# 3. A muted desktop, unmuteOnStart false -> volume set, mute state preserved.
run_case keep-mute 50 1 20 false true 0
final="$(read_state "$work/keep-mute")"
case "$final" in
  "Volume: 0.20 [MUTED]") ;;
  *) fail "unmuteOnStart false: sink reads '$final', expected it to stay muted" ;;
esac
if grep -q "set-mute" "$work/keep-mute/calls"; then
  fail "unmuteOnStart false: set-mute was called"
fi

# 4. volume null -> never touch the sink; audio enabled immediately.
run_case null-volume 65 0 null true true 0
final="$(read_state "$work/null-volume")"
case "$final" in
  "Volume: 0.65") ;;
  *) fail "volume null: sink reads '$final', expected it untouched at 'Volume: 0.65'" ;;
esac
if [ -s "$work/null-volume/calls" ]; then
  fail "volume null: wpctl was invoked ($(tr '\n' ';' < "$work/null-volume/calls"))"
fi
grep -q "audio enabled (volume is not managed)" "$work/null-volume/log" \
  || fail "volume null: audio was not enabled"

# 5. dry-run -> never touch the sink; audio stays muted.
run_case dry-run 65 0 20 true true 1
final="$(read_state "$work/dry-run")"
case "$final" in
  "Volume: 0.65") ;;
  *) fail "dry-run: sink reads '$final', expected it untouched at 'Volume: 0.65'" ;;
esac
if [ -s "$work/dry-run/calls" ]; then
  fail "dry-run: wpctl was invoked ($(tr '\n' ';' < "$work/dry-run/calls"))"
fi
grep -q "dry-run: not invoking wpctl" "$work/dry-run/log" \
  || fail "dry-run: the supervisor did not report the dry-run"

echo "PASS: startup volume is exact, never louder than configured, and the mute rule holds"
