//! Scripted stand-in for qgreet-render, used by qgreetd's integration tests (M2).
//!
//! Behaviour is selected with `QGREET_FAKE_MODES` (semicolon-separated, one entry
//! per supervisor restart) or `QGREET_FAKE_MODE`. Every lifecycle event is appended
//! to `QGREET_FAKE_LOG` as one JSON object per line so tests can assert on it.
//!
//! `qgreetd` hands the child end of a socketpair over as an inherited descriptor.
//! Because this process cannot own it safely without `FromRawFd`, the single
//! conversion below is the only `unsafe` block; it is test-only code, recorded in
//! `docs/DECISIONS.md`.
#![deny(unsafe_op_in_unsafe_fn)]

use qgreet_proto::{RendererMsg, SupervisorMsg, decode_line, encode_line};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Run index (0-based, one per supervisor restart), stamped on every log line.
static RUN: AtomicU32 = AtomicU32::new(0);

fn main() {
    // Descendant for the process-group test: `spawn_child` re-execs this same
    // binary in this mode, so no `sleep` (or any other host binary) is needed.
    // It must do nothing else and never touch the inherited IPC descriptor.
    if std::env::var("QGREET_FAKE_CHILD_SLEEP").as_deref() == Ok("1") {
        sleep_forever();
    }
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let options = Options::parse(&args);
    let run = next_run();
    RUN.store(run, Ordering::Relaxed);
    log(&json!({
        "event": "spawn",
        "run": run,
        "pid": std::process::id(),
        "args": args,
    }));

    let mode = Mode::for_run(run);

    if let Some(code) = mode.exit_code {
        std::process::exit(code);
    }

    let Some(fd) = options.ipc_fd else {
        // Standalone mode: nothing to talk to. Stay alive like a real renderer.
        log(&json!({"event": "standalone"}));
        std::thread::sleep(Duration::from_secs(30));
        return;
    };

    // SAFETY: qgreetd passes a live, connected AF_UNIX socket in `--ipc-fd`.
    // The fake renderer owns it for the rest of the process and never duplicates it.
    let mut stream = unsafe { UnixStream::from_raw_fd(fd) };
    if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(50))) {
        log(&json!({"event": "setup-error", "error": error.to_string()}));
        std::process::exit(1);
    }
    let mut writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(error) => {
            log(&json!({"event": "setup-error", "error": error.to_string()}));
            std::process::exit(1);
        }
    };

    if std::env::var("QGREET_FAKE_CHILD").as_deref() == Ok("1") {
        spawn_child();
    }

    if mode.never_hello {
        log(&json!({"event": "never-hello"}));
        sleep_forever();
    }

    send(
        &mut writer,
        &RendererMsg::Hello {
            protocol: qgreet_proto::PROTOCOL_VERSION,
            pid: std::process::id(),
            outputs: if mode.no_outputs {
                Vec::new()
            } else {
                vec!["FAKE-1".into()]
            },
        },
    );
    log(&json!({"event": "hello", "noOutputs": mode.no_outputs}));

    if mode.abort {
        // Failure matrix: the renderer segfaults/aborts. SIGABRT is the exact
        // signal a real segfault becomes under a panic=abort build.
        log(&json!({"event": "abort"}));
        std::process::abort();
    }

    if mode.hang {
        log(&json!({"event": "hang"}));
        sleep_forever();
    }

    if mode.close_socket {
        log(&json!({"event": "close-socket"}));
        drop(writer);
        drop(stream);
        sleep_forever();
    }

    let started = Instant::now();
    let mut last_heartbeat = started;
    let mut first_frame = false;
    let mut pending_ended: Option<(Instant, u64)> = None;
    let mut buffer = Vec::new();
    let mut read_buffer = [0u8; 4096];

    loop {
        if let Some(limit) = mode.crash_after
            && started.elapsed() >= limit
        {
            log(&json!({"event": "crash", "afterMs": started.elapsed().as_millis()}));
            std::process::exit(1);
        }

        if !mode.hang && last_heartbeat.elapsed() >= Duration::from_millis(200) {
            send(&mut writer, &RendererMsg::Heartbeat);
            last_heartbeat = Instant::now();
        }

        if let Some((deadline, serial)) = pending_ended
            && Instant::now() >= deadline
        {
            send(&mut writer, &RendererMsg::Ended { serial });
            log(&json!({"event": "ended", "serial": serial}));
            pending_ended = None;
        }

        match stream.read(&mut read_buffer) {
            Ok(0) => {
                log(&json!({"event": "socket-closed"}));
                return;
            }
            Ok(size) => {
                if let Some(chunk) = read_buffer.get(..size) {
                    buffer.extend_from_slice(chunk);
                }
                while let Some(index) = buffer.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = buffer.drain(..=index).collect();
                    match decode_line::<SupervisorMsg>(&line) {
                        Ok(message) => handle(
                            &mut writer,
                            &mut first_frame,
                            &mut pending_ended,
                            &mode,
                            message,
                        ),
                        Err(error) => log(&json!({
                            "event": "bad-message",
                            "error": error.to_string(),
                        })),
                    }
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => {
                log(&json!({"event": "read-error", "error": error.to_string()}));
                return;
            }
        }
    }
}

#[derive(Debug, Default)]
struct Options {
    ipc_fd: Option<RawFd>,
    windowed: bool,
    poster: Option<String>,
    cache_dir: Option<String>,
}

impl Options {
    fn parse(args: &[String]) -> Self {
        let mut options = Self::default();
        let mut index = 0;
        while let Some(argument) = args.get(index) {
            match argument.as_str() {
                "--ipc-fd" => {
                    if let Some(value) = args.get(index + 1).and_then(|v| v.parse().ok()) {
                        options.ipc_fd = Some(value);
                    }
                    index += 2;
                }
                "--windowed" => {
                    options.windowed = true;
                    index += 1;
                }
                "--poster" => {
                    options.poster = args.get(index + 1).cloned();
                    index += 2;
                }
                "--cache-dir" => {
                    options.cache_dir = args.get(index + 1).cloned();
                    index += 2;
                }
                _ => index += 1,
            }
        }
        options
    }
}

#[derive(Debug, Default)]
struct Mode {
    crash_after: Option<Duration>,
    hang: bool,
    never_hello: bool,
    exit_code: Option<i32>,
    ignore_quit: bool,
    stale_serial: bool,
    failed_video: bool,
    unlock: bool,
    no_first_frame: bool,
    close_socket: bool,
    init_failed: bool,
    abort: bool,
    /// `hello` reports no outputs (the compositor has none yet): exercises the
    /// supervisor's extended READY wait.
    no_outputs: bool,
}

impl Mode {
    fn for_run(run: u32) -> Self {
        let list = std::env::var("QGREET_FAKE_MODES")
            .or_else(|_| std::env::var("QGREET_FAKE_MODE"))
            .unwrap_or_else(|_| "normal".into());
        let entries: Vec<&str> = list.split(';').filter(|entry| !entry.is_empty()).collect();
        let entry = entries
            .get(run as usize)
            .copied()
            .or_else(|| entries.last().copied())
            .unwrap_or("normal");
        Self::parse(entry)
    }

    fn parse(entry: &str) -> Self {
        let mut mode = Self::default();
        for token in entry.split(',').map(str::trim) {
            match token {
                "" | "normal" => {}
                "hang" => mode.hang = true,
                "never-hello" => mode.never_hello = true,
                "ignore-quit" => mode.ignore_quit = true,
                "stale-serial" => mode.stale_serial = true,
                "failed-video" => mode.failed_video = true,
                "unlock" => mode.unlock = true,
                "no-first-frame" => mode.no_first_frame = true,
                "close-socket" => mode.close_socket = true,
                "init-failed" => mode.init_failed = true,
                "abort" => mode.abort = true,
                "no-outputs" => mode.no_outputs = true,
                other => {
                    if let Some(value) = other.strip_prefix("crash-after=") {
                        mode.crash_after = value
                            .parse::<f64>()
                            .ok()
                            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                            .map(Duration::from_secs_f64);
                    } else if let Some(value) = other.strip_prefix("exit=") {
                        mode.exit_code = value.parse().ok();
                    }
                }
            }
        }
        mode
    }
}

fn handle(
    writer: &mut UnixStream,
    first_frame: &mut bool,
    pending_ended: &mut Option<(Instant, u64)>,
    mode: &Mode,
    message: SupervisorMsg,
) {
    match message {
        SupervisorMsg::Config { ui } => {
            log(&json!({"event": "config", "ui": ui}));
            // Failure matrix: mpv fails to init. The real renderer reports it as
            // `Failed { serial: 0 }` and keeps the gradient + card on screen.
            if mode.init_failed && !*first_frame {
                send(
                    writer,
                    &RendererMsg::Failed {
                        serial: 0,
                        reason: "fake mpv init failure".into(),
                    },
                );
                log(&json!({"event": "init-failed"}));
            }
            if !mode.no_first_frame && !*first_frame {
                *first_frame = true;
                send(writer, &RendererMsg::FirstFrame);
                log(&json!({"event": "first-frame"}));
            }
        }
        SupervisorMsg::Play {
            serial,
            path,
            loops,
            next,
        } => {
            log(&json!({
                "event": "play",
                "serial": serial,
                "path": path,
                "loops": loops,
                "next": next,
                "history_ok": history_contains(&path),
            }));
            if mode.failed_video {
                send(writer, &RendererMsg::Started { serial });
                log(&json!({"event": "started", "serial": serial}));
                send(
                    writer,
                    &RendererMsg::Failed {
                        serial,
                        reason: "fake decode failure".into(),
                    },
                );
                log(&json!({"event": "failed", "serial": serial}));
            } else if mode.stale_serial {
                let stale = serial.saturating_add(100);
                send(writer, &RendererMsg::Started { serial: stale });
                log(&json!({"event": "started", "serial": stale}));
                send(writer, &RendererMsg::Ended { serial: stale });
                log(&json!({"event": "ended", "serial": stale}));
            } else if mode.unlock {
                send(writer, &RendererMsg::Started { serial });
                log(&json!({"event": "started", "serial": serial}));
                std::thread::sleep(Duration::from_millis(80));
                send(writer, &RendererMsg::Unlocked);
                log(&json!({"event": "unlocked"}));
                let _flushed = writer.flush();
                std::process::exit(0);
            } else {
                send(writer, &RendererMsg::Started { serial });
                log(&json!({"event": "started", "serial": serial}));
                if loops > 0 {
                    *pending_ended = Some((Instant::now() + Duration::from_millis(80), serial));
                }
            }
        }
        SupervisorMsg::Audio { enabled } => {
            log(&json!({"event": "audio", "enabled": enabled}));
        }
        SupervisorMsg::Quit => {
            log(&json!({"event": "quit"}));
            if !mode.ignore_quit {
                std::process::exit(0);
            }
        }
    }
}

fn history_contains(path: &str) -> bool {
    let Ok(history) = std::env::var("QGREET_FAKE_HISTORY") else {
        return true;
    };
    let Ok(text) = std::fs::read_to_string(history) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    value.get("last").and_then(Value::as_str) == Some(path)
        || value
            .get("played")
            .and_then(Value::as_array)
            .is_some_and(|played| played.iter().any(|entry| entry.as_str() == Some(path)))
}

fn send(writer: &mut UnixStream, message: &RendererMsg) {
    match encode_line(message) {
        Ok(bytes) => {
            if let Err(error) = writer.write_all(&bytes) {
                log(&json!({"event": "write-error", "error": error.to_string()}));
            }
        }
        Err(error) => log(&json!({"event": "encode-error", "error": error.to_string()})),
    }
}

fn spawn_child() {
    // Re-exec this same binary in sleep mode rather than spawning `sleep`: the
    // integration tests run the child under a pinned PATH, and the Nix build
    // sandbox has no `sleep`, so a host tool would make the test non-hermetic.
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            log(&json!({"event": "child-error", "error": error.to_string()}));
            return;
        }
    };
    match std::process::Command::new(exe)
        .env("QGREET_FAKE_CHILD_SLEEP", "1")
        .spawn()
    {
        Ok(child) => {
            let child: Child = child;
            log(&json!({"event": "child", "pid": child.id()}));
            std::mem::forget(child);
        }
        Err(error) => log(&json!({"event": "child-error", "error": error.to_string()})),
    }
}

fn sleep_forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn next_run() -> u32 {
    let Ok(path) = std::env::var("QGREET_FAKE_COUNTER") else {
        return 0;
    };
    let current = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let _written = std::fs::write(&path, (current + 1).to_string());
    current
}

fn log(value: &Value) {
    let Some(path) = std::env::var_os("QGREET_FAKE_LOG") else {
        return;
    };
    let path = PathBuf::from(path);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let mut object = value.clone();
    if let Some(map) = object.as_object_mut() {
        map.insert("t".into(), json!(timestamp));
        map.insert("run".into(), json!(RUN.load(Ordering::Relaxed)));
    }
    let line = serde_json::to_string(&object).unwrap_or_else(|_| "{}".into());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _written = writeln!(file, "{line}");
    }
}
