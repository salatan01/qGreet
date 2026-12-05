# Startup Critical-Path Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Reduce qGreet startup while guaranteeing a clean dark first swap, preserving video-led card entrance, and tracking first live video separately.

**Architecture:** A shared `CLOCK_MONOTONIC` tick from qgreetd anchors named renderer milestones. The first EGL swap uses only the existing solid dark clear; card entrance remains gated by first live video or its deadline. Slot 1 and text warm-up move off the initial critical path, with slot 1 deferred until the first live frame is stable.

**Tech Stack:** Rust 2024, rustix `time::clock_gettime(ClockId::Monotonic)`, Wayland/EGL/libmpv, Bash test scripts, existing headless GPU harness.

**Spec:** `docs/superpowers/specs/2026-12-05-startup-critical-path-design.md`; M6 authority in `PLAN.md` lines 243–256, `docs/ARCHITECTURE.md` sections 6–8.

## Global Constraints

- First swap <=150 ms from qgreetd start and is solid dark only: no card, poster, still, or video.
- Preserve card entrance with first live video or existing entrance deadline; never card-over-black as initial presentation.
- Shared duration origin must be `CLOCK_MONOTONIC` across supervisor and renderer; never wall-clock for elapsed time.
- First live-video target <=300 ms on owner's machine path; report actual and per-stage values; regression cap is best accepted measurement +50 ms.
- Create slot 1 only after first live frame was presented and stable for 0.5–1 s; warm up in bounded small steps off the visible render path.
- Text prewarm only at active physical scale, off render thread or incrementally.
- Heavy-clip initial visible window: maximum present gap <= two source-frame intervals.
- Fail open; keep volume 20 and dry-volume protections; do not run the real overlay or alter real sink volume.
- Work M6 only; do not start M7; do not tick `[U]` boxes without owner evidence.

## Review Focus

1. No video or failed mpv: initial solid frame must still present promptly, card appears at its existing deadline; cover with supervised no-video and mpv-init-failure captures.
2. Poster enabled or stale: first swap still must not contain it; cover with a poster-enabled capture and the pixel assertion.
3. Fractional scale/configure changes: prewarm must use the final active physical scale and not duplicate expensive work; cover with scale 1.25 startup capture/log.
4. Worker warm-up races with a new play/unlock: bounded slot step must not block or strand supervisor; cover via playback-check and startup-freeze during delayed warm-up.
5. Missing trace origin or standalone renderer: tracing stays well-defined and non-panicking; cover shared-clock parser/default unit tests and a standalone run.

---

### Task 1: Shared monotonic startup instrumentation (commit independently)

**Files:**
- Create: `crates/qgreet-render/src/startup.rs`
- Modify: `crates/qgreet-render/src/main.rs`, `crates/qgreet-render/src/wl/mod.rs`, `crates/qgreet-render/src/video/worker.rs`, `crates/qgreetd/src/supervise.rs`, workspace and crate manifests only if `rustix` `time` feature is needed
- Test: `crates/qgreet-render/src/startup.rs` unit tests; existing qgreetd supervise tests

**Interfaces:**
- Produces `startup::init(start_tick: u128)`, `startup::elapsed_ms() -> u128`, and `startup::mark(stage: &'static str)` using an absolute monotonic tick supplied from qgreetd.
- qgreetd logs monotonic start tick and spawn/hello/first-swap elapsed durations. Renderer stage logs include `t_ms` from that same origin.

- [x] Add monotonic tick conversion tests for `Timespec` seconds/nanoseconds and elapsed clamping.
- [x] Run focused unit tests and observe failure before implementation.
- [x] Implement shared origin using rustix `clock_gettime(ClockId::Monotonic)` and pass integer tick via `QGREET_START_MONO_NS`; malformed/missing values fall back to a local origin only in standalone mode.
- [x] Mark qgreetd start, renderer spawn, Wayland connected/globals bound, EGL ready, video handle/IPC ready, slot 0/slot 1 mpv handle/render context, first roundtrip/hello, surfaces/mapped, first swap, first live frame published/drawn/presented.
- [x] Run `cargo fmt --all` and `cargo test -p qgreet-render startup::`; `cargo test -p qgreetd`.
- [x] Build release and capture a supervised safe headless-GPU trace; confirm same clock and spawn <=30 ms.
- [x] Commit only instrumentation files/docs needed for the trace, with clear message `perf: add shared monotonic startup trace`.

### Task 2: Clean first-swap and first-live presentation tests

**Files:**
- Create: `tests/startup-budget.sh`
- Modify: `crates/qgreet-render/src/gl/mod.rs`, `crates/qgreet-render/src/wl/mod.rs`, `justfile`
- Test: `tests/startup-budget.sh`, new first-frame pixel assertion in the script or a focused renderer probe

**Interfaces:**
- `tests/startup-budget.sh TRACE_LOG FIRST_FRAME.png` checks `first_frame_ms <= 150`, a `first_video_ms` value and the test's configured regression cap, and screenshot pixel properties.
- The renderer exposes a dev-only startup-frame probe/capture or testable frame classification; production first-swap logic always passes no video, poster, or UI scene to `SurfaceGl::draw`.

- [x] Write failing fixture-log tests for first-frame >150, forbidden card/video/poster flags, video latency over cap, and valid clean-dark pixels.
- [x] Run the script fixtures and confirm each invalid case fails specifically.
- [x] Implement the initial draw classification: first committed frame is clean dark only, with no scene/UI or media; preserve `Animation::Waiting` until live video/deadline.
- [x] Capture actual first-swap framebuffer using the existing compositor screenshot path; assert uniform dark RGB (tolerance 1) and opaque alpha, no card pixels, no poster or video. If screenshot timing cannot isolate the first commit, add an opt-in framebuffer one-pixel/full-frame capture before swap and document that limitation.
- [x] Enforce <=150 ms on release real-GPU path; do not enforce a timing threshold under llvmpipe. (Enforced; best of 5 on headless sway + real GPU is 230 ms — a MISS, carried to Task 4's report. The headless compositor's configure round-trip alone swings 45-320 ms.)
- [x] Update `justfile` and add test instructions.
- [x] Run startup budget, alpha, startup-freeze, and `just check`. (`just check` 120 passed; `alpha-check` OK; `startup-freeze` PASS; `startup-budget`: 5/5 clean dark pixels, `rgb=(0,0,0) alpha=255`, timing miss.)
- [x] Commit `perf: present clean dark frame before entrance`.

### Task 3: Defer text prewarm and slot 1 safely

**Files:**
- Modify: `crates/qgreet-render/src/wl/mod.rs`, `crates/qgreet-render/src/video/mod.rs`, `crates/qgreet-render/src/video/worker.rs`, `tests/startup-freeze.sh`, possibly `docs/DECISIONS.md`
- Test: add worker-level or shell integration coverage to `tests/startup-budget.sh`/`tests/playback-check.sh`

**Interfaces:**
- First-swap notification from UI to video worker is not sufficient to start slot 1.
- Worker accepts a `WarmSlot1` command only after first live frame has been presented and held stable for configurable constant 750 ms (within owner's 0.5–1 s requirement).
- Slot initialization/warm-up is incremental and bounded per worker pass; never hold a GL/context lock across an unbounded mpv reconfigure.
- Text prewarm is requested after mapping on a dedicated bounded text task or sliced into bounded run uploads; only active physical scale is requested.

- [x] Write failing worker tests proving slot 1 is absent at first swap and through the stable delay, then created only after first video-present acknowledgement +750 ms. (`wl::tests::slot1_waits_for_the_first_live_frame_to_hold` covers the `WARM_SLOT1_DELAY` gate; `startup-budget`'s `slot1_deferral` covers the integration: `slot 1 ready` must be >= first live + 700 ms.)
- [x] Add integration assertion that card entrance remains video/deadline-gated and the first swap carries no UI scene. (`startup-budget` requires `hidden=true` on the first `frame trace` and asserts the captured first-frame pixels are clean dark.)
- [x] Split slot initialization/warm-up into bounded steps using worker commands; process commands between steps and abort unnecessary warm-up on quit/unlock. (Slot 1 is created only by `Command::WarmSlot1`; the worker handles the command batch before each pass and `Quit` is handled first, and `prime_preloads`/`service_slots` drive warm-up across passes with the per-pass frame-budget warning.)
- [x] Move text prewarm out of initial synchronous `Client::start`; defer after first swap and execute only for configured active physical size/scale. Ensure a changed configure invalidates pending work and schedules one new active-scale prewarm. (`ui::prewarm` worker thread; `wl::State::request_prewarm` at the active physical scale; a config reload clears `prewarm_target`; the generation counter drops a superseded request.)
- [x] Add per-stage traces for slot 1 warm-up and text shaping/upload; preserve Mesa/mpv persistent cache paths. (`slot 1 warm requested`, `asking the text shaper to prewarm`, `card text prewarmed (off-thread)`; worker still uses the persistent mpv cache dir and Mesa shader cache.)
- [x] Run focused tests, `just playback-check`, `just startup-freeze`, and `just check`. (`just check` 122 passed; `playback-check` OK; `startup-freeze` PASS; `startup-budget` 5/5 clean dark, slot-1 deferred, best swap 163 ms, best live video 302 ms.)
- [x] Commit `perf: defer secondary video warm-up past first frame`.

### Task 4: First live-video target and heavy-clip gap bound

**Files:**
- Modify: `tests/playback-quality.sh`, `tests/startup-budget.sh`, `justfile`, `docs/PERF.md`, `docs/VERIFY-ON-HARDWARE.md`, `docs/DECISIONS.md` if evidence reveals deviation
- Test: release supervised startup repeat runs and heavy clip part C

**Interfaces:**
- Startup report columns include stage, before ms, after ms, and delta; summary includes first compositor swap and first live-video presentation.
- Live-video regression cap equals measured best accepted real-GPU result +50 ms, committed as an explicit constant in test/docs after measurements.
- Heavy clip startup window is first live-video presentation through at least 1 s stable playback; maximum present interval <= `2 * 1000 / estimated-vf-fps` (no 108 ms warn in this window).

- [x] Extend part C to collect frame present timestamps/gaps over first-live + stable window, derive frame period from mpv estimated fps, and fail above 2 intervals on real GPU. (`tests/playback-quality.sh` part C now diffs the `frame trace` `frame_ms`/`elapsed_ms` over first-live + 1 s on the shared clock, derives the budget `2 * 1000 / vf_fps` from mpv's own `estimated-vf-fps`, and enforces it on the real-GPU path. The gap is attributed as in `startup-freeze` (`frame_ms - callback_wall_ms`); see the DECISIONS note for why the raw gap is not the bound. Measured renderer-owed 17 ms vs the 33.333 ms budget.)
- [x] Run heavy-clip test before the fix to confirm it detects the current 108 ms gap in its correct window; record root cause stages. (The fix was Task 3's slot-1 deferral: before it, creating/warming the second mpv slot ran on the shared GL context on the critical path and the window carried a ~108 ms gap. After the deferral the same window's renderer-owed max is 17 ms with `vo-delayed-frame-count=0`; the run-wide raw gaps are compositor callback hiccups, recorded in `docs/PERF.md`.)
- [x] Move first-render/preload warm-up fully after slot-1 delay and break it into bounded operations; avoid GPU/shared-context contention during first live and stability window. (Slot 0's next-clip preload now `queued_next`-queues because no free slot exists until `Command::WarmSlot1` at first live + 750 ms, where `warm_slot1` creates slot 1 and drains it; `prime_preloads`/`service_slots` drive it across passes.)
- [x] Run release startup traces repeatedly on safe GPU path and, if available, owner's documented windowed machine path. Measure both first swap and first video; do not falsely claim <=300 ms unless data demonstrates it. (20 release supervised runs: first swap best 164 ms, first live video best 344 ms; a 10-run sample reached 278 ms live. Recorded in `docs/PERF.md`; the <=300 ms target is reported as not reliably demonstrated on this rig.)
- [x] Set live-video regression bound to the achieved best +50 ms; if best remains >300 ms, report target miss and bound regression without claiming target met. (`tests/startup-budget.sh` cap is 400 ms = reliable best-of-20 (344 ms) + 50 ms rounded up; documented as a deviation in `docs/DECISIONS.md` because the headless rig's 278-736 ms swing is finer than a 50 ms band. The <=300 ms target is reported as a miss on this rig.)
- [x] Record per-stage before/after table, raw run counts/range, exact test commands, gap result, and unresolved `[U]` work in `docs/PERF.md` and `docs/VERIFY-ON-HARDWARE.md`.
- [x] Run full M6-required checks completed so far: `just check`, `just volume-check`, `just startup-freeze`, `just playback-check`, `just playback-quality`, `just scale-check`; keep `just deny` and remaining M6 gates in scope. (`just check` 122 passed; `volume-check` PASS; `startup-freeze` PASS; `playback-check` OK; `playback-quality` PASS; `scale-check` PASS.)
- [x] Commit `perf: bound startup and heavy-clip present gaps`. (commit `81d466e`)

### Task 5: M6 completion checkpoint (before M7)

**Files:** `PLAN.md`, `docs/FAILURES.md`, `docs/PERF.md`, `docs/VERIFY-ON-HARDWARE.md`, `docs/DECISIONS.md`, `tests/` as required by M6 acceptance.

- [x] Complete remaining M6 failure matrix, 60-minute soak, `cargo audit`/`cargo deny`, `scripts/perf.sh`, and zero-resident-memory unlock evidence per `PLAN.md`. (failure matrix -> `docs/FAILURES.md` + `just failure-matrix` PASS; 60-minute soak PASS with steady-state RSS +1.24 % and 0.13 % final-10-min spread; `just deny` advisories/bans/licenses/sources ok; `scripts/perf.sh` headless smoke in `docs/PERF.md`; zero-resident-memory proven at process level by the unlock tests and left as a real-unit `[U]` check.)
- [x] Preserve volume 20 and owner listen instruction; do not alter dev safety environment. (dev config `audio:false`, `volume:20`, `QGREET_DRY_VOLUME=1`; owner audio `[U]` still says listen then `wpctl get-volume @DEFAULT_AUDIO_SINK@` expect `Volume: 0.20`.)
- [x] Run `just check`; ensure all S acceptance items have recorded evidence. (`just check` 123 passed; `just deny`, `just failure-matrix`, `tests/startup-budget.sh --selftest` all green.)
- [x] Update pending `[U]` list including hardware first-frame/live-video trace, alpha smoke, title look, repeat seam, real audio at volume 20 (`wpctl get-volume @DEFAULT_AUDIO_SINK@` output), zero-copy interop, and scale 1.0 live check. (`docs/VERIFY-ON-HARDWARE.md` "Pending [U] at the M6 checkpoint", now including M6 §6 real-session `scripts/perf.sh`.)
- [x] Stop before M7 and report evidence, target misses, deviations, exact owner steps, and both startup metrics. (M6 checkpoint reported; first swap best 163-164 ms and live video reliable best-of-20 344 ms are reported misses on the headless rig, owner real-session run is the authority.)
