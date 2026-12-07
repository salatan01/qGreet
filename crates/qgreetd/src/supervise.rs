//! Process supervision: spawn/restart the renderer, watchdog it, react to its
//! events and fail open on every exit path.

use crate::cli::Args;
use crate::engine::Engine;
use crate::ipc::{Ipc, IpcError};
use crate::{logging, notify};
use qgreet_core::config::{self, Env as ConfigEnv};
use qgreet_core::history;
use qgreet_core::media;
use qgreet_core::paths::Env as PathsEnv;
use qgreet_core::poster_cache;
use qgreet_core::volume::{self, VolumeOpts};
use qgreet_core::watcher::ConfigWatcher;
use qgreet_proto::{PROTOCOL_VERSION, RendererMsg, SupervisorMsg, exit as exit_code};
use rustix::process::{Pid, Signal, kill_process_group};
use rustix::time::{ClockId, clock_gettime};
use std::collections::VecDeque;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);
const READY_FALLBACK: Duration = Duration::from_secs(5);
/// While the renderer reports no outputs (the compositor has not brought a
/// monitor up yet, so the greeter genuinely has nothing to draw on), do not
/// release `READY=1` after 5 s: the wrapper would start the desktop behind a
/// greeter that is still waiting. Wait up to this bounded cap, then fail open.
/// `QGREET_READY_NO_OUTPUTS_SEC` overrides it (tests).
const READY_FALLBACK_NO_OUTPUTS: Duration = Duration::from_secs(25);
const CRASH_WINDOW: Duration = Duration::from_secs(60);

/// Bounded wait before `READY=1` when `hello` reported no outputs.
fn ready_no_outputs_fallback() -> Duration {
    std::env::var("QGREET_READY_NO_OUTPUTS_SEC")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map_or(READY_FALLBACK_NO_OUTPUTS, Duration::from_secs)
}

fn monotonic_now_ns() -> u128 {
    let now = clock_gettime(ClockId::Monotonic);
    (now.tv_sec.max(0) as u128)
        .saturating_mul(1_000_000_000)
        .saturating_add((now.tv_nsec as i64).max(0) as u128)
}

fn elapsed_ms_from(origin_ns: u128) -> u128 {
    monotonic_now_ns().saturating_sub(origin_ns) / 1_000_000
}
const CRASH_LIMIT: usize = 3;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
const BACKOFF: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    Unlocked,
    Sigterm,
    MaxLifetime,
    CrashLoop,
    NoRetry,
    RendererClean,
    Once,
    ProtocolMismatch,
    Fatal,
}

#[derive(Debug)]
struct ScanResult {
    generation: u64,
    entries: Vec<media::Entry>,
    source_changed: bool,
}

pub fn run(args: Args) -> i32 {
    let start_mono_ns = monotonic_now_ns();
    let started = Instant::now();
    let mut cfg_env = ConfigEnv::from_process();
    if let Some(path) = &args.config {
        cfg_env.config_override = Some(path.clone());
    }
    let (cfg, source) = config::load(&cfg_env);
    logging::init(&cfg.log_level);
    tracing::info!(
        start_mono_ns,
        elapsed_ms = elapsed_ms_from(start_mono_ns),
        "qgreetd monotonic startup origin"
    );
    tracing::info!(
        config = %source,
        version = env!("CARGO_PKG_VERSION"),
        "qgreetd starting"
    );

    let paths_env = PathsEnv::from_process();
    let history = match history::load(&paths_env.history_path()) {
        Ok(history) => history,
        Err(error) => {
            tracing::warn!(%error, "history unavailable; starting fresh");
            history::History::default()
        }
    };
    let engine = Engine::new(cfg, cfg_env, paths_env, history);
    let mut supervisor = Supervisor::new(args, engine, started, start_mono_ns);
    supervisor.event_loop()
}

struct Supervisor {
    args: Args,
    start: Instant,
    start_mono_ns: u128,
    engine: Engine,
    renderer: PathBuf,
    ipc: Option<Ipc>,
    child: Option<Child>,
    pgid: Option<Pid>,
    hello_seen: bool,
    last_heartbeat: Instant,
    hello_deadline: Option<Instant>,
    child_spawned_at: Option<Instant>,
    ipc_closed_at: Option<Instant>,
    ready_sent: bool,
    /// The renderer's `hello` reported no outputs: the compositor has none yet.
    no_outputs_reported: bool,
    /// Bounded wait before `READY=1` while no outputs were reported.
    ready_no_outputs: Duration,
    failures: VecDeque<Instant>,
    failure_recorded: bool,
    restart_at: Option<Instant>,
    scan_generation: u64,
    scan_tx: Sender<ScanResult>,
    scan_rx: Receiver<ScanResult>,
    volume_generation: u64,
    volume_tx: Sender<(u64, Result<(), volume::VolumeError>)>,
    volume_rx: Receiver<(u64, Result<(), volume::VolumeError>)>,
    volume_warned: bool,
    config_tx: Sender<()>,
    config_rx: Receiver<()>,
    sigterm: Arc<AtomicBool>,
    sigint: Arc<AtomicBool>,
    exit_reason: Option<ExitReason>,
}

impl Supervisor {
    fn new(args: Args, engine: Engine, start: Instant, start_mono_ns: u128) -> Self {
        let (scan_tx, scan_rx) = mpsc::channel();
        let (volume_tx, volume_rx) = mpsc::channel();
        let (config_tx, config_rx) = mpsc::channel();
        let sigterm = Arc::new(AtomicBool::new(false));
        let sigint = Arc::new(AtomicBool::new(false));
        for (signal, flag) in [
            (signal_hook::consts::SIGTERM, Arc::clone(&sigterm)),
            (signal_hook::consts::SIGINT, Arc::clone(&sigint)),
        ] {
            if let Err(error) = signal_hook::flag::register(signal, flag) {
                tracing::warn!(%error, signal, "could not register signal handler");
            }
        }
        let renderer = renderer_path(&args);
        Self {
            args,
            start,
            start_mono_ns,
            engine,
            renderer,
            ipc: None,
            child: None,
            pgid: None,
            hello_seen: false,
            last_heartbeat: start,
            hello_deadline: None,
            child_spawned_at: None,
            ipc_closed_at: None,
            ready_sent: false,
            no_outputs_reported: false,
            ready_no_outputs: ready_no_outputs_fallback(),
            failures: VecDeque::new(),
            failure_recorded: false,
            restart_at: None,
            scan_generation: 0,
            scan_tx,
            scan_rx,
            volume_generation: 0,
            volume_tx,
            volume_rx,
            volume_warned: false,
            config_tx,
            config_rx,
            sigterm,
            sigint,
            exit_reason: None,
        }
    }

    fn event_loop(&mut self) -> i32 {
        self.spawn_renderer();
        self.request_scan(false);
        self.start_volume();
        self.start_config_watcher();

        loop {
            self.poll_ipc();
            self.poll_child();
            self.poll_scan();
            self.poll_volume();
            self.poll_config();
            self.poll_ipc_closed();
            self.check_timers();

            if self.sigterm.load(Ordering::Relaxed) || self.sigint.load(Ordering::Relaxed) {
                self.exit_reason.get_or_insert(ExitReason::Sigterm);
            }
            if let Some(reason) = self.exit_reason {
                return self.shutdown(reason);
            }

            self.drain_outbox();
            self.wait_for_io();
        }
    }

    fn spawn_renderer(&mut self) {
        if self.child.is_some() {
            return;
        }
        let ipc = match Ipc::pair() {
            Ok(ipc) => ipc,
            Err(error) => {
                tracing::error!(%error, "could not create the IPC socketpair");
                self.fail_open_or_restart("ipc");
                return;
            }
        };
        let child_fd = ipc.child_fd_number();
        let mut command = Command::new(&self.renderer);
        command.arg("--ipc-fd").arg(child_fd.to_string());
        if self.args.windowed || std::env::var("QGREET_WINDOWED").as_deref() == Ok("1") {
            command.arg("--windowed");
        }
        if let Some(cache) = self.engine.cache_dir() {
            command.arg("--cache-dir").arg(cache);
        }
        if let Some(poster) = self.engine.poster_for_spawn() {
            command.arg("--poster").arg(poster);
        }
        if let Some(video) = self.engine.first_video_for_spawn() {
            command.arg("--first-video").arg(video);
            command
                .arg("--loops")
                .arg(self.engine.cfg.playback.to_string());
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .process_group(0);
        command.env("QGREET_START_MONO_NS", self.start_mono_ns.to_string());

        match command.spawn() {
            Ok(child) => {
                let pid = child.id();
                let elapsed_ms = elapsed_ms_from(self.start_mono_ns);
                tracing::info!(
                    pid,
                    renderer = %self.renderer.display(),
                    elapsed_ms,
                    "renderer spawned"
                );
                self.pgid = Pid::from_raw(pid as i32);
                self.child = Some(child);
                if let Some(pgid) = self.pgid {
                    // The child end must not stay open in the supervisor, or EOF
                    // never arrives when the renderer exits.
                    let mut ipc = ipc;
                    ipc.close_child_end();
                    self.ipc = Some(ipc);
                    tracing::debug!(pgid = pgid.as_raw_nonzero().get(), "renderer process group");
                } else {
                    let mut ipc = ipc;
                    ipc.close_child_end();
                    self.ipc = Some(ipc);
                }
                self.hello_seen = false;
                self.hello_deadline = Some(Instant::now() + HELLO_TIMEOUT);
                self.child_spawned_at = Some(Instant::now());
                self.last_heartbeat = Instant::now();
                self.ipc_closed_at = None;
                self.failure_recorded = false;
                self.engine.on_renderer_spawned();
                self.engine.audio_sent = false;
                self.engine.queue_config();
            }
            Err(error) => {
                tracing::error!(%error, renderer = %self.renderer.display(), "could not spawn the renderer");
                self.fail_open_or_restart("spawn");
            }
        }
    }

    fn fail_open_or_restart(&mut self, why: &str) {
        if self.record_failure(why) {
            self.exit_reason = Some(ExitReason::CrashLoop);
        } else {
            let backoff = self.backoff();
            self.restart_at = Some(Instant::now() + backoff);
            tracing::info!(?backoff, "renderer will be restarted");
        }
    }

    fn backoff(&self) -> Duration {
        let index = self.failures.len().saturating_sub(1).min(BACKOFF.len() - 1);
        BACKOFF
            .get(index)
            .copied()
            .unwrap_or(Duration::from_millis(200))
    }

    fn record_failure(&mut self, why: &str) -> bool {
        let now = Instant::now();
        self.failures.push_back(now);
        while self
            .failures
            .front()
            .is_some_and(|at| now.duration_since(*at) > CRASH_WINDOW)
        {
            self.failures.pop_front();
        }
        tracing::warn!(
            why,
            failures = self.failures.len(),
            "renderer failure counted"
        );
        if self.failures.len() >= CRASH_LIMIT {
            tracing::error!(
                failures = self.failures.len(),
                "renderer failed three times within 60 s; failing open"
            );
            notify::status("qgreet: renderer failed repeatedly; letting the desktop start");
            true
        } else {
            false
        }
    }

    fn poll_ipc(&mut self) {
        let mut messages = Vec::new();
        if let Some(ipc) = self.ipc.as_mut() {
            match ipc.read_messages() {
                Ok(received) => messages = received,
                Err(error) => {
                    tracing::warn!(%error, "IPC read failed; treating it as a crash");
                    self.ipc_closed_at.get_or_insert_with(Instant::now);
                }
            }
            if ipc.is_closed() {
                self.ipc_closed_at.get_or_insert_with(Instant::now);
            }
        }
        for message in messages {
            self.handle_message(message);
        }
    }

    fn handle_message(&mut self, message: RendererMsg) {
        match message {
            RendererMsg::Hello {
                protocol,
                pid,
                outputs,
            } => {
                if self.hello_seen {
                    tracing::debug!(pid, "ignoring duplicate hello");
                    return;
                }
                if protocol != PROTOCOL_VERSION {
                    tracing::error!(
                        protocol,
                        expected = PROTOCOL_VERSION,
                        "renderer protocol mismatch; failing open"
                    );
                    self.exit_reason = Some(ExitReason::ProtocolMismatch);
                    return;
                }
                tracing::info!(
                    pid,
                    outputs = ?outputs,
                    elapsed_ms = elapsed_ms_from(self.start_mono_ns),
                    "renderer hello"
                );
                self.hello_seen = true;
                self.hello_deadline = None;
                self.last_heartbeat = Instant::now();
                self.no_outputs_reported = outputs.is_empty();
                if self.no_outputs_reported {
                    tracing::warn!(
                        cap_s = self.ready_no_outputs.as_secs(),
                        "renderer reports no outputs yet; holding READY=1 until a frame or the cap"
                    );
                }
                self.engine.on_hello();
                self.maybe_enable_audio();
            }
            RendererMsg::Heartbeat => {
                self.last_heartbeat = Instant::now();
            }
            RendererMsg::FirstFrame => {
                tracing::info!(
                    elapsed_ms = elapsed_ms_from(self.start_mono_ns),
                    "first frame presented"
                );
                if !self.ready_sent {
                    self.ready_sent = true;
                    notify::ready();
                    tracing::info!(
                        elapsed_ms = elapsed_ms_from(self.start_mono_ns),
                        "READY sent"
                    );
                }
            }
            RendererMsg::Started { serial } => {
                tracing::debug!(serial, "video started");
            }
            RendererMsg::Ended { serial } => {
                if self.args.once {
                    tracing::info!(serial, "--once: video ended; exiting");
                    self.exit_reason = Some(ExitReason::Once);
                } else {
                    self.engine.on_ended(serial);
                }
            }
            RendererMsg::Failed { serial, reason } => {
                tracing::warn!(serial, reason, "renderer reported a failed video");
                self.engine.on_failed(serial);
                if self.engine.rescan_requested {
                    self.engine.rescan_requested = false;
                    self.request_scan(false);
                }
            }
            RendererMsg::Unlocked => {
                tracing::info!("renderer reported unlock");
                self.exit_reason = Some(ExitReason::Unlocked);
            }
            RendererMsg::Log { level, msg } => {
                tracing::info!(level, message = msg, "renderer log");
            }
        }
    }

    fn poll_child(&mut self) {
        let status = match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => return,
        };
        match status {
            Ok(Some(status)) => self.on_child_exit(status),
            Ok(None) => {}
            Err(error) => {
                tracing::error!(%error, "could not reap the renderer");
                self.exit_reason.get_or_insert(ExitReason::Fatal);
            }
        }
    }

    fn on_child_exit(&mut self, status: ExitStatus) {
        self.child = None;
        self.ipc = None;
        self.hello_deadline = None;
        if let Some(pgid) = self.pgid.take() {
            self.kill_group(pgid, Signal::KILL);
        }
        tracing::info!(
            code = status.code(),
            success = status.success(),
            "renderer exited"
        );
        if self.exit_reason.is_some() {
            return;
        }
        match status.code() {
            Some(exit_code::CLEAN) => {
                tracing::info!("renderer exited cleanly; failing open");
                self.exit_reason = Some(ExitReason::RendererClean);
            }
            Some(exit_code::NO_RETRY) => {
                tracing::warn!("renderer says this host can never work; failing open");
                self.exit_reason = Some(ExitReason::NoRetry);
            }
            _ => {
                let was_counted = self.failure_recorded;
                self.failure_recorded = false;
                if !was_counted && self.record_failure("renderer crashed") {
                    self.exit_reason = Some(ExitReason::CrashLoop);
                    return;
                }
                let backoff = self.backoff();
                self.restart_at = Some(Instant::now() + backoff);
                tracing::info!(?backoff, "restarting the renderer");
            }
        }
    }

    fn poll_ipc_closed(&mut self) {
        let Some(closed_at) = self.ipc_closed_at else {
            return;
        };
        if self.child.is_none() {
            return;
        }
        if closed_at.elapsed() >= Duration::from_millis(500) && !self.failure_recorded {
            tracing::warn!("renderer closed the socket without unlocking; treating it as a crash");
            self.failure_recorded = true;
            if self.record_failure("socket closed") {
                self.exit_reason = Some(ExitReason::CrashLoop);
            }
            if let Some(pgid) = self.pgid {
                self.kill_group(pgid, Signal::KILL);
            }
        }
    }

    fn check_timers(&mut self) {
        let ready_fallback = if self.no_outputs_reported {
            self.ready_no_outputs
        } else {
            READY_FALLBACK
        };
        if !self.ready_sent && self.start.elapsed() >= ready_fallback {
            if self.no_outputs_reported {
                tracing::warn!(
                    cap_s = ready_fallback.as_secs(),
                    "no output after the wait; sending READY=1 anyway so the desktop can start"
                );
            } else {
                tracing::warn!("no first frame after 5 s; sending READY=1 anyway");
            }
            self.ready_sent = true;
            notify::ready();
        }
        if self.engine.cfg.max_lifetime_sec > 0
            && self.start.elapsed()
                >= Duration::from_secs(u64::from(self.engine.cfg.max_lifetime_sec))
        {
            tracing::info!(
                seconds = self.engine.cfg.max_lifetime_sec,
                "maxLifetimeSec elapsed; quitting"
            );
            self.exit_reason.get_or_insert(ExitReason::MaxLifetime);
            return;
        }

        if self.child.is_none() {
            if let Some(restart_at) = self.restart_at
                && Instant::now() >= restart_at
            {
                self.restart_at = None;
                self.spawn_renderer();
            }
            return;
        }

        if !self.hello_seen {
            if let Some(deadline) = self.hello_deadline
                && Instant::now() >= deadline
            {
                let elapsed_ms = self
                    .child_spawned_at
                    .map(|at| at.elapsed().as_millis())
                    .unwrap_or(0);
                tracing::warn!(elapsed_ms, "renderer did not send hello within 5 s");
                self.failure_recorded = true;
                if self.record_failure("no hello") {
                    self.exit_reason = Some(ExitReason::CrashLoop);
                }
                if let Some(pgid) = self.pgid {
                    self.kill_group(pgid, Signal::KILL);
                }
            }
            return;
        }

        if self.last_heartbeat.elapsed() >= HEARTBEAT_TIMEOUT {
            let missed_ms = self.last_heartbeat.elapsed().as_millis();
            tracing::warn!(
                missed_ms,
                "no heartbeat for 5 s; killing the renderer group"
            );
            self.failure_recorded = true;
            if self.record_failure("no heartbeat") {
                self.exit_reason = Some(ExitReason::CrashLoop);
            }
            if let Some(pgid) = self.pgid {
                self.kill_group(pgid, Signal::KILL);
            }
        }
    }

    fn request_scan(&mut self, source_changed: bool) {
        self.scan_generation = self.scan_generation.saturating_add(1);
        let generation = self.scan_generation;
        let cfg = self.engine.cfg.clone();
        let paths_env = self.engine.paths.clone();
        let sender = self.scan_tx.clone();
        thread::spawn(move || {
            let entries = media::scan(&cfg.video_directories, cfg.recursive);
            if cfg.poster {
                let videos: Vec<PathBuf> = entries.iter().map(|entry| entry.path.clone()).collect();
                let cache = paths_env.poster_cache_dir();
                match poster_cache::cleanup(&cache, u64::from(cfg.poster_cache_mb), &videos) {
                    Ok(report) => tracing::debug!(
                        cache = %cache.display(),
                        removed_missing = report.removed_missing_video,
                        removed_for_cap = report.removed_for_cap,
                        bytes_after = report.bytes_after,
                        "poster cache cleaned"
                    ),
                    Err(error) => {
                        tracing::warn!(cache = %cache.display(), %error, "poster cache cleanup failed")
                    }
                }
            }
            tracing::info!(files = entries.len(), source_changed, "media scan finished");
            let _sent = sender.send(ScanResult {
                generation,
                entries,
                source_changed,
            });
        });
    }

    fn poll_scan(&mut self) {
        while let Ok(result) = self.scan_rx.try_recv() {
            if result.generation != self.scan_generation {
                tracing::debug!(
                    generation = result.generation,
                    "ignoring a stale media scan"
                );
                continue;
            }
            self.engine
                .accept_scan(result.entries, result.source_changed);
            self.maybe_enable_audio();
        }
    }

    fn start_volume(&mut self) {
        let Some(percent) = self.engine.cfg.volume else {
            return;
        };
        if self.engine.dry_run {
            tracing::info!(percent, "dry-run: not invoking wpctl; audio stays muted");
            return;
        }
        self.volume_generation = self.volume_generation.saturating_add(1);
        let generation = self.volume_generation;
        let unmute = self.engine.cfg.unmute_on_start;
        let sender = self.volume_tx.clone();
        thread::spawn(move || {
            let options = VolumeOpts::from_process(percent, unmute);
            let result = volume::apply(&options);
            let _sent = sender.send((generation, result));
        });
    }

    fn poll_volume(&mut self) {
        while let Ok((generation, result)) = self.volume_rx.try_recv() {
            if generation != self.volume_generation {
                continue;
            }
            match result {
                Ok(()) => {
                    if self.engine.dry_run {
                        tracing::info!("dry-run volume reported success; audio stays muted");
                        continue;
                    }
                    tracing::info!("volume verified by read-back");
                    self.engine.volume_verified = true;
                    self.maybe_enable_audio();
                }
                Err(error) => {
                    self.engine.volume_verified = false;
                    if !self.volume_warned {
                        self.volume_warned = true;
                        tracing::warn!(%error, "volume could not be verified; audio stays muted");
                    }
                }
            }
        }
    }

    fn maybe_enable_audio(&mut self) {
        if !self.engine.hello || self.engine.audio_sent {
            return;
        }
        if !self.engine.cfg.audio {
            self.engine
                .outbox
                .push_back(SupervisorMsg::Audio { enabled: false });
            self.engine.audio_sent = true;
            return;
        }
        match self.engine.cfg.volume {
            None => {
                self.engine
                    .outbox
                    .push_back(SupervisorMsg::Audio { enabled: true });
                self.engine.audio_sent = true;
                tracing::info!("audio enabled (volume is not managed)");
            }
            Some(percent) if self.engine.dry_run => {
                tracing::info!(percent, "dry-run: audio stays muted");
            }
            Some(_) if self.engine.volume_verified => {
                self.engine
                    .outbox
                    .push_back(SupervisorMsg::Audio { enabled: true });
                self.engine.audio_sent = true;
                tracing::info!("audio enabled after volume read-back");
            }
            Some(_) => {}
        }
    }

    fn start_config_watcher(&mut self) {
        let path = self
            .engine
            .cfg_env
            .config_override
            .clone()
            .or_else(|| self.engine.cfg_env.user_config.clone());
        let Some(path) = path else {
            return;
        };
        let sender = self.config_tx.clone();
        thread::spawn(move || {
            let mut watcher = match ConfigWatcher::new(&path) {
                Ok(watcher) => watcher,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "config hot reload is unavailable");
                    return;
                }
            };
            loop {
                match watcher.wait_for_change(Duration::from_millis(200)) {
                    Ok(true) => {
                        if sender.send(()).is_err() {
                            return;
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, "config watcher stopped");
                        return;
                    }
                }
            }
        });
    }

    fn poll_config(&mut self) {
        while self.config_rx.try_recv().is_ok() {
            let (cfg, source) = config::load_with_last_good(&self.engine.cfg_env, &self.engine.cfg);
            if cfg == self.engine.cfg {
                continue;
            }
            tracing::info!(config = %source, "configuration reloaded");
            let delta = self.engine.apply_config(cfg);
            if delta.source_changed {
                tracing::info!("video sources changed; rescanning and switching immediately");
                self.request_scan(true);
            }
            if delta.volume_changed {
                self.apply_volume_change();
            }
            self.maybe_enable_audio();
        }
    }

    fn apply_volume_change(&mut self) {
        self.engine.audio_sent = false;
        self.engine.volume_verified = false;
        if self.engine.cfg.volume.is_none() {
            self.engine.volume_verified = true;
        } else {
            self.engine
                .outbox
                .push_back(SupervisorMsg::Audio { enabled: false });
            self.start_volume();
        }
        self.maybe_enable_audio();
    }

    fn drain_outbox(&mut self) {
        let Some(ipc) = self.ipc.as_mut() else {
            return;
        };
        while let Some(message) = self.engine.outbox.pop_front() {
            ipc.queue(message);
        }
        match ipc.flush() {
            Ok(()) => {}
            Err(IpcError::PeerClosed) => {
                self.ipc_closed_at.get_or_insert_with(Instant::now);
            }
            Err(error) => tracing::debug!(%error, "IPC write failed"),
        }
    }

    fn wait_for_io(&self) {
        let Some(ipc) = &self.ipc else {
            thread::sleep(POLL_INTERVAL);
            return;
        };
        let mut descriptors = [rustix::event::PollFd::new(
            ipc.fd(),
            rustix::event::PollFlags::IN,
        )];
        let timeout = rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: POLL_INTERVAL.as_nanos() as i64,
        };
        if let Err(error) = rustix::event::poll(&mut descriptors, Some(&timeout)) {
            tracing::debug!(%error, "poll failed");
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn kill_group(&self, pgid: Pid, signal: Signal) {
        if let Err(error) = kill_process_group(pgid, signal)
            && error != rustix::io::Errno::SRCH
        {
            tracing::debug!(%error, "could not signal the renderer process group");
        }
    }

    fn shutdown(&mut self, reason: ExitReason) -> i32 {
        tracing::info!(?reason, "shutting down; writing pending history");
        self.engine.prepare_exit();

        if let Some(ipc) = self.ipc.as_mut() {
            ipc.queue(SupervisorMsg::Quit);
            let _flushed = ipc.flush();
        }

        if let Some(child) = self.child.as_mut() {
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_status)) => break,
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        }

        if let Some(pgid) = self.pgid {
            self.kill_group(pgid, Signal::TERM);
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            while Instant::now() < deadline {
                if let Some(child) = self.child.as_mut()
                    && child.try_wait().ok().flatten().is_some()
                {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            self.kill_group(pgid, Signal::KILL);
        }

        if let Some(child) = self.child.as_mut() {
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }

        notify::stopping();
        tracing::info!(?reason, "qgreetd exiting");
        0
    }
}

fn renderer_path(args: &Args) -> PathBuf {
    if let Some(path) = &args.render {
        return path.clone();
    }
    if let Some(path) = std::env::var_os("QGREET_RENDER").filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    if let Ok(current) = std::env::current_exe() {
        let sibling = current.with_file_name("qgreet-render");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("qgreet-render")
}

#[cfg(test)]
mod tests {
    use super::*;
    use qgreet_core::config::Config;

    #[test]
    fn backoff_grows_and_is_capped() {
        let mut supervisor = Supervisor::new(
            Args::default(),
            Engine::new(
                Config::defaults(&ConfigEnv::new("/tmp/qgreet-test")),
                ConfigEnv::new("/tmp/qgreet-test"),
                PathsEnv::new("/tmp/qgreet-test"),
                history::History::default(),
            ),
            Instant::now(),
            monotonic_now_ns(),
        );
        assert_eq!(supervisor.backoff(), Duration::from_millis(200));
        supervisor.failures.push_back(Instant::now());
        assert_eq!(supervisor.backoff(), Duration::from_millis(200));
        supervisor.failures.push_back(Instant::now());
        assert_eq!(supervisor.backoff(), Duration::from_millis(500));
        supervisor.failures.push_back(Instant::now());
        assert_eq!(supervisor.backoff(), Duration::from_secs(1));
        supervisor.failures.push_back(Instant::now());
        assert_eq!(supervisor.backoff(), Duration::from_secs(1));
    }
}
