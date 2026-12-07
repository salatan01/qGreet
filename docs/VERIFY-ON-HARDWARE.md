# Checks only the owner's machine can do

The agent appends exact, copy-pasteable steps here for every [U] box in PLAN.md, then stops
and reports. The owner runs them and reports results (paste logs from
`journalctl --user -u qgreet -b`).

The dev box is software GL (`hwdec=no`, llvmpipe): it cannot exercise hardware decode, the
zero-copy path, the 33 ms frame budget, or real audio output. Everything below is M4.

## M4 - hardware decode, CPU, zero-copy

All four checks use the real greeter, so restart the unit once and read its journal:

```
systemctl --user restart qgreet
journalctl --user -u qgreet -b --since '2 min ago' -o cat | grep -E \
  'video decoding|video started|Failed to create texture|hwdec|sending play'
```

1. **Hardware decode active** (`[U]` hwdec box). Expect
   `video decoding hwdec=vaapi` (Intel/AMD) or `hwdec=nvdec`/`cuda` (NVIDIA), not `no`.
   If it says `no`, record the `hwdec` value from the config and the mpv/GPU module versions;
   the PLAIN fails open (software decode) but the box is not met.

2. **Video first frame after `Play` <= 800 ms** (section 7). From the same log, subtract the
   `qgreetd` `sending play serial=N` timestamp from the renderer's `video started serial=N`
   for the same serial. With `-o short-precise` on the journal this is a one-liner:

   ```
   journalctl --user -u qgreet -b --since '5 min ago' -o short-precise | \
     grep -E 'sending play|video started' | tail -20
   ```

3. **Steady-state CPU <= 5 % of one core** (supervisor + renderer, 1080p30 hwdec). Play for a
   minute, then sample both processes:

   ```
   top -b -d 1 -n 30 -p "$(pgrep -x qgreetd),$(pgrep -x qgreet-render)" | \
     grep -E 'qgreetd|qgreet-render' | tail -10
   ```

   Record the mean `%CPU` of each. (`top` shows percent of one core.)

4. **Zero-copy interop works** (`[U]` box): no `Failed to create texture` (or similar
   `vaapi`/`dmabuf`/`egl` interop) warnings in the debug log, and the `hwdec` line is a real
   hardware decoder. To capture the renderer's debug log, temporarily set
   `"logLevel": "debug"` in `~/.config/qgreet/config.json`, restart the unit, reproduce, then
   restore the config. If interop fails, record the exact warning and the fallback mpv used;
   that is an acceptable outcome for the box as long as it is written down.

## M4 - poster capture hitch (33 ms frame budget)

The agent proved capture/dissolve/fallback on llvmpipe; only the frame-budget clause needs
real hardware, because llvmpipe blocks ~1 s on the first decoded frame even with
`poster:false`.

Run these as your normal user on the real session (they do not touch the systemd unit; use
`--windowed` so nothing overlays the login):

```
# 1. Fresh poster capture (delete the cached poster for this clip first).
ls ~/.cache/qgreet/posters/
cp /path/to/a/1080p30/clip.mp4 /tmp/poster-check.mp4
RUST_LOG=info,qgreet_render=debug \
  ./target/release/qgreet-render --windowed --video /tmp/poster-check.mp4 \
  --cache-dir ~/.cache/qgreet/posters --loops 0 2>&1 | tee /tmp/poster-run1.log
# Ctrl-C after the video starts, then:
grep -E 'poster captured|video started' /tmp/poster-run1.log
```

Expect `poster captured ... width=640` and a `.poster` file in `~/.cache/qgreet/posters/`.
Then check the frame log around `started` (the target is no interval over 33 ms):

```
awk '/frame frame_ms=/ { v=$0; sub(/.*frame_ms=/, "", v); sub(/ serial=.*/, "", v);
  if (v+0 > 33) print "OVER 33ms:", $0 }' /tmp/poster-run1.log
```

A clean run prints nothing after the warm-up; state the worst interval next to `started`.

```
# 2. Poster on screen within 150 ms, then dissolve into live video.
poster=$(ls -t ~/.cache/qgreet/posters/*.poster | head -1)
RUST_LOG=info,qgreet_render=debug \
  ./target/release/qgreet-render --windowed --video /tmp/poster-check.mp4 \
  --poster "$poster" --cache-dir ~/.cache/qgreet/posters --loops 0 2>&1 | tee /tmp/poster-run2.log
grep -E 'poster loaded|first frame presented|video started' /tmp/poster-run2.log
```

Expect `poster loaded` **before** `first frame presented`, and `first_frame_ms <= 150`.

3. **Fallback** (no screenshot needed): `--poster /tmp/does-not-exist.poster` must log
   `cannot read the poster; using the gradient` and still present a first frame. The same
   holds for a truncated/corrupt poster file.

## M4 - real audio output

```
# config: "audio": true, "volume": null (volume is not managed by qgreet)
# make sure QGREET_DRY_VOLUME is NOT set for the real unit (it is a dev-only variable)
systemctl --user restart qgreet
journalctl --user -u qgreet -b --since '1 min ago' -o cat | grep -E \
  'audio enabled|audio gate|video started'
```

Expect `audio enabled (volume is not managed)`, then audible sound that ramps in over ~400 ms
(and mutes on unlock). If the machine is muted or has no sink, say so; the logic is already
covered by the `ao=null` dev run, this box only checks the real device path.
## M5 - the owner's look/feel gate

Only one M5 box needs the owner: "smooth and elegant" is subjective and cannot be measured
on llvmpipe. Everything else in M5 is proven under the headless compositor
(`tests/m5-visual.sh`, `tests/m5-gl-run.sh`, `docs/screens/`).

```
# Safe dev run on the real desktop (windowed, audio untouched, dev state in .dev/):
just dev
```

1. **Look** (`[U]`). With the window in front and a real video playing:
   - the card sits bottom-right with the same margin from the right and bottom edges;
   - WELCOME, thin clock, date, avatar + name and the bobbing "Swipe up" chevron are all
     inside the card, with no overlapping lines and no clipped long usernames;
   - the video is clear everywhere except the card and its soft shadow; the card shows a
     blurred, tinted copy of what is behind it, a hairline border and a top highlight;
   - the clock stays readable over bright footage (compare with a bright frame such as
     `fixtures/videos/b_bars.mp4`).

   If anything looks off, list the item and the desired direction; the numbers live only in
   `crates/qgreet-render/src/ui/theme.rs` (card fractions, blur tint/veil, motion timing).

2. **Motion**. Watch a full entrance after the first video frame, drag the card up with the
   mouse or a touchscreen (it follows the finger, shrinks and fades), release below the
   threshold (springs back) and flick up (520 ms fade + 1.045x growth, then exit 0). Enter
   and Escape must still unlock, and the cursor must never be visible over the greeter.
   Judge smoothness on the real GPU at the panel's refresh rate; the devShell runs llvmpipe.

3. **Real output size / scale**. On the real login (niri), the card is sized from the
   configured output, so check it on the laptop panel and on an external monitor if one is
   attached. Two outputs at different sizes are the case the headless rig cannot reproduce.
   On a panel whose niri scale is above 1 the renderer draws at native pixels
   (`wp_fractional_scale_v1` + `wp_viewport`, see the UI-pass check below), so text and
   video should be as sharp as native apps; judge that against the niri bar.

## Real-session overlay smoke test (`[U]`; do not run from an agent)

This target intentionally creates the real layer-shell overlay over the current Niri
session. Run only when ready to test it. It uses `dev/config.real.json`, forces
`audio=false` and `volume=null`, keeps `QGREET_DRY_VOLUME=1`, writes the effective config
under `.dev/`, and sets `maxLifetimeSec=45`. An outer 50-second timeout is an independent
backstop. It is not a hardware-verification box to tick until the owner has run it.

```
just dev-overlay
```

The recipe prints this before starting:

```
Overlay test: Enter or swipe unlocks, auto-exit in 45 s, emergency: Ctrl+Alt+F2 then `just panic`
```

Verify Enter or swipe exits cleanly, and if no input is accepted the overlay exits by itself
within 45 seconds (the outer timeout stops the process by 50 seconds). Do not edit out either
time limit. If anything grabs the screen unexpectedly, switch to tty with Ctrl+Alt+F2 and run
`just panic`.

## VAAPI driver discovery (`[U]`; do not tick until the owner rebuilds)

The renderer now forwards mpv's decoder log at `RUST_LOG=debug`, so the reason for a
software fallback is visible:

```
systemctl --user restart qgreet
journalctl --user -u qgreet -b --since '1 min ago' -o cat | \
  grep -E 'requested mpv debug|hwdec|vaapi|Using hardware decoding|Using software decoding|video decoding'
```

On this machine (Intel ADL GT2) the current host has no `iHD_drv_video.so`: the log shows
`libva: Trying to open /run/opengl-driver/lib/dri/iHD_drv_video.so` followed by
`va_openDriver() returns -1` and `Using software decoding.`, and `video decoding hwdec=no`.
The dev shell proves the code path works when the plugin is present: it reported
`Using hardware decoding (vaapi)` and `video decoding hwdec=vaapi`.

The host driver is a system graphics setting, not a qGreet dependency. Add to the NixOS
configuration and rebuild/reboot:

```nix
hardware.graphics.extraPackages = with pkgs; [
  intel-media-driver
];
```

After the rebuild, check the plugin and the environment, then re-run the greeter:

```
ls -l /run/opengl-driver/lib/dri/iHD_drv_video.so
systemctl --user show-environment | grep LIBVA_DRIVERS_PATH
systemctl --user restart qgreet
journalctl --user -u qgreet -b --since '1 min ago' -o cat | \
  grep -E 'Using hardware decoding|video decoding'
```

Pass this box when the log contains `Using hardware decoding (vaapi)` and
`video decoding hwdec=vaapi`. The packaged renderer wrapper sets
`LIBVA_DRIVERS_PATH=/run/opengl-driver/lib/dri` unless the owner already set it; do not
force `LIBVA_DRIVER_NAME`.

## UI pass - startup text prewarm and clock replacement (before M6)

These are the owner's hardware/visual checks for the pre-M6 UI pass. The agent proved the
same paths on headless llvmpipe; the frame-budget and sharpness clauses still need the real
GPU/panel.

1. **Startup text-upload hitch** (`[U]`; use the bounded overlay so the first frame is
   already mapped). Capture a debug log:

   ```
   RUST_LOG=info,qgreet_render=debug just dev-overlay 2>&1 | tee /tmp/qgreet-startup.log
   ```

   After it exits, confirm the text was prepared before the first frame and nothing was
   rasterised afterwards:

   ```
   grep -nE 'card text prewarmed|first frame presented|rasterised a text run' \
     /tmp/qgreet-startup.log
   ```

   Expect `card text prewarmed` before `first frame presented`, and no `rasterised a text
   run` line after it. Then list any present interval over 33 ms after the first frame:

   ```
   awk '
   /first frame presented/ { seen=1; next }
   seen && /frame frame_ms=/ {
     v=$0; sub(/.*frame_ms=/, "", v); sub(/ serial=.*/, "", v);
     if (v+0 > 33) print "OVER 33ms:", $0
   }' /tmp/qgreet-startup.log
   ```

   A clean hardware run prints nothing. The first one or two intervals while the video
   decoder starts may still exceed 33 ms on the host; record them rather than hiding them.
   On the agent's llvmpipe run the prewarm line was at 55.621 s, the first frame at 55.738 s
   (`first_frame_ms=598`), and no text raster followed; the remaining ~974 ms headless gap
   is the pre-map first swap, not a text upload.

2. **Clock updates and video dip** (`[U]`; windowed, safe). Run the supervisor with a
   temporary config that shows seconds, then watch the clock through several updates and at
   least one video change:

   ```
   tmp=$(mktemp --suffix=.json)
   jq '.timeFormat="%H:%M:%S"' dev/config.real.json > "$tmp"
   QGREET_CONFIG="$tmp" QGREET_DRY_VOLUME=1 \
     XDG_STATE_HOME="$PWD/.dev/state" XDG_CACHE_HOME="$PWD/.dev/cache" \
     just dev 2>&1 | tee /tmp/qgreet-clock.log
   ```

   Expect every second to change without the clock disappearing, flickering, or showing a
   stale value; a failed upload must leave the previous second visible. Through a video
   change the new clip crossfades over the old one (200 ms) while the clock stays legible;
   the log shows `crossfade started` then `crossfade finished` and never `dip_alpha` rising.
   The dev log should show `rasterised a text run role=Clock` once per second and
   no `cannot upload a text run` warnings. Stop the window when done and remove `$tmp`.

## UI pass - fluid pacing and 1.25 sharpness (before M6)

Owner asked for two things on the real panel (eDP-1, niri `scale 1.25`, 1920x1080 @60):
fluid frame pacing and HiDPI sharpness. The agent proved both on the nested rig and the
real session windowed; these two checks are the owner's eye on the real login.

Both use a windowed dev run so nothing overlays the login, pointed at the real library:

```
just dev-real 2>&1 | tee /tmp/dev-real.log     # ~/qSets/qGreet, audio off, volume
                                               # untouched, QGREET_FRAME_STATS=1,
                                               # history/cache under .dev/
```

1. **Frame pacing** (`[S]` measured; needs the real GPU for the final word). With the
   window in front, watch one full entrance and drag the card up and release ~10 s (keep
   the motion going, below the unlock threshold so it springs back). Then read the
   per-second `frame stats` lines:

   ```
   grep 'frame stats' /tmp/dev-real.log
   ```

   Steady state expected: `frames` == `callbacks` (within 1), `avg_ms` ~= the refresh
   interval (16.7 ms at 60 Hz), `p95_ms` <= 1.2x the interval (~20 ms), `max_ms` < 2x
   (~33 ms), and `over_1_5x` 0 or a rare 1. The first one or two lines after startup are
   slow (window mapping + text raster) and do not count. Record the worst `p95_ms` and
   `max_ms` and whether any one-second window failed the bounds.

2. **1.25 sharpness**. On the same run, put the window next to a native toolkit app (the
   niri bar, a terminal): the clock digits, the `:` and the date must have equally hard
   edges, with no soft halo or doubled stroke. The renderer logs
   `pane created integer_scale=.. fractional=true viewporter=true` and
   `compositor preferred fractional scale factor=1.25`; the per-frame debug line ends with
   `scale=1.25`. Then confirm the same at the real login:

   ```
   systemctl --user restart qgreet
   journalctl --user -u qgreet -b --since '1 min ago' -o cat | \
     grep -E 'pane created|preferred fractional scale|OpenGL context'
   ```

   Expect the same `fractional=true viewporter=true` and `factor=1.25`. If the clock looks
   soft, grab a screenshot (`niri msg action screenshot-screen`) and say which part; a
   fallback (no fractional protocol) would log `preferred fractional scale` as absent and
   the pane as `fractional=false`.

## Video title (pre-M6)

1. **Title/no-title pixel identity** (`[S]`, headless). `just title-visual` builds the
   renderer and runs `tests/title-visual.sh` at scale 1 and 1.25. It renders the same
   lossless still with and without `--no-title` and requires every pixel outside the title
   bounds and the card to be bit-identical, while the title region must change. The stable
   screenshots are `docs/screens/title-1x.png`, `title-1x-no-title.png`,
   `title-1.25.png` and `title-1.25-no-title.png`; the last run passed both scales with
   maximum difference 0 outside the title+card and a non-zero title region difference.

2. **Owner look at the real panel** (`[U]`; windowed, safe). On the real eDP-1 panel
   (`scale 1.25`), run `just dev-real` with at least one video whose filename is long enough
   to need the 40 % cut. Confirm the title sits at the bottom-left, stays legible over both
   dark and bright video, gets a single `…` rather than a clipped glyph, and fades
   out/in through a video change instead of popping. Then edit `dev/config.real.json` to
   `"showTitle": false`; the title must disappear within the config debounce and the video
   and card must otherwise stay exactly as they were. Set it back to `true` and confirm it
   returns without an extra entrance. Stop the window when done. These are the owner's eyes
   on the final look; the agent has only the headless captures above.

## Opaque window (pre-M6)

The renderer now prefers an EGL config with no alpha channel, masks alpha writes on the
window, sets an opaque region over the whole surface and ignores the video texture's alpha.
The headless regression is `[S]` and automated; the two looks below are the owner's.

1. **Headless regression** (`[S]`, already run by the agent). `just alpha-check` builds the
   supervisor and renderer and runs `tests/alpha-check.sh` in the headless compositor. It
   covers steady playback, the poster-to-video dissolve, a video change, a `%H:%M:%S`
   minute rollover and a forced alpha-8 EGL fallback. Success is the final line
   `OK: opaque in steady state, poster dissolve, video change, minute rollover and the
   alpha-8 fallback`; no `window alpha is not opaque` and no `min_alpha=254` (or lower) may
   appear. The composited evidence is `docs/screens/alpha-before-text-behind.png` /
   `alpha-after-text-behind.png` and the `*-card-crop.png` pair: before the fix the white
   text behind the card shows through the shadow and card edge; after it does not.

2. **`dev-overlay` smoke** (`[U]`; the owner runs this, never the agent). This uses a
   fixtures playlist with short clips so a change is guaranteed inside the 45 s lifetime,
   still keeps the recipe's `maxLifetimeSec: 45` and outer 50 s kill, and adds the alpha
   readback. Open a terminal with large white-on-black text and leave it visible where the
   card sits (bottom-right). Then:

   ```
   mkdir -p .dev/cache
   jq '. + {audio: false, volume: null, maxLifetimeSec: 45, mode: "sequential", playback: 1,
            videoDirectory: ["'"$PWD"'/fixtures/videos"]}' \
     dev/config.real.json > .dev/config.alpha-overlay.json
   timeout --signal=TERM --kill-after=2s 50s env QGREET_DRY_VOLUME=1 \
     QGREET_ALPHA_CHECK=1 QGREET_CONFIG="$PWD/.dev/config.alpha-overlay.json" \
     XDG_STATE_HOME="$PWD/.dev/state" XDG_CACHE_HOME="$PWD/.dev/cache" \
     cargo run -q -p qgreetd 2>&1 | tee /tmp/qgreet-overlay-alpha.log
   grep -E 'EGL config|alpha check summary|window alpha is not opaque' \
     /tmp/qgreet-overlay-alpha.log
   ```

   Check three moments:
   - **First video start / poster dissolve:** at the first card entrance, the area around
     the card (the soft shadow ring and the 1 px border) shows only the video, never glyphs
     or bright bands from the terminal behind it.
   - **Video change:** every `video started serial=N` after the first should be followed by
     `crossfade started` / `crossfade finished` (the first video keeps the 350 ms entrance
     dip). No terminal text may appear through the card or the shadow during or after the
     change.
   - **Area around the card:** with a bright terminal line directly behind the card, take a
     screenshot (`niri msg action screenshot-screen`) and inspect the shadow. It must be a
     smooth dark falloff over the video, not a text-shaped hole.
   Expect `alpha_size=0` (or `alpha_size=8` plus the "no opaque EGL config" warning on a
   driver without an opaque config) and only `failures=0 min_alpha=255` summaries. If the
   overlay ever grabs the screen, press Ctrl+Alt+F2 and run `just panic`.

3. **`dev-real` look** (`[U]`; windowed, safe, uses the real qSets library):

   ```
   QGREET_ALPHA_CHECK=1 just dev-real 2>&1 | tee /tmp/qgreet-dev-real-alpha.log
   ```

   Position a white-on-black terminal so its text is behind the dev window's card and
   shadow. Then confirm:
   - **First video start:** after the poster, the first live frame does not flash the
     desktop/terminal through the card or shadow; the card appears solid.
   - **Video change:** trigger a change (short clip or the next `video started` in the log)
     and watch the dip and the new first frame. The shadow ring and the card edge stay solid
     over both bright and dark video; no terminal glyphs appear.
   - **Area around the card:** the 1 px border and the shadow are continuous at the rounded
     corners and on all four sides, with no washed-out band where the desktop shows through.
   Stop the window when done. The log line to report is the last
   `alpha check summary frames=... failures=0 min_alpha=255`; any
   `window alpha is not opaque` line is a failure and should be pasted with the surrounding
   `frame` lines.

## Video latency pass (pre-M6)

Startup and video-change latency work: mpv moved to a dedicated worker thread, the
pre-picked `pending` video is primed with `--first-video` before the supervisor's first
`play`, and a video change is a 200 ms crossfade instead of a gradient dip
(`docs/ARCHITECTURE.md` 5c, `docs/DECISIONS.md` 2026-12-03).

1. **Headless regression** (`[S]`, already run by the agent). `just playback-check` builds
   the supervisor and renderer and runs `tests/playback-check.sh` in the headless
   compositor. It seeds a `pending`, then runs a three-clip random playlist with
   `QGREET_FRAME_TRACE=1` and checks the primed start, the crossfade blend and the absence
   of any visible frame with no video. Success is

   ```
   playback analysis: frames=324 visible=316 gap=0 max_mix=1.000 rising=11 max_title_dip=0.992 (first_frame_ms=444)
   OK: primed start, 7 crossfades, no gradient gap, all clips played and ended
   ```

   This runs on llvmpipe, so `first_frame_ms` here is not hardware-representative; the
   deterministic assertions are the primed order, `gap=0`, the rising `video_mix` and the
   title fade (`max_title_dip`) around a change.

2. **Hardware startup frame** (`[U]`; windowed, safe). The 150 ms target is a hardware
   number; llvmpipe startup is ~400-800 ms and tells us nothing about it. On the real GPU,
   run the release build twice against the real library, once with an emptied Mesa shader
   cache, and record the first frame:

   ```
   just build
   QGREET_FRAME_STATS=1 XDG_CACHE_HOME="$PWD/.dev/cache-cold" \
     XDG_STATE_HOME="$PWD/.dev/state" QGREET_CONFIG="$PWD/dev/config.real.json" \
     QGREET_DRY_VOLUME=1 ./target/release/qgreetd --windowed 2>&1 | tee /tmp/qgreet-cold.log
   QGREET_FRAME_STATS=1 XDG_CACHE_HOME="$PWD/.dev/cache" \
     XDG_STATE_HOME="$PWD/.dev/state" QGREET_CONFIG="$PWD/dev/config.real.json" \
     QGREET_DRY_VOLUME=1 ./target/release/qgreetd --windowed 2>&1 | tee /tmp/qgreet-warm.log
   grep -E 'pending check|priming the first video|first frame presented|video started' \
     /tmp/qgreet-warm.log
   ```

   Expected: `pending check pending_valid=true reason=ok`, then `priming the first video`
   **before** the first `video started serial=1` (the renderer loads the clip during
   Wayland setup, not after the scan/hello/play round trip). Target `first_frame_ms <= 150`
   on the warm run; report both runs' `first_frame_ms` and the `video started` line so the
   owner can see how much of it is Mesa's shader compile. Slow first-run numbers are
   shader-cache-cold, not a regression.

3. **Seamless switch** (`[U]`; windowed, safe). Play a playlist with short clips and watch
   at least three changes (audio on, if the owner's config allows it):

   ```
   tmp=$(mktemp --suffix=.json)
   jq '. + {mode: "random", playback: 1,
            videoDirectory: ["'"$HOME"'/qSets/qGreet"]}' \
     dev/config.real.json > "$tmp"
   QGREET_FRAME_TRACE=1 QGREET_CONFIG="$tmp" QGREET_DRY_VOLUME=1 \
     XDG_STATE_HOME="$PWD/.dev/state" XDG_CACHE_HOME="$PWD/.dev/cache" \
     cargo run -q -p qgreetd -- --windowed 2>&1 | tee /tmp/qgreet-switch.log
   ```

   Expect no gradient frame between clips (the old frame holds until the new one is
   fenced), a 200 ms blend, and no visible stall or pop. The log shows, per change,
   `crossfade started (200 ms)` then `crossfade finished; slot retired`; the frame traces
   in between carry `video_next=true` and a rising `video_mix`. Report the first few frame
   traces around one `video started serial=N`. If audio is enabled, confirm it does not
   restart, stutter or unmute early at the change.

4. **Poster default** (`[U]`; windowed, safe). `poster` now defaults to `false`
   (`docs/CONFIG.md`), so a fresh `dev/config.real.json` without a `poster` key must not
   pass `--poster`/`--cache-dir` and must not flash a different video before the primed
   one. Confirm the renderer log has no `poster loaded` and that startup goes straight to
   the primed video. Then set `"poster": true` and confirm the poster is still captured
   from the **published** frame (the incoming one during a crossfade) and dissolves into
   the live video as before.

5. **Seamless repeat** (`[U]`; `dev-real`, windowed and safe). A repeat is the bug the
   headless `playback-check` replay cases guard, but only the owner's GPU can show it at
   full rate. Set `"playback": 2` in `dev/config.real.json` (temporarily; revert after),
   so every clip plays twice in a row, then run the real-library dev session and watch at
   least three repeats and one clip-to-clip change:

   ```
   mkdir -p .dev
   jq '.playback = 2' dev/config.real.json > .dev/config.repeat.json
   QGREET_CONFIG="$PWD/.dev/config.repeat.json" QGREET_FRAME_STATS=1 QGREET_FRAME_TRACE=1 \
     XDG_STATE_HOME="$PWD/.dev/state" XDG_CACHE_HOME="$PWD/.dev/cache" \
     cargo run -q -p qgreetd -- --windowed 2>&1 | tee /tmp/qgreet-repeat.log
   ```

   For each repeat expect, in order:

   ```
   video boundary: crossfade at duration - overlap active=A incoming=B remaining_ms~200 plays_done=0 loops=2 repeat=true incoming_ms=0
   crossfade started (200 ms, equal-power audio) incoming=B outgoing=A repeat=true outgoing_ms~<duration-200> incoming_ms=0
   ```

   `incoming_ms=0` and the rising `video_next_time_ms` in the frame traces prove the replay
   starts on the file's first frame; `outgoing_ms` near the clip length minus 200 ms proves
   the outgoing play was still moving when the blend began. There must be **no** frame with
   `poster=true` or `video=false` after the first video frame, and no freeze longer than one
   frame interval at the seam. `ended` is logged once per serial, not per play; a
   `playback: 0` clip must repeat forever with no `video ended`. Report one repeat's full
   log block and the frame traces across it.

   **Audio** is only audible on the real greeter: `dev-real` keeps the volume untouched and
   `audio: false` (and the dev shell is muted by `QGREET_DRY_VOLUME=1`). The windowed run
   above proves the picture; for the seam sound, with `playback: 2` still set and
   `"audio": true`, `"volume": null` in the installed `~/.config/qgreet/config.json`,
   `systemctl --user restart qgreet` and listen across three repeats. It must not click,
   restart or double; `audio gate applied (400 ms ramp)` appears once, not per repeat.

   Also run the deterministic gate: `just playback-check` prints a per-boundary table
   (`repeat=`, `outgoing_ms=`, `incoming_ms=`) and a per-blend gap table for the 640x360
   single-clip, two-clip and `playback: 0` cases. The headless rig renders with llvmpipe
   and can starve the renderer until the heartbeat watchdog fires (the same crash-loop
   happens on the unmodified tree); the script retries an unhealthy run, so a green gate
   here still needs the owner's eye on the real seam.

## Playback quality pass (pre-M6)

The owner reported that qGreet looked softer and stuttered where plain `mpv` did not. This
pass removed the soft quality profile, stopped the worker blocking on mpv calls, and made a
paused preload reliably deliver its first frame (`docs/DECISIONS.md` 2026-12-04). The
deterministic gates are green; these are the owner's real-hardware confirmations.

1. **Deterministic gates** (`[S]`, already run by the agent).

   ```
   just playback-quality 2>&1 | tee /tmp/qgreet-quality.log
   just playback-check   2>&1 | tee /tmp/qgreet-playback.log
   ```

   Expected:

   ```
   == A. sharpness: qGreet --no-ui vs plain mpv at the physical 1920x1080
     source: a real frame at t=7 s of shinano_sway.mp4
     qGreet vs mpv --vo=gpu      RMSE = 0.00117 (bound 0.004)
     qGreet vs mpv --vo=gpu-next RMSE = 0.00227
     mpv --vo=gpu vs --vo=gpu-next RMSE = 0.00228 (the VOs' own divergence)
   PASS: qGreet renders the real 1080p frame as sharply as plain mpv (RMSE ... <= 0.004)
   PASS: sharp like plain mpv, FBO at native size, per-slot continuity, no late frames, no post-start drops
   ...
   boundaries=N bad_incoming=0 bad_outgoing=0
   OK: repeats are seamless switches (no poster, no frozen repeat, first-frame replay, no audio re-gate)
   ```

   (When the owner's clip is absent, part A falls back to a synthetic testsrc2 frame with
   the older 0.012 bound and prints `source: synthetic testsrc2`.)

2. **Real-GPU sharpness and pacing** (`[U]`; headless, safe). On the owner's machine the same
   gate uses the real render node (`/dev/dri/renderD128`) and VAAPI, so it measures the
   production path without touching the running session:

   ```
   just playback-quality 2>&1 | tee /tmp/qgreet-quality-gpu.log
   ```

   Expect `renderer: GPU (/dev/dri/renderD128), hwdec=vaapi`, then per clip `24/30/60 fps:
   vo-delayed-frame-count=0`, `after-start delta=0`, `max content gap ... <= ... budget`,
   `repeats >= 3`, and the final `PASS`. Report the RMSE and each clip's max gap versus its
   budget. A failure means the real driver behaves differently from the headless GPU: keep
   the log directory the script prints (`/tmp/qgreet-quality-*`) and the `mpv frame rendered`
   lines around the failure.

3. **Real session, 60 s clip and three repeats** (`[U]`; windowed, safe). Use one long clip
   (the owner's library) with `playback: 2` so it repeats, and watch three seams:

   ```
   mkdir -p .dev
   jq '. + {videoDirectory: ["'"$HOME"'/qSets/qGreet"], mode: "sequential", playback: 2}' \
     dev/config.real.json > .dev/config.quality.json
   QGREET_CONFIG="$PWD/.dev/config.quality.json" QGREET_FRAME_STATS=1 QGREET_FRAME_TRACE=1 \
     QGREET_DRY_VOLUME=1 XDG_STATE_HOME="$PWD/.dev/state" XDG_CACHE_HOME="$PWD/.dev/cache" \
     cargo run -q -p qgreetd -- --windowed 2>&1 | tee /tmp/qgreet-quality-real.log
   ```

   Expect, per repeat, `video boundary: ... remaining_ms~200 ... repeat=true incoming_ms=0`
   then `crossfade started (200 ms ...) ... incoming_ms=0`, with no frame carrying
   `poster=true`/`video=false` after the first frame and no pause at the seam. Compare the
   picture next to a native toolkit app: it must be as sharp, not softened. Report the log
   block and a few `frame trace` lines across one seam.

   A plain `--windowed` run on the real session is throttled by niri (an unfocused window
   gets ~5 fps), so frame *pacing* is measured in step 2, not here; this step is the eye and
   the seam log.

4. **M6 stays closed.** The 60-minute soak and the perf numbers remain M6 work; do not start
   them from this pass.

## Per-stage GPU cost, physical-size sharpness and output scale (pre-M6)

The owner's bar for this pass: on the real machine qGreet must look and play like plain
`mpv` — smooth at the video's own rate, equally sharp, no freeze at start, repeat or switch.
The agent measured every one of these on the reference GPU through the headless rig and
fixed what the numbers exposed; the boxes below are the owner's eye and the real panel.

1. **Per-stage GPU cost and zero-copy** (`[U]`; headless, safe, does not touch the session).
   `just playback-quality` part C now plays the real 1080p60 clip through the supervisor at
   the eDP-1 geometry and prints the per-stage GL timer report. Paste the whole `== C`
   block back. Expected shape:

   ```
   == C. real heavy clip at the eDP-1 pixel size (1920x1080, fractional scale 1.25)
     decoder: slot=1 hwdec="vaapi"
     video FBO: video FBO pair created width=1920 height=1080
     zero-copy: vaapi (EGL dmabuf import via MPV_RENDER_PARAM_WL_DISPLAY), no readback path
     first-live + 1 s window: 61 present gaps, renderer-owed max ~17 ms, raw present gap max ~33 ms (two-source-interval budget 33.333 ms)
     GPU video: p50=~1.6 ms, worst window p95=~2.8 ms, peak=~5 ms (~17% of the 16.667 ms budget)
     GPU glass: p50=~0.08 ms, ...
     GPU ui:    p50=~0.07 ms, ... (peaks on the once-per-second clock raster)
     GPU swap:  p50=~0.8 ms, ...
     slowest GL stage: ... (worst window p95=... ms, hard bound 8.0 ms)
   ```

   `QGREET_QUALITY_STRICT=1 just playback-quality` is the strict run: the
   two-source-interval present-gap bound over the first-live + 1 s window is now enforced by
   default (on the renderer's owed share), and strict additionally requires zero presents to
   miss 1.5 display intervals anywhere. Run both and paste the `== C` block from each. If the
   strict run fails, keep the printed
   `logs kept in /tmp/qgreet-quality-*` directory and paste the `frame stats`, `gpu stage
   stats` and `mpv frame rendered` lines around the worst window.

2. **UI off vs UI on** (`[U]`; windowed, safe). This is the separation the owner asked for;
   the agent measured it on the reference GPU and found no measurable blur cost, but only
   the real panel can confirm the look does not change when the UI is hidden. Run the UI-off
   path for ~30 s, then the normal `just dev-real` for comparison:

   ```
   just dev-real-noui 2>&1 | tee /tmp/qgreet-noui.log    # first clip in ~/qSets/qGreet
   grep -E 'frame stats|gpu stage stats' /tmp/qgreet-noui.log | tail -20
   QGREET_VIDEO=/path/to/another/clip just dev-real-noui  # optional second clip
   ```

   Paste the last few `gpu stage stats` lines and the `frame stats` lines. The agent's
   reference numbers are on the `docs/DECISIONS.md` 2026-12-04 entry; anything within noise
   of them means no regression. Then run `just dev-real` with the card visible and confirm
   the video is equally smooth and sharp with the UI drawn (the card only covers its own
   corner).

3. **Sharpness and smoothness next to plain `mpv`** (`[U]`; windowed, safe). This is the
   owner's own A/B. With `just dev-real` open on the real library, play the same clip in
   plain `mpv` on the same output and compare by eye:

   ```
   mpv --no-config "$HOME/qSets/qGreet/shinano_sway.mp4"    # default vo (gpu-next)
   mpv --no-config --vo=gpu "$HOME/qSets/qGreet/shinano_sway.mp4"
   ```

   qGreet must be as sharp as both and as smooth as the gpu one (its renderer). Watch at
   least one repeat and one clip-to-clip switch: no stutter, no frozen frame, no visible
   residual or wrong poster. Report which, if any, looks softer or less smooth, and whether
   it differs between the two mpv invocations.

4. **Real output scale and the scale matrix** (`[U]`; headless, safe). `just scale-check`
   runs the layer-shell greeter across scales 1.0/1.25/1.5/2.0 at 1920x1080 and 2560x1440,
   a mid-run `1.25 -> 1.0` change and two mixed-scale outputs, asserting buffer == physical
   size, the render scale, a native video FBO and no panic. Run it and paste the summary:

   ```
   just scale-check 2>&1 | tee /tmp/qgreet-scale.log
   ```

   Then, on the real login, confirm the same at the panel's own scale (1.25) and, if an
   external monitor is attached, on both outputs at once (the headless rig can change
   scales and run two outputs, but only the real session proves niri's own scale handling
   and hotplug):

   ```
   systemctl --user restart qgreet
   journalctl --user -u qgreet -b --since '1 min ago' -o cat | \
     grep -E 'pane created|preferred fractional scale|OpenGL context'
   niri msg outputs
   ```

   Expect a pane per output with `fractional=true viewporter=true` and `preferred
   fractional scale factor=1.25` on the panel. Change the scale live with
   `niri msg output <name> scale 1.0` while the greeter is up; the card and text must
   re-raster sharp at the new scale with no jump and no crash (the agent proved the
   equivalent via `swaymsg`). Paste the journal lines and the `niri msg outputs` block.

## M6 - startup critical path ([U])

The design targets a clean dark first swap <= 150 ms and a first live video <= 300 ms on the
owner's real login, plus a bounded heavy-clip startup window. The agent measured all of these
on the headless-GPU rig (see `docs/PERF.md`): the interleaved before/after A/B put the best
renderer-relative first swap at 233 ms and the best first live video at 479 ms on the
hardening tree, and a separate 5-run `startup-budget` gate on the committed tree measured
best 153 ms / 320 ms. Both targets are still **missed** on the rig; the remaining cost is EGL
display connect plus the driver's lazy surface GL init. The real login is the authority for
both timing targets because the compositor round-trip and the GPU contention on the shared
rig are not representative.

1. **Hardware startup trace** (`[U]`; windowed, safe). On the real GPU, run the release
   supervisor three times and read the shared-clock trace. Each run reports
   `first_frame_ms` (renderer-relative, target <= 150) and `first_video_ms` (renderer-relative,
   target <= 300) plus the shared `t_ms` of every stage:

   ```
   just build
   for i in 1 2 3; do
     QGREET_FRAME_TRACE=1 QGREET_DRY_VOLUME=1 \
       XDG_STATE_HOME="$PWD/.dev/state" XDG_CACHE_HOME="$PWD/.dev/cache" \
       QGREET_CONFIG="$PWD/dev/config.real.json" \
       RUST_LOG="info,qgreet_render=debug" \
       timeout --signal=TERM --kill-after=2 8 ./target/release/qgreetd --windowed \
       2>&1 | tee "/tmp/qgreet-m6-startup-$i.log"
     grep -aE 'startup stage=|first frame presented|first live video presented|slot 1 (ready|warm)' \
       "/tmp/qgreet-m6-startup-$i.log"
   done
   ```

   Report, for each of the three runs, `first_frame_ms` and `first_video_ms` (the
   renderer-relative section 7 basis) **and** the shared `t_ms` of each, plus the per-stage
   `t_ms` chain (`renderer entry` / `egl ready` / `slot 0 ready` / `first roundtrip` /
   `surface programs` / `first compositor swap` / `first live video`). The shared clock
   originates in `qgreetd`, so `t_ms("renderer entry")` includes the supervisor's
   exec/loader/link cost before the renderer's `main`; the renderer-relative numbers exclude
   it. The first committed frame must be one solid dark frame only: the first `frame trace`
   line must carry `hidden=true poster=false video=false`. `slot 1 ready` must be after
   `first live video presented` (the warm-up is now lazy, not a fixed 750 ms). Repeat against
   the installed unit and paste both:

   ```
   systemctl --user restart qgreet
   journalctl --user -u qgreet -b --since '2 min ago' -o cat | \
     grep -E 'first frame presented|first live video presented|slot 1 ready'
   ```

2. **Startup text-upload hitch** (`[U]`; bounded overlay). With the text now shaped
   off-thread after the first live frame, confirm no present interval over 33 ms is a text
   upload and no run is rasterised on the render thread:

   ```
   RUST_LOG=info,qgreet_render=debug just dev-overlay 2>&1 | tee /tmp/qgreet-m6-prewarm.log
   grep -nE 'asking the text shaper to prewarm|card text prewarmed|first live video presented|rasterised a text run' \
     /tmp/qgreet-m6-prewarm.log
   ```

   Expect `card text prewarmed (off-thread)` **after** `first live video presented`, and no
   `rasterised a text run` on the render thread after startup. If a frame over 33 ms lands
   between them, paste the surrounding `frame trace` lines so the agent can attribute it.

3. **Heavy-clip startup window** (`[U]`; headless, safe). `just playback-quality` part C plays
   the real 1080p60 clip at the eDP-1 geometry and prints the renderer-owed present gap over
   the first-live + 10 s window **and** around the lazy slot-1 creation. Paste the `== C`
   block, including both `renderer-owed max ... ms, raw present gap max ... ms` lines. The
   agent's bound is the renderer-owed share <= two source intervals; the raw gap may exceed it
   because the headless compositor skips vblanks. A shared-GPU contention spike can put one
   run over the bound (observed once: 88 ms, with a 276 ms worker first render and 12 dropped
   frames vs 4-11 ms uncontended); part C retries the heavy window once and gates the better
   result, printing both. If the retry also exceeds the bound, paste both blocks so the agent
   can separate a renderer stall from host contention. The agent's measurement on the
   reference GPU is in `docs/PERF.md`; the real panel is the authority for whether the owner
   sees a hitch.

4. **Real audio at the configured volume, on every play** (`[U]`; the real qgreet unit). The
   installed config sets `"audio": true` and `"volume": 20`, so the greeter must bring the
   default sink to exactly 20 %, never louder, **and the renderer must open a real output
   stream on every play**. Two silent-audio bugs shipped here. The first (M6) opened **no**
   stream at all: the sink reached `0.20` and `audio gate applied (400 ms ramp) enabled=true`
   was logged while mpv kept its null AO. The second opened a stream on only one of the two
   alternating mpv slots, so with `playback: 3` the **2nd, 4th, ... plays were silent** (the
   lazily created slot kept `ao=null`). Set the greeter to play at least four times and listen
   to *every* play end to end (≈60 s for a 15 s clip at `playback: 3`), then paste the sink
   volume *and* the streams the renderer opened:

   ```
   # in ~/.config/qgreet/config.json set: "playback": 3  (four plays), "audio": true
   systemctl --user restart qgreet
   # listen to every play for ~60 s; run the sink check and, between plays, the stream check:
   wpctl get-volume @DEFAULT_AUDIO_SINK@
   pw-dump | jq -r '.[] | select(.info.props["media.class"]=="Stream/Output/Audio")
     | "\(.info.state) app=\(.info.props["application.name"]) node=\(.info.props["node.name"])"'
   ```

   Expect `Volume: 0.20`, and a `running ... app=mpv` line on **every** play. Because the two
   mpv slots alternate per play, run the `pw-dump` line at least twice during different plays
   (a good moment is the first play and the second): a silent play is exactly the one whose
   `app=mpv` node is `suspended` or absent. If any play is silent, or the volume is not 20 %,
   also paste:

   ```
   journalctl --user -u qgreet -b --since '2 min ago' -o cat | \
     grep -E 'audio gate applied|rejected the audio output driver|could not reload the audio output'
   ```

   A `WARN ... mpv rejected the audio output driver` or `mpv could not reload the audio output`
   line, or a `crossfade started ... incoming=N` pair whose `incoming` slot never shows a
   running `app=mpv` stream, is the exact failure signature to report. `audio gate applied (400
   ms ramp)` must appear **once**, not per play.

5. **Zero resident memory after unlock** (`[U]`; the real qgreet unit). After an unlock,
   neither process may stay resident. Swipe up (or press Enter) to unlock, then check within a
   second:

   ```
   pgrep -a qgreet; pgrep -a qgreet-render
   ```

   Expect no output (both exited with code 0). If either survives, paste its
   `systemctl --user status qgreet` output and the last journal lines.

6. **Section 7 targets on the real login** (`[U]`; the perf box). The agent's `scripts/perf.sh`
   numbers are informational (shared GPU); the real-session sample is the authority. With the
   greeter up (before unlocking), run:

   ```
   just build
   scripts/perf.sh --attach 60 2>&1 | tee /tmp/qgreet-m6-perf.log
   cat /tmp/qgreet-m6-perf.log
   ```

   Paste the CPU/RSS and frame-pacing summary, then record it in the `docs/PERF.md` section 7
   table. Optional soak on the real unit is **not** required: it lives for seconds and the
   headless 60-minute soak is the stability evidence.


## M7 - packaging and real boot ([U])

The design is settled (`docs/ARCHITECTURE.md` 3, 3a, 3b): tty1 autologin starts
`niri-session`, `niri.service` pulls in the `Type=notify` user unit `qgreet.service`
(`Requisite`/`After`), and the greeter must be the first thing on screen — before the
wallpaper and before any `spawn-at-startup` program. The agent cannot run any of this: it
needs the real tty1, the real NixOS rebuild and the real panel. Do the steps in order; each
is separately reportable.

### Step 0 — install the module without changing boot

Do this before Step 1. It installs `qgreet.service` and the package but leaves tty1
autologin **off**, so your login path and your niri setup are not changed yet. Written for
**your** flake at `/home/superkat01/superNiri` (host `nixos`, nixpkgs `nixos-26.05`).

Two facts from `nix/module.nix` this relies on (both re-checked against your pinned nixpkgs
revision — see "Verified against your channel" at the end of this step):

- `services.qgreet.autologin.user` has **no default**; it is only *required* when
  `autologin.enable = true` (module assertion). With `autologin.enable = false`, both
  `services.getty.autologinUser` and `environment.loginShellInit` are `lib.mkIf false`, so
  getty and `/etc/profile` are left exactly as they are — nothing about tty1 changes.
- The module only adds `environment.systemPackages`, a `/etc/qgreet/config.json` default
  (only if `services.qgreet.settings` is set) and the `qgreet.service` user unit. It sets
  **no** niri, mesa or overlay option; it only *asserts* `programs.niri.enable = true`,
  which your host already has. Your `~/.config/niri/config.kdl` is untouched.

So no package overlay and no extra niri/mesa settings are needed: the default package comes
from this flake (`self.packages.${system}.default`), and the renderer uses your host's
existing GPU drivers (the same dlopen'd EGL/Vulkan/VAAPI setup your niri session already
uses).

**1. Add the flake input** to `/home/superkat01/superNiri/flake.nix`, following your
existing pattern (`qlock`, `qlex` and `parallex` all set `inputs.nixpkgs.follows`, so the
greeter is built against *your* nixpkgs `nixos-26.05` instead of dragging in a second copy):

```nix
# /home/superkat01/superNiri/flake.nix  (inside `inputs`)
qgreet = {
  url = "github:salatan01/qgreet";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

The repo is public, so the plain `github:` input works with no token and no local path (the
git fetcher honours `.gitignore`, so it does not drag this repo's multi-GB `target/` in).
Like `qlock`/`qlex`, `inputs.nixpkgs.follows = "nixpkgs"` builds qGreet against *your*
nixpkgs, and `nix flake lock` records the exact revision in `flake.lock` so the input is
pinned (a bare branch URL does not float between rebuilds). To pin by hand instead, use a
revision: `url = "github:salatan01/qgreet/<rev>";`. Your `flake.nix` already forwards the
whole input set to the modules (`specialArgs = { inherit inputs unstable old; }`), so no
`specialArgs` change is needed.

**2. Add `modules/qgreet.nix`** (same style as `modules/qlock.nix`) and import it from
`modules/default.nix`:

```nix
# /home/superkat01/superNiri/modules/qgreet.nix
# qGreet swipe-up greeter. Package + NixOS module follow the repo's explicit-flake-input
# pattern (see qlock in ./qlock.nix): no global overlay, pinned via flake.lock.
{ inputs, pkgs, ... }:
{
  imports = [ inputs.qgreet.nixosModules.default ];

  services.qgreet = {
    enable = true;
    autologin.enable = false;   # Step 0: install only; tty1/getty untouched
    # settings = { videoDirectory = "~/qSets/qGreet"; };  # optional system defaults
  };
}
```

```nix
# /home/superkat01/superNiri/modules/default.nix — add one line
imports = [
  ./core.nix
  ./boot.nix
  ./desktop.nix
  ./kanata.nix
  ./niri.nix
  ./qlock.nix
  ./qgreet.nix          # <-- new
  ./packages.nix
];
```

You do **not** touch `configuration.nix` (it already imports `./modules`), and
`programs.niri.enable = true` already lives in `modules/niri.nix`, so the module assertion
passes.

**3. Lock it and stage the new file.** Flakes only see **git-tracked** files, so a new
`modules/qgreet.nix` must be `git add`ed or the rebuild fails with "path … does not exist".
Then record the new input in `flake.lock`:

```
cd ~/superNiri
git add modules/qgreet.nix flake.nix
nix flake lock --update-input qgreet
```

**4. Activate it without changing the boot default.**

```
sudo nixos-rebuild test --flake ~/superNiri#nixos
systemctl --user daemon-reload
systemctl --user cat qgreet.service    # must print the unit (the Step 1 prerequisite)
```

`nixos-rebuild test` builds and activates the new generation **now** but does not make it
the boot default, so a reboot returns to the previous generation. It does **not** reload
running *user* services: the new `qgreet.service` is a new file under `/etc/systemd/user`,
so `systemctl --user daemon-reload` is what makes your user manager see it. A reload does
not start the unit — it is `WantedBy=niri.service`, so it starts on your next niri login,
or you start it by hand in Step 1.

**5. Undo it** (any time before Step 3): a reboot returns to the previous generation, or
`sudo nixos-rebuild switch --rollback`. `nixos-rebuild test` does not touch the boot
loader, so nothing needs re-signing here (see the Lanzaboote note in Step 3).

**What happens at your next niri login, once Step 0 is active.** Because the unit is
`WantedBy=niri.service`, the first time you log into niri after Step 0, `niri.service`
pulls in `qgreet.service` and the greeter appears **automatically** — even though you have
not done Step 2 yet. That is expected: Step 2 only changes *ordering* and adds the black
background; it does not gate the greeter. Unlock as in your session: **swipe up** or press
**Enter** (Space and Up also work). If it ever grabs the screen, the recovery path is
`docs/FAILURES.md` §M7: **Ctrl+Alt+F2** to a text console, log in, `systemctl --user stop
qgreet`; for a stray non-unit run, `pkill -f qgreet-render; pkill -f qgreetd`. Fail-open
means a missing video folder, a broken config or a missing layer-shell still leaves the
desktop reachable.

**Verified against your channel.** The flake was built and its checks run with nixpkgs
overridden to your exact locked revision
(`github:NixOS/nixpkgs/1d060086d60cb76a40cf37109f979d88a5bd6396`, `nixos-26.05`, 2026-11-03):

```
nix build .#default --override-input nixpkgs github:NixOS/nixpkgs/1d060086d60cb76a40cf37109f979d88a5bd6396
nix flake check     --override-input nixpkgs github:NixOS/nixpkgs/1d060086d60cb76a40cf37109f979d88a5bd6396
```

Both succeed. The package builds **with its build-time test suite** (`doCheck`): the 18
`qgreetd` integration tests plus `qgreet-core`/`qgreet-proto` pass. Toolchain: Rust
**1.100.1** (stable, rust-overlay), libmpv **0.41.0**, ffmpeg **9.0.2** — all from your
nixpkgs — and the `makeWrapper` RPATH/`LD_LIBRARY_PATH` +
`LIBVA_DRIVERS_PATH=/run/opengl-driver/lib/dri` fixups resolved. `nix flake check` prints
"all checks passed!" (its `module` check runs `systemd-analyze verify` on the generated
`qgreet.service`). **No flake change is needed for your channel.** (`aarch64-linux` is
skipped; you build `x86_64-linux`.) Evaluating the module on your rev also confirmed the two
facts above: with `autologin.enable = false`, `services.getty.autologinUser` stays unset and
`/etc/profile` contains no `niri-session` line, while `qgreet.service` is
`wantedBy`/`requisite = [ "niri.service" ]`.

Re-verified through the **public input**: `nix build github:salatan01/qgreet
--override-input nixpkgs github:NixOS/nixpkgs/1d060086d60cb76a40cf37109f979d88a5bd6396`
builds the **identical** store path (`/nix/store/mmb202z2gk8zfq4wjf9mdk6d12xlnb5l-qgreet-0.3.0`),
so the fetched remote source and the locally tested tree agree.

### Step 1 — manual start inside your running niri session

Prerequisite: Step 0 is done and `systemctl --user cat qgreet.service` succeeds (your user
manager can see the unit). You also need `niri.service` active in your user manager, which
it is if you logged in through `niri-session` — the unit is `Requisite=niri.service`. This
step needs no further rebuild. In a terminal in your niri session:

```
systemctl --user start qgreet
systemctl --user status qgreet | head -6
```

Look for:
- The greeter covers every output (overlay), the cursor is hidden, and both **swipe up** and
  **Enter** unlock.
- `systemctl --user start` returns at the first frame (it blocks until `READY=1`), not only
  when you unlock.
- After unlocking: `systemctl --user is-active qgreet` prints `inactive` and
  `pgrep -a qgreet` prints nothing.
- Because the unit is `Requisite=niri.service`, a start from a tty **without** niri fails
  immediately (intended) and never starts a second compositor.

Paste back:

```
systemctl --user status qgreet | head -6
systemctl --user is-active qgreet
pgrep -a qgreet || echo "no greeter resident"
journalctl --user -u qgreet -b -o short-monotonic | grep -E 'first frame presented|ready|renderer spawned|exit'
```

### Step 2 — the startup-wrapper ordering (bar + wallpaper)

The greeter must be ready before anything that paints, or you get a flash: **all four**
`spawn-at-startup` lines in your niri config (lines 13–18) — `noctalia` (bar),
`stretchly`, `awww-daemon` and `qlexd` (the wallpaper daemons) — must wait for the
greeter. The wallpaper daemons matter most: they would otherwise draw the wallpaper before
the greeter appears.

**Where to edit.** `~/.config/niri/config.kdl` is a read-only **store symlink** managed by
Home Manager (`home/niri.nix`: `xdg.configFile."niri/config.kdl".source =
./assets/niri-config.kdl`). Edit the source instead:

```
/home/superkat01/superNiri/home/assets/niri-config.kdl
```

(`noctalia.kdl` beside it is generated at runtime and stays writable — the relative
`include "noctalia.kdl"` keeps resolving; only `config.kdl` is managed. The comment in
`home/qlex.nix` calling `config.kdl` a "manual file" is **stale**.)

**How it is applied.** Home Manager runs as a NixOS **module** in this config
(`configuration.nix` imports `home-manager.nixosModules.home-manager`; the
`home-manager-superkat01.service` system unit runs the activation). So the **same**
`nixos-rebuild` that installs qGreet also rewrites `config.kdl` — there is no separate
`home-manager switch`.

**1. Wrap all four startup lines.** Replace lines 13–18 with one wrapper per line (`;`,
not `&&`):

```kdl
spawn-at-startup "sh" "-c" "systemctl --user start qgreet.service; exec noctalia"
spawn-at-startup "sh" "-c" "systemctl --user start qgreet.service; exec stretchly"
spawn-at-startup "sh" "-c" "systemctl --user start qgreet.service; exec awww-daemon"
spawn-at-startup "sh" "-c" "systemctl --user start qgreet.service; exec qlexd"
```

`systemctl --user start` blocks until the greeter's `READY=1` (or until it fails / the 5 s
no-first-frame fallback / `TimeoutStartSec=15s`), so the wrapped program starts only after
the greeter is up. The `;` means the program starts in **every** case — the wrapper can
never trap you without a desktop.

**2. Add the black background** inside the existing `layout {` block (line 77), so niri's
own background matches the greeter's first frame and there is no green flash
(`docs/ARCHITECTURE.md` 3b):

```kdl
layout {
    background-color "#000000"
    gaps 10
    /* … existing keys unchanged … */
}
```

**3. Validate, stage, apply.** niri only reads its config at startup, so restart niri (log
out and back in) after the rebuild:

```
cd ~/superNiri
niri validate --config home/assets/niri-config.kdl   # needs a sibling noctalia.kdl — see home/niri.nix
git add home/assets/niri-config.kdl
sudo nixos-rebuild test --flake ~/superNiri#nixos
# then restart niri (log out / back in) to load the new config.kdl
```

If ordering is still wrong after the rebuild, the Home Manager activation did not re-run;
force it with `sudo systemctl restart home-manager-superkat01.service` (or reboot). Paste
back the four wrapper lines and:

```
journalctl --user -b -o short-monotonic -u qgreet -u niri | grep -E 'Started|READY|spawn'
```

**Why four concurrent `systemctl --user start` calls are safe** (verified against the live
user manager with transient units, the same technique as `tests/m7-launch.sh`): systemd
coalesces them into **one** start job, so all four return together at `READY=1` (measured
3.2 s) and the greeter's `ExecStart` runs once; niri's own `WantedBy` pull joins the same
job. When the greeter fails open (exits 0 before READY: no video dir, no layer-shell), all
four calls return promptly with a non-zero status (no hang), and the `; exec` wrapper ran
its program in all four cases. So the desktop always comes up.

**Undo.** Edit the source back (`git checkout -- home/assets/niri-config.kdl`) and rebuild,
or `sudo nixos-rebuild switch --rollback` / reboot into the previous generation. You cannot
hand-edit `~/.config/niri/config.kdl`: it is a store symlink.

### Step 3 — full tty1 autologin boot

Only now turn autologin **on** (Step 0 already installed the module with it off). Edit
`modules/qgreet.nix`: drop `autologin.enable = false;` and name the user:

```nix
# /home/superkat01/superNiri/modules/qgreet.nix
services.qgreet = {
  enable = true;
  autologin.user = "superkat01";     # autologin.enable defaults to true
  settings = { videoDirectory = "~/qSets/qGreet"; volume = 20; };
};
```

This step must survive a reboot, so use `switch`/`boot` (not `test`):

```
cd ~/superNiri
git add modules/qgreet.nix
sudo nixos-rebuild switch --flake ~/superNiri#nixos    # or `boot` to defer to next boot
```

**Lanzaboote / Secure Boot.** `switch` and `boot` write and **re-sign** a new boot entry
(your flake loads `lanzaboote.nixosModules.lanzaboote`), so your Secure Boot signing must
work as usual. `nixos-rebuild test` (Steps 0–2) does **not** touch the boot loader, so
nothing is re-signed until this step. To undo: pick the previous generation in the boot
menu, or `sudo nixos-rebuild switch --rollback`.

Then reboot. Paste back:

```
journalctl -b -o short-monotonic | grep -E 'niri.service|qgreet.service|reached target graphical'
```

Ordering check: `niri.service` starts, then `qgreet.service` (first frame), then Noctalia —
in that order by the monotonic timestamps. **No green (`#003300`) flash** before the greeter;
the first greeter frame is black. Then do the resident-memory and crash-recovery checks:

```
# after unlocking:
pgrep -a qgreet || echo "no greeter resident"
systemctl --user is-active qgreet                 # expect: inactive
# crash recovery (the greeter must come back):
systemctl --user restart qgreet
pkill -SEGV -f qgreet-render                      # expect the greeter to reappear
# three fast crashes must land on the desktop (fail open), not loop:
for i in 1 2 3; do pkill -SEGV -f qgreet-render; sleep 0.3; done
```

Also confirm the volume path on this boot: with `"volume": 20` and `"audio": true`, the
first frame of audio plays at `Volume: 0.20` (see M6 §4 for the exact sink/stream commands).

### Step 4 — confirm the late-output boot race is gone

At the previous boot niri had no output for ~8 s (niri at t=23.9 s, first `wl_output` at
t=32.1 s), the renderer created its EGL display before that (settling on llvmpipe), and a
pane hot-plugged when the output finally arrived was drawn before its initial configure,
which the compositor answered with a `zwlr_layer_surface_v1` protocol error the renderer then
spun on (35 588 `Protocol error` lines; the unit showed a `1.1 G` peak and `~100 %` CPU).
All three are fixed and the fix is proven in the rig (`just late-output-check`,
`just failure-matrix`); this step confirms it on a real boot. After the reboot from Step 3:

```
journalctl --user -b -u qgreet -o short-monotonic | grep -E \
  'EGL created after the compositor had an output|OpenGL context|advertises no outputs|Protocol error|no first frame|READY' 
```

Expect, in time order:

- `advertises no outputs yet; waiting for one` (the renderer is idle while niri brings up the
  panel), and **no** EGL/OpenGL line before the first output;
- then `EGL created after the compositor had an output outputs=N renderer=Mesa Intel(R) ...`
  (the GPU, not `llvmpipe`), i.e. the EGL line's timestamp is **after** the output appears;
- **no** `Protocol error` lines at all;
- the unit reaches `READY=1` at the first frame (a `Started qgreet.service` / `READY=1` line
  near the first-frame log), not the old 5 s fallback.

Then the cost of the whole boot (systemd's own accounting; `Consumed` is printed to the
unit's journal when it stops, i.e. at unlock):

```
systemctl --user show qgreet -p MemoryPeak -p MemoryCurrent -p CPUUsageNSec -p MainPID
journalctl --user -b -u qgreet -o short-monotonic | grep -E 'Consumed .* CPU'
```

Record the `MemoryPeak` (bytes) and the `Consumed` line. On the fixed path the pre-output
window costs ~0 CPU and a flat ~60 MB, and once the output exists the GPU is used, so the
peak should be a few hundred MB at most (the dev rig measures ~225 MB with 1080p video on the
Intel GPU) — not the previous ~1.1 G. Paste both lines back.

### Step 4b — the late output must not silence the video

Deferring mpv until an output exists (Step 4) meant the supervisor's `config` and its
`audio { enabled: true }` gate — sent at t≈24 s, right after `volume verified by read-back` —
arrived **before** mpv existed (t≈32 s) and were silently dropped. mpv was then born on
`ao=null`, so the video played with **no sound** even though the volume was still applied at
unlock. `State` now retains and re-applies both; the fix is proven in the rig
(`just late-audio-check`). Confirm on the same cold boot as Step 4: **listen to the greeter**
(the audio must be audible and ramp in over ~400 ms), then paste:

```
journalctl --user -b -u qgreet -o short-monotonic | grep -Ei 'audio|ao='
```

Expect, in time order: `audio enabled after volume read-back` (supervisor), then, after the
output appears, `EGL created after the compositor had an output` / `mpv slot ready`, then
`audio gate applied (400 ms ramp) enabled=true` **once**, and per-slot
`slot audio state ... current_ao=pipewire audio_device=... aid=1 mute=false volume=<n>` lines
from the first play on. A `current_ao=null` on the first play, or a gate count of 0, is the
dropped-audio-message failure.

### What replaces a NixOS VM test

A headless NixOS test VM cannot run this boot: niri needs a DRM device and the test VM has
none (the same reason the M0 layer-shell rig uses nested niri rather than headless weston),
so `niri.service` never comes up and the test would hang until `wait_for_unit` timed out.
The substitute evidence is `checks.module` (module evaluation + `systemd-analyze verify` on
the generated unit), `tests/m7-launch.sh` (`just launch-check`), which drives the real
systemd user manager with transient units and proves the blocking-start/READY contract, the
fail-open restart policy and the `Requisite` behaviour, and `tests/autologin-loop.sh`
(`just autologin-check`), which renders the real `/etc/profile` and proves the tty1 hook
execs `niri-session -l` exactly once across niri-session's login-shell re-exec. The full
boot remains this `[U]` step.


## Pending [U] at the M7 checkpoint

Everything the agent cannot run on the dev box, cross-referenced to its section above. Work
top to bottom; each section has the exact copy-pasteable commands.

- [ ] M7 §Step 0 **Install the module without changing boot** — add the `qgreet` input +
      `modules/qgreet.nix`, `git add`, `nix flake lock --update-input qgreet`,
      `nixos-rebuild test`, `systemctl --user daemon-reload`, then `systemctl --user cat
      qgreet.service` prints the unit (the prerequisite for Steps 1–2, tty1 autologin off).
- [ ] M7 §Step 1 **Manual start in your niri session** — start returns at the first frame,
      swipe and Enter both unlock, `Requisite` fails cleanly without niri, nothing resident
      after unlock.
- [ ] M7 §Step 2 **All four startup wrappers + black background** — edit
      `home/assets/niri-config.kdl` (store-managed by Home Manager), wrap `noctalia`,
      `stretchly`, `awww-daemon`, `qlexd`, add `background-color "#000000"`; niri starts the
      greeter first (no green/wallpaper flash); paste the four lines and the ordering journal.
- [ ] M7 §Step 3 **Full tty1 autologin boot** — greeter first, black first frame, unlock
      exits 0 with no restart, crash recovery, three fast crashes land on the desktop, volume
      20 % at the first audio frame.
- [ ] M7 §Step 4 **Late-output boot race gone** — `journalctl --user -b -u qgreet -o
      short-monotonic` shows `EGL created after the compositor had an output` (GPU, not
      llvmpipe) after the output appears, no `Protocol error`, `READY=1` at the first frame;
      paste `systemctl --user show qgreet -p MemoryPeak -p CPUUsageNSec` and the `Consumed`
      journal line.
- [ ] M7 §Step 4b **Late output keeps the audio gate open** — on the same cold boot, listen
      for the greeter's audio and paste `journalctl --user -b -u qgreet -o short-monotonic |
      grep -Ei 'audio|ao='`: expect `audio gate applied (400 ms ramp) enabled=true` **once**
      after the output appears and `slot audio state ... current_ao=pipewire` from the first
      play (a `null` AO or gate count 0 is the silent-video bug).

- [ ] M6 §1 **Hardware startup trace** — three runs, each reporting `first_frame_ms`
      (target <= 150) and `first_video_ms` (target <= 300) with the shared `t_ms` of every
      stage, the per-stage `t_ms` chain, the clean first frame, and `slot 1 ready` after
      `first live video presented`.
- [ ] M6 §2 **Startup text-upload hitch** — `card text prewarmed (off-thread)` after the first
      live frame, no render-thread text raster.
- [ ] M6 §3 **Heavy-clip startup window** — paste the `== C` block (renderer-owed <= two source
      intervals).
- [ ] M6 §4 **Real audio at volume 20 on every play** — set `playback: 3` (four plays), listen
      to **every** play for ~60 s, then paste `wpctl get-volume @DEFAULT_AUDIO_SINK@` (expect
      `Volume: 0.20`) **and** the `pw-dump` `Stream/Output/Audio` line taken during two
      different plays (expect a `running app=mpv` node on each; the two slots alternate).
- [ ] M6 §5 **Zero resident memory after unlock** — `pgrep -a qgreet` and
      `pgrep -a qgreet-render` print nothing after an unlock.
- [ ] M6 §6 **Section 7 targets on the real login** — paste the `scripts/perf.sh --attach 60`
      summary and record it in `docs/PERF.md`.
- [ ] Per-stage GPU §1 **Zero-copy interop** — no `Failed to create texture`, real `hwdec`.
- [ ] Per-stage GPU §2 **UI off vs UI on** — the card does not change the video's look.
- [ ] Per-stage GPU §3 **Sharpness/smoothness next to plain `mpv`**.
- [ ] Per-stage GPU §4 **Real output scale** — scale 1.0 mid-run on the real panel, plus an
      external monitor if attached.
- [ ] Playback quality §2 **Real-GPU sharpness and pacing**; §3 **60 s clip, three repeats**.
- [ ] Video latency §2 **Hardware startup frame**, §3 **Seamless switch**, §4 **Poster default**,
      §5 **Seamless repeat** (the seam the owner watches).
- [ ] Video title §2 **Owner look at the real panel**; M5 §1 **Look** (the "smooth and elegant"
      gate), §2 **Motion**, §3 **Real output size**.
- [ ] Opaque window §2 **`dev-overlay` smoke**, §3 **`dev-real` look**.
- [ ] UI pass **Clock updates and video dip**; **1.25 sharpness**.
- [ ] M4 §1 **Hardware decode active**, §2 **first frame after `Play`**, §3 **steady-state CPU**,
      §4 **zero-copy**; **real audio output**.
- [ ] **VAAPI driver discovery** (tick once the owner rebuilds).
- [ ] **Real-session overlay smoke test** (owner only).
