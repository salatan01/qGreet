#!/usr/bin/env bash
# M7 launch contract, exercised against the real systemd user manager.
#
# Two kinds of probe:
#   * transient units (systemd-run) for the Type=notify / READY / restart semantics;
#   * two hand-written throwaway unit files in the user runtime dir for Requisite,
#     which needs a named unit systemd already knows about.
# Nothing persistent is written: every transient unit is stopped and every runtime
# unit file is removed (with a daemon-reload) in the trap below.
# Requires a user systemd session; skips (exit 0) when there is none.
set -euo pipefail

# `is-system-running` exits non-zero for "degraded"; use reachability instead.
systemctl --user show -p Version --value >/dev/null 2>&1 \
  || { echo "SKIP: no user systemd session"; exit 0; }

fail() { echo "FAIL: $*" >&2; exit 1; }

runtime_dir="/run/user/$(id -u)/systemd/user"
sleep_bin="$(command -v sleep)"
work=$(mktemp -d)
units=(qgreet-probe-ready qgreet-probe-main qgreet-probe-noout qgreet-probe-exit0 qgreet-probe-crash qgreet-probe-unlock)

cleanup() {
  for u in "${units[@]}"; do
    systemctl --user stop "$u" >/dev/null 2>&1 || true
    systemctl --user reset-failed "$u" >/dev/null 2>&1 || true
  done
  systemctl --user stop qgreet-tx.service niri-tx.service >/dev/null 2>&1 || true
  systemctl --user reset-failed qgreet-tx.service niri-tx.service >/dev/null 2>&1 || true
  rm -rf "${runtime_dir:?}/niri-tx.service" "${runtime_dir:?}/qgreet-tx.service" \
         "${runtime_dir:?}/niri-tx.service.wants" 2>/dev/null || true
  systemctl --user daemon-reload >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

run() { # run <unit> <args...>  (args end with the command to exec)
  local unit="$1"; shift
  timeout 20 systemd-run --user --service-type=notify \
    --property=Restart=on-failure --property=RestartPreventExitStatus=0 \
    --property=RestartSec=0.3 --property=StartLimitIntervalSec=60 --property=StartLimitBurst=3 \
    --unit="$unit" "$@" 2>&1
}

echo "== Type=notify / READY / restart =="

# 1. A blocking start waits for READY=1, and returns as soon as it is sent.
# NotifyAccess=all on purpose: this probe notifies from a child (`systemd-notify`),
# which the shipped `main` rejects. Probe 1b proves the shipped setting with the
# real supervisor.
start=$(date +%s.%N)
run qgreet-probe-ready --property=NotifyAccess=all \
  bash -c 'sleep 3; systemd-notify --ready; sleep 60' >/dev/null
end=$(date +%s.%N)
el=$(awk -v a="$start" -v b="$end" 'BEGIN{printf "%.1f", b-a}')
[ "$(systemctl --user is-active qgreet-probe-ready)" = active ] || fail "probe-ready not active"
awk -v e="$el" 'BEGIN{exit !(e>=2.5 && e<=6)}' \
  || fail "blocking start returned at ${el}s, not at READY (~3s)"
echo "  ready:  blocking start returned at ${el}s (process lives 60s) -> it waited for READY"

# 1b. The shipped `NotifyAccess=main` accepts the supervisor's own READY=1.
# qgreetd notifies from the main process; a renderer that never presents a frame
# makes it take the 5 s fallback, which is exactly the boot path for a broken GPU.
qgreetd_bin=""
for c in target/debug/qgreetd result/bin/qgreetd; do
  # Absolute: systemd execs the supervisor with its own working directory, and
  # the supervisor spawns the renderer relative to *its* cwd, not the repo.
  [ -x "$c" ] && { qgreetd_bin="$(readlink -f "$c")"; break; }
done
if [ -n "$qgreetd_bin" ]; then
  mkdir -p "$work/main/videos" "$work/main/state" "$work/main/cache"
  printf '#!/bin/sh\nsleep 60\n' >"$work/main/render"
  chmod +x "$work/main/render"
  printf '{"videoDirectory":["%s"],"mode":"random","playback":0,"volume":null,"audio":false}\n' \
    "$work/main/videos" >"$work/main/config.json"
  start=$(date +%s.%N)
  main_rc=0
  run qgreet-probe-main --property=NotifyAccess=main --property=TimeoutStartSec=30 \
    -E HOME="$work/main" -E XDG_STATE_HOME="$work/main/state" \
    -E XDG_CACHE_HOME="$work/main/cache" -E QGREET_DRY_VOLUME=1 -E RUST_LOG=qgreetd=info \
    "$qgreetd_bin" --render "$work/main/render" --config "$work/main/config.json" \
    >/dev/null || main_rc=$?
  end=$(date +%s.%N)
  el=$(awk -v a="$start" -v b="$end" 'BEGIN{printf "%.1f", b-a}')
  [ "$main_rc" = 0 ] || fail "the real supervisor did not become ready with NotifyAccess=main (rc=$main_rc)"
  [ "$(systemctl --user is-active qgreet-probe-main)" = active ] || fail "probe-main not active"
  awk -v e="$el" 'BEGIN{exit !(e>=4 && e<=12)}' \
    || fail "ready arrived at ${el}s, not at the 5 s no-first-frame fallback"
  systemctl --user stop qgreet-probe-main >/dev/null 2>&1 || true
  sleep 0.6
  [ "$(systemctl --user show -p Result --value qgreet-probe-main)" = success ] \
    || fail "stopping the supervisor did not end in success"
  echo "  main:   shipped NotifyAccess=main accepted the real supervisor's READY at ${el}s"
else
  echo "  main:   SKIP (no built qgreetd; run 'just check' or 'nix build')"
fi

# 1c. The renderer reports no outputs yet (a compositor still bringing a monitor
# up). The supervisor must NOT release READY at the 5 s fallback; it waits for
# the bounded no-outputs cap. The real boot path that shipped this bug.
fake_render=""
for c in target/debug/qgreet-fake-render result/bin/qgreet-fake-render; do
  [ -x "$c" ] && { fake_render="$(readlink -f "$c")"; break; }
done
if [ -n "$qgreetd_bin" ] && [ -n "$fake_render" ]; then
  mkdir -p "$work/noout/videos" "$work/noout/state" "$work/noout/cache"
  printf '{"videoDirectory":["%s"],"mode":"random","playback":0,"volume":null,"audio":false}\n' \
    "$work/noout/videos" >"$work/noout/config.json"
  start=$(date +%s.%N)
  noout_rc=0
  run qgreet-probe-noout --property=NotifyAccess=main --property=TimeoutStartSec=30 \
    -E HOME="$work/noout" -E XDG_STATE_HOME="$work/noout/state" \
    -E XDG_CACHE_HOME="$work/noout/cache" -E QGREET_DRY_VOLUME=1 \
    -E QGREET_FAKE_MODE="no-outputs,no-first-frame" -E QGREET_READY_NO_OUTPUTS_SEC=6 \
    -E RUST_LOG=qgreetd=info \
    "$qgreetd_bin" --render "$fake_render" --config "$work/noout/config.json" \
    >/dev/null || noout_rc=$?
  end=$(date +%s.%N)
  el=$(awk -v a="$start" -v b="$end" 'BEGIN{printf "%.1f", b-a}')
  [ "$noout_rc" = 0 ] || fail "the real supervisor did not become ready with no outputs (rc=$noout_rc)"
  awk -v e="$el" 'BEGIN{exit !(e>=5.5 && e<=12)}' \
    || fail "READY arrived at ${el}s; the no-outputs cap (6 s) was not honoured (5 s fallback fired?)"
  systemctl --user stop qgreet-probe-noout >/dev/null 2>&1 || true
  systemctl --user reset-failed qgreet-probe-noout >/dev/null 2>&1 || true
  echo "  noout:  no-outputs hello held READY past 5 s to the ${el}s cap"
else
  echo "  noout:  SKIP (need built qgreetd and qgreet-fake-render)"
fi

# 2. Dying before READY returns promptly (no deadlock); exit 0 is not restarted.
run qgreet-probe-exit0 bash -c 'sleep 1; exit 0' >/dev/null || true
sleep 2
n=$(systemctl --user show -p NRestarts --value qgreet-probe-exit0 2>/dev/null || echo 0)
result=$(systemctl --user show -p Result --value qgreet-probe-exit0 2>/dev/null || echo "")
main_status=$(systemctl --user show -p ExecMainStatus --value qgreet-probe-exit0 2>/dev/null || echo "")
state=$(systemctl --user is-active qgreet-probe-exit0 2>/dev/null || true)
[ "${n:-0}" = 0 ] || fail "exit 0 before READY was restarted ($n times)"
[ "$result" = protocol ] || fail "exit 0 before READY Result=$result, not protocol"
[ "$main_status" = 0 ] || fail "exit 0 before READY ExecMainStatus=$main_status, not 0"
[ "$state" = failed ] || fail "exit 0 before READY state=$state, not failed"
echo "  exit0:  pre-READY exit is failed/protocol, status=0, NRestarts=0 (no restart)"

# 3. A crash (non-zero) is restarted, then bounded by the start limit (fail open).
# StartLimitBurst=3: after the burst the unit must stop retrying, not loop forever.
run qgreet-probe-crash bash -c 'exit 101' >/dev/null || true
sleep 3
n=$(systemctl --user show -p NRestarts --value qgreet-probe-crash 2>/dev/null || echo 0)
res=$(systemctl --user show -p Result --value qgreet-probe-crash 2>/dev/null || echo "")
awk -v n="$n" 'BEGIN{exit !(n>=1)}' || fail "crash was not restarted (NRestarts=$n)"
awk -v n="$n" 'BEGIN{exit !(n<=3)}' || fail "crash restarted $n times, past StartLimitBurst=3 (not bounded)"
[ "$(systemctl --user is-active qgreet-probe-crash 2>&1)" != active ] \
  || fail "crash loop still active after StartLimitBurst=3"
[ "$res" = start-limit-hit ] || fail "crash loop ended with Result=${res:-?}, not start-limit-hit"
echo "  crash:  restarted ${n} times, then start-limit-hit (bounded, does not loop forever)"

# 4. READY then clean exit 0 (the unlock path) ends inactive/success with no restart.
# A child notifier again, so this probe needs NotifyAccess=all (see probe 1).
run qgreet-probe-unlock --property=NotifyAccess=all \
  bash -c 'sleep 0.5; systemd-notify --ready; sleep 1; exit 0' >/dev/null
sleep 1.5
[ "$(systemctl --user is-active qgreet-probe-unlock)" = inactive ] || fail "unlock did not end inactive"
[ "$(systemctl --user show -p Result --value qgreet-probe-unlock)" = success ] || fail "unlock result != success"
echo "  unlock: inactive (dead), Result=success"

echo "== Requisite (owner amendment) =="

# Hand-written stubs so both units are known to systemd and the dependency can be
# exercised exactly as the real niri.service / qgreet.service pair will be.
mkdir -p "$runtime_dir"
cat > "$runtime_dir/niri-tx.service" <<EOF
[Unit]
Description=niri transient stub
[Service]
Type=simple
ExecStart=$sleep_bin 300
EOF
cat > "$runtime_dir/qgreet-tx.service" <<EOF
[Unit]
Description=qgreet transient stub
Requisite=niri-tx.service
After=niri-tx.service
[Service]
Type=simple
ExecStart=$sleep_bin 300
[Install]
WantedBy=niri-tx.service
EOF
mkdir -p "$runtime_dir/niri-tx.service.wants"
ln -sf ../qgreet-tx.service "$runtime_dir/niri-tx.service.wants/qgreet-tx.service"
systemctl --user daemon-reload

# 5. A manual start while niri is inactive must fail, and must NOT pull niri in
#    (otherwise it would start a second compositor).
start_rc=0
# With pipefail, `$?` is the pipeline status (systemctl's, since tail succeeds).
systemctl --user start qgreet-tx.service 2>&1 | tail -1 || start_rc=$?
[ "$start_rc" != 0 ] || fail "manual start with niri inactive reported success"
[ "$(systemctl --user is-active qgreet-tx.service 2>&1)" != active ] \
  || fail "qgreet-tx is active although niri is inactive"
[ "$(systemctl --user is-active niri-tx.service 2>&1)" != active ] \
  || fail "manual start pulled niri in (would start a second compositor)"
echo "  manual: start failed cleanly (rc=$start_rc), qgreet inactive, niri stayed inactive"

# 6. A session-style start (niri WantedBy-pulls qgreet) succeeds; stopping niri stops qgreet.
systemctl --user reset-failed niri-tx.service qgreet-tx.service >/dev/null 2>&1 || true
systemctl --user start niri-tx.service >/dev/null 2>&1
sleep 0.7
[ "$(systemctl --user is-active niri-tx.service)" = active ] || fail "niri stub did not start"
[ "$(systemctl --user is-active qgreet-tx.service)" = active ] || fail "qgreet was not pulled in with niri"
systemctl --user stop niri-tx.service >/dev/null 2>&1
sleep 0.7
[ "$(systemctl --user is-active qgreet-tx.service 2>&1)" != active ] || fail "qgreet survived niri stopping"
echo "  session: niri pulled qgreet in; stopping niri stopped qgreet"

echo "PASS: start waits for READY, never deadlocks, fail-open exit 0 is never restarted,"
echo "      and Requisite pins qgreet to an already-running niri"
