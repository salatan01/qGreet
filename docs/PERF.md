# Performance measurements

Filled in during M3 (first frame), M4/M6 (CPU, RSS, frame timing). Include hardware, driver,
command used, and raw numbers next to the targets in docs/ARCHITECTURE.md section 7.

## M3 - renderer start to first presented frame

Metric: process start (`Instant::now()` at the top of `main`) to the first EGL swap committed
to the compositor, logged as `first_frame_ms` by `qgreet-render`. Without `wp_presentation`
the exact scan-out time is not observable, so this is the commit of the first frame rather
than the moment the pixels are scanned out.

Hardware: 12th Gen Intel Core i5-1235U (integrated Iris Xe), software GL
(`LIBGL_ALWAYS_SOFTWARE=1` is set by `scripts/headless.sh` and `scripts/niri-nested.sh`),
release build (`cargo build --release -p qgreet-render`).

| command | compositor | output size | `first_frame_ms` |
|---|---|---|---|
| `scripts/headless.sh -- ./target/release/qgreet-render` | sway headless | 1280x720 | 127, 120, 107 |
| `scripts/niri-nested.sh -- timeout 4 ./target/release/qgreet-render` | nested niri | 930x971 | 665, 584, 564 |

The target is <= 150 ms (ARCHITECTURE section 7). The sway-headless number is inside it even
with llvmpipe (software rasteriser). The nested-niri number is dominated by the nested
compositor configuring a full-output overlay and the software rasteriser, and is not
representative of the login path; M6 re-measures on the owner's hardware with the real login
(hardware GL) and decides whether the target holds.

## M4 - video playback (libmpv)

Hardware and build as M3: 12th Gen Intel Core i5-1235U (Iris Xe), software GL (`llvmpipe`,
`LIBGL_ALWAYS_SOFTWARE=1`), release build. Every run logged `video decoding hwdec=no`: this
box has no VAAPI/EGL interop, so decode, scaling and the FBO blit are all CPU work. Timing
comes from the renderer's `frame` log line, which is pane present to pane present (`frame_ms`)
and therefore includes mpv's render into the shared FBO plus the pane's draw.

| clip | mode | output | `frame_ms` min / mean / max |
|---|---|---|---|
| `a_testsrc.mp4` 1920x1080@30 | `--windowed`, 3 s | 1920x1080 | 7 / 118 / 620 ms |
| `b_bars.mp4` 1920x1080@30 | layer-shell, two outputs | 2x 640x360 | 4 / 136 / 664 ms |
| `small640.mp4` 640x360@30 | `--windowed`, 6 s | 640x360 | 10 / 35 / 376 ms |

The section 7 frame budget is 33 ms (30 fps). Software GL does not meet it at any size
tested: even the 640x360 clip averages 35 ms, and frames over 33 ms are common. Hardware
decode/interop is the [U] path; M6 re-measures there.

First presented frame (gradient, before any video):

| scenario | `first_frame_ms` |
|---|---|
| warm Mesa shader cache | 140, 142, 146, 151, 161 |
| cold `XDG_CACHE_HOME` (fresh shader cache) | 276, 282, 290 |

The poster path does not change this: the poster is loaded and drawn as part of the first
frame (146 ms in the second-run test, with the poster logged 48 ms before the first frame).
Mesa's shader compile dominates the cold number, not the poster.

First video frame: on llvmpipe the first decoded frame blocks the render loop for ~1 s
(988 ms and 897 ms in the poster-capture run; 1035 ms and 993 ms in the same run with
`poster:false`). A control run without posters shows the same stall, so it is mpv's
first-frame pipeline (software decode + Mesa compile), not the poster readback. That is why
the "no frame over 33 ms around `started`" part of the M4 poster box is measured on hardware
(see `docs/VERIFY-ON-HARDWARE.md`), while the capture/dissolve/fallback parts are proven with
the logs below.

Loop exactness: `--loops 3` on the 3.000 s `a_testsrc.mp4` logged `video started` at
13:26:24.014 and `video ended` at 13:26:32.938, i.e. **8.924 s** for three plays (target
~9 s +/- 0.5 s).

Poster: first run wrote `QGP1` 640x360, 921 612 bytes (12-byte header + 640*360*4), exactly
the configured 640 px width. Second run logged `poster loaded width=640 height=360` then
`first frame presented first_frame_ms=146`; the captured frame (timecode 00:00:00.633) was on
screen before the live video, and the early/late screenshots differ
(`compare -metric AE` = 16 624.5, 7.2 % of pixels) as the poster dissolves. The on-screen
poster matches the stored frame to 155.7 px of 230 400 (0.07 %) after the row-order fix; it
was drawn upside down before it (see `docs/DECISIONS.md`).

Audio ramp: with `ao=null` (forced by `QGREET_DRY_VOLUME=1`; mpv is initialised with
`ao=null mute=yes volume=0`), the supervisor's `audio enabled (volume is not managed)` opened
the gate and the renderer pushed eight monotonic volume steps, 0.00025 -> 100.0, with
`mute=false`. `audio::RAMP` is 400 ms, but steps are emitted per rendered frame, so on this
box the observed ramp spans ~805 ms; it is frame-cadence bound, not a different constant.

Two outputs: the two virtual sway outputs (`HEADLESS-1`, `HEADLESS-2`, both 640x360) showed
the same frame; `compare -metric AE` = 10.99 pixels out of 230 400 (0.005 %), i.e. capture
timing noise. This is simulated multi-output, not two physical monitors.
