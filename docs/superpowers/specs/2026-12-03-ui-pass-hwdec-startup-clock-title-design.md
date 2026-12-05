# UI Pass: VAAPI, Startup, Clock Stability, Video Title

## Intent

Continue the pre-M6 UI pass, in the requested order, on the owner's Intel ADL GT2 NixOS machine. Make VAAPI diagnostics actionable and enable the system VAAPI driver path; remove avoidable startup stalls; make changing clock text transactional; add an optional crisp title outside the glass card. M6 remains explicitly out of scope.

## Goals and non-goals

- At `RUST_LOG=debug`, include mpv's relevant `hwdec`/`vd` log messages and establish `hwdec-current=vaapi` when host support exists.
- Configure both the Nix dev shell and installed renderer wrapper to search `/run/opengl-driver/lib/dri`; document the NixOS `intel-media-driver` requirement. Do not alter system configuration.
- Prewarm the current card text and video render targets before entrance; capture before/after startup frame timing. Target: no post-first-frame interval >33 ms during startup on supported hardware.
- Keep the last valid clock texture drawable until the replacement texture has uploaded; deterministically exercise `%H:%M:%S`, minute rollover, 350 ms video dip, poster dissolve, and blur-key reuse/recompute.
- Add `showTitle` (default true, hot reload) and an outside-card title cleaned from the current video filename, unicode-safe ellipsis at 40% output width, native-pixel rasterization, subtle text and blurred drop shadow, and the specified entrance/dip/drag/unlock visibility.
- Verify that pixels outside the title's own draw/shadow bounds are identical to the no-title baseline at scales 1 and 1.25.
- Remove the unused workspace `bytemuck` dependency warning.
- Do not tick any `[U]` box or start M6.

## Approaches

1. **Selected: prepare resources before animation; transactional text cache; title as a separate scene layer.** Keeps the present Wayland/GL architecture, exposes pure title and timing helpers for unit tests, and uses existing frame/blur instrumentation. This is the smallest maintainable change.
2. **Split title into another Wayland surface.** Rejected: introduces independent scale/callback/lifecycle synchronization and more ways for the title to lag the video dip.
3. **Render titles into the video FBO or bake text into blurred glass.** Rejected: violates the outside-card pixel identity requirement and mixes UI pixels into the video/blur cache.
4. **Install VAAPI as a qGreet runtime dependency.** Rejected: NixOS owns the kernel/graphics driver and `/run/opengl-driver`; the current host demonstrably has no Intel `iHD_drv_video.so`. The package can search the host path and document the host option, but must not pretend to provide a host driver.

## Constraints and implementation calls

- Work exactly on this UI pass; do not start M6. Keep `just check` green and commit each numbered logical step.
- Fail open; no writes to system configuration or user qGreet state; retain `QGREET_DRY_VOLUME=1`, audio disabled in the real dev config, and windowed/headless runs only.
- No new dependencies unless the existing workspace policy is followed and `docs/DECISIONS.md` justifies them.
- mpv log-message request uses the raw `libmpv2-sys` API only if needed; `libmpv2 7.0.1` exposes `Event::LogMessage` but does not wrap `mpv_request_log_messages`. Direct dependency addition must be pinned through workspace dependencies and justified.
- Prewarm uses actual configured UI and the configured output physical scale. Resource failures log and degrade; entrance remains available.
- Title is a separate scene list so `Scene::apply_visual` can fade/transform card elements without moving the title. Title opacity is multiplied by card opacity; the title itself uses a short fade after entrance and symmetric fade-out/swap/fade-in through the configured video dip.
- CPU-built shadow alpha is an implementation call if it yields a soft shadow without changing underlying video pixels; the title's text texture stays crisp.
- Replacing a run is transactional: only after successful rasterization and texture upload does it become current and the former texture enter the deletion queue.

## Acceptance evidence

For each item, retain exact before/after commands and logs under `/tmp/opencode/` during work and summarize them in `docs/DECISIONS.md`; only stable, useful artifacts/screenshots go in `docs/screens/`.

1. VAAPI: pre-change `hwdec=no`, Mesa Intel ADL GT2, `/run/opengl-driver/lib/dri/iHD_drv_video.so` absent; after change debug log includes mpv selection diagnostics and the hardware run reports `hwdec-current=vaapi`, or remains explicitly `[U]` if the host driver is not installed. Include exact NixOS option.
2. Startup: before log showed `service_ms=516`, an `frame_ms=859` gap after first frame, and late text rasterization; after log must show no frame interval >33 ms on hardware during startup. Run in dev window/headless, never layer-shell on real session.
3. Clock: deterministic captured consecutive frames around second/minute updates and transition stages; regression verifies old texture remains selected on upload failure, and retires only after successful replacement. Verify blur reuse for clock-only redraw, recompute on video frame/dip as applicable, and poster fade.
4. Title: tests for filename normalization, unicode/long ellipsis, timing and config compatibility; screenshots at scales 1 and 1.25; no-title/title pixel diff is zero outside the declared title/shadow bounds.
5. `just check` passes; no unused `bytemuck` warning.
6. Append exact `[U]` re-check instructions to `docs/VERIFY-ON-HARDWARE.md`; stop for owner before M6.
