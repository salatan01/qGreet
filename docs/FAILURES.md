# Failure matrix: evidence

Every row of the failure matrix in `docs/ARCHITECTURE.md` section 8 is covered by one of:

- an **automated test** under `cargo nextest` (unit tests in `qgreet-core`/`qgreet-proto`/
  `qgreet-render`, or integration tests in `qgreetd`), or
- a **scripted check** in `tests/failure-matrix.sh` (`just failure-matrix`), or
- a **scripted manual check** (exact commands) for rows a headless sandbox cannot reach, marked
  `[U]` and also listed in `docs/VERIFY-ON-HARDWARE.md`.

`just check` runs all crate tests; `just failure-matrix` runs the compositor checks. Run
`cargo nextest run -p qgreetd` to reproduce a supervisor row directly, or
`cargo nextest run -p qgreet-core`/`-p qgreet-proto` for the core rows.

| # | Failure | Behaviour | Evidence |
|---|---|---|---|
| 1 | renderer segfaults / aborts | restart with backoff; 3 in 60 s -> exit 0 | `qgreetd::supervise::an_aborting_renderer_is_restarted` (real SIGABRT), `one_crash_restarts_and_plays`, `three_crashes_within_60s_fail_open`, `crash_loop_fail_open_writes_pending`, `a_renderer_that_closes_the_socket_is_restarted_as_a_crash`; backoff unit test `qgreetd::supervise::backoff_grows_and_is_capped` |
| 2 | renderer hangs | missed heartbeats -> SIGKILL -> restart | `qgreetd::supervise::missing_heartbeats_are_killed_within_five_to_six_seconds`; `never_hello_counts_as_a_failure_after_five_seconds` |
| 3 | supervisor panics / dies | systemd restarts (burst 3 / 60 s), then desktop | `[U]` manual check (below); unit ordering in `nix/module.nix` (`Restart=on-failure`, `RestartSec=300ms`, `StartLimitIntervalSec=60`, `StartLimitBurst=3`) |
| 4 | no layer-shell / no EGL / protocol mismatch | renderer exits 10 -> supervisor exits 0 | `tests/failure-matrix.sh` (real weston: renderer 10, supervisor 0); `qgreetd::supervise::exit_code_10_and_clean_exit_do_not_restart`; `qgreet_render::wl::tests::a_quit_that_ends_the_batch_wins_over_the_eof` (ProtocolMismatch); `fail_open_exits_are_clean_and_only_unsupportable_ones_skip_retry` |
| 5 | mpv fails to init | gradient + card, `failed` with serial 0; still unlockable | `qgreetd::supervise::mpv_init_failure_keeps_the_gradient_and_still_unlocks` (fake mode `init-failed`) |
| 6 | a video is corrupt / unsupported | `Failed{serial}` -> marked bad, skipped, next pick | `qgreetd::supervise::failed_video_is_marked_bad_and_the_next_plays`; `qgreet_core::playlist::bad_files_are_skipped_and_stay_out`; `qgreet_core::media::sniffing_checks_supported_container_signatures` |
| 7 | every video bad / folder missing or empty | gradient + card; rescan on directory change | `qgreet_core::playlist::all_bad_ends_instead_of_looping`, `an_empty_source_set_yields_none`; `qgreet_core::media::missing_source_directory_is_empty`; rescan on `Failed` is row 6; source-set change `qgreetd::state::source_change_while_playback_zero_plays_the_new_set_immediately` |
| 8 | no hardware decode | mpv falls back to software; warning logged | `qgreet_render::video::forwards_hwdec_and_video_decoder_logs_at_debug`, `forwards_decoder_selection_reported_by_cplayer_at_debug`; every dev run is software (llvmpipe); `[U]` real hardware decode (M4, `docs/VERIFY-ON-HARDWARE.md`) |
| 9 | audio device missing / wpctl fails | muted, retries up to 60 s, gives up quietly | `qgreet_core::volume::retries_a_transient_command_failure`, `a_readback_mismatch_is_an_error`, `a_timed_out_command_is_killed_within_the_bound`, `dry_run_does_not_spawn_wpctl`; `qgreetd::state::audio_stays_muted_when_the_read_back_never_matches`; `tests/volume-check.sh` |
| 10 | config invalid | per-key defaults; broken file ignored, last good kept | `qgreet_core::config::wrong_types_and_out_of_range_values_fall_back_per_key`, `invalid_json_layer_is_ignored_whole_and_last_good_config_is_kept`, `a_missing_or_unreadable_layer_is_skipped`, `non_object_json_is_ignored_and_unknown_keys_do_not_change_defaults`; proptest `arbitrary_config_bytes_never_panic` |
| 11 | poster missing / corrupt / wrong size / cache dir unwritable | ignored; gradient start; never an error | `qgreet_proto::poster::corrupt_file_on_disk_is_an_error_not_a_panic`, `pixel_buffer_must_match_dimensions_exactly`, `short_and_truncated_files_are_rejected`, `a_file_with_trailing_garbage_is_rejected`; `qgreet_core::poster_cache::a_missing_cache_directory_is_a_no_op`; `tests/startup-budget.sh` proves the first frame is a clean gradient with no poster; `[U]` manual check below |
| 12 | `pending` video gone or already played | normal pick | `qgreet_core::playlist::invalid_pending_is_ignored` (gone + already-played) |
| 13 | history unwritable | in-memory only, one warning | `qgreetd::supervise::unwritable_history_warns_once_and_still_fails_open`; `qgreet_core::history::atomic_save_fails_cleanly_for_unwritable_location`, `corrupt_missing_and_unreadable_history_is_empty` |
| 14 | compositor goes away | renderer exits 0, supervisor exits 0 | `tests/failure-matrix.sh` (real sway killed: renderer exit 0); `qgreet_render::wl::tests::fail_open_exits_are_clean_and_only_unsupportable_ones_skip_retry` (CompositorGone -> clean); supervisor exit 0 is `exit_code_10_and_clean_exit_do_not_restart` (exit=0) |
| 15 | SIGTERM / SIGINT | renderer fade-less quit, supervisor exits 0 | `qgreetd::supervise::sigterm_sends_quit_and_exits_within_one_second`, `sigint_sends_quit_and_exits_zero`, `ignore_quit_is_killed_after_the_one_second_grace`; `qgreetd::normal::normal_run_hello_config_play_ended_play_and_history_before_play`; renderer quit `qgreet_render::wl::tests::a_quit_that_ends_the_batch_wins_over_the_eof` |
| 16 | clock jumps / timezone change | clock reads local time each tick, no cached offsets | `qgreet_render::ui::theme::the_clock_text_changes_once_a_minute`, `the_date_text_changes_once_a_day`; `qgreet_render::ui::card::every_second_and_minute_rollover_replace_transactionally`, `the_clock_flag_reports_a_minute_change_once`; the scene calls `jiff::Zoned::now()` every frame (no cached offset) |
| 17 | `maxLifetimeSec` elapsed | supervisor sends quit and exits 0 | `qgreetd::state::max_lifetime_quits_cleanly_and_writes_pending` |
| 18 | no input device (no pointer/keyboard/touch) for 5 s | renderer exits 0 (fail open) | `tests/failure-matrix.sh` (real sway with `WLR_LIBINPUT_NO_DEVICES=1`: exit 0); `qgreet_render::wl::tests::a_capability_counts_only_when_its_handler_exists`, `fail_open_exits_are_clean_and_only_unsupportable_ones_skip_retry` (NoInput -> clean) |
| 19 | exclusive keyboard grab not honoured | cannot be detected; M7 hardware test | `[U]` `docs/VERIFY-ON-HARDWARE.md` (overlay keyboard grab; escape is Ctrl+Alt+F2) |
| 20 | compositor has no output when the greeter starts, or brings one up late | renderer defers EGL/mpv until an output exists (GPU, not llvmpipe), draws nothing before the initial configure, and exits fast on a dead connection; supervisor holds `READY=1` up to a bounded cap (25 s) then fails open | `tests/late-output.sh` (`just late-output-check`, real sway: zero outputs, add one late, and add/remove/add); `qgreetd::state::ready_waits_for_the_cap_when_the_renderer_reports_no_outputs`; `qgreet_render::wl::tests::a_pane_never_draws_before_its_initial_configure`; `tests/failure-matrix.sh` (protocol error -> exit 70 in ~1 s, no spin); `[U]` reboot check below |
| 21 | audio gate arrives before the deferred mpv after a late output | the renderer retains the supervisor's `Config`/`Audio` messages and applies them when mpv is finally created; the first video can never be left silently on `ao=null` | `tests/late-audio.sh` (`just late-audio-check`, real sway + real PipeWire: zero outputs then one late, the gate must open once and produce a running mpv stream and a tone); `[U]` reboot/listen check below |

## Zero resident memory after unlock

Not a failure row, but the same requirement: an unlock must leave no greeter
process behind.

- `qgreetd::supervise::unlock_takes_the_whole_process_group_with_it` spawns the
  fake renderer with a child process, unlocks, and asserts the supervisor exits 0
  and **every** pid in the renderer's process group is gone within 1 s.
- `qgreetd::supervise::unlocked_exits_zero_and_leaves_pending` asserts the exit 0
  and the pending write.
- The real unit (`[U]`): `docs/VERIFY-ON-HARDWARE.md` section M6 step 5.

## M7 - recovery from a stuck greeter

The recovery recipe (installed system, `[U]`) and the three named conditions the
fail-open policy covers. `tests/recovery.sh` (`just recovery-check`) proves the
`pkill` recipe against decoy processes; the real `Ctrl+Alt+F2` path is the owner's.

1. **Software path, nothing stuck.** `Ctrl+Alt+F2` for a text console, log in, then
   `systemctl --user stop qgreet` (stops the unit's cgroup and every child).
2. **Installed equivalent of `just panic`** (a stray run that is not the unit):
   `pkill -f qgreet-render; pkill -f qgreetd`.
3. **The greeter is not on screen.** Repair or delete `~/.config/qgreet/config.json`
   (or point `videoDirectory` at a folder that exists), then
   `systemctl --user restart qgreet`.

Named conditions and their defined lesser behaviour:

- **Crash loop** (renderer or supervisor dies repeatedly): systemd restarts the
  supervisor up to the burst limit (`StartLimitIntervalSec=60`, `StartLimitBurst=3`,
  `nix/module.nix`), and `qgreetd` itself restarts a crashed renderer at most three
  times in 60 s before exiting 0. Either way the desktop is reachable. Evidence:
  matrix row 1; `tests/m7-launch.sh` proves the unit-level contract (a crash restarts,
  a clean exit 0 never does).
- **Missing layer-shell / no EGL / protocol mismatch**: the renderer exits 10, the
  supervisor exits 0, the unit ends in a failed start (`is-active=failed`,
  `Result=protocol`, `ExecMainStatus=0`) and is **not** restarted. The `protocol` result is
  systemd's Type=notify bookkeeping for exiting before READY; the clean exit status still
  prevents restart, and the desktop remains reachable. Evidence: matrix row 4.
- **No video directory (missing, empty, or every file bad)**: gradient + card, still
  unlockable; the directory is re-scanned when it appears. Evidence: matrix row 7.

## M7 - no output at boot / late output (row 20)

At a real boot niri starts before its output is up: in the owner's journal niri came up at
t=23.9 s but the first `wl_output` arrived at t=32.1 s. That window exposed three defects,
all fixed:

1. **EGL settled on llvmpipe.** The renderer created its EGL display immediately
   (t=24.2 s), before niri advertised an output or a usable DRM render node, so Mesa
   logged `failed to get driver name for fd -1` / `egl: failed to create dri2 screen` and
   chose llvmpipe even though the machine has a GPU. The choice is sticky for the life of
   the `wl_display` (`eglGetPlatformDisplay` returns the same display; `glutin` does not
   expose `eglTerminate`), so EGL, mpv and the poster are now created lazily, on the first
   tick the compositor has an output (`State::init_gl`). The log line
   `EGL created after the compositor had an output outputs=N renderer=...` names the
   renderer and why it was created then.
2. **A hot-plugged pane drew before its initial configure.** `add_pane` marked a pane
   ready to draw before the compositor's first `configure`, which a compositor answers with
   a `zwlr_layer_surface_v1` protocol error. A pane now carries a `configured` flag (false
   in `add_pane`, set by the layer-shell/xdg configure handlers) and `pane_may_draw` gates
   every draw on it.
3. **A protocol error spun forever.** `calloop-wayland-source` 0.4.1 swallows the protocol
   error the wayland backend stores, so `event_loop.dispatch` kept returning `Ok`. The loop
   now polls `Connection::protocol_error()` after every dispatch and exits with the crash
   code (70) within one tick (16 ms), so the supervisor restarts the renderer instead of the
   greeter burning a core (`1.1 G` peak, `~100 %` CPU over the 24 s the unit lived).

The supervisor side: while the renderer's `hello` reports no outputs, the 5 s READY
fallback is raised to a bounded cap (25 s, `QGREET_READY_NO_OUTPUTS_SEC`); `READY=1` is
still sent at the first frame, and the unit's `TimeoutStartSec` is 40 s
(`nix/module.nix`). Evidence: `tests/late-output.sh` (real sway, zero outputs then a late
add, plus an add/remove/add variant), the protocol-error row in `tests/failure-matrix.sh`,
and the numbers in `docs/PERF.md` (M7).

### M7 - the late output left the video silent (row 21)

Deferring mpv until an output exists (defect 1 above) introduced a second, quieter
regression: the greeter's video had **no sound** on every cold boot even though the system
volume was applied. The owner's journal shows why. The supervisor sends its `config` and
its `audio { enabled: true }` gate as soon as it can - at t=24.1 s, right after
`volume verified by read-back`. The first `wl_output` does not arrive until t=32.1 s, so
mpv is not created until t=32.5 s. `State` forwarded `Config`/`Audio` to `self.video` only
`if let Some(video) = self.video.as_mut()`, so both messages were **silently dropped** while
`video` was `None`. mpv was then born on `ao=null` with the gate closed
(`audio_allowed = false`), and every play stayed on the null output. The volume was still
applied at unlock because that runs entirely in the supervisor.

`State` now retains `audio_allowed` (from `Config`) and `audio_gate` (the last
`SupervisorMsg::Audio`) whenever they arrive, and `init_gl` applies both to the `Video` the
moment it is created (allowed first, then the gate, so `set_audio_enabled` sees
`audio_allowed == true`). The worker also logs an always-on INFO snapshot per slot at load,
at every play and at the gate edge (`slot audio state ... current_ao=... audio_device=...
aid=... mute=... volume=...`), so a silent slot is diagnosable from the journal alone.

Evidence: `tests/late-audio.sh` (`just late-audio-check`) runs the real supervisor and
renderer against headless sway with zero outputs, brings one up after 6 s, routes to a
temporary PipeWire null sink and asserts the gate is applied exactly once, an mpv
`Stream/Output/Audio` node runs, and the recorded 440 Hz tone is above the floor. On the
pre-fix renderer the same test fails with `the audio gate was applied 0 times`. A/B from
the rig: before, `audio gate received enabled=true` at t=28.3 s but `audio gate applied = 0`
and no mpv stream; after, `audio gate applied = 1` and an mpv stream runs.

## Scripted manual checks (`[U]`)

These rows need the owner's machine or a real session. Each is also in
`docs/VERIFY-ON-HARDWARE.md`.

### Row 3 - supervisor dies, systemd brings it back

```
# while the greeter is up in a real session:
main=$(systemctl --user show -p MainPID --value qgreet)
kill -9 "$main"
sleep 2
systemctl --user status qgreet | head -4        # expect active (running), Restart=on-failure
journalctl --user -u qgreet -b --since '1 min ago' -o cat | grep -E 'Started|Scheduled restart|Main process'
```

Then kill it three times inside 60 s and confirm it stops restarting and the desktop is
reachable (fail open). The burst limits live in `nix/module.nix`.

### Row 8 - hardware decode falls back to software

```
journalctl --user -u qgreet -b --since '2 min ago' -o cat | grep -E 'hwdec|video decoding'
```

Expect a `hwdec=...` line; when the GPU path is unavailable mpv logs `hwdec: no` and still
plays (software). No error reaches the user.

### Row 11 - poster ignored, gradient start

```
# point the config at a poster that is corrupt or the wrong size, restart, and confirm
systemctl --user restart qgreet
journalctl --user -u qgreet -b --since '1 min ago' -o cat | grep -E 'poster'
```

The greeter must start on the gradient/card with no error to the user.

### Row 21 - late output keeps the audio gate open (silent video)

```
# reboot cold, listen for the greeter's audio, then paste the boot log:
journalctl --user -b -u qgreet -o short-monotonic | grep -Ei 'audio|ao=|slot audio state'
```

Expect, in order: `audio enabled after volume read-back` (supervisor), then, when the
output appears, `EGL created after the compositor had an output`, `mpv slot ready`, and
`audio gate applied (400 ms ramp) enabled=true` **once**. The per-slot `slot audio state`
lines must show `current_ao=pipewire` (not `null` and not `?`) from the first play on. If
the gate count is 0 the audio messages arrived before mpv existed and were dropped.
