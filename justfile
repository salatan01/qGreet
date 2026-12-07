set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# the gate every change must pass
check: fmt-check lint test

fmt:
    cargo fmt --all
fmt-check:
    cargo fmt --all -- --check
lint:
    cargo clippy --workspace --all-targets -- -D warnings
    # keep the fault injector compiling; it is cfg'd out of the default build
    cargo clippy -p qgreet-render --features fault-injection --all-targets -- -D warnings
test:
    cargo build -q -p qgreet-fake-render
    cargo nextest run --workspace
    cargo nextest run -p qgreet-render --features fault-injection
build:
    cargo build --workspace --release

# supply chain
deny:
    cargo deny check
audit:
    cargo audit

# media + headless compositor
fixtures:
    scripts/fixtures.sh
# run the renderer in a window inside nested niri, screenshot after 4s
shot name="t4": fixtures
    scripts/niri-nested.sh --shot shots/{{name}}.png --after 4 -- timeout 8 cargo run -q -p qgreet-render -- --windowed
# same, but on a headless sway (CI / sandbox, no display to nest into)
shot-ci name="t4": fixtures
    scripts/headless.sh --shot shots/{{name}}.png --after 4 -- timeout 8 cargo run -q -p qgreet-render -- --windowed
# title/no-title pixel identity at scale 1 and 1.25; refreshes docs/screens evidence
title-visual: fixtures
    cargo build -q -p qgreet-render
    tests/title-visual.sh --screens docs/screens
# opaque-window alpha readback over steady state, poster dissolve, video change,
# minute rollover and the alpha-8 EGL fallback (headless compositor)
alpha-check: fixtures
    cargo build -q -p qgreetd -p qgreet-render
    tests/alpha-check.sh
# primed first video + seamless crossfade, checked from the frame trace
# (headless compositor)
playback-check: fixtures
    cargo build -q -p qgreetd -p qgreet-render
    tests/playback-check.sh
# sharpness vs plain mpv (RMSE at native size) and no mpv-call stalls at
# 24/30/60 fps, the frame rate read back from mpv (headless compositor)
playback-quality: fixtures
    cargo build -q -p qgreetd -p qgreet-render
    tests/playback-quality.sh
# startup present pacing: no frame over two frame intervals after the first, in
# standalone and supervised layer-shell runs, with and without video, on the
# real GPU (headless compositor)
startup-freeze: fixtures
    cargo build -q -p qgreetd -p qgreet-render
    tests/startup-freeze.sh
# startup critical path: the first compositor swap is one clean solid dark frame
# (pixels read back from a captured RGBA PAM) within 150 ms best-of-N, the card
# text and the idle second player are deferred past it, and the first live video
# is reported against its regression cap. Real GPU, headless layer-shell; timing
# is reported but not enforced without a render node or on a software rasteriser.
startup-budget: fixtures
    cargo build -q --release -p qgreetd -p qgreet-render
    tests/startup-budget.sh
# output-scale matrix (layer-shell, real GPU): scales 1.0/1.25/1.5/2.0 at
# 1920x1080 and 2560x1440, a mid-run scale change and two mixed-scale outputs
scale-check: fixtures
    cargo build -q -p qgreet-render
    tests/scale-check.sh
# startup volume: the fake wpctl logs the default sink before and after; the sink
# must become exactly the configured value, never louder, and the unmute rule
# holds (no compositor, CI-safe)
volume-check:
    cargo build -q -p qgreetd -p qgreet-fake-render
    tests/volume-check.sh
# audio gate: the renderer must produce real, non-silent output. Runs the
# supervisor with audio on into a temporary PipeWire null sink, records it, and
# asserts a running stream, RMS above silence, and no gap over 150 ms across
# repeats/crossfades. Skips when no PipeWire session is reachable.
audio-check: fixtures
    cargo build -q -p qgreetd -p qgreet-render
    tests/audio-check.sh
# failure matrix rows that need a real compositor: no layer-shell -> exit 10 and
# supervisor exit 0, compositor goes away -> exit 0, no input device -> exit 0,
# a protocol error -> exit 70 fast without spinning (headless compositors,
# software GL). The renderer is built with fault-injection for the last row.
failure-matrix:
    cargo build -q -p qgreetd
    cargo build -q -p qgreet-render --features fault-injection
    tests/failure-matrix.sh
# boot race: the compositor has no output for a few seconds (docs/FAILURES.md).
# EGL must wait for an output (no llvmpipe pick), and a pane hot-plugged after
# startup must never draw before its initial configure (no protocol error/spin).
late-output-check:
    cargo build -q -p qgreet-render
    tests/late-output.sh target/debug/qgreet-render
# boot race + audio: with a late output the supervisor's config and audio gate
# arrive before the deferred mpv exists; the renderer must still open the real
# audio output. Zero outputs then one late, real PipeWire null sink, tone check.
late-audio-check: fixtures
    cargo build -q -p qgreetd -p qgreet-render
    tests/late-audio.sh
# 60-minute soak: windowed headless run with 3 s clips, playback 1; RSS growth
# < 5 %, no fd/thread growth and no WARN/ERROR after the first minute.
# `just soak 5` runs a 5-minute smoke.
soak *args: fixtures
    cargo build -q --release -p qgreetd -p qgreet-render
    tests/soak.sh {{args}}
# sample the section 7 performance targets of a running unit (CPU/RSS from /proc,
# frame pacing from mpv's counters). On the owner's real session:
#   scripts/perf.sh --attach 60
perf secs="60":
    cargo build -q --release -p qgreetd -p qgreet-render
    scripts/perf.sh {{secs}}
# run the whole thing (supervisor + renderer) windowed on the CURRENT desktop, volume untouched
dev: fixtures
    cargo run -q -p qgreetd -- --windowed
# dev on the real qSets library: video directory ~/qSets/qGreet, audio off, volume untouched,
# frame pacing logged. History/cache stay under .dev/ (XDG_STATE_HOME from .envrc, XDG_CACHE_HOME here).
dev-real:
    @mkdir -p "$PWD/.dev/cache"
    QGREET_CONFIG="$PWD/dev/config.real.json" QGREET_FRAME_STATS=1 XDG_CACHE_HOME="$PWD/.dev/cache" just dev
# same as dev-real with the card/UI off: measures the video path alone (the
# `frame stats` and `gpu stage stats` lines show what the UI adds per frame).
# It runs the standalone renderer because the supervisor always shows the UI
# (the `--no-ui` flag is ignored under IPC). Plays the first clip in
# ~/qSets/qGreet; set QGREET_VIDEO to pick another.
dev-real-noui:
    @mkdir -p "$PWD/.dev/cache"
    @clip="$${QGREET_VIDEO:-$$(ls "$$HOME/qSets/qGreet"/*.mp4 2>/dev/null | head -1)}"; \
    [ -n "$$clip" ] || { echo "no videos in ~/qSets/qGreet (set QGREET_VIDEO)" >&2; exit 1; }; \
    echo "no-UI playback: $$clip"; \
    QGREET_CONFIG="$PWD/dev/config.real.json" QGREET_FRAME_STATS=1 QGREET_GPU_TIMERS=1 \
    XDG_STATE_HOME="$PWD/.dev/state" XDG_CACHE_HOME="$PWD/.dev/cache" \
    cargo run -q -p qgreet-render -- --windowed --video "$$clip" --loops 0 --no-ui --cache-dir "$PWD/.dev/cache"
# WARNING: this deliberately creates a real overlay on the current session. The 45 s config
# lifetime is backed by an outer 50 s timeout; never remove either safety limit.
dev-overlay:
    @echo 'Overlay test: Enter or swipe unlocks, auto-exit in 45 s, emergency: Ctrl+Alt+F2 then `just panic`'
    @mkdir -p "$PWD/.dev/cache"
    @jq '. + {audio: false, volume: 20, maxLifetimeSec: 45}' dev/config.real.json > .dev/config.overlay.json
    timeout --signal=TERM --kill-after=2s 50s env QGREET_DRY_VOLUME=1 QGREET_CONFIG="$PWD/.dev/config.overlay.json" XDG_STATE_HOME="$PWD/.dev/state" XDG_CACHE_HOME="$PWD/.dev/cache" cargo run -q -p qgreetd

# M7: the built package exists and its wrappers carry the right env
nix-package-check:
    nix build .#default
    tests/package-check.sh result
# M7: prove the Type=notify / Requisite launch contract with real user units
launch-check:
    tests/m7-launch.sh
# M7: the documented recovery recipe clears a stuck greeter (decoy processes)
recovery-check:
    tests/recovery-safety.sh
    tests/recovery.sh
# M7: tty1 autologin -> niri-session is safe across its login-shell re-exec
autologin-check:
    tests/autologin-loop.sh

# nix
nix-check:
    nix flake check --no-build
nix-build:
    nix build .#default

# fail-open escape hatch if a dev run ever grabs the screen
panic:
    -pkill -f qgreet-render
    -pkill -f qgreetd
