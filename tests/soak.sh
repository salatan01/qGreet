#!/usr/bin/env bash
# 60-minute soak: RSS/fd/thread stability and zero warnings after the first minute.
#
#   tests/soak.sh                 # 60 minutes (QGREET_SOAK_MINUTES overrides)
#   tests/soak.sh 5               # 5 minutes (for a quick smoke)
#   just soak
#
# Runs the release supervisor + renderer *windowed* under a headless compositor
# with 3 s clips and `playback: 1`, so a clip ends and the next starts every few
# seconds for the whole run. Every 30 s it samples RSS, open fds and threads for
# both processes. The run fails if, after the first minute:
#
#   * either process's RSS grows by >= 5 % (QGREET_SOAK_RSS_PCT),
#   * open fds or threads grow beyond a small tolerance
#     (QGREET_SOAK_FD_TOLERANCE / QGREET_SOAK_THREAD_TOLERANCE),
#   * any WARN or ERROR is logged, or
#   * the supervisor exits before the run ends.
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

[ -x target/release/qgreetd ] || { echo "soak.sh: build release first (just build)" >&2; exit 2; }
[ -x target/release/qgreet-render ] || { echo "soak.sh: build release first (just build)" >&2; exit 2; }
[ -f fixtures/videos/e_small.mp4 ] || { echo "soak.sh: run 'just fixtures' first" >&2; exit 2; }

work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-soak-XXXXXX")"
keep="${QGREET_SOAK_KEEP:-0}"
cleanup() { [ "$keep" = 1 ] || rm -rf "$work"; }
trap cleanup EXIT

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
log="$work/run.log"
pidfile="$work/supervisor.pid"
samples_file="$work/samples.tsv"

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
warm_lines=""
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
  # Baseline log offset once the first minute is past (no warnings after this).
  if [ "$t" -ge 60 ] && [ -z "$warm_lines" ]; then
    warm_lines="$lines"
  fi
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

# --- analysis ----------------------------------------------------------------
[ -n "$warm_lines" ] || warm_lines=0
end_tick=$((samples * INTERVAL))
warm_lo=60
warm_hi=$((warm_lo + 60))
final_lo=$((end_tick - 60)); [ "$final_lo" -gt "$warm_lo" ] || final_lo="$warm_lo"

min_over() { # column t0 t1
  awk -v col="$1" -v t0="$2" -v t1="$3" \
    '$1 >= t0 && $1 <= t1 && $col != "-" {if (!n || $col < m) m = $col; n++} END{print (n ? m : "-")}' "$samples_file"
}
growth() { awk -v w="$1" -v f="$2" 'BEGIN{print (w == "-" || f == "-" || w + 0 == 0) ? "-" : sprintf("%.2f", (f - w) / w * 100)}'; }
delta() { awk -v w="$1" -v f="$2" 'BEGIN{print (w == "-" || f == "-") ? "-" : f - w}'; }
above() { awk -v v="$1" -v lim="$2" 'BEGIN{if (v == "-") exit 2; exit !(v + 0 > lim + 0)}'; }
fails=0
pass() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fails=$((fails + 1)); }
within() { # label value limit
  if above "$2" "$3"; then bad "$1"; else pass "$1"; fi
}

s_rss_w="$(min_over 2 "$warm_lo" "$warm_hi")"; s_rss_f="$(min_over 2 "$final_lo" "$end_tick")"
r_rss_w="$(min_over 5 "$warm_lo" "$warm_hi")"; r_rss_f="$(min_over 5 "$final_lo" "$end_tick")"
s_fd_d="$(delta "$(min_over 3 "$warm_lo" "$warm_hi")" "$(min_over 3 "$final_lo" "$end_tick")")"
r_fd_d="$(delta "$(min_over 6 "$warm_lo" "$warm_hi")" "$(min_over 6 "$final_lo" "$end_tick")")"
s_thr_d="$(delta "$(min_over 4 "$warm_lo" "$warm_hi")" "$(min_over 4 "$final_lo" "$end_tick")")"
r_thr_d="$(delta "$(min_over 7 "$warm_lo" "$warm_hi")" "$(min_over 7 "$final_lo" "$end_tick")")"
s_growth="$(growth "$s_rss_w" "$s_rss_f")"
r_growth="$(growth "$r_rss_w" "$r_rss_f")"

echo
echo "== soak report (${minutes} min) =="
printf 'RSS  qgreetd %s -> %s kB (%s %%)   qgreet-render %s -> %s kB (%s %%)\n' \
  "$s_rss_w" "$s_rss_f" "$s_growth" "$r_rss_w" "$r_rss_f" "$r_growth"
printf 'fds  qgreetd %s   qgreet-render %s   thr qgreetd %s   qgreet-render %s   (delta)\n' \
  "$s_fd_d" "$r_fd_d" "$s_thr_d" "$r_thr_d"

within "qgreetd RSS growth < ${RSS_PCT}%" "$s_growth" "$RSS_PCT"
within "qgreet-render RSS growth < ${RSS_PCT}%" "$r_growth" "$RSS_PCT"
within "qgreetd fd growth <= ${FD_TOL}" "$s_fd_d" "$FD_TOL"
within "qgreet-render fd growth <= ${FD_TOL}" "$r_fd_d" "$FD_TOL"
within "qgreetd thread growth <= ${THREAD_TOL}" "$s_thr_d" "$THREAD_TOL"
within "qgreet-render thread growth <= ${THREAD_TOL}" "$r_thr_d" "$THREAD_TOL"

warn_count="$(tail -n +"$((warm_lines + 1))" "$log" 2>/dev/null | grep -cE ' (WARN|ERROR) ' || true)"
warn_count="${warn_count:-0}"
within "no WARN/ERROR after the first minute (seen $warn_count)" "$warn_count" 0
[ "$warn_count" -gt 0 ] && tail -n +"$((warm_lines + 1))" "$log" 2>/dev/null | grep -E ' (WARN|ERROR) ' | head -5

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
