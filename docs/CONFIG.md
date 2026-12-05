# qGreet configuration

Format: JSON, camelCase keys, compatible in spirit with qLock's (`videoDirectory`, `mode`,
`volume`, `playback`) so one future settings daemon can edit both the same way.

## Location and layering (later wins)

1. `/etc/qgreet/config.json` (optional system defaults, written by the NixOS module)
2. `~/.config/qgreet/config.json` (the user's file; the source of truth) **[owner]**
3. `$QGREET_CONFIG` (development / tests)

Keys are merged per key, not per file. `~` and `$HOME` expand in paths. Unknown keys are
ignored with one debug-level note (this includes qLock's `repeat`, which is intentionally
not supported). Wrong-typed or out-of-range values fall back to the key's default with one
warning. A file that is not valid JSON is ignored as a whole and the last good config
stays in effect. Nothing in the config can make qgreetd exit or crash.

## Hot reload

The supervisor watches the config directory (inotify, 300 ms debounce). All keys are hot:

| Change | Effect |
|---|---|
| `videoDirectory`, `recursive` | rescan, fresh bag, **immediate** switch (new `play`, crossfading), also when `playback` is 0 |
| `mode`, `fixedFile`, `playback` | applies from the next pick (switching to `fixed` plays immediately) |
| `volume`, `unmuteOnStart` | volume is re-applied immediately |
| UI keys (`userName`, `timeFormat`, `dateFormat`, `blur`, `showTitle`, `unlockThreshold`, `monitors`, `hwdec`...) | pushed to the renderer; `hwdec` applies to the next video |
| `theme` | reserved, ignored in v0.3 |

## Keys

| Key | Type | Default | Meaning |
|---|---|---|---|
| `videoDirectory` | string or string[] | `"~/qSets/qGreet"` | one or more source folders **[owner: "specify some sources"]** |
| `recursive` | bool | `false` | descend into subfolders |
| `mode` | `"random"` \| `"sequential"` \| `"fixed"` | `"random"` | random = shuffle bag, never repeats before all played **[owner]** |
| `fixedFile` | string or null | `null` | used when `mode` is `fixed`; relative paths resolve inside the first source |
| `playback` | int >= 0 | `1` | times each video plays in a row before advancing; `0` = loop forever **[owner]** |
| `volume` | int 0-100 or null | `null` | system volume set at launch; `null` = never touch the volume or the mute state (audio is then simply enabled) **[call: default null so a default install cannot surprise anyone; the NixOS example sets 20]** |
| `unmuteOnStart` | bool | `true` | unmute the sink when `volume` is applied |
| `audio` | bool | `true` | `false` = mpv uses the null audio output |
| `hwdec` | string | `"auto-safe"` | mpv hwdec value (`auto-safe`, `vaapi`, `no`, ...) |
| `dipMs` | int 0-2000 | `350` | entrance dip and title fade; a later video change crossfades over 200 ms instead |
| `monitors` | `"all"` \| `"primary"` \| string[] | `"all"` | which outputs get a window; names as reported by the compositor; `"primary"` = the first advertised output; a name list that matches no output shows every output (fail open) |
| `userName` | string or null | `null` | shown name; `null` = login name (`$USER`, then passwd entry) |
| `timeFormat` | string | `"%H:%M"` | chrono/strftime format |
| `dateFormat` | string | `"%A, %-d %B"` | chrono/strftime format |
| `poster` | bool | `false` | instant-start poster (docs/ARCHITECTURE.md 5b); off because the renderer now primes the video |
| `posterCacheMb` | int 8-1024 | `64` | size cap of the poster cache |
| `blur` | bool | `true` | frosted-glass blur; `false` = tinted translucent card only (low-end GPUs) |
| `showTitle` | bool | `true` | draw the cleaned video filename in the bottom-left corner; `false` = video and card only |
| `unlockThreshold` | float 0.05-0.8 | `0.2` | drag distance, as a fraction of screen height, that unlocks |
| `maxLifetimeSec` | int >= 0 | `0` | `0` = never; otherwise unlock automatically after this long |
| `logLevel` | `"error"`..`"trace"` | `"info"` | `RUST_LOG` overrides |
| `theme` | string or null | `null` | reserved for the future settings daemon; ignored |

Not configurable on purpose: hiding the cursor (always hidden), unlock keys
(Enter, KP_Enter, Space, Up), fail-open policy.

`showTitle` uses the video's basename without its last extension, `_` as a space, and
collapses whitespace. Hidden files and names that reduce to nothing show no title. Long
titles are cut at 40 % of the output width with a single `…` at a UTF-8 cluster boundary.

## Example (user file)

```json
{
  "videoDirectory": ["~/qSets/qGreet", "/mnt/media/loops"],
  "mode": "random",
  "playback": 2,
  "volume": 20
}
```

## Environment variables

| Variable | Used by | Meaning |
|---|---|---|
| `QGREET_CONFIG` | qgreetd | extra top-layer config file |
| `QGREET_RENDER` | qgreetd | path to `qgreet-render` (set by the Nix wrapper; default: next to the supervisor binary, then `$PATH`) |
| `QGREET_DRY_VOLUME` | qgreetd | `1` = log the volume action, do not run `wpctl` |
| `QGREET_WPCTL` | core | path to `wpctl` (tests use a fake) |
| `QGREET_WINDOWED` | both | `1` = normal window instead of layer-shell (same as `--windowed`) |
| `QGREET_FRAME_STATS` | renderer | `1` = log one `frame stats` line per second (pacing evidence); inherited from `qgreetd`, so `QGREET_FRAME_STATS=1 just dev` works |
| `QGREET_FAULT` | renderer | fault injection, only with `--features fault-injection` |
| `RUST_LOG` | both | log filter |
| `XDG_STATE_HOME` | core | history location |

## Files written

`$XDG_STATE_HOME/qgreet/history.json` (default `~/.local/state/qgreet/`) and the poster cache
`$XDG_CACHE_HOME/qgreet/posters/` (default `~/.cache/qgreet/posters/`), see 5b in the architecture:
`{"version":1,"sourceKey":"<hash of sources>","played":["/abs/path", ...],"last":"/abs/path","pending":"/abs/path"}`
(`pending` = the pre-picked first video of the next boot, optional).
Written atomically. qgreet never writes to the config.

Extra environment variable: `XDG_CACHE_HOME` (core) = poster cache location.
