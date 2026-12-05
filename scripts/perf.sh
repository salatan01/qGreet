#!/usr/bin/env bash
# Measure the section 7 performance targets on one machine.
#
#   scripts/perf.sh                 # 60 s supervised release run in the headless GPU rig
#   scripts/perf.sh 30              # 30 s
#   scripts/perf.sh --attach 60     # sample the running qgreet unit (real session)
#   scripts/perf.sh --attach 60 --json
#
# CPU and RSS come from /proc once a second for qgreetd and qgreet-render; the
# frame pacing comes from the renderer's own `frame stats` lines, which carry
# mpv's drop/delayed/mistimed counters and the decoded fps (`QGREET_FRAME_STATS`).
# The report is printed against docs/ARCHITECTURE.md section 7. The owner's real
# login is the authority, so run `scripts/perf.sh --attach` there; the headless
# rig (llvmpipe or a shared GPU) can only sanity-check.
#
# Needs the devShell and, for the default mode, `just fixtures` + a release build.
set -euo pipefail
cd "$(dirname "$0")/.."

seconds=60
attach=0
json=0
video_dir="$PWD/fixtures/videos"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --attach) attach=1; shift ;;
    --json) json=1; shift ;;
    --video) video_dir="$2"; shift 2 ;;
    -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    ''|*[!0-9]*) echo "perf.sh: unknown argument '$1'" >&2; exit 2 ;;
    *) seconds="$1"; shift ;;
  esac
done

case "$seconds" in ''|*[!0-9]*) echo "perf.sh: seconds must be an integer" >&2; exit 2 ;; esac
[ "$seconds" -ge 2 ] || { echo "perf.sh: seconds must be >= 2" >&2; exit 2; }

HZ="$(getconf CLK_TCK)"
ticks() { awk '{print $14 + $15}' "/proc/$1/stat" 2>/dev/null || true; }
rss_kb() { awk '/^VmRSS:/{print $2}' "/proc/$1/status" 2>/dev/null || true; }
cpu_pct() { awk -v a="$1" -v b="$2" -v hz="$HZ" 'BEGIN{printf "%.1f", (b - a) / hz * 100}'; }
# "mean peak" over the non-empty samples in an array.
summary() { # name
  local -n values="$1"
  if [ "${#values[@]}" -eq 0 ]; then
    echo "- -"
    return
  fi
  printf '%s\n' "${values[@]}" |
    awk '$1 != "-" { n++; s += $1; if ($1 > m || n == 1) m = $1 } END { if (n) printf "%.1f %.1f", s / n, m; else printf "- -" }'
}

work=""
cleanup() { [ -z "$work" ] || rm -rf "$work"; }
trap cleanup EXIT

if [ "$attach" = 1 ]; then
  if ! pgrep -x qgreetd >/dev/null 2>&1 && ! pgrep -x qgreet-render >/dev/null 2>&1; then
    echo "perf.sh --attach: no running qgreetd/qgreet-render (start the unit first)" >&2
    exit 2
  fi
  log="/dev/null"
  echo "perf.sh: sampling the running unit for ${seconds}s"
else
  [ -x target/release/qgreetd ] || { echo "perf.sh: build release first (just build)" >&2; exit 2; }
  [ -d "$video_dir" ] || { echo "perf.sh: no video directory $video_dir (just fixtures)" >&2; exit 2; }
  work="$(mktemp -d "${TMPDIR:-/tmp}/qgreet-perf-XXXXXX")"
  log="$work/run.log"
  cfg="$work/config.json"
  cat >"$cfg" <<JSON
{
  "videoDirectory": ["$video_dir"],
  "mode": "random",
  "playback": 2,
  "audio": false,
  "volume": 20,
  "poster": true,
  "showTitle": true,
  "logLevel": "info"
}
JSON
  mkdir -p "$work/state" "$work/cache" "$work/xdg"
  echo "perf.sh: ${seconds}s supervised release run in the headless GPU rig"
  # shellcheck disable=SC2016  # $0/$! are expanded by the inner bash, not here
  scripts/headless.sh --gpu --size 1920x1080 --after 0 -- \
    env -u JOURNAL_STREAM QGREET_CONFIG="$cfg" QGREET_DRY_VOLUME=1 \
    QGREET_FRAME_STATS=1 QGREET_FRAME_TRACE=1 \
    XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache" XDG_CONFIG_HOME="$work/xdg" \
    RUST_LOG="info,qgreet_render=debug" \
    bash -c 'target/release/qgreetd > "$0" 2>&1 & echo $! > "$1"; wait' "$log" "$work/supervisor.pid" &
  headless_pid=$!
  for _ in $(seq 1 50); do
    [ -s "$work/supervisor.pid" ] && break
    sleep 0.1
  done
fi

supervisor_pid="$(cat "$work/supervisor.pid" 2>/dev/null || true)"
sup_cpu=(); sup_rss=(); ren_cpu=(); ren_rss=()
render_pid() {
  if [ -n "${supervisor_pid:-}" ]; then
    pgrep -P "$supervisor_pid" -x qgreet-render 2>/dev/null | head -n1 || true
  elif [ "$attach" = 1 ]; then
    pgrep -x qgreet-render 2>/dev/null | head -n1 || true
  fi
}
for i in $(seq 1 "$seconds"); do
  spid="$supervisor_pid"
  [ "$attach" = 1 ] && spid="$(pgrep -x qgreetd 2>/dev/null | head -n1 || true)"
  rpid="$(render_pid)"
  st0="$(ticks "${spid:-0}")"
  rt0="$(ticks "${rpid:-0}")"
  sleep 1
  st1="$(ticks "${spid:-0}")"
  rt1="$(ticks "${rpid:-0}")"
  sr="$(rss_kb "${spid:-0}")"
  rr="$(rss_kb "${rpid:-0}")"
  if [ -n "$st0" ] && [ -n "$st1" ]; then
    sup_cpu+=("$(cpu_pct "$st0" "$st1")")
  else
    sup_cpu+=("-")
  fi
  if [ -n "$rt0" ] && [ -n "$rt1" ]; then
    ren_cpu+=("$(cpu_pct "$rt0" "$rt1")")
  else
    ren_cpu+=("-")
  fi
  sup_rss+=("${sr:--}")
  ren_rss+=("${rr:--}")
  printf '\rperf.sh: %d/%d s' "$i" "$seconds" >&2
done
printf '\n' >&2

if [ "$attach" = 0 ]; then
  [ -n "${supervisor_pid:-}" ] && kill -TERM "$supervisor_pid" 2>/dev/null || true
  sleep 1
  wait "$headless_pid" 2>/dev/null || true
fi

s_cpu="$(summary sup_cpu)"
s_rss="$(summary sup_rss)"
r_cpu="$(summary ren_cpu)"
r_rss="$(summary ren_rss)"

# --- frame pacing from mpv's own counters ------------------------------------
stats_lines() { grep -h 'frame stats' "$1" 2>/dev/null || true; }
field_sum() { # lines key
  grep -oE "$2=[0-9]+" <<<"$1" | cut -d= -f2 | awk '{s += $1} END {print s + 0}'
}
field_max() { # lines key
  grep -oE "$2=[0-9.]+" <<<"$1" | cut -d= -f2 | sort -g | tail -n1 || true
}

lines="$(stats_lines "$log")"
first_frame_ms="$(grep -m1 'first frame presented' "$log" 2>/dev/null | grep -oE 'first_frame_ms=[0-9]+' | cut -d= -f2 || true)"
first_video_ms="$(grep -m1 'first live video presented' "$log" 2>/dev/null | grep -oE 'first_video_ms=[0-9]+' | cut -d= -f2 || true)"
frames_total="$(field_sum "$lines" frames)"
over_total="$(field_sum "$lines" over_1_5x)"
max_ms="$(field_max "$lines" max_ms)"
vf_fps="$(field_max "$lines" vf_fps)"
mpv_drop="$(field_max "$lines" mpv_drop)"
mpv_delayed="$(field_max "$lines" mpv_delayed)"
mpv_mistimed="$(field_max "$lines" mpv_mistimed)"
over_pct="$(awk -v o="${over_total:-0}" -v f="${frames_total:-0}" 'BEGIN{printf "%.2f", (f > 0 ? o / f * 100 : 0)}')"
s_rss_peak="$(printf '%s' "$s_rss" | awk '{print ($2 == "-" ? 0 : $2)}')"
r_rss_peak="$(printf '%s' "$r_rss" | awk '{print ($2 == "-" ? 0 : $2)}')"
rss_both_peak="$(awk -v a="$s_rss_peak" -v b="$r_rss_peak" 'BEGIN{print a + b}')"

if [ "$json" = 1 ]; then
  cat <<JSON
{
  "seconds": $seconds,
  "attach": $attach,
  "first_frame_ms": ${first_frame_ms:-null},
  "first_video_ms": ${first_video_ms:-null},
  "supervisor_cpu_pct": "$s_cpu",
  "renderer_cpu_pct": "$r_cpu",
  "supervisor_rss_kb": "$s_rss",
  "renderer_rss_kb": "$r_rss",
  "rss_both_peak_kb": ${rss_both_peak:-0},
  "frames": ${frames_total:-0},
  "over_1_5x": ${over_total:-0},
  "over_1_5x_pct": ${over_pct:-0},
  "worst_window_max_ms": ${max_ms:-null},
  "vf_fps": ${vf_fps:-null},
  "mpv_drop": ${mpv_drop:-null},
  "mpv_delayed": ${mpv_delayed:-null},
  "mpv_mistimed": ${mpv_mistimed:-null}
}
JSON
  [ "$attach" = 1 ] || { [ -n "${QGREET_PERF_KEEP:-}" ] || rm -rf "$work"; work=""; }
  exit 0
fi

echo
echo "== perf report (${seconds}s, $([ "$attach" = 1 ] && echo 'attached run' || echo 'headless GPU rig')) =="
if [ "$attach" = 0 ]; then
  printf 'perceived start: first frame %s ms (target <= 150), first live video %s ms\n' \
    "${first_frame_ms:-?}" "${first_video_ms:-?}"
fi
printf 'CPU  (mean/peak %%-of-one-core): qgreetd %s | qgreet-render %s\n' "$s_cpu" "$r_cpu"
printf 'RSS  (mean/peak MB):               qgreetd %s | qgreet-render %s\n' \
  "$(awk -v v="$s_rss" 'BEGIN{split(v,a," "); printf "%.1f %.1f", a[1]/1024, a[2]/1024}')" \
  "$(awk -v v="$r_rss" 'BEGIN{split(v,a," "); printf "%.1f %.1f", a[1]/1024, a[2]/1024}')"
printf 'RSS  both peak: %s MB (target <= 200)\n' "$(awk -v k="$rss_both_peak" 'BEGIN{printf "%.1f", k/1024}')"
printf 'frames: %s presented, %s missed 1.5x refresh (%.2f%%, target < 1%% dropped/late) worst window max %s ms\n' \
  "${frames_total:-0}" "${over_total:-0}" "$over_pct" "${max_ms:-?}"
printf 'mpv: drop=%s delayed=%s mistimed=%s, decoded fps=%s\n' \
  "${mpv_drop:-?}" "${mpv_delayed:-?}" "${mpv_mistimed:-?}" "${vf_fps:-?}"
if [ "$attach" = 0 ]; then
  if grep -Eq 'llvmpipe|softpipe|swrast' "$log" 2>/dev/null; then
    echo "note: software rasteriser in this run; timing is not representative"
  fi
  [ -n "${QGREET_PERF_KEEP:-}" ] && echo "log: $log"
  [ -n "${QGREET_PERF_KEEP:-}" ] || rm -rf "$work"
  work=""
fi
