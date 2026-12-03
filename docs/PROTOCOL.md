# Supervisor <-> renderer protocol (version 1)

Transport: a Unix `socketpair(AF_UNIX, SOCK_STREAM)`. The supervisor creates it and passes
the child's end as an inherited file descriptor; the renderer gets `--ipc-fd N`. No path,
no discovery, no way for another process to connect. Framing: one JSON object per line
(`\n`), UTF-8, max 64 KiB per line (longer = protocol error). Both sides ignore unknown
fields and reject unknown `type` values with a logged warning, not a crash.

Every message has `"type"`. Field names are camelCase. The Rust types live in `qgreet-proto`
(`serde` with `#[serde(tag = "type", rename_all = "camelCase")]`).

## Renderer -> supervisor

| type | fields | when |
|---|---|---|
| `hello` | `protocol: u32`, `pid: u32`, `outputs: [String]` | right after the first Wayland roundtrip; supervisor replies with `config` |
| `heartbeat` | - | every 1 s from the main loop (a stuck loop stops sending it) |
| `firstFrame` | - | the first presented frame (gradient + card); triggers `READY=1` |
| `started` | `serial: u64` | mpv decoded the first frame of the video `serial` |
| `ended` | `serial: u64` | the video finished all of its `loops` |
| `failed` | `serial: u64`, `reason: String` | open/decode error or stall; `serial` 0 = mpv init failed (not tied to a video) |
| `unlocked` | - | user swiped/pressed; the renderer is about to exit 0 |
| `log` | `level`, `msg` | optional; normally the renderer logs to stderr itself |

## Supervisor -> renderer

| type | fields | effect |
|---|---|---|
| `config` | `ui: { userName, timeFormat, dateFormat, blur, showTitle, unlockThreshold, monitors, hwdec, dipMs, audio }` | apply/replace UI settings (idempotent) |
| `play` | `serial: u64`, `path: String`, `loops: u32` (0 = forever), `next: Option<String>` | start this video (replace current); `next` is preloaded for gapless play |
| `audio` | `enabled: bool` | gate: unmute with a 400 ms ramp / mute |
| `quit` | - | exit 0 now (supervisor is shutting down) |

## Renderer command line

`qgreet-render [--ipc-fd N] [--windowed] [--poster PATH] [--cache-dir DIR] [--first-video PATH] [--video PATH]... [--loops N] [--alpha-check]`.
`--poster` and `--cache-dir` are set by the supervisor (architecture 5b); `--first-video`
is the validated `pending` video the renderer starts before the supervisor's first `play`
(architecture 5c); `--video`/`--loops`
are for standalone mode only. `--no-ui`, `--no-blur` and `--no-title` are dev/evidence flags,
standalone only: they draw the video with no card (a no-UI baseline for pixel tests), force
`blur:false`, and hide the video title; with `--ipc-fd` they are logged and ignored, because
the supervisor's `config` owns the real values. `--alpha-check` (or the inherited
`QGREET_ALPHA_CHECK=1`) is a dev/evidence readback of the default framebuffer alpha after
every frame and works in both modes; `QGREET_ALPHA_EGL8=1` forces the alpha-8 EGL fallback so
the colour-mask path can be tested on drivers that offer an opaque config.

## Rules

- `serial` increases by one on every `play`. The renderer echoes it in `started`, `ended`
  and `failed`. The supervisor ignores events whose serial is not the current one (stale).
- The renderer never decides what to play next. It plays what it is told and reports.
- If the socket closes, the renderer exits 0 (the supervisor is gone; fail open).
- If the renderer closes the socket without `unlocked`, the supervisor treats it as a crash.
- Protocol mismatch (`hello.protocol != PROTOCOL_VERSION`): supervisor sends `quit`; the
  renderer exits with `EXIT_NO_RETRY` (10).
- The supervisor never blocks on a write: sockets are non-blocking, with a bounded outbound
  queue (drop-oldest for `config`, never drop `play`/`quit`).

## Exit codes (`qgreet-proto::exit`)

| code | meaning | supervisor action |
|---|---|---|
| 0 | unlocked / clean quit / compositor gone | exit 0 |
| 10 | `EXIT_NO_RETRY`: cannot ever work here (no layer-shell, no EGL, protocol mismatch) | exit 0, fail open |
| other, or killed by signal | crash | restart per policy |

## Example session

```
R: {"type":"hello","protocol":1,"pid":4242,"outputs":["DP-1","HDMI-A-1"]}
S: {"type":"config","ui":{"userName":"nightkat","timeFormat":"%H:%M","dateFormat":"%A, %-d %B","blur":true,"showTitle":true,"unlockThreshold":0.2,"monitors":"all","hwdec":"auto-safe","dipMs":350,"audio":true}}
R: {"type":"firstFrame"}
S: {"type":"play","serial":1,"path":"/home/u/qSets/qGreet/a.mp4","loops":2,"next":"/home/u/qSets/qGreet/c.mp4"}
R: {"type":"started","serial":1}
S: {"type":"audio","enabled":true}
R: {"type":"ended","serial":1}
S: {"type":"play","serial":2,"path":"/home/u/qSets/qGreet/c.mp4","loops":2,"next":null}
R: {"type":"unlocked"}
```
