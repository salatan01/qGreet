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