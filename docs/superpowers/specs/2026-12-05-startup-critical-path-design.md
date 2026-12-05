# Startup Critical-Path Design

## Intent

Make qGreet's first compositor swap fast and trustworthy, then reduce and continuously guard the delay until actual video appears. The first swap is the existing startup metric; the first live-video frame is a separate metric. No still, poster, or frame from a different video may be used to improve either result.

## Goals

- First compositor swap is at or below 150 ms from supervisor start and is one solid dark frame only: no card, poster, still, or video.
- Preserve the existing rule that the card enters with the first live video, or at the existing entrance deadline. Never show the card over plain black as the first visible state.
- Trace startup stages on one `CLOCK_MONOTONIC` origin shared across `qgreetd` and `qgreet-render`, from daemon start through first swap and first live-video presentation (spawn, Wayland/EGL, mpv setup, text prewarm, decode/publish, and present).
- First live video is a separate target: achieve <=300 ms on the owner's machine path if possible, report the actual result and per-stage costs, then set the regression bound to the best accepted measurement + 50 ms.
- Defer slot 1 until the first live frame has been presented and stable for 0.5–1 s; perform slot-1 warm-up in small steps so it does not block visible rendering. Only prewarm text at the active physical scale, off the render thread or incrementally.
- Keep a hard heavy-clip test bound: no present gap greater than two source-frame intervals during the initial visible window. Remove or explain the current 108 ms warning in playback-quality part C.
- Preserve fail-open behavior and never show a misleading image as a latency shortcut.

## Non-goals

- No redesign of the settled card, motion, or video treatment beyond rendering the specified clean initial frame.
- No 150 ms decode/live-video requirement.
- No real overlay or real audio runs by the agent; real-session checks remain owner-only.

## Current evidence and constraints

- The renderer currently waits for a video texture or entrance deadline before beginning the card entrance. Preserve this; the first swap should be clean dark only.
- Latest release supervised traces measured the first compositor swap at 223–290 ms and first live-video presentation at 653–675 ms. Text prewarm took about 45–58 ms; creation of the second mpv slot occurred before first swap and before first video presentation.
- Existing startup logs use separate process-relative clocks. A `CLOCK_MONOTONIC` supervisor-origin tick must be passed to the renderer so both processes share a reliable duration timeline.
- The renderer is launched by `qgreetd`; slot setup and decode occur on a worker, while the UI controls when the card is shown.
- Hardware startup measurements must use the safe GPU/headless path or a windowed owner run, never the real layer-shell overlay from development.

## Approaches considered

1. **Chosen — clean compositor frame first, preserve video-led entrance.** First swap is solid dark only, then the card enters with the first live video or the existing deadline. Keep slot 0 decode asynchronous; defer slot 1 until live video has been presented and remained stable for 0.5–1 s. Prewarm text only at the active physical scale off-thread or incrementally. This matches the settled product behavior while making the first swap independent of decode and optional warm-up.
2. **Require live video in 150 ms.** Rejected: this conflicts with the existing first-swap metric and risks starving decode to meet an artificial target. Instead, live video has a separate <=300 ms improvement target and a measured best + 50 ms regression cap.
3. **Use a poster/still first.** Rejected: directly violates the clean first-frame rule and risks showing the wrong video.

## Design

- Initialize a shared `CLOCK_MONOTONIC` origin in `qgreetd` and pass its nanosecond/millisecond tick to `qgreet-render`; do not use wall-clock time for duration comparisons.
- Record named milestones through first swap, first live frame publication, and the first EGL swap containing live video. Keep `first_frame_ms` as the first-swap metric and add `first_video_ms` for live video; log card entrance/deadline separately.
- The first rendered frame must be solid dark only: no card, no video texture, and no poster. Verify the actual captured first frame's pixels, not only a log label. Preserve the current video-led card entrance and its deadline fallback.
- After the first live video frame has been presented and stable for 0.5–1 s, initialize slot 1 and warm it in small bounded steps so the UI render thread does not stall. Text prewarm is only for the active physical scale and runs off the render thread or incrementally.
- Add tests for the first-swap 150 ms cap and clean-frame pixels; live-video <=300 ms improvement target and regression bound = best accepted measurement + 50 ms; and heavy-clip maximum presentation gap <= two source intervals during the initial visible window. Measure repeated release-mode runs and report the per-stage before/after table.
- Document before/after measurements and per-stage traces in `docs/PERF.md`; do not tick `[U]` hardware checks.

## Acceptance evidence

- First-swap and live-video timestamps are reported separately on a shared `CLOCK_MONOTONIC` clock.
- The first-swap pixel/capture test proves the first frame is solid dark only; card entrance still waits for live video or deadline, and poster/still/video are absent from first swap.
- Repeated measurements report the per-stage before/after table, first-swap <=150 ms, first live-video target <=300 ms (or the achieved value if unmet), live-video regression bound at best accepted +50 ms, and heavy-clip initial-window present gaps <=2 source intervals.
- `just check` and the existing playback, startup-freeze, volume, and scale checks remain green.
- Any unavoidable mismatch with the spec is recorded in `docs/DECISIONS.md`; hardware-only checks remain in `docs/VERIFY-ON-HARDWARE.md`.
