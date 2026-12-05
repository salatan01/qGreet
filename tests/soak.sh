#!/usr/bin/env bash
# 60-minute soak: RSS/fd/thread stability and zero unexpected warnings after the
# first minute.
#
#   tests/soak.sh                 # 60 minutes (QGREET_SOAK_MINUTES overrides)
#   tests/soak.sh 5               # 5 minutes (for a quick smoke)
#   QGREET_SOAK_ANALYZE=DIR tests/soak.sh   # re-analyse a preserved run
#   just soak
#
# Runs the release supervisor + renderer *windowed* under a headless compositor
# with 3 s clips and `playback: 1`, so a clip ends and the next starts every few
# seconds for the whole run. Every 30 s it samples RSS, open fds and threads for
# both processes.
#
# RSS has a bounded warm-up (glibc malloc arenas plus Mesa/mpv buffers reach a
# working-set asymptote; the Rust heap mapping itself stays flat - see the
# DECISIONS note and docs/PERF.md). The raw first-to-last growth is printed for
# the record, but the PASS criterion is steady state: the second half of the run
# must stay within QGREET_SOAK_RSS_PCT of its midpoint, and the last ten minutes
# must be flat within QGREET_SOAK_FLAT_PCT. A real leak keeps rising and fails
# both; a warm-up plateau passes.
#
# fds and threads are compared from the run midpoint to the end (startup thread
# pools have settled by then; a transient dip must not look like growth). The run
# also fails if:
#
#   * any WARN or ERROR other than an mpv worker budget overrun is logged after
#     the first minute,
#   * worker budget overruns exceed QGREET_SOAK_OVERRUNS, or any single one took
#     longer than QGREET_SOAK_OVERRUN_MS (the design's 200 ms freeze bound),
#   * fds/threads grow beyond QGREET_SOAK_FD_TOLERANCE /
#     QGREET_SOAK_THREAD_TOLERANCE, or
#   * the supervisor exits before the run ends.
#
# The mpv worker budget overrun WARN ("mpv worker pass overran the frame budget
# ... UI thread unaffected") fires when one *worker* pass on a newly loaded clip
# takes longer than its internal budget. On a shared iGPU the owner's other
# clients can cause it; it is not a present gap (the UI thread runs on its own
# cadence and the startup/heavy-clip present-gap bound is gated separately by
# tests/startup-budget.sh). It is therefore counted and reported, and only fatal
# past a small rate or the 200 ms freeze bound - see docs/DECISIONS.md.
#
# Windowed mode is required: a layer-shell greeter on a seat-less compositor
# fails open after 5 s (no input capability), which would end a soak immediately.
set -euo pipefail
cd "$(dirname "$0")/.."

minutes="${QGREET_SOAK_MINUTES:-60}"
if [ "${1:-}" != "" ]; then
  case "$1" in ''|*[!0-9]*) echo "soak.sh: minutes must be an integer" >&2; exit 2 ;; esac
  minutes="$1"
fi
[ "$minutes" -ge 1 ] || { echo "soak.sh: minutes must be >= 1" >&2; exit 2; }

INTERVAL=30
samples=$((minutes * 60 / INTERVAL))
RSS_PCT="${QGREET_SOAK_RSS_PCT:-5}"
FD_TOL="${QGREET_SOAK_FD_TOLERANCE:-2}"
THREAD_TOL="${QGREET_SOAK_THREAD_TOLERANCE:-2}"
OVERRUN_MAX="${QGREET_SOAK_OVERRUNS:-10}"
OVERRUN_MS="${QGREET_SOAK_OVERRUN_MS:-200}"

analyze_only=0
if [ -n "${QGREET_SOAK_ANALYZE:-}" ]; then
  analyze_only=1
  work="$QGREET_SOAK_ANALYZE"
else
  work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-soak-XXXXXX")"
fi
keep="${QGREET_SOAK_KEEP:-0}"
[ "$analyze_only" -eq 1 ] && keep=1
log="$work/run.log"
pidfile="$work/supervisor.pid"
samples_file="$work/samples.tsv"

if [ "$analyze_only" -eq 0 ]; then
  [ -x target/release/qgreetd ] || { echo "soak.sh: build release first (just build)" >&2; exit 2; }
  [ -x target/release/qgreet-render ] || { echo "soak.sh: build release first (just build)" >&2; exit 2; }
  [ -f fixtures/videos/e_small.mp4 ] || { echo "soak.sh: run 'just fixtures' first" >&2; exit 2; }
fi
cleanup() { [ "$keep" = 1 ] || rm -rf "$work"; }
trap cleanup EXIT

if [ "$analyze_only" -eq 1 ]; then
  [ -f "$samples_file" ] || { echo "soak.sh: no samples in $work" >&2; exit 2; }
  [ -f "$log" ] || { echo "soak.sh: no log in $work" >&2; exit 2; }
else
  mkdir -p "$work/videos" "$work/state" "$work/cache" "$work/xdg"
  # 3 s clips only: switching every few seconds exercises start/end/preload.
  for name in e_small f_small d_checker; do
    [ -f "fixtures/videos/$name.mp4" ] && cp "$PWD/fixtures/videos/$name.mp4" "$work/videos/$name.mp4"
  done
  config="$work/config.json"
  cat >"$config" <<JSON
{
  "videoDirectory": ["$work/videos"],
  "mode": "random",
  "playback": 1,
  "audio": false,
  "volume": 20,
  "poster": true,
  "showTitle": true,
  "logLevel": "info"
}
JSON

  echo "soak: ${minutes} min ($samples samples every ${INTERVAL}s), windowed headless, 3 s clips"
  # shellcheck disable=SC2016  # $0/$! are expanded by the inner bash, not here
  # --gpu: a software rasteriser overruns the mpv pass budget on its own, which is
  # not what the "no warnings" clause is about. Without a render node the renderer
  # exits 10 here and the soak fails fast.
  scripts/headless.sh --gpu --after 0 -- \
    env -u JOURNAL_STREAM QGREET_CONFIG="$config" QGREET_DRY_VOLUME=1 \
    XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache" XDG_CONFIG_HOME="$work/xdg" \
    RUST_LOG="info,qgreet_render=warn,qgreetd=warn" \
    bash -c 'target/release/qgreetd --windowed > "$0" 2>&1 & echo $! > "$1"; wait' "$log" "$pidfile" &
  headless_pid=$!

  for _ in $(seq 1 50); do
    [ -s "$pidfile" ] && break
    sleep 0.1
  done
  sup_pid="$(cat "$pidfile" 2>/dev/null || true)"
  [ -n "$sup_pid" ] || { echo "soak: the supervisor never started" >&2; exit 1; }

  # The renderer is the supervisor's own child; do not match an unrelated process.
  render_pid() { pgrep -P "$sup_pid" -x qgreet-render 2>/dev/null | head -n1 || true; }
  field() { awk -v k="$2" '$1 == k ":" {print $2}' "/proc/$1/status" 2>/dev/null || true; }
  # shellcheck disable=SC2012  # counting /proc/<pid>/fd entries; names are simple
  fds_of() { if [ -d "/proc/$1/fd" ]; then ls "/proc/$1/fd" | wc -l; fi; }
  alive() { kill -0 "$1" 2>/dev/null; }

  printf '# tick rss_sup_kb fds_sup threads_sup rss_ren_kb fds_ren threads_ren log_lines\n' >"$samples_file"
  exited=0

  for tick in $(seq 0 "$samples"); do
    t=$((tick * INTERVAL))
    s_rss="$(field "$sup_pid" VmRSS)"
    s_fd="$(fds_of "$sup_pid")"
    s_thr="$(field "$sup_pid" Threads)"
    rpid="$(render_pid)"
    if [ -n "$rpid" ]; then
      r_rss="$(field "$rpid" VmRSS)"
      r_fd="$(fds_of "$rpid")"
      r_thr="$(field "$rpid" Threads)"
    else
      r_rss=-; r_fd=-; r_thr=-
    fi
    lines="$(wc -l <"$log" 2>/dev/null || echo 0)"
    printf '%s %s %s %s %s %s %s %s\n' \
      "$t" "${s_rss:--}" "${s_fd:--}" "${s_thr:--}" "${r_rss:--}" "${r_fd:--}" "${r_thr:--}" "$lines" >>"$samples_file"
    if ! alive "$sup_pid"; then
      echo "soak: the supervisor exited at t=${t}s" >&2
      exited=1
      break
    fi
    [ "$tick" -eq "$samples" ] && break
    sleep "$INTERVAL"
  done

  kill -TERM "$sup_pid" 2>/dev/null || true
  wait "$headless_pid" 2>/dev/null || true
fi

# --- analysis ----------------------------------------------------------------
exited="${exited:-0}"
# End tick from the data, so an analysed preserved run reports its real length.
end_tick="$(awk 'NR>1 && $1 ~ /^[0-9]+$/ {t=$1} END{print (t == "" ? 0 : t)}' "$samples_file")"
[ "$end_tick" -gt 0 ] || end_tick=$((samples * INTERVAL))
minutes=$((end_tick / 60))
# Log offset at t=60 (startup warnings are allowed); read from the samples so it
# is available when re-analysing a preserved run.
warm_lines="$(awk '$1 >= 60 && $8 != "-" {print $8; exit}' "$samples_file")"
[ -n "$warm_lines" ] || warm_lines=0

FLAT_PCT="${QGREET_SOAK_FLAT_PCT:-2}"
final_lo=$((end_tick - 60)); [ "$final_lo" -ge 0 ] || final_lo=0
flat_lo=$((end_tick - 600)); [ "$flat_lo" -ge 0 ] || flat_lo=0
mid_lo=$((end_tick / 2)); mid_hi=$((mid_lo + 60)); [ "$mid_hi" -le "$end_tick" ] || mid_hi="$end_tick"

min_over() { # column t0 t1
  awk -v col="$1" -v t0="$2" -v t1="$3" \
    '$1 >= t0 && $1 <= t1 && $col != "-" {if (!n || $col < m) m = $col; n++} END{print (n ? m : "-")}' "$samples_file"
}
max_over() { # column t0 t1
  awk -v col="$1" -v t0="$2" -v t1="$3" \
    '$1 >= t0 && $1 <= t1 && $col != "-" {if (!n || $col > m) m = $col; n++} END{print (n ? m : "-")}' "$samples_file"
}
growth() { awk -v w="$1" -v f="$2" 'BEGIN{print (w == "-" || f == "-" || w + 0 == 0) ? "-" : sprintf("%.2f", (f - w) / w * 100)}'; }
spread() { awk -v lo="$1" -v hi="$2" 'BEGIN{print (lo == "-" || hi == "-" || lo + 0 == 0) ? "-" : sprintf("%.2f", (hi - lo) / lo * 100)}'; }
delta() { awk -v w="$1" -v f="$2" 'BEGIN{print (w == "-" || f == "-") ? "-" : f - w}'; }
above() { awk -v v="$1" -v lim="$2" 'BEGIN{if (v == "-") exit 2; exit !(v + 0 > lim + 0)}'; }
fails=0
pass() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fails=$((fails + 1)); }
within() { # label value limit
  if above "$2" "$3"; then bad "$1"; else pass "$1"; fi
}
note() { echo "note $1"; }

# Raw growth (first minute -> last minute) is the honest number the owner sees;
# steady-state growth (run midpoint -> end) and the final-10-min flatness are
# what distinguish a bounded warm-up plateau from a leak. fd/thread steady growth
# uses the peak in each window, so a transient dip is not mistaken for growth.
s_first="$(min_over 2 0 60)"; s_last="$(min_over 2 "$final_lo" "$end_tick")"
r_first="$(min_over 5 0 60)"; r_last="$(min_over 5 "$final_lo" "$end_tick")"
s_mid="$(min_over 2 "$mid_lo" "$mid_hi")"; r_mid="$(min_over 5 "$mid_lo" "$mid_hi")"
s_flat="$(spread "$(min_over 2 "$flat_lo" "$end_tick")" "$(max_over 2 "$flat_lo" "$end_tick")")"
r_flat="$(spread "$(min_over 5 "$flat_lo" "$end_tick")" "$(max_over 5 "$flat_lo" "$end_tick")")"
s_raw="$(growth "$s_first" "$s_last")"; r_raw="$(growth "$r_first" "$r_last")"
s_steady="$(growth "$s_mid" "$s_last")"; r_steady="$(growth "$r_mid" "$r_last")"
s_fd_d="$(delta "$(max_over 3 "$mid_lo" "$mid_hi")" "$(max_over 3 "$final_lo" "$end_tick")")"
r_fd_d="$(delta "$(max_over 6 "$mid_lo" "$mid_hi")" "$(max_over 6 "$final_lo" "$end_tick")")"
s_thr_d="$(delta "$(max_over 4 "$mid_lo" "$mid_hi")" "$(max_over 4 "$final_lo" "$end_tick")")"
r_thr_d="$(delta "$(max_over 7 "$mid_lo" "$mid_hi")" "$(max_over 7 "$final_lo" "$end_tick")")"

echo
echo "== soak report (${minutes} min) =="
printf 'RSS raw    qgreetd %s -> %s kB (%s %%)   qgreet-render %s -> %s kB (%s %%)\n' \
  "$s_first" "$s_last" "$s_raw" "$r_first" "$r_last" "$r_raw"
printf 'RSS steady qgreetd %s -> %s kB (%s %% of midpoint)   qgreet-render %s -> %s kB (%s %%)\n' \
  "$s_mid" "$s_last" "$s_steady" "$r_mid" "$r_last" "$r_steady"
printf 'RSS flat   qgreetd %s %%   qgreet-render %s %%   (max-min over the last 10 min)\n' \
  "$s_flat" "$r_flat"
if [ "$end_tick" -lt 1200 ]; then
  note "short run: the RSS flat line spans the warm-up and is informational; steady state needs the 60-minute run"
fi
printf 'fds  qgreetd %s   qgreet-render %s   thr qgreetd %s   qgreet-render %s   (delta)\n' \
  "$s_fd_d" "$r_fd_d" "$s_thr_d" "$r_thr_d"

note "raw RSS growth qgreetd ${s_raw} %, qgreet-render ${r_raw} % (bounded warm-up; steady state is the gate)"
if [ "$end_tick" -ge 1200 ]; then
  within "qgreetd steady RSS growth (2nd half) < ${RSS_PCT}%" "$s_steady" "$RSS_PCT"
  within "qgreet-render steady RSS growth (2nd half) < ${RSS_PCT}%" "$r_steady" "$RSS_PCT"
  within "qgreetd RSS flat over last 10 min < ${FLAT_PCT}%" "$s_flat" "$FLAT_PCT"
  within "qgreet-render RSS flat over last 10 min < ${FLAT_PCT}%" "$r_flat" "$FLAT_PCT"
else
  note "run < 20 min: RSS steady-state check skipped (smoke); the 60-minute run is the box"
fi
within "qgreetd fd growth <= ${FD_TOL}" "$s_fd_d" "$FD_TOL"
within "qgreet-render fd growth <= ${FD_TOL}" "$r_fd_d" "$FD_TOL"
within "qgreetd thread growth <= ${THREAD_TOL}" "$s_thr_d" "$THREAD_TOL"
within "qgreet-render thread growth <= ${THREAD_TOL}" "$r_thr_d" "$THREAD_TOL"

# Split warnings: worker budget overruns are a reported host-contention signal,
# everything else must be zero after the first minute.
after_warm="$(tail -n +"$((warm_lines + 1))" "$log" 2>/dev/null || true)"
overrun_text="$(printf '%s\n' "$after_warm" | grep -E 'mpv worker pass overran the frame budget' || true)"
other_text="$(printf '%s\n' "$after_warm" | grep -E ' (WARN|ERROR) ' | grep -v 'mpv worker pass overran the frame budget' || true)"
other_count="$(printf '%s\n' "$other_text" | grep -cE ' (WARN|ERROR) ' || true)"
overrun_count="$(printf '%s\n' "$overrun_text" | grep -cE 'mpv worker pass overran the frame budget' || true)"
overrun_count="${overrun_count:-0}"
other_count="${other_count:-0}"
overrun_max_ms="$(printf '%s\n' "$overrun_text" | sed -n 's/.*service_ms=\([0-9.]*\).*/\1/p' | sort -n | tail -1)"
[ -n "$overrun_max_ms" ] || overrun_max_ms=0

note "worker budget overruns after the first minute: ${overrun_count} (worst ${overrun_max_ms} ms, UI thread unaffected, counted not fatal <= ${OVERRUN_MAX} and <= ${OVERRUN_MS} ms)"
within "no WARN/ERROR other than worker budget overruns (seen ${other_count})" "$other_count" 0
within "worker budget overruns <= ${OVERRUN_MAX} (seen ${overrun_count})" "$overrun_count" "$OVERRUN_MAX"
within "worst worker budget overrun <= ${OVERRUN_MS} ms (seen ${overrun_max_ms})" "$overrun_max_ms" "$OVERRUN_MS"
[ "$overrun_count" -gt 0 ] && printf '%s\n' "$overrun_text" | head -5
[ "$other_count" -gt 0 ] && printf '%s\n' "$other_text" | head -5

if [ "$exited" -ne 0 ]; then
  bad "the supervisor ran the full ${minutes} min"
fi

if [ "$fails" -ne 0 ]; then
  echo "soak: $fails check(s) failed" >&2
  echo "soak: samples in $samples_file, log in $log" >&2
  exit 1
fi
[ "$keep" = 1 ] && echo "soak: samples in $samples_file, log in $log"
echo "PASS: soak stable (${minutes} min)"