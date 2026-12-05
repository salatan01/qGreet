# Pre-M6 UI Pass Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix real-GPU VAAPI discovery and startup/frame hitches, make clock texture changes atomic, add a configurable video title overlay, then stop before M6.

**Architecture:** Keep one layered series of changes in the current workspace: diagnose/route mpv logs and Nix driver paths; prewarm existing card/video GL resources; make the card text cache transactional; implement pure title formatting/timing plus a title scene layer in the existing GL scene. Track behavior/config in core, protocol and docs; verify pixel identity with existing headless screenshot infrastructure.

**Tech Stack:** Rust 2024, libmpv2/libmpv2-sys, Wayland/EGL/GL, cosmic-text, serde JSON, NixOS, just, existing nested-niri/headless scripts.

**Spec:** `docs/superpowers/specs/2026-12-03-ui-pass-hwdec-startup-clock-title-design.md`

## Global Constraints

- Follow `AGENTS.md`; do not start M6; do not tick any `[U]` acceptance box.
- Start and finish green with `just check`; commit each numbered deliverable separately.
- Fail open; qgreetd/core/proto forbid unsafe; renderer unsafe only with SAFETY comments.
- Never start/stop the real unit or run a layer-shell overlay from the agent. Use windowed or nested/headless runs. Keep `QGREET_DRY_VOLUME=1`, `audio=false`, state/cache in `.dev/`.
- Do not edit system configuration; document `hardware.graphics.extraPackages = with pkgs; [ intel-media-driver ];` for the owner.
- No C/media dependencies in qgreetd/core/proto; no new dependency absent workspace pin and DECISIONS justification.
- Title must render at physical scale, use no backing strip, and leave video bit-identical outside its own text/shadow bounds.

## Review Focus

- Host has no VAAPI plugin vs discovery path missing: distinguish both in debug logs and owner instructions (Task 1 test/log run).
- libmpv logging event request may require unsafe/raw FFI: use direct `libmpv2-sys` API only in renderer with documented SAFETY and avoid unsafe by preferring supported options if evidence permits (Task 1 compile and debug run).
- Startup resource dimensions may not be known before first decode: precreate a small fallback target, then resize on `VideoReconfig`; keep first paint available (Task 2 test/run).
- Failed/invalid new text must not retire the last drawable GL texture (Task 3 state-transition test).
- Unicode ellipsis must not split grapheme boundaries if the shaping/font path permits; at minimum never split UTF-8 scalar boundaries (Task 4 test).

---

### Task 0: Add bounded real-session overlay developer target

**Files:**
- Modify: `justfile`
- Modify: `docs/VERIFY-ON-HARDWARE.md`

**Interfaces:**
- Produces `just dev-overlay`, a `[U]` instruction only; no test invokes the recipe.

- [ ] Step 1: Dry-run `just --dry-run dev-overlay`; assert recipe includes exact warning, generated effective config with `audio=false`, `volume=null`, `maxLifetimeSec=45`, `QGREET_DRY_VOLUME=1`, `.dev/` state/cache, no `--windowed`, and outer 50s timeout.
- [ ] Step 2: Document exact command and input/auto-exit/emergency checks as `[U]`; explicitly do not tick it.
- [ ] Step 3: `just --dry-run dev-overlay`, inspect config-generation expression, commit `chore(dev): add bounded real-session overlay target`.

### Task 1: VAAPI diagnostics and runtime discovery

**Files:**
- Modify: `Cargo.toml`, `Cargo.lock` only if direct raw sys crate is needed
- Modify: `crates/qgreet-render/Cargo.toml`
- Modify: `crates/qgreet-render/src/video/mod.rs`
- Modify: `flake.nix`, `nix/package.nix`
- Modify: `docs/CONFIG.md`, `docs/VERIFY-ON-HARDWARE.md`, `docs/DECISIONS.md`

**Interfaces:**
- `Video::new` enables mpv log messages at debug (including `hwdec` and `vd` namespaces) and `drain_events` forwards `{prefix, level, text}` to `tracing::debug!`.
- Dev shell and wrapped renderer set `LIBVA_DRIVERS_PATH=/run/opengl-driver/lib/dri` without clobbering an explicitly set variable.

- [ ] Step 1: Capture baseline environment and run: `LIBVA_DRIVERS_PATH` currently unset; `/run/opengl-driver/lib/dri/iHD_drv_video.so` absent; existing real-session `hwdec=no` and Mesa ADL GT2 logs are at `/tmp/opencode/uipass-before.log`.
- [ ] Step 2: Write a focused unit/helper test for mpv log-line filtering/routing metadata, if routing is factored into a pure helper; ensure relevant `hwdec`/`vd` messages reach debug while unrelated verbose mpv output can remain trace.
- [ ] Step 3: Determine exact `mpv_request_log_messages` API. If raw sys is required, add exact pinned workspace dependency first, then renderer dependency; call before mpv initialize as API specifies, add scoped SAFETY comment.
- [ ] Step 4: Implement dedicated `Event::LogMessage` handling and preserve `hwdec-current` query. Route driver search path through `mkShell` and `wrapProgram --set-default LIBVA_DRIVERS_PATH /run/opengl-driver/lib/dri` (do not force `LIBVA_DRIVER_NAME`).
- [ ] Step 5: Run targeted unit/compile and a windowed real-library debug capture. Expected if host remains unchanged: logs explain no plugin and `hwdec-current=no`; do not claim VAAPI active.
- [ ] Step 6: Document exact owner NixOS setting and `[U]` commands to rebuild/reboot/check `ls /run/opengl-driver/lib/dri/iHD_drv_video.so`, `LIBVA_DRIVERS_PATH`, and `hwdec-current=vaapi`; do not touch `/etc/nixos`.
- [ ] Step 7: `just check`, `just nix-check` (no build), inspect wrapper env, commit `fix(video): expose VAAPI diagnostics and driver discovery`.

### Task 2: Remove startup hitch by preparing resources before entrance

**Files:**
- Modify: `crates/qgreet-render/src/ui/card.rs`
- Modify: `crates/qgreet-render/src/video/mod.rs`
- Modify: `crates/qgreet-render/src/wl/mod.rs`
- Modify tests/scripts as needed under `crates/qgreet-render` and `tests/`
- Modify: `docs/DECISIONS.md`, `docs/VERIFY-ON-HARDWARE.md`

**Interfaces:**
- Card gains a fallible `prepare` method that rasterizes/uploads configured static runs before animation; normal draw uses those cached runs.
- Video gains a bounded warm-up that allocates a 1280x720 fallback shared FBO and initializes mpv render context before entrance; first real `VideoReconfig` may resize it.

- [ ] Step 1: Preserve before log `/tmp/opencode/uipass-before.log`; baseline first swap at ~597 ms process age, then 859 ms post-first-frame gap; first live clock/text raster ~1.2 s and mpv FBO `service_ms=516`.
- [ ] Step 2: Add a pure test that prewarming prepares the six card run roles with current config and expected scale, without changing visual/animation phase.
- [ ] Step 3: Prewarm font raster and upload cache after config application but before animation starts; avoid deleting fallback textures until replacement uploads (Task 3 helper may be shared only if Task 3 has landed first).
- [ ] Step 4: Allocate fallback video FBO at renderer setup; verify libmpv render context is already initialized in `Video::new`; ensure later dimensions recreate FBO only after video dimension events.
- [ ] Step 5: Run windowed debug startup capture and report every per-frame `frame_ms` after the first frame; verify no >33 ms on this environment if feasible, and explain software-decoder/host differences. Do not misrepresent llvmpipe as hardware evidence.
- [ ] Step 6: Record before/after exact logs and `[U]` real-GPU startup re-check. `just check`; commit `perf(qgreet-render): prepare UI and video resources before entrance`.

### Task 3: Make clock updates transactional; deterministic transition regression

**Files:**
- Modify: `crates/qgreet-render/src/ui/card.rs`
- Modify: `crates/qgreet-render/src/gl/mod.rs` tests if needed
- Modify/add: `tests/` deterministic frame capture helper
- Modify: `docs/DECISIONS.md`, `docs/VERIFY-ON-HARDWARE.md`

**Interfaces:**
- Extract pure pending replacement transition to a testable helper: keep old cached `CachedRun` active until new raster+upload are both ready; commit swaps new run and queues old texture for deletion; failure preserves old texture and retries later.

- [ ] Step 1: Add test `%H:%M:%S` consecutive second updates and minute rollover, with old texture sentinel preserved on simulated upload failure; verify failure currently exposes the bug (RED).
- [ ] Step 2: Implement transactional cache replacement; verify old run remains selected/undeleted after failure, new run becomes selected and old texture retires only after success (GREEN).
- [ ] Step 3: Add deterministic test/timing helper covering second update, minute rollover, 350 ms dip, poster 150 ms dissolve, and blur cache key behavior (clock-only reuse; video-frame/region/output change recomputes).
- [ ] Step 4: Capture consecutive startup/clock frames around an injected fixed `DateTime` rollover and transition stages on headless/nested niri; retain outputs/logs in `/tmp/opencode/`, commit stable before/after screenshot evidence in `docs/screens/` if the issue is visually reproducible.
- [ ] Step 5: `just check`, inspect blur stats for recompute/reuse, commit `fix(qgreet-render): keep clock texture during text replacement`.

### Task 4: Configurable crisp video title overlay

**Files:**
- Modify: `crates/qgreet-core/src/config.rs`
- Modify: `crates/qgreet-proto/src/messages.rs` and serde tests
- Modify: `crates/qgreet-render/src/ui/theme.rs`, `ui/card.rs`, add `ui/title.rs` if clean boundary
- Modify: `crates/qgreet-render/src/gl/mod.rs`, `src/wl/mod.rs`, `src/video/mod.rs`
- Modify: `docs/CONFIG.md`, `docs/PROTOCOL.md`, `docs/ARCHITECTURE.md`, `docs/DECISIONS.md`, `docs/VERIFY-ON-HARDWARE.md`
- Test: config/proto/card/title tests and pixel identity script/screenshots

**Interfaces:**
- Add `Config.show_title: bool` and `UiConfig.show_title: bool`, config key `showTitle`, default `true`; unknown/missing protocol JSON deserializes old UI payload compatibly via `#[serde(default = ...)]` if needed.
- Add pure `clean_title(path: &str) -> String`, `ellipsize_title(text: &str, max_width: f32, size: f32) -> String` (or accept width measurement closure), and `title_opacity(visual, entrance_progress, dip_phase, has_video, show_title) -> f32`.
- Add a separate `Scene.titles`/overlay elements vector; title stays outside card transformation but multiplies card opacity and independent title/dip fade. Draw text at 0.017 * logical output height (shaped at physical scale), white alpha 0.75, bottom-left at existing output bottom margin. Maximum layout width = 0.40 * output logical width. Use no backing rect; blurred drop shadow confined to title bounds.

- [x] Step 1: RED unit tests for `showTitle` default/parse/hot reload and protocol roundtrip/backward-compatible omitted field.
- [x] Step 2: RED title name cases (Unicode basename, underscore replacement, trim, no extension, hidden/empty names, long ellipsis on Unicode boundaries, within 40% width).
- [x] Step 3: RED title fade timing: absent without video or config false; fades after entrance ends; fades out/swap/fades in through the configured 350 ms dip; opacity follows drag and unlock visual opacity.
- [x] Step 4: Implement config/protocol propagation, docs and tests.
- [x] Step 5: Implement separate crisp title text/drop-shadow rendering in physical pixels, passing actual current filename from `Video`; pre-rasterize/update title runs on `Play` before fade-in; retain old title until replacement is ready.
- [x] Step 6: Capture matching no-title/title images at scale 1 and 1.25; assert pixels outside explicit title+shadow bounding box are bit-identical; store `docs/screens/title-scale-1.png` and `title-scale-1.25.png` plus no-title baselines if the script is deterministic.
- [x] Step 7: `just check`; commit `feat(qgreet-render): show configurable video title overlay`.

### Task 5: Remove warning, consolidate owner verification, final gate

**Files:**
- Modify: `Cargo.toml` (remove unused `bytemuck` only after verifying no crate imports it)
- Modify: `docs/VERIFY-ON-HARDWARE.md`, `docs/DECISIONS.md`

- [x] Step 1: `rg bytemuck`; remove workspace dependency if unused; run `just check` and confirm warning gone.
- [x] Step 2: Add exact `[U]` re-check steps for hardware VAAPI, startup frame timing, title sharpness/behavior and overlay target. Never tick hardware boxes.
- [x] Step 3: `just check` final; `just nix-check`; verify `git status` and each numbered commit; stop and report, do not start M6.
