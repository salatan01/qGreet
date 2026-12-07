//! The dedicated mpv worker: every mpv and video-GL call happens here, never
//! on the UI thread (`docs/ARCHITECTURE.md` section 5).
//!
//! Two slots, each with its own mpv handle, render context and double-buffered
//! FBO pair. The worker renders into the back buffer, inserts a fence and only
//! publishes the texture after the fence signals, so the UI never samples a
//! frame that is still being written. The active slot is what the UI draws; the
//! other slot preloads the next video paused. On a video change both published
//! textures are exposed for a short crossfade.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glow::HasContext;
use libmpv2::events::{Event as MpvEvent, PropertyData};
use libmpv2::render::{
    OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType, mpv_render_update,
};
use libmpv2::{EndFileReason, Format, Mpv, mpv_end_file_reason};

use super::{STALL, VideoError, Wakeup, mpv_log_is_debug, progress};
use crate::audio::Audio;
use crate::gl::{self, GlError, TextureRef, VideoFbo};
use crate::startup;

/// Crossfade between two videos (`docs/ARCHITECTURE.md` 5c).
pub(super) const CROSSFADE: Duration = Duration::from_millis(200);
/// The hwdec the worker starts with, before the supervisor's `Ui` arrives.
pub(super) const DEFAULT_HWDEC: &str = "auto-safe";
/// Start the idle second player when the active clip has this much left, so its
/// handle and render context are ready before the hand-over but do not cost
/// startup time or a mid-playback stall.
pub(super) const SLOT1_PRELOAD_LEAD_MS: i64 = 2500;
/// The worker wakes at least this often: a slow mpv call only delays the next
/// video frame, never a UI present.
const IDLE_WAIT: Duration = Duration::from_millis(2);
/// Most mpv events processed per slot per worker pass. mpv can emit hundreds of
/// video-chain log events at once on a slow start; draining them all in one
/// pass stalls the picture, so the remainder is left for the next pass.
const MAX_EVENTS_PER_DRAIN: u32 = 64;
/// `observe_property` ids, so a `PropertyChange` event can be routed without
/// comparing names.
const OBS_DWIDTH: u64 = 1;
const OBS_DHEIGHT: u64 = 2;
const OBS_PTS: u64 = 3;
const OBS_DROP: u64 = 4;
const OBS_DELAYED: u64 = 5;
const OBS_MISTIMED: u64 = 6;
const OBS_VF_FPS: u64 = 7;
const OBS_DURATION: u64 = 8;
const OBS_HWDEC: u64 = 9;
const OBS_PAUSE: u64 = 10;
const OBS_VPW: u64 = 11;
const OBS_VPH: u64 = 12;
/// `reply_userdata` of the async command the worker issues, kept out of the
/// observation-id space: the paused preload's priming `seek 0.001 exact`.
const PRELOAD_SEEK_REPLY: u64 = 1002;
/// Wait between priming attempts: an async command issued while mpv is still
/// replacing the file is rejected (`Raw(-12)`), so a rejected prime is retried
/// on a later pass instead of being dropped.
const PRIME_RETRY: Duration = Duration::from_millis(250);
/// Keep an outgoing texture published this long after the crossfade ends, so a
/// frame the UI already read is never deleted underneath it.
const RETIRE_GRACE: Duration = Duration::from_millis(80);
/// The audio output driver list used when the gate opens: the empty string is
/// mpv's default priority list (pipewire -> pulse -> alsa -> ...), exactly like
/// a plain `mpv`. It must **not** be the literal `"auto"`: mpv has no driver of
/// that name, and switching the `ao` property to it fails with "audio output
/// initialization failed" (the M6 silent-audio bug).
const AUDIBLE_AO: &str = "";

#[derive(Debug)]
pub(super) enum Command {
    /// mpv's callbacks only wake the loop.
    Wake,
    /// Start before the supervisor's first `play` (`--first-video`).
    Prime {
        path: String,
        loops: u32,
    },
    /// Start (or switch to) a video now.
    Play {
        serial: u64,
        path: String,
        loops: u32,
        next: Option<String>,
    },
    /// The supervisor's `play` for the video already primed or preloaded.
    Adopt {
        serial: u64,
        loops: u32,
        next: Option<String>,
    },
    SetHwdec(String),
    AudioAllowed(bool),
    AudioEnabledAt(bool, Instant),
    DitherOff,
    /// Create and warm the idle second player. Sent by the UI once the worker
    /// reports the second player is needed and the first live frame has held for
    /// `WARM_SLOT1_FLOOR`; until then slot 1 does not exist and a preload request
    /// is queued.
    WarmSlot1,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Event {
    Started(u64),
    Ended(u64),
    Failed(u64, String),
    /// A new frame for the active slot was published.
    Frame,
    /// The worker could not initialise mpv at all.
    InitFailed(String),
}

/// The textures and metadata the UI reads. `a` is the outgoing/current frame;
/// `b` is the incoming frame during a crossfade.
#[derive(Debug, Clone, Default)]
pub(super) struct Published {
    pub a: Option<TextureRef>,
    pub b: Option<TextureRef>,
    pub crossfade: Option<Instant>,
    pub generation: u64,
    pub serial: u64,
    pub title: Option<String>,
    /// Playback positions for `a` and `b` in milliseconds (debug trace).
    pub time_ms: Option<i64>,
    pub next_time_ms: Option<i64>,
    /// Decoded duration of the active clip in milliseconds, once mpv reports it.
    pub duration_ms: Option<i64>,
    /// The active clip is close enough to its end (or has a known next file)
    /// that the idle second player is needed. The UI debounces this into one
    /// `WarmSlot1`; the worker never creates the second player for a clip that
    /// ends without another play.
    pub needs_second: bool,
    /// mpv's counters for the frame on screen (see `VideoCounters`).
    pub drop_count: i64,
    pub delayed_count: i64,
    pub mistimed_count: i64,
    pub vf_fps: f64,
    pub pts_ms: Option<i64>,
}

pub(super) struct Shared {
    pub published: Mutex<Published>,
}

impl Shared {
    pub(super) fn new() -> Self {
        Self {
            published: Mutex::new(Published::default()),
        }
    }
}

struct Fbo {
    fbo: VideoFbo,
    /// Render-complete fence; the frame is not published until it signals.
    fence: Option<glow::Fence>,
}

struct Slot {
    mpv: &'static Mpv,
    render: RenderContext<'static>,
    /// mpv's update callback fired and has not been served yet. Rendering only
    /// when this is set keeps the worker from re-rendering the same frame in a
    /// busy loop (mpv leaves the update flag set until a frame is presented).
    frame_ready: Arc<AtomicBool>,
    fbos: [Fbo; 2],
    front: usize,
    has_frame: bool,
    serial: u64,
    path: String,
    /// Total plays for this file in this serial (`0` = forever).
    loops: u32,
    /// Plays completed before the current one.
    plays_done: u32,
    /// The file the supervisor wants after this one, used when the last play
    /// of this file is about to end.
    next: Option<String>,
    /// mpv's reported duration, from the `duration` observation. Never read
    /// with `get_property`: that stalls while mpv reconfigures the video chain.
    duration: Option<f64>,
    /// When the current play started; the position is derived from this clock
    /// instead of polling mpv. The worker reads no mpv property on its loop at
    /// all: every value it needs arrives as an observation.
    started_at: Option<Instant>,
    playing: bool,
    started: bool,
    ended: bool,
    failed: bool,
    /// Loaded paused as the next video.
    preloaded: bool,
    /// Started from `--first-video`, before the supervisor's serial arrived.
    primed: bool,
    /// A `Started` event is withheld until a real serial arrives.
    awaiting_serial: bool,
    paused: bool,
    /// Earliest time the paused preload may try its priming seek again.
    next_prime_at: Instant,
    /// The preload seek has not been answered yet. It is the only async
    /// command the worker issues, so a failed reply while it is set is that
    /// command being rejected, not a playback failure.
    seek_pending: bool,
    last_progress: Instant,
    dims_dirty: bool,
    pending_publish: bool,
    /// The decoder was logged once for this play, from the observed
    /// `hwdec-current` value.
    hwdec_logged: bool,
    /// Video size from the observed `dwidth`/`dheight` properties. Reading the
    /// property directly on the render path blocked for ~200 ms while mpv's
    /// core was reconfiguring the video chain.
    video_width: u32,
    video_height: u32,
    /// The coded size from `video-params/w` and `video-params/h`. For a paused
    /// preload mpv reports these early but `dwidth`/`dheight` only once the
    /// video chain is configured, which a paused player never does on the
    /// software rasteriser. They are the fallback that lets the preload's
    /// first frame be rendered at all.
    param_width: u32,
    param_height: u32,
    /// The last `volume`/`mute` written to mpv. The audio tick runs up to 500
    /// times a second; rewriting identical values takes mpv's core lock for no
    /// reason.
    sent_volume: Option<f64>,
    sent_mute: Option<bool>,
    /// The last `ao` driver written to this slot. Per slot, not per worker: a
    /// slot created while the gate is already open (the lazily built slot 1)
    /// must be switched to the real output itself, or it plays silently.
    sent_ao: Option<&'static str>,
    /// mpv's own counters, kept up to date by property observations (never a
    /// blocking read): the frame's pts, dropped/delayed/mistimed frames and the
    /// decoded frame rate. Logged per rendered frame and per frame-stats window.
    pts_ms: Option<i64>,
    drop_count: i64,
    delayed_count: i64,
    mistimed_count: i64,
    vf_fps: f64,
}

impl Slot {
    /// Whether one more play of the current file follows this one.
    fn more_plays(&self) -> bool {
        more_plays(self.loops, self.plays_done)
    }

    /// Position of the current play in ms: mpv's own `time-pos` when it has
    /// reported one, otherwise the worker's start clock. The wall clock starts
    /// before mpv has buffered, so it lags the media by the buffering time; the
    /// boundary and the UI must follow the media, not the worker. A paused
    /// preload is held on the file's first frame; an unknown slot reports `-1`.
    fn time_pos_ms(&self, now: Instant) -> i64 {
        if let Some(pts_ms) = self.pts_ms {
            return pts_ms.max(0);
        }
        if let Some(started_at) = self.started_at {
            return now.saturating_duration_since(started_at).as_millis() as i64;
        }
        if self.has_frame && (self.paused || self.preloaded) {
            return 0;
        }
        -1
    }

    fn texture(&self) -> Option<TextureRef> {
        if !self.has_frame || self.failed {
            return None;
        }
        let fbo = &self.fbos.get(self.front)?.fbo;
        Some(TextureRef {
            texture: fbo.texture(),
            aspect: fbo.aspect(),
            width: fbo.width(),
            height: fbo.height(),
        })
    }
}

enum Action {
    Started(u64),
    Ended(usize, u64),
    Failed(usize, u64, String),
}

/// Deliberately discard a result we decided not to act on (mpv property sets
/// during teardown, wakeups after shutdown). Named so the intent is visible and
/// `clippy::let_underscore_must_use` stays quiet.
fn ignore_result<T>(result: T) {
    drop(result);
}

struct Worker {
    gl: glow::Context,
    display: &'static glutin::display::Display,
    display_ptr: usize,
    cache_dir: Option<PathBuf>,
    command_tx: Sender<Command>,
    slots: [Option<Slot>; 2],
    active: Option<usize>,
    /// The slot reserved for the next video: preloaded, or a replacement whose
    /// first frame we are waiting for.
    incoming: Option<usize>,
    /// The supervisor has adopted `incoming`; crossfade as soon as it has a
    /// fenced frame (used when a paused preload had not rendered yet).
    handover: bool,
    crossfade: Option<Instant>,
    retire_at: Option<Instant>,
    retire_slot: Option<usize>,
    queued_next: Option<String>,
    shared: Arc<Shared>,
    events: Sender<Event>,
    wakeup: Wakeup,
    audio: Audio,
    audio_allowed: bool,
    dry_volume: bool,
    hwdec: String,
    last_published: Option<Instant>,
    last_watchdog: Instant,
    last_audio_push: Instant,
    max_service_ms: f64,
    slow_services: u64,
    first_video_published: bool,
    /// The first slot's mpv handle, created on a helper thread while Wayland and
    /// EGL come up. `None` once slot 0 exists or when the prewarm thread could
    /// not start.
    prewarm: Option<MpvPrewarm>,
    /// The deferred second slot's mpv handle, being created off the worker
    /// thread. Polled once per pass so slot 0 keeps rendering.
    slot1_init: Option<MpvPrewarm>,
    /// Per-stage durations of the worker pass in flight, reset each pass. Only
    /// read when a pass is slow, so it stays allocation-free at 500 Hz.
    trace: Vec<(&'static str, f64)>,
}

fn get_proc_address(display: &&'static glutin::display::Display, name: &str) -> *mut c_void {
    gl::proc_address(display, name)
}

impl Worker {
    fn run(mut self, rx: Receiver<Command>) -> Result<(), GlError> {
        // The context is already current (it had to be before the glow
        // context was built); every mpv render and FBO/fence call below runs
        // on it.
        let prewarm = self.prewarm.take();
        let prewarmed = match prewarm {
            Some(init) => match init.take() {
                Ok(mpv) => Some(mpv),
                Err(error) => {
                    tracing::warn!(%error, "mpv prewarm failed; creating slot 0 now");
                    None
                }
            },
            None => None,
        };
        if !self.create_slot(0, prewarmed)? {
            // The UI already got `InitFailed`; there is nothing to play.
            return Ok(());
        }
        // Start the primed first video before the second (idle) player costs
        // any startup time. Slot 1 is created only on `WarmSlot1`, after the
        // first live frame has held (see `WarmSlot1`); a preload requested
        // before then is queued and drained by `warm_slot1`. Commands that
        // arrive this early are still handled in order.
        loop {
            match rx.try_recv() {
                Ok(Command::Quit) => return Ok(()),
                Ok(command) => {
                    self.handle(command);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        self.last_watchdog = Instant::now();
        loop {
            let started = Instant::now();
            self.trace.clear();
            let mut quit = false;
            match rx.recv_timeout(IDLE_WAIT) {
                Ok(Command::Wake) | Err(RecvTimeoutError::Timeout) => {}
                Ok(command) => quit = self.handle(command),
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let stage = Instant::now();
            while let Ok(command) = rx.try_recv() {
                quit |= self.handle(command);
            }
            if quit {
                break;
            }
            self.phase("commands", stage);
            let stage = Instant::now();
            self.service_slots();
            self.phase("service_slots", stage);
            self.poll_slot1();
            self.drain_queued_preload();
            let stage = Instant::now();
            self.prime_preloads(Instant::now());
            self.poll_publishes();
            self.phase("poll_publishes", stage);
            let stage = Instant::now();
            self.maybe_repeat_boundary(Instant::now());
            self.maybe_crossfade(Instant::now());
            self.maybe_retire(Instant::now());
            self.phase("handover", stage);
            let stage = Instant::now();
            self.watchdog(Instant::now());
            self.tick_audio(Instant::now());
            self.phase("audio", stage);
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            if ms > self.max_service_ms {
                self.max_service_ms = ms;
            }
            // A pass that overruns two video frame intervals has fallen behind
            // the content. The interval comes from mpv's own per-file fps
            // estimate, never a hard-coded rate; until mpv reports one there is
            // nothing to compare against, so early passes are not flagged.
            let fps = self
                .slots
                .iter()
                .flatten()
                .map(|slot| slot.vf_fps)
                .fold(0.0_f64, f64::max);
            let budget_ms = if fps > 0.0 { 2000.0 / fps } else { 0.0 };
            if budget_ms > 0.0 && ms > budget_ms {
                self.slow_services = self.slow_services.saturating_add(1);
                tracing::warn!(
                    service_ms = format_args!("{ms:.1}"),
                    budget_ms = format_args!("{budget_ms:.1}"),
                    active = ?self.active,
                    incoming = ?self.incoming,
                    phases = ?self.trace,
                    "mpv worker pass overran the frame budget (UI thread unaffected)"
                );
            }
        }
        tracing::debug!(
            max_service_ms = format_args!("{:.1}", self.max_service_ms),
            slow_services = self.slow_services,
            "mpv worker leaving"
        );
        Ok(())
    }

    /// Record the duration of one pass stage for the slow-pass warning.
    fn phase(&mut self, name: &'static str, started: Instant) {
        self.trace
            .push((name, started.elapsed().as_secs_f64() * 1000.0));
    }

    /// Ensure the idle second player exists, then drain any preload that was
    /// queued while it did not. The mpv handle is built on a helper thread so
    /// the worker keeps rendering slot 0 while it is created (an in-line
    /// `mpv_create` + option setup stalls the video for tens of ms). Idempotent.
    fn warm_slot1(&mut self) {
        if self.slots.get(1).and_then(Option::as_ref).is_none() && self.slot1_init.is_none() {
            match MpvPrewarm::start(&self.hwdec, &self.cache_dir) {
                Some(init) => {
                    startup::mark("slot 1 handle requested");
                    self.slot1_init = Some(init);
                }
                None => {
                    // The helper thread could not start; fall back to the
                    // synchronous path rather than never having a second slot.
                    if let Err(error) = self.create_slot(1, None) {
                        tracing::warn!(%error, "cannot create the deferred second mpv slot");
                    }
                }
            }
        }
        self.poll_slot1();
        self.drain_queued_preload();
    }

    /// Start the preload that was queued while both slots were busy, once a slot
    /// is free. A lazy slot 1 is created asynchronously, so the first request
    /// (`warm_slot1`) can arrive before the slot exists; without this the queue
    /// would never drain and a repeat would have no incoming slot to hand over
    /// to. `preload` re-queues when no slot is free, so this is idempotent and
    /// safe to call every pass.
    fn drain_queued_preload(&mut self) {
        if self.incoming.is_none()
            && self.free_slot().is_some()
            && let Some(next) = self.queued_next.clone()
        {
            self.queued_next = None;
            self.preload(&next);
        }
    }

    /// Install the deferred second slot once its pre-created handle arrives.
    fn poll_slot1(&mut self) {
        let Some(init) = self.slot1_init.as_mut() else {
            return;
        };
        let Some(result) = init.try_take() else {
            return;
        };
        self.slot1_init = None;
        match result {
            Ok(mpv) => {
                if let Err(error) = self.create_slot(1, Some(mpv)) {
                    tracing::warn!(%error, "cannot install the deferred second mpv slot");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot create the deferred second mpv slot");
            }
        }
    }

    /// Install slot `index`, reusing a handle from a [`MpvPrewarm`] when one
    /// finished in time. `prewarmed` is the already-resolved handle.
    fn create_slot(&mut self, index: usize, prewarmed: Option<Mpv>) -> Result<bool, GlError> {
        match self.new_slot(prewarmed) {
            Ok(slot) => {
                startup::mark(if index == 0 {
                    "slot 0 ready"
                } else {
                    "slot 1 ready"
                });
                tracing::info!(slot = index, "mpv slot ready");
                if let Some(entry) = self.slots.get_mut(index) {
                    *entry = Some(slot);
                }
                // A slot created while the gate is already open (the lazily
                // built slot 1) must open the real audio output now, before its
                // file loads: `create_mpv` starts it on `ao=null`, and the gate
                // edge that ran earlier never saw this slot.
                let ao = self.desired_ao();
                self.set_ao(ao);
                Ok(true)
            }
            Err(error) => {
                tracing::error!(slot = index, %error, "mpv slot is unavailable");
                if index == 0 {
                    ignore_result(self.events.send(Event::InitFailed(error.to_string())));
                    self.wakeup.notify();
                }
                Ok(false)
            }
        }
    }

    fn new_slot(&mut self, prewarmed: Option<Mpv>) -> Result<Slot, VideoError> {
        let wake_tx = self.command_tx.clone();
        let hwdec = self.hwdec.clone();
        let init_started = Instant::now();
        let mut mpv = match prewarmed {
            Some(mpv) => mpv,
            None => create_mpv(&hwdec, mpv_cache_dir(&self.cache_dir))?,
        };
        // Watch the video size, so the worker sizes its FBO from an event
        // instead of a `get_property` on the render path (that read blocked the
        // worker for ~200 ms while mpv reconfigured the video chain).
        if let Err(error) = mpv.observe_property("dwidth", Format::Int64, OBS_DWIDTH) {
            tracing::debug!(%error, "mpv rejected the dwidth observation");
        }
        if let Err(error) = mpv.observe_property("dheight", Format::Int64, OBS_DHEIGHT) {
            tracing::debug!(%error, "mpv rejected the dheight observation");
        }
        // Playback counters for diagnostics. Observed, not polled: the worker
        // must never take mpv's core lock on the render path.
        for (name, format, id) in [
            // mpv 0.42 has no observable `video-pts`; `time-pos` is the
            // per-frame content clock it updates for the displayed frame, so
            // that is the frame timestamp logged and checked for continuity.
            ("time-pos", Format::Double, OBS_PTS),
            ("frame-drop-count", Format::Int64, OBS_DROP),
            ("vo-delayed-frame-count", Format::Int64, OBS_DELAYED),
            ("mistimed-frame-count", Format::Int64, OBS_MISTIMED),
            ("estimated-vf-fps", Format::Double, OBS_VF_FPS),
            ("duration", Format::Double, OBS_DURATION),
            // The decoder actually in use, logged once per play. Observed so
            // the worker never takes mpv's core lock to read it.
            ("hwdec-current", Format::String, OBS_HWDEC),
            ("pause", Format::Flag, OBS_PAUSE),
            ("video-params/w", Format::Int64, OBS_VPW),
            ("video-params/h", Format::Int64, OBS_VPH),
        ] {
            if let Err(error) = mpv.observe_property(name, format, id) {
                tracing::debug!(%error, name, "mpv rejected the counter observation");
            }
        }
        let notify = wake_tx.clone();
        mpv.set_wakeup_callback(move || {
            ignore_result(notify.send(Command::Wake));
        });

        // mpv's log traffic arrives as worker events, and the worker also
        // renders on this thread: forwarding a flood of decoder debug logs
        // stalls the picture. Request only what is needed. `warn` keeps real
        // problems visible without the chatter; set `QGREET_MPV_LOG=debug`
        // (or `v`/`trace`/`info`/`status`/`error`/`no`) for a diagnostic run.
        let level: &std::ffi::CStr = match std::env::var("QGREET_MPV_LOG").as_deref() {
            Ok("v") => c"v",
            Ok("debug") => c"debug",
            Ok("trace") => c"trace",
            Ok("info") => c"info",
            Ok("status") => c"status",
            Ok("error") => c"error",
            Ok("no") => c"no",
            _ => c"warn",
        };
        // SAFETY: `mpv.ctx` is the live handle owned by `mpv` until process
        // exit, and `level` is a valid NUL-terminated string.
        let requested =
            unsafe { libmpv2_sys::mpv_request_log_messages(mpv.ctx.as_ptr(), level.as_ptr()) };
        tracing::debug!(code = requested, level = %level.to_string_lossy(), "requested mpv log messages");

        let mpv: &'static Mpv = Box::leak(Box::new(mpv));
        let display = self.display;
        let display_ptr = self.display_ptr as *mut c_void;
        let mut render = mpv.create_render_context([
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams {
                get_proc_address,
                ctx: display,
            }),
            // VAAPI/EGL zero-copy interop needs the live wl_display.
            RenderParam::WaylandDisplay(display_ptr),
        ])?;
        let notify = wake_tx;
        let frame_ready = Arc::new(AtomicBool::new(true));
        let signal = frame_ready.clone();
        render.set_update_callback(move || {
            signal.store(true, Ordering::Release);
            ignore_result(notify.send(Command::Wake));
        });

        // SAFETY: the worker context is current on this thread.
        let fbo_a = unsafe { gl::create_shared_video_fbo(&self.gl, 1280, 720) }?;
        // SAFETY: as above.
        let fbo_b = unsafe { gl::create_shared_video_fbo(&self.gl, 1280, 720) }?;
        startup::mark("mpv render context ready");
        tracing::info!(
            init_ms = init_started.elapsed().as_millis(),
            "mpv initialised"
        );
        Ok(Slot {
            mpv,
            render,
            frame_ready,
            fbos: [
                Fbo {
                    fbo: fbo_a,
                    fence: None,
                },
                Fbo {
                    fbo: fbo_b,
                    fence: None,
                },
            ],
            front: 0,
            has_frame: false,
            serial: 0,
            path: String::new(),
            loops: 1,
            plays_done: 0,
            next: None,
            duration: None,
            started_at: None,
            playing: false,
            started: false,
            ended: false,
            failed: false,
            preloaded: false,
            primed: false,
            awaiting_serial: false,
            paused: false,
            next_prime_at: Instant::now(),
            seek_pending: false,
            last_progress: Instant::now(),
            dims_dirty: true,
            pending_publish: false,
            hwdec_logged: false,
            video_width: 0,
            video_height: 0,
            param_width: 0,
            param_height: 0,
            sent_volume: None,
            sent_mute: None,
            sent_ao: None,
            pts_ms: None,
            drop_count: 0,
            delayed_count: 0,
            mistimed_count: 0,
            vf_fps: 0.0,
        })
    }

    fn handle(&mut self, command: Command) -> bool {
        match command {
            Command::Wake => false,
            Command::Prime { path, loops } => {
                self.prime(path, loops);
                false
            }
            Command::Play {
                serial,
                path,
                loops,
                next,
            } => {
                self.play(serial, path, loops, next);
                false
            }
            Command::Adopt {
                serial,
                loops,
                next,
            } => {
                self.adopt(serial, loops, next);
                false
            }
            Command::SetHwdec(hwdec) => {
                self.hwdec = hwdec;
                for slot in self.slots.iter_mut().flatten() {
                    if let Err(error) = slot.mpv.set_property("hwdec", self.hwdec.clone()) {
                        tracing::warn!(%error, hwdec = %self.hwdec, "mpv rejected hwdec");
                    }
                }
                false
            }
            Command::AudioAllowed(allowed) => {
                self.audio_allowed = allowed;
                if !allowed || self.dry_volume {
                    self.set_ao("null");
                }
                false
            }
            Command::AudioEnabledAt(enabled, now) => {
                self.set_audio_enabled(enabled, now);
                false
            }
            Command::DitherOff => {
                for slot in self.slots.iter_mut().flatten() {
                    ignore_result(slot.mpv.set_property("dither-depth", "no".to_owned()));
                    ignore_result(slot.mpv.set_property("temporal-dither", false));
                }
                false
            }
            Command::WarmSlot1 => {
                self.warm_slot1();
                false
            }
            Command::Quit => true,
        }
    }

    fn prime(&mut self, path: String, loops: u32) {
        let allowed = self.audio_allowed;
        let muted = self.audio.is_muted();
        {
            let Some(slot) = self.slots.get_mut(0).and_then(Option::as_mut) else {
                return;
            };
            tracing::info!(%path, loops, "priming the first video before the supervisor");
            slot.path = path.clone();
            slot.serial = 0;
            slot.loops = loops;
            slot.plays_done = 0;
            slot.next = None;
            slot.duration = None;
            slot.started_at = None;
            slot.playing = true;
            slot.started = false;
            slot.ended = false;
            slot.failed = false;
            slot.preloaded = false;
            slot.primed = true;
            slot.awaiting_serial = true;
            slot.seek_pending = false;
            slot.pts_ms = None;
            ignore_result(slot.mpv.set_property("pause", false));
            if let Err(error) = slot.mpv.command("loadfile", &[&path, "replace"]) {
                tracing::warn!(%error, %path, "mpv rejected the primed file");
                slot.failed = true;
            }
            log_audio_state(slot, 0, "load", allowed, muted);
        }
        // The primed slot is what the UI draws before the supervisor's `play`
        // arrives; its first frames must be published like any active video.
        self.active = Some(0);
        self.incoming = None;
        self.publish();
        self.publish_title(Some(path));
    }

    fn play(&mut self, serial: u64, path: String, loops: u32, next: Option<String>) {
        let allowed = self.audio_allowed;
        let muted = self.audio.is_muted();
        // The supervisor's first `play` for a primed or end-of-file-advanced
        // file must not restart it. A slot that already advanced has serial 0
        // until this `play` adopts it.
        if let Some(index) = self.active
            && self
                .slots
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|slot| {
                    slot.path == path && (slot.primed || slot.awaiting_serial || slot.serial == 0)
                })
        {
            self.adopt(serial, loops, next);
            return;
        }
        // A `play` for the preloaded slot is the gapless hand-over.
        if let Some(index) = self.incoming
            && self
                .slots
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|slot| slot.path == path)
        {
            self.adopt(serial, loops, next);
            return;
        }
        // Prefer a slot that is not visible: the preloaded one, otherwise any
        // free slot. Never clobber the active video when a replacement is due.
        let target = self
            .incoming
            .or_else(|| self.free_slot())
            .or(self.retire_slot)
            .unwrap_or(0);
        if self.retire_slot == Some(target) {
            // Reusing the slot that is fading out would rewrite the texture
            // the crossfade still draws. Drop the blend first; the returning
            // supervisor `play` is the newer intent.
            self.retire_slot = None;
            self.retire_at = None;
            self.crossfade = None;
            self.handover = false;
            self.publish();
        }
        if let Some(slot) = self.slots.get_mut(target).and_then(Option::as_mut) {
            if slot.playing {
                let stop_started = Instant::now();

                ignore_result(slot.mpv.command("stop", &[]));

                let stop_ms = stop_started.elapsed().as_secs_f64() * 1000.0;

                if stop_ms > 2.0 {
                    tracing::debug!(
                        slot = target,
                        stop_ms = format_args!("{stop_ms:.2}"),
                        "mpv preload stop"
                    );
                }
            }
            // Clear both fence slots: the slot may have been used before, and a
            // stale fence left on the buffer `render_frame` is about to write
            // would make it refuse that buffer for ever.
            for fbo in &mut slot.fbos {
                if let Some(fence) = fbo.fence.take() {
                    // SAFETY: worker context is current and the fence is ours.
                    unsafe { self.gl.delete_sync(fence) };
                }
            }
            slot.path = path.clone();
            slot.serial = serial;
            slot.loops = loops;
            slot.plays_done = 0;
            slot.next = next.clone();
            slot.duration = None;
            slot.started_at = None;
            slot.playing = true;
            slot.started = false;
            slot.ended = false;
            slot.failed = false;
            slot.preloaded = false;
            slot.primed = false;
            slot.awaiting_serial = false;
            slot.paused = false;
            slot.seek_pending = false;
            slot.has_frame = false;
            slot.pending_publish = false;
            slot.hwdec_logged = false;
            slot.dims_dirty = true;
            slot.last_progress = Instant::now();
            slot.pts_ms = None;
            // A new file resets mpv's volume; forget what we last sent so the
            // next audio tick writes the greeter's value again.
            slot.sent_volume = None;
            slot.sent_mute = None;
            ignore_result(slot.mpv.set_property("pause", false));
            if let Err(error) = slot.mpv.command("loadfile", &[&path, "replace"]) {
                tracing::warn!(%error, %path, "mpv rejected the file");
                slot.failed = true;
                ignore_result(self.events.send(Event::Failed(serial, error.to_string())));
                self.wakeup.notify();
            }
            log_audio_state(slot, target, "load", allowed, muted);
        }
        let old_visible = self
            .active
            .filter(|index| *index != target)
            .and_then(|index| self.slots.get(index).and_then(Option::as_ref))
            .is_some_and(|slot| slot.has_frame);
        if old_visible {
            self.incoming = Some(target);
            self.handover = true;
            self.crossfade = None;
            tracing::info!(serial, %path, "video replacement waiting for its first frame");
        } else {
            self.active = Some(target);
            self.incoming = None;
            self.crossfade = None;
            self.publish_title(Some(path));
        }
        self.preload_upcoming(target);
    }

    fn adopt(&mut self, serial: u64, loops: u32, next: Option<String>) {
        let Some(index) = self.incoming.or(self.active) else {
            return;
        };
        let allowed = self.audio_allowed;
        let muted = self.audio.is_muted();
        let was_incoming = self.incoming == Some(index);
        let mut emit_started = false;
        let mut start_now = false;
        let mut alone = false;
        let mut failed = None;
        let mut title = None;
        if let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut) {
            slot.serial = serial;
            slot.loops = loops;
            slot.next = next.clone();
            slot.primed = false;
            slot.awaiting_serial = false;
            emit_started = slot.started || slot.has_frame;
            failed = slot.failed.then(|| {
                slot.failed = false;
                "the preloaded video could not be played".to_owned()
            });
            title = Some(slot.path.clone());
            if was_incoming {
                // A preloaded player is paused; it only produces frames once
                // it runs. Keep the outgoing frame published until the
                // incoming one has a fenced frame, so a change is never empty.
                slot.paused = false;
                slot.last_progress = Instant::now();
                ignore_result(slot.mpv.set_property("pause", false));
                if slot.started_at.is_none() {
                    slot.started_at = Some(Instant::now());
                }
                if slot.has_frame {
                    start_now = true;
                } else if self.active.is_none() {
                    self.active = Some(index);
                    self.incoming = None;
                    alone = true;
                }
                if self.active.is_some() && self.active != Some(index) {
                    self.handover = true;
                }
            }
            log_audio_state(slot, index, "play", allowed, muted);
        }
        if let Some(reason) = failed {
            self.send(Event::Failed(serial, reason));
        }
        if let Some(title) = title {
            self.publish_title(Some(title));
        }
        if alone {
            // Nothing was visible before; make the adopted slot current now.
            self.publish();
        }
        if start_now {
            self.start_crossfade(index, Instant::now());
        }
        if emit_started {
            self.send(Event::Started(serial));
        }
        self.preload_upcoming(index);
    }

    fn preload(&mut self, path: &str) {
        if path.is_empty() {
            return;
        }
        let Some(index) = self.free_slot() else {
            // Both slots are busy (the outgoing slot is still fading). Keep the
            // request; `maybe_retire` preloads it as soon as a slot frees up.
            tracing::debug!(%path, "no free slot to preload into; queued");
            self.queued_next = Some(path.to_owned());
            return;
        };
        let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut) else {
            return;
        };
        if slot.playing {
            let stop_started = Instant::now();

            ignore_result(slot.mpv.command("stop", &[]));

            let stop_ms = stop_started.elapsed().as_secs_f64() * 1000.0;

            if stop_ms > 2.0 {
                tracing::debug!(
                    slot = index,
                    stop_ms = format_args!("{stop_ms:.2}"),
                    "mpv preload stop"
                );
            }
        }
        for fbo in &mut slot.fbos {
            if let Some(fence) = fbo.fence.take() {
                // SAFETY: worker context is current and the fence is ours.
                unsafe { self.gl.delete_sync(fence) };
            }
        }
        tracing::debug!(slot = index, %path, "preloading the next video");
        // Reserve the slot: the supervisor's `play` adopts it, or end-of-file
        // hands over to it. It never crossfades while the current video runs.
        self.incoming = Some(index);
        self.handover = false;
        slot.path = path.to_owned();
        slot.serial = 0;
        slot.loops = 1;
        slot.plays_done = 0;
        slot.next = None;
        slot.duration = None;
        slot.started_at = None;
        slot.playing = true;
        slot.started = false;
        slot.ended = false;
        slot.failed = false;
        slot.preloaded = true;
        slot.primed = false;
        slot.awaiting_serial = true;
        slot.paused = true;
        slot.next_prime_at = Instant::now() + PRIME_RETRY;
        slot.seek_pending = false;
        slot.has_frame = false;
        slot.pending_publish = false;
        slot.hwdec_logged = false;
        slot.dims_dirty = true;
        slot.last_progress = Instant::now();
        slot.pts_ms = None;
        // Arm the first `render.update()` for the new file. mpv's render
        // callback only fires when there is a frame; a reused slot left the
        // flag consumed, so without this the new file's first frame would not
        // be drawn.
        slot.frame_ready.store(true, Ordering::Release);
        slot.sent_volume = None;
        slot.sent_mute = None;
        ignore_result(slot.mpv.set_property("pause", true));
        // `pause=yes` is a per-file option: the file is loaded paused, so no
        // post-load `set_property("pause", true)` is needed. That setter is
        // synchronous and waits for mpv to finish the file reconfigure, which
        // blocked the worker for ~200 ms (measured) while the outgoing video
        // was playing.
        // The options argument is the fourth: `loadfile <url> <flags> <index>
        // <options>`.
        let load_started = Instant::now();
        let load_result = slot
            .mpv
            .command("loadfile", &[path, "replace", "-1", "pause=yes"]);
        let load_ms = load_started.elapsed().as_secs_f64() * 1000.0;
        if load_ms > 2.0 {
            tracing::debug!(
                slot = index,
                load_ms = format_args!("{load_ms:.2}"),
                "mpv preload loadfile"
            );
        }
        if let Err(error) = load_result {
            tracing::warn!(%error, %path, "mpv rejected the preloaded file");
            slot.failed = true;
        }
    }

    /// Prime a paused preload until it has a frame.
    ///
    /// A paused player does not reliably decode its first frame: on the
    /// software rasteriser mpv sometimes never configures the video chain for a
    /// paused file, so `dwidth` stays 0 and no frame is ever delivered (the
    /// frame is what the hand-over blends from). A `seek 0.001 exact` asks mpv
    /// to decode and deliver frame 0. It is asynchronous — the synchronous form
    /// waited for the whole chain reconfigure (~200 ms) while the outgoing
    /// video was playing — and issuing it straight from `FileLoaded` raced with
    /// mpv replacing the file (`Raw(-12)`), so it is issued here a
    /// `PRIME_RETRY` after the load settles and retried until a frame lands.
    /// The target is a hair past zero rather than zero: a seek to the position
    /// the player is already at is a silent no-op, and 1 ms is still inside
    /// frame 0 at any real rate.
    fn prime_preloads(&mut self, now: Instant) {
        for index in 0..2 {
            let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut) else {
                continue;
            };
            if !slot.preloaded || !slot.paused || slot.has_frame || slot.seek_pending {
                continue;
            }
            if now < slot.next_prime_at {
                continue;
            }
            slot.next_prime_at = now + PRIME_RETRY;
            slot.seek_pending = true;
            tracing::debug!(slot = index, "priming the paused preload");
            request_preload_rewind(slot);
        }
    }

    /// Queue the next thing this slot will need: a repeat of the same file
    /// while plays remain, otherwise the supervisor's `next` file.
    fn preload_upcoming(&mut self, index: usize) {
        let Some(slot) = self.slots.get(index).and_then(Option::as_ref) else {
            return;
        };
        let target = if slot.more_plays() {
            Some(slot.path.clone())
        } else {
            slot.next.clone()
        };
        let Some(target) = target.filter(|path| !path.is_empty()) else {
            return;
        };
        // Preload as soon as the supervisor names `next`. The first play of a
        // slot pays a one-time renderer warm-up (a VAAPI/reconfig pass of
        // ~190 ms on the reference GPU); doing it here is the earliest it can
        // happen, so the hitch lands during the entrance rather than mid-video.
        self.ensure_preload(&target);
    }

    /// Preload `path` unless the reserved slot already holds it.
    fn ensure_preload(&mut self, path: &str) {
        let already = self
            .incoming
            .and_then(|index| self.slots.get(index).and_then(Option::as_ref))
            .is_some_and(|slot| slot.path == path && (slot.preloaded || slot.has_frame));
        if already || self.queued_next.as_deref() == Some(path) {
            return;
        }
        self.preload(path);
    }

    fn free_slot(&self) -> Option<usize> {
        (0..2).find(|index| {
            Some(*index) != self.active
                && Some(*index) != self.incoming
                && Some(*index) != self.retire_slot
                && self
                    .slots
                    .get(*index)
                    .and_then(Option::as_ref)
                    .is_some_and(|s| !s.preloaded)
        })
    }

    fn publish_title(&self, title: Option<String>) {
        if let Ok(mut published) = self.shared.published.lock() {
            published.title = title;
        }
    }

    fn service_slots(&mut self) {
        let mut actions = Vec::new();
        for index in 0..2 {
            let stage = Instant::now();
            self.drain_events(index, &mut actions);
            self.phase(if index == 0 { "drain0" } else { "drain1" }, stage);
            let stage = Instant::now();
            // A slot is on screen when it is the active play or still fading
            // out; only then must its texture not be replaced under the UI.
            let visible = self.active == Some(index) || self.retire_slot == Some(index);
            let rendered = self
                .slots
                .get_mut(index)
                .map(|slot| render_frame(&self.gl, slot, index, visible));
            self.phase(if index == 0 { "render0" } else { "render1" }, stage);
            match rendered {
                Some(Ok(true)) => {
                    if let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut) {
                        slot.pending_publish = true;
                    }
                }
                Some(Ok(false)) | None => {}
                Some(Err(error)) => {
                    tracing::error!(%error, slot = index, "mpv render failed");
                    if let Some(slot) = self.slots.get(index).and_then(Option::as_ref) {
                        actions.push(Action::Failed(
                            index,
                            slot.serial,
                            format!("mpv render failed: {error}"),
                        ));
                    }
                }
            }
        }
        for action in actions {
            match action {
                Action::Started(serial) => self.send(Event::Started(serial)),
                Action::Ended(index, serial) => self.after_ended(index, serial),
                Action::Failed(index, serial, reason) => {
                    self.fail_slot(index, serial, reason);
                }
            }
        }
    }

    fn drain_events(&mut self, index: usize, actions: &mut Vec<Action>) {
        let started = Instant::now();
        let mut count = 0u32;
        loop {
            if count >= MAX_EVENTS_PER_DRAIN {
                // A burst (mpv's own video-chain logs, or a backlog of
                // per-frame `time-pos` changes) can be hundreds of events.
                // Processing them all in one pass would stall the worker (and
                // the picture) for as long as they take. Stop here *before*
                // taking the next event, so nothing is dropped; the next pass
                // drains the rest, and the frame path still runs.
                tracing::debug!(
                    slot = index,
                    events = count,
                    "mpv drain hit its per-pass cap"
                );
                return;
            }
            let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut) else {
                return;
            };
            let Some(event) = slot.mpv.wait_event(0.0) else {
                let drain_ms = started.elapsed().as_secs_f64() * 1000.0;
                if drain_ms > 2.0 {
                    tracing::debug!(
                        slot = index,
                        drain_ms = format_args!("{drain_ms:.2}"),
                        events = count,
                        "mpv drain"
                    );
                }
                return;
            };
            count = count.saturating_add(1);
            let now = Instant::now();
            match event {
                Ok(MpvEvent::StartFile) => slot.last_progress = now,
                Ok(MpvEvent::FileLoaded) | Ok(MpvEvent::VideoReconfig) => {
                    slot.dims_dirty = true;
                    slot.last_progress = now;
                }
                Ok(MpvEvent::PlaybackRestart) => {
                    slot.last_progress = now;
                    if !slot.paused && slot.started_at.is_none() {
                        // The play clock starts when mpv actually runs it.
                        slot.started_at = Some(now);
                    }
                    if slot.playing && !slot.started {
                        slot.started = true;
                        if slot.awaiting_serial {
                            tracing::debug!(slot = index, "playback restarted before its serial");
                        } else {
                            // The decoder in use is logged from the
                            // `hwdec-current` observation when it arrives; the
                            // worker never reads a property here (that read
                            // blocked the pass for ~200 ms while mpv
                            // reconfigured the chain).
                            actions.push(Action::Started(slot.serial));
                        }
                    }
                }
                Ok(MpvEvent::EndFile(reason)) => match end_file(slot, reason) {
                    Some(End::Ended(serial)) => actions.push(Action::Ended(index, serial)),
                    Some(End::Failed(serial, reason)) => {
                        actions.push(Action::Failed(index, serial, reason));
                    }
                    None => {}
                },
                Ok(MpvEvent::PropertyChange {
                    reply_userdata,
                    change,
                    ..
                }) => match (reply_userdata, change) {
                    // Sizing information arrives as an event, so the render
                    // path never blocks on `get_property`.
                    (OBS_DWIDTH, PropertyData::Int64(value)) => {
                        let value = u32::try_from(value.max(0)).unwrap_or(0);
                        if slot.video_width != value {
                            slot.video_width = value;
                            slot.dims_dirty = true;
                        }
                    }
                    (OBS_DHEIGHT, PropertyData::Int64(value)) => {
                        let value = u32::try_from(value.max(0)).unwrap_or(0);
                        if slot.video_height != value {
                            slot.video_height = value;
                            slot.dims_dirty = true;
                        }
                    }
                    (OBS_PTS, PropertyData::Double(value)) if value.is_finite() => {
                        slot.pts_ms = Some((value * 1000.0).round() as i64);
                    }
                    (OBS_DROP, PropertyData::Int64(value)) => slot.drop_count = value,
                    (OBS_DELAYED, PropertyData::Int64(value)) => slot.delayed_count = value,
                    (OBS_MISTIMED, PropertyData::Int64(value)) => slot.mistimed_count = value,
                    (OBS_VF_FPS, PropertyData::Double(value)) if value.is_finite() => {
                        slot.vf_fps = value;
                    }
                    (OBS_DURATION, PropertyData::Double(value))
                        if value.is_finite() && value > 0.0 =>
                    {
                        slot.duration = Some(value);
                    }
                    (OBS_PAUSE, PropertyData::Flag(value)) => {
                        tracing::debug!(slot = index, pause = value, "mpv pause changed");
                    }
                    (OBS_VPW, PropertyData::Int64(value)) => {
                        slot.param_width = u32::try_from(value.max(0)).unwrap_or(0);
                        slot.dims_dirty = true;
                    }
                    (OBS_VPH, PropertyData::Int64(value)) => {
                        slot.param_height = u32::try_from(value.max(0)).unwrap_or(0);
                        slot.dims_dirty = true;
                    }
                    (OBS_HWDEC, PropertyData::Str(value)) if !slot.hwdec_logged => {
                        slot.hwdec_logged = true;
                        tracing::info!(slot = index, hwdec = value, "video decoding");
                    }
                    _ => {}
                },
                Ok(MpvEvent::LogMessage {
                    prefix,
                    level,
                    text,
                    log_level,
                }) => {
                    if mpv_log_is_debug(prefix, text) {
                        tracing::debug!(slot = index, prefix, level, ?log_level, text, "mpv log");
                    } else {
                        tracing::trace!(slot = index, prefix, level, text, "mpv log");
                    }
                }
                Ok(MpvEvent::CommandReply(PRELOAD_SEEK_REPLY)) => {
                    slot.seek_pending = false;
                }
                Ok(MpvEvent::Shutdown) => tracing::debug!(slot = index, "mpv shut down"),
                Ok(other) => tracing::trace!(slot = index, event = ?other, "mpv event"),
                Err(error) => {
                    // A rejected preload seek is not a playback failure: the
                    // prime is retried on a later pass.
                    if slot.seek_pending {
                        slot.seek_pending = false;
                        tracing::debug!(slot = index, %error, "mpv rejected the preload priming seek");
                    } else {
                        tracing::warn!(slot = index, %error, "mpv event error");
                        if slot.playing {
                            actions.push(Action::Failed(
                                index,
                                slot.serial,
                                format!("mpv event error: {error}"),
                            ));
                        }
                    }
                }
            }
        }
    }

    fn after_ended(&mut self, index: usize, serial: u64) {
        // A repeat inside one serial is our own hand-over: the supervisor must
        // not hear `ended` until every play of this file is done, or it would
        // advance to the next file early.
        let repeat = self
            .slots
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(Slot::more_plays);
        if repeat {
            if self.active == Some(index) && self.crossfade.is_none() {
                let ready = self
                    .incoming
                    .and_then(|incoming| self.slots.get(incoming).and_then(Option::as_ref))
                    .is_some_and(|slot| slot.has_frame);
                if ready {
                    if let Some(incoming) = self.incoming {
                        tracing::info!("crossfading to the next play at end-of-file");
                        self.start_crossfade(incoming, Instant::now());
                    }
                } else {
                    // Duration was unknown (or the preload was late): keep the
                    // last frame only until the replay's first frame is fenced,
                    // then blend exactly like any other hand-over.
                    let path = self
                        .slots
                        .get(index)
                        .and_then(Option::as_ref)
                        .map(|slot| slot.path.clone());
                    if let Some(path) = path {
                        self.ensure_preload(&path);
                    }
                    self.handover = true;
                }
            }
            return;
        }
        self.send(Event::Ended(serial));
        // The supervisor advances on `Ended`. If the next slot already has a
        // first frame, start the crossfade immediately instead of waiting for
        // the round trip; its serial is adopted by the following `play`.
        if self.active == Some(index)
            && let Some(incoming) = self.incoming
            && self
                .slots
                .get(incoming)
                .and_then(Option::as_ref)
                .is_some_and(|slot| slot.has_frame)
            && self.crossfade.is_none()
        {
            tracing::info!("crossfading to the preloaded video at end-of-file");
            self.start_crossfade(incoming, Instant::now());
        }
    }

    fn fail_slot(&mut self, index: usize, serial: u64, reason: String) {
        tracing::warn!(slot = index, serial, %reason, "video failed");
        if let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut) {
            slot.playing = false;
            slot.started = false;
            slot.failed = true;
            ignore_result(slot.mpv.command("stop", &[]));
        }
        // A preloaded slot has no serial yet (serial 0). The UI reports the
        // failure when the supervisor's `play` adopts it, so a broken *next*
        // video never looks like a broken *current* one.
        if serial > 0 {
            self.send(Event::Failed(serial, reason));
        }
    }

    fn poll_publishes(&mut self) {
        let mut changed = false;
        let mut active_frame = false;
        for index in 0..2 {
            let mut published = false;
            if let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut)
                && slot.pending_publish
            {
                let back = 1 - slot.front;
                if let Some(fence) = slot.fbos.get(back).and_then(|fbo| fbo.fence) {
                    // SAFETY: worker context current; zero timeout never blocks.
                    let status = unsafe { self.gl.client_wait_sync(fence, 0, 0) };
                    // `ALREADY_SIGNALED` (0x911A) or `CONDITION_SATISFIED` (0x911B).
                    if status == glow::ALREADY_SIGNALED || status == glow::CONDITION_SATISFIED {
                        // SAFETY: the fence is signaled and no longer needed.
                        unsafe {
                            self.gl.delete_sync(fence);
                        }
                        if let Some(fbo) = slot.fbos.get_mut(back) {
                            fbo.fence = None;
                        }
                        slot.front = back;
                        slot.has_frame = true;
                        slot.pending_publish = false;
                        published = true;
                    } else if status != glow::TIMEOUT_EXPIRED {
                        tracing::warn!(
                            status = format_args!("{status:#x}"),
                            slot = index,
                            "video fence wait failed"
                        );
                        if let Some(fbo) = slot.fbos.get_mut(back) {
                            fbo.fence = None;
                        }
                        slot.pending_publish = false;
                    }
                }
            }
            if published {
                if self.active == Some(index) && !self.first_video_published {
                    self.first_video_published = true;
                    startup::mark("first video frame fence published");
                }
                changed = true;
                active_frame |= self.active == Some(index);
            }
        }
        if changed {
            self.publish();
        }
        if active_frame && self.crossfade.is_none() {
            self.send(Event::Frame);
        }
    }

    fn publish(&mut self) {
        let now = Instant::now();
        let active = self
            .active
            .and_then(|index| self.slots.get(index).and_then(Option::as_ref));
        // While crossfading, `a` is still the outgoing frame and `b` the
        // incoming one, matching the UI's `mix(a, b, progress)` order.
        let outgoing = self
            .retire_slot
            .and_then(|index| self.slots.get(index).and_then(Option::as_ref));
        let Ok(mut published) = self.shared.published.lock() else {
            return;
        };
        if self.crossfade.is_some() {
            published.a = outgoing
                .and_then(Slot::texture)
                .or_else(|| active.and_then(Slot::texture));
            published.b = active.and_then(Slot::texture);
            published.time_ms = outgoing.map(|slot| slot.time_pos_ms(now));
            published.next_time_ms = active.map(|slot| slot.time_pos_ms(now));
        } else {
            published.a = active.and_then(Slot::texture);
            published.b = None;
            published.time_ms = active.map(|slot| slot.time_pos_ms(now));
            published.next_time_ms = None;
        }
        published.crossfade = self.crossfade;
        published.serial = active.map_or(0, |slot| slot.serial);
        if let Some(slot) = active {
            published.title = Some(slot.path.clone());
            published.drop_count = slot.drop_count;
            published.delayed_count = slot.delayed_count;
            published.mistimed_count = slot.mistimed_count;
            published.vf_fps = slot.vf_fps;
            published.pts_ms = slot.pts_ms;
        }
        let second_exists =
            self.slots.get(1).and_then(Option::as_ref).is_some() || self.slot1_init.is_some();
        let (duration_ms, needs_second) = match active {
            Some(slot) => {
                let duration_ms = slot.duration.map(|seconds| (seconds * 1000.0) as i64);
                let wants_next = slot.more_plays() || slot.next.is_some();
                let needs_second = second_player_due(
                    duration_ms,
                    slot.time_pos_ms(now),
                    wants_next,
                    second_exists,
                );
                (duration_ms, needs_second)
            }
            None => (None, false),
        };
        published.duration_ms = duration_ms;
        published.needs_second = needs_second;
        published.generation = published.generation.saturating_add(1);
    }

    fn start_crossfade(&mut self, incoming: usize, now: Instant) {
        let Some(outgoing) = self.active else {
            self.active = Some(incoming);
            self.incoming = None;
            return;
        };
        if outgoing == incoming {
            return;
        }
        // A repeat is the same file continuing: carry the play count and the
        // supervisor's `next` into the new slot so the last play still hands
        // over to the next file and `ended` is only sent once, after all plays.
        let outgoing_state = self
            .slots
            .get(outgoing)
            .and_then(Option::as_ref)
            .map(|slot| {
                (
                    slot.path.clone(),
                    slot.more_plays(),
                    slot.loops,
                    slot.plays_done,
                    slot.serial,
                    slot.next.clone(),
                    slot.time_pos_ms(now),
                )
            });
        let repeat = outgoing_state.as_ref().is_some_and(|(path, more, ..)| {
            *more
                && self
                    .slots
                    .get(incoming)
                    .and_then(Option::as_ref)
                    .is_some_and(|slot| slot.path == *path)
        });
        if repeat
            && let Some((_, _, loops, plays_done, serial, next, _)) = outgoing_state.as_ref()
            && let Some(slot) = self.slots.get_mut(incoming).and_then(Option::as_mut)
        {
            slot.loops = *loops;
            slot.plays_done = plays_done.saturating_add(1);
            // The repeat belongs to the same supervisor serial; carrying it
            // keeps `ended` correct when the last play of that serial ends.
            slot.serial = *serial;
            slot.next = next.clone();
        }
        let incoming_ms = self
            .slots
            .get(incoming)
            .and_then(Option::as_ref)
            .map_or(-1, |slot| slot.time_pos_ms(now));
        if let Some(slot) = self.slots.get_mut(outgoing).and_then(Option::as_mut) {
            set_mute(slot, true);
        }
        if let Some(slot) = self.slots.get_mut(incoming).and_then(Option::as_mut) {
            slot.preloaded = false;
            slot.paused = false;
            slot.seek_pending = false;
            // A paused preload makes no frames; its `last_progress` is as old
            // as the load. Starting it now is not a stall, so the watchdog
            // must not count the preload wait against it.
            slot.last_progress = now;
            if slot.started_at.is_none() {
                // The replay (or hand-over) starts moving now, at its first
                // frame; its position clock runs from here.
                slot.started_at = Some(now);
            }
            ignore_result(slot.mpv.set_property("pause", false));
            set_mute(slot, false);
        }
        self.handover = false;
        self.crossfade = Some(now);
        self.retire_at = Some(now + CROSSFADE + RETIRE_GRACE);
        self.retire_slot = Some(outgoing);
        self.active = Some(incoming);
        self.incoming = None;
        self.publish();
        let outgoing_ms = outgoing_state.as_ref().map_or(-1, |(.., ms)| *ms);
        tracing::info!(
            incoming,
            outgoing,
            repeat,
            outgoing_ms,
            incoming_ms,
            "crossfade started ({} ms, equal-power audio)",
            CROSSFADE.as_millis()
        );
        self.push_audio(now);
        self.send(Event::Frame);
        // Queue the next preload now; the outgoing slot can only be reused
        // after it retires.
        self.preload_upcoming(incoming);
    }

    /// Start the next play or the next file `CROSSFADE` before the current
    /// play ends, while both videos are still moving. If the duration is
    /// unknown the end-of-file path in `after_ended` is the fallback.
    fn maybe_repeat_boundary(&mut self, now: Instant) {
        if self.crossfade.is_some() || self.handover {
            return;
        }
        let Some(active) = self.active else {
            return;
        };
        let Some(incoming) = self.incoming else {
            return;
        };
        let Some(slot) = self.slots.get(active).and_then(Option::as_ref) else {
            return;
        };
        if !slot.playing || slot.preloaded || slot.paused || slot.ended || slot.failed {
            return;
        }
        // mpv's media clock (its observed `time-pos`) is the position the
        // boundary must use; the wall clock starts before mpv has buffered and
        // would start the crossfade late. `time_pos_ms` prefers it.
        let position = match slot.time_pos_ms(now) {
            ms if ms >= 0 => Some(ms as f64 / 1000.0),
            _ => None,
        };
        // Unknown duration or start: no early boundary, the end-of-file path in
        // `after_ended` does the hand-over instead.
        let Some(remaining) = boundary_remaining(slot.duration, position) else {
            return;
        };
        if !boundary_due(remaining) {
            return;
        }
        let repeat = slot.more_plays()
            && slot.path
                == self
                    .slots
                    .get(incoming)
                    .and_then(Option::as_ref)
                    .map_or("", |incoming| incoming.path.as_str());
        let has_frame = self
            .slots
            .get(incoming)
            .and_then(Option::as_ref)
            .is_some_and(|slot| slot.has_frame);
        if !has_frame {
            // A hardware decoder does not decode a paused player on demand: a
            // seek is answered but yields no frame, so the preload can still be
            // frameless at the boundary. Unpausing is the one reliable ask; the
            // first frame follows within a frame or two and is what this
            // hand-over blends from.
            self.kick_incoming(now);
            return;
        }
        let Some(incoming_slot) = self.slots.get(incoming).and_then(Option::as_ref) else {
            return;
        };
        tracing::info!(
            active,
            incoming,
            remaining_ms = (remaining.max(0.0) * 1000.0) as i64,
            plays_done = slot.plays_done,
            loops = slot.loops,
            repeat,
            incoming_ms = incoming_slot.time_pos_ms(now),
            "video boundary: crossfade at duration - overlap"
        );
        self.start_crossfade(incoming, now);
    }

    fn maybe_crossfade(&mut self, now: Instant) {
        if self.crossfade.is_some() || !self.handover {
            return;
        }
        let Some(incoming) = self.incoming else {
            return;
        };
        if self
            .slots
            .get(incoming)
            .and_then(Option::as_ref)
            .is_some_and(|slot| slot.has_frame)
        {
            self.start_crossfade(incoming, now);
        } else {
            // The hand-over is due but the incoming has no frame yet; force the
            // decoder to produce one rather than hold the outgoing frame for
            // ever.
            self.kick_incoming(now);
        }
    }

    /// Make the incoming preload produce a frame.
    ///
    /// A hardware decoder (VAAPI) does not decode a paused libmpv player on
    /// demand: `seek` and `frame-step` are both answered without a frame
    /// arriving, so a preload can reach the hand-over frameless and hold the
    /// outgoing picture for ever. Unpausing is the one reliable ask. The player
    /// is still `preloaded`, so the audio tick keeps it muted, and the first
    /// frame lands within a frame or two, in time for the hand-over to blend.
    fn kick_incoming(&mut self, now: Instant) {
        let Some(incoming) = self.incoming else {
            return;
        };
        let Some(slot) = self.slots.get_mut(incoming).and_then(Option::as_mut) else {
            return;
        };
        if !slot.preloaded || !slot.paused || slot.has_frame {
            return;
        }
        slot.paused = false;
        slot.seek_pending = false;
        slot.last_progress = now;
        if slot.started_at.is_none() {
            slot.started_at = Some(now);
        }
        ignore_result(slot.mpv.set_property("pause", false));
        tracing::debug!(
            slot = incoming,
            "unpausing the preload to force its first frame"
        );
    }

    fn maybe_retire(&mut self, now: Instant) {
        let Some(retire_at) = self.retire_at else {
            return;
        };
        if now < retire_at {
            return;
        }
        let Some(index) = self.retire_slot.take() else {
            return;
        };
        self.retire_at = None;
        self.crossfade = None;
        self.handover = false;
        // The outgoing slot is about to be replaced. If its file reached the
        // end while this thread was busy inside a long render, mpv's `EndFile`
        // can be superseded by the replacing `loadfile` and never reach the
        // event loop. The supervisor would then never hear that this serial
        // ended and the greeter would hold the last frame for ever (observed
        // on the software rasteriser, whose frames can take ~700 ms). Report
        // the end here instead. A repeat keeps its serial (the incoming slot
        // already carries it), so only a serial that nothing continues is
        // reported, and only once.
        let active_serial = self
            .active
            .and_then(|active| self.slots.get(active))
            .and_then(Option::as_ref)
            .map(|slot| slot.serial);
        let ended_serial = self
            .slots
            .get(index)
            .and_then(Option::as_ref)
            .and_then(|slot| {
                retired_serial_to_report(slot.serial, slot.ended, slot.more_plays(), active_serial)
            });
        if let Some(serial) = ended_serial {
            if let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut) {
                slot.ended = true;
            }
            tracing::debug!(slot = index, serial, "reporting the retired play's end");
            self.send(Event::Ended(serial));
        }
        if self.active != Some(index)
            && let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut)
        {
            // No explicit `stop`: the preload below replaces the file, and an
            // async stop could land after that `loadfile` and kill the new
            // one (observed as a repeat that never produced a frame).
            slot.playing = false;
            slot.has_frame = false;
            slot.pending_publish = false;
            slot.path.clear();
        }
        self.publish();
        self.push_audio(now);
        if let Some(next) = self.queued_next.take() {
            self.preload(&next);
        }
        tracing::debug!(slot = index, "crossfade finished; slot retired");
    }

    fn watchdog(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_watchdog) < Duration::from_millis(200) {
            return;
        }
        self.last_watchdog = now;
        let mut failed = Vec::new();
        for index in 0..2 {
            let Some(slot) = self.slots.get(index).and_then(Option::as_ref) else {
                continue;
            };
            if slot.playing
                && slot.started
                && !slot.preloaded
                && !slot.paused
                && now.saturating_duration_since(slot.last_progress) >= STALL
            {
                failed.push((index, slot.serial));
            }
        }
        for (index, serial) in failed {
            tracing::warn!(slot = index, serial, "no video frames for 4 s");
            self.fail_slot(index, serial, "no video frames for 4 s".to_owned());
        }
        self.last_published.get_or_insert(now);
    }

    fn set_audio_enabled(&mut self, enabled: bool, now: Instant) {
        if enabled && self.audio_allowed && !self.dry_volume {
            self.set_ao(AUDIBLE_AO);
            let muted = self.audio.is_muted();
            for (index, slot) in self.slots.iter_mut().enumerate() {
                let Some(slot) = slot.as_mut() else {
                    continue;
                };
                ignore_result(slot.mpv.set_property("audio", "auto".to_owned()));
                set_mute(slot, false);
                if let Err(error) = slot.mpv.command("ao-reload", &[]) {
                    // A rejected reload means silence: the gate is "open" but
                    // no audio leaves mpv. Never swallow it.
                    tracing::warn!(%error, "mpv could not reload the audio output");
                }
                // The gate edge is where the real AO must open; snapshot what
                // mpv actually did so a silently open gate is visible.
                log_audio_state(slot, index, "gate", true, muted);
            }
        }
        self.audio.set_enabled(enabled, now);
        tracing::info!(enabled, "audio gate applied (400 ms ramp)");
        self.push_audio(now);
    }

    fn tick_audio(&mut self, now: Instant) {
        if let Some(volume) = self.audio.tick(now) {
            self.push_audio_at(volume, now);
        }
        // While the picture crossfades, both players run. Step their gains
        // along the equal-power curve often enough to be smooth.
        if self.crossfade.is_some()
            && now.saturating_duration_since(self.last_audio_push) >= Duration::from_millis(10)
        {
            let volume = self.audio.volume_at(now);
            self.push_audio_at(volume, now);
        }
        if self.audio.is_muted() && !self.audio_allowed {
            self.set_ao("null");
        }
    }

    fn push_audio(&mut self, now: Instant) {
        let volume = self.audio.volume_at(now);
        self.push_audio_at(volume, now);
    }

    fn push_audio_at(&mut self, volume: f32, now: Instant) {
        self.last_audio_push = now;
        let mute = self.audio.is_muted();
        let gains = self.crossfade.map(|start| {
            let mix = progress(now, start, CROSSFADE);
            crossfade_gains(mix)
        });
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let Some(slot) = slot.as_mut() else {
                continue;
            };
            let gain = match gains {
                Some((_, incoming)) if self.active == Some(index) => incoming,
                Some((outgoing, _)) if self.retire_slot == Some(index) => outgoing,
                Some(_) => 0.0,
                None if self.active == Some(index) => 1.0,
                None => 0.0,
            };
            let wanted_volume = f64::from(volume * gain);
            let wanted_mute = mute || slot.preloaded || slot.paused || !slot.playing || gain <= 0.0;
            set_volume(slot, wanted_volume);
            set_mute(slot, wanted_mute);
        }
    }

    /// The output driver a slot should use right now: the real default list
    /// while the gate is audible (enabled, allowed, not a dry run), otherwise
    /// the null output. `is_muted()` is false from the moment the gate opens
    /// until a down-ramp finishes, so the real driver also covers the tail of a
    /// fade-out.
    fn desired_ao(&self) -> &'static str {
        if !self.audio.is_muted() && self.audio_allowed && !self.dry_volume {
            AUDIBLE_AO
        } else {
            "null"
        }
    }

    fn set_ao(&mut self, driver: &'static str) {
        for slot in self.slots.iter_mut().flatten() {
            set_slot_ao(slot, driver);
        }
    }

    fn send(&self, event: Event) {
        if self.events.send(event).is_ok() {
            self.wakeup.notify();
        }
    }
}

/// Write `volume`/`mute` only when they change. The audio tick runs every
/// worker pass (up to 500 Hz); an unchanged `set_property` still takes mpv's
/// core lock, which contends with decoding.
fn set_volume(slot: &mut Slot, volume: f64) {
    if slot.sent_volume != Some(volume) {
        slot.sent_volume = Some(volume);
        ignore_result(slot.mpv.set_property("volume", volume));
    }
}

fn set_mute(slot: &mut Slot, mute: bool) {
    if slot.sent_mute != Some(mute) {
        slot.sent_mute = Some(mute);
        ignore_result(slot.mpv.set_property("mute", mute));
    }
}

/// Write `ao` only when the slot's driver changes: applying it reconfigures the
/// audio output. A rejected driver is the silent-play failure mode, so it is
/// logged, never discarded.
fn set_slot_ao(slot: &mut Slot, driver: &'static str) {
    if slot.sent_ao == Some(driver) {
        return;
    }
    slot.sent_ao = Some(driver);
    if let Err(error) = slot.mpv.set_property("ao", driver.to_owned()) {
        tracing::warn!(%error, driver, "mpv rejected the audio output driver");
    }
}

/// Read a string property, or `"?"` when mpv does not answer. Called only at
/// load and per play (never on the render path), so the one-off core-lock read
/// is acceptable.
fn mpv_string(mpv: &Mpv, name: &str) -> String {
    mpv.get_property::<String>(name)
        .unwrap_or_else(|_| "?".to_owned())
}

/// An always-on INFO snapshot of one slot's audio state, taken at load and at
/// every play. It records what the worker believes the gate is, the driver mpv
/// actually opened, the device, the selected track and mute/volume, so a silent
/// slot is diagnosable from the journal alone.
fn log_audio_state(slot: &Slot, index: usize, context: &str, allowed: bool, muted: bool) {
    let current_ao = mpv_string(slot.mpv, "current-ao");
    let audio_device = mpv_string(slot.mpv, "audio-device");
    let aid = mpv_string(slot.mpv, "aid");
    let mute = slot
        .mpv
        .get_property::<bool>("mute")
        .unwrap_or(slot.sent_mute.unwrap_or(true));
    let volume = slot
        .mpv
        .get_property::<f64>("volume")
        .unwrap_or(slot.sent_volume.unwrap_or(0.0));
    tracing::info!(
        slot = index,
        context,
        allowed,
        gate_muted = muted,
        current_ao = %current_ao,
        audio_device = %audio_device,
        aid = %aid,
        mute,
        volume = format_args!("{volume:.1}"),
        "slot audio state"
    );
}

/// `loops` counts total plays (`0` = forever); `plays_done` counts the plays
/// already finished before the current one.
fn more_plays(loops: u32, plays_done: u32) -> bool {
    loops == 0 || plays_done.saturating_add(1) < loops
}

/// Whether the idle second player must exist now: the active clip is within
/// `SLOT1_PRELOAD_LEAD_MS` of its reported end and something follows it (another
/// play of the same file, or a next file the supervisor named).
///
/// An unknown duration (mpv has not reported one yet) or an unknown position
/// (still `-1`) never triggers it, so the second mpv init can never land during
/// slot 0's first decode — the startup stall this work removes. `second_exists`
/// keeps it a one-shot.
fn second_player_due(
    duration_ms: Option<i64>,
    time_pos_ms: i64,
    wants_next: bool,
    second_exists: bool,
) -> bool {
    if second_exists || !wants_next {
        return false;
    }
    duration_ms
        .map(|duration| duration - time_pos_ms)
        .is_some_and(|remaining| remaining <= SLOT1_PRELOAD_LEAD_MS)
}

/// The serial a retiring slot must report because mpv's own end-of-file event
/// was lost, or `None` when nothing needs to be reported.
///
/// A slot is retired a crossfade after its last frame, while this thread may
/// still be inside a long render; the replacing `loadfile` can then swallow the
/// queued `EndFile`, leaving the supervisor with no `ended` and the greeter
/// holding the last frame for ever. A serial that a repeat continues (the
/// incoming slot already carries it), a serial that already reported its end,
/// and the never-adopted serial 0 need nothing.
fn retired_serial_to_report(
    serial: u64,
    ended: bool,
    more_plays: bool,
    active_serial: Option<u64>,
) -> Option<u64> {
    if serial == 0 || ended || more_plays || active_serial == Some(serial) {
        return None;
    }
    Some(serial)
}

/// Equal-power crossfade gains `(outgoing, incoming)` at `mix` in `[0, 1]`.
/// `out^2 + in^2 == 1`, so the summed power never dips or doubles at the seam.
fn crossfade_gains(mix: f32) -> (f32, f32) {
    let theta = mix.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2;
    (theta.cos(), theta.sin())
}

/// True when the active play is within `CROSSFADE` of its end, so the repeat can
/// begin while both plays are still moving.
fn boundary_due(remaining: f64) -> bool {
    remaining <= CROSSFADE.as_secs_f64() + 0.005
}

/// Time left before the crossfade must start, or `None` when the duration or
/// start time is unknown. `None` means no early boundary: the end-of-file path
/// in `after_ended` is the fallback.
fn boundary_remaining(duration: Option<f64>, position: Option<f64>) -> Option<f64> {
    Some(duration? - position?)
}

fn end_file(slot: &mut Slot, reason: EndFileReason) -> Option<End> {
    match reason {
        mpv_end_file_reason::Eof => {
            if slot.playing && slot.started && !slot.ended {
                let repeat = slot.more_plays();
                slot.ended = true;
                slot.playing = false;
                slot.started = false;
                if repeat {
                    tracing::debug!(serial = slot.serial, "one play ended; a repeat follows");
                } else {
                    tracing::info!(serial = slot.serial, "video ended");
                }
                Some(End::Ended(slot.serial))
            } else {
                None
            }
        }
        mpv_end_file_reason::Stop | mpv_end_file_reason::Quit => None,
        other => {
            let reason = if other == mpv_end_file_reason::Error {
                "mpv could not decode the file".to_owned()
            } else {
                format!("mpv end-file reason {other}")
            };
            if slot.playing {
                slot.playing = false;
                slot.started = false;
                slot.failed = true;
                ignore_result(slot.mpv.command("stop", &[]));
                tracing::warn!(serial = slot.serial, %reason, "video failed");
                Some(End::Failed(slot.serial, reason))
            } else {
                None
            }
        }
    }
}

/// Queue `seek 0.001 exact` on the paused preload without blocking the worker.
fn request_preload_rewind(slot: &mut Slot) {
    // SAFETY: `slot.mpv` is a live handle (each slot's handle is leaked until
    // process exit), `args` is a valid NULL-terminated array of static C
    // strings, and mpv parses and copies the arguments during the call.
    let args = [
        c"seek".as_ptr(),
        c"0.001".as_ptr(),
        c"absolute".as_ptr(),
        c"exact".as_ptr(),
        std::ptr::null(),
    ];
    let code = unsafe {
        libmpv2_sys::mpv_command_async(
            slot.mpv.ctx.as_ptr(),
            PRELOAD_SEEK_REPLY,
            args.as_ptr().cast_mut(),
        )
    };
    if code < 0 {
        slot.seek_pending = false;
        tracing::debug!(code, "mpv rejected the async preload priming seek");
    }
}

enum End {
    Ended(u64),
    Failed(u64, String),
}

fn render_frame(
    gl: &glow::Context,
    slot: &mut Option<Slot>,
    index: usize,
    visible: bool,
) -> Result<bool, VideoError> {
    let Some(slot) = slot.as_mut() else {
        return Ok(false);
    };
    if !slot.playing {
        return Ok(false);
    }
    if !slot.frame_ready.swap(false, Ordering::AcqRel) {
        return Ok(false);
    }
    let update_started = Instant::now();
    let flags = slot.render.update()?;
    let update_ms = update_started.elapsed().as_secs_f64() * 1000.0;
    if flags & mpv_render_update::Frame == 0 {
        // A spurious wake. Leave it consumed; the next callback re-arms it.
        return Ok(false);
    }
    // Size the FBO from mpv's own numbers: the display size once the video
    // chain is configured, otherwise the coded size from `video-params`. A
    // paused preload never configures the chain on the software rasteriser, so
    // `dwidth`/`dheight` stay 0 for its whole preload; without the coded-size
    // fallback its frame could never be rendered and the repeat would stall.
    let (width, height) = if slot.video_width > 0 && slot.video_height > 0 {
        (slot.video_width, slot.video_height)
    } else {
        (slot.param_width, slot.param_height)
    };
    if width == 0 || height == 0 {
        // Neither size is known yet; wait for the observation, which wakes the
        // worker, and retry. The frame flag is re-armed so this very frame is
        // not lost.
        slot.frame_ready.store(true, Ordering::Release);
        return Ok(false);
    }
    let fbo_started = Instant::now();
    ensure_fbo(gl, slot, width, height, visible)?;
    let fbo_ms = fbo_started.elapsed().as_secs_f64() * 1000.0;
    let back = 1 - slot.front;
    if slot.fbos.get(back).is_some_and(|fbo| fbo.fence.is_some()) {
        // The previous frame into this buffer is still in flight; skip this
        // one rather than block. The UI keeps the published frame.
        slot.frame_ready.store(true, Ordering::Release);
        return Ok(false);
    }
    let Some(back_fbo) = slot.fbos.get(back) else {
        return Ok(false);
    };
    let (fbo_id, width, height) = (
        back_fbo.fbo.fbo(),
        back_fbo.fbo.width(),
        back_fbo.fbo.height(),
    );
    let started = Instant::now();
    slot.render
        .render::<c_void>(fbo_id, width as i32, height as i32, true)?;
    // Tell mpv this frame is on screen. libmpv's render API uses `report_swap`
    // to release the frame and queue the next one; the documented pattern is to
    // call it right after `render`. (Deferring it to the compositor's swap was
    // tried and starved playback: mpv then delivered ~1.3 frames/s, so it must
    // stay synchronous with the draw.)
    slot.render.report_swap();
    let render_ms = started.elapsed().as_secs_f64() * 1000.0;
    let fence_started = Instant::now();
    // SAFETY: the worker context is current and owns the fence.
    let fence = unsafe {
        gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0)
            .map_err(GlError::Gl)?
    };
    if let Some(fbo) = slot.fbos.get_mut(back) {
        fbo.fence = Some(fence);
    }
    // SAFETY: worker context is current.
    unsafe { gl.flush() };
    let fence_ms = fence_started.elapsed().as_secs_f64() * 1000.0;
    slot.last_progress = Instant::now();
    tracing::debug!(
        render_ms = format_args!("{render_ms:.2}"),
        update_ms = format_args!("{update_ms:.2}"),
        fbo_ms = format_args!("{fbo_ms:.2}"),
        fence_ms = format_args!("{fence_ms:.2}"),
        width,
        slot = index,
        height,
        serial = slot.serial,
        pts_ms = slot.pts_ms.unwrap_or(-1),
        vf_fps = format_args!("{:.2}", slot.vf_fps),
        drop_count = slot.drop_count,
        delayed_count = slot.delayed_count,
        mistimed_count = slot.mistimed_count,
        "mpv frame rendered"
    );
    Ok(true)
}

fn ensure_fbo(
    gl: &glow::Context,
    slot: &mut Slot,
    width: u32,
    height: u32,
    visible: bool,
) -> Result<(), VideoError> {
    if !slot.dims_dirty {
        return Ok(());
    }
    if slot
        .fbos
        .iter()
        .all(|fbo| fbo.fbo.width() == width && fbo.fbo.height() == height)
    {
        slot.dims_dirty = false;
        return Ok(());
    }
    // Never pull a texture the UI may still sample: a slot that is on screen
    // (`visible`) and already has a frame keeps its FBO until it is replaced.
    // A preloaded slot is not on screen, so it may be resized at any time; that
    // is how a provisional coded-size FBO is corrected when the display size
    // arrives.
    if slot.has_frame && visible {
        return Ok(());
    }
    for fbo in &mut slot.fbos {
        if let Some(fence) = fbo.fence.take() {
            // SAFETY: worker context current; the fence is ours.
            unsafe { gl.delete_sync(fence) };
        }
        // SAFETY: worker context is current.
        let new_fbo = unsafe { gl::create_shared_video_fbo(gl, width, height)? };
        let old = std::mem::replace(&mut fbo.fbo, new_fbo);
        // SAFETY: worker context is current and the old FBO is no longer used.
        unsafe { gl::delete_shared_video_fbo(gl, old) };
    }
    slot.front = 0;
    slot.dims_dirty = false;
    tracing::debug!(width, height, "video FBO pair created");
    Ok(())
}

/// A dedicated shader-cache directory, independent of the poster cache (which is
/// only present when posters are enabled). Slot 1 must hit the same cache slot 0
/// wrote, whatever the poster setting, or every hand-over recompiles mpv's
/// shaders inside the worker pass.
fn mpv_cache_dir(cache_dir: &Option<PathBuf>) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")));
    match base {
        Some(base) => Some(base.join("qgreet/mpv")),
        None => cache_dir.clone(),
    }
}

/// Create an isolated mpv handle. Both slots use this (the first one off the
/// renderer's critical path, via [`MpvPrewarm`]); everything is locked down:
/// no user config, no scripts, no network, no terminal, no key bindings, no OSC.
fn create_mpv(hwdec: &str, mpv_cache: Option<PathBuf>) -> Result<Mpv, VideoError> {
    let mpv = Mpv::with_initializer(|init| {
        init.set_option("config", false)?;
        init.set_option("load-scripts", false)?;
        init.set_option("ytdl", false)?;
        init.set_option("terminal", false)?;
        init.set_option("input-default-bindings", false)?;
        init.set_option("input-vo-keyboard", false)?;
        init.set_option("osc", false)?;
        init.set_option("idle", true)?;
        init.set_option("vo", "libmpv")?;
        init.set_option("gpu-api", "opengl")?;
        init.set_option("hwdec", hwdec)?;
        // The UI frame callback is the only clock: never block inside `render`
        // waiting for a display time.
        init.set_option("video-timing-offset", 0.0)?;
        init.set_option("audio-display", false)?;
        // The audio *track* stays enabled at load. `audio=no` here is not
        // reversible: setting `audio`/`aid` back to `auto` at runtime reports
        // `aid=auto` but never selects the track, so no AO is ever created and
        // the greeter is silent (the M6 silent-audio bug). Silence before the
        // gate comes from the null AO, mute and volume 0 instead, so the track
        // is already selected when the gate opens.
        init.set_option("ao", "null")?;
        init.set_option("mute", true)?;
        init.set_option("volume", 0i64)?;
        // Test/diagnostic hook: route the gate's audio to a specific device
        // (`--audio-device` syntax, e.g. `pipewire/null-sink`). Unset means
        // mpv's default. `tests/audio-check.sh` uses it to capture the real
        // output into a temporary null sink.
        if let Ok(device) = std::env::var("QGREET_AUDIO_DEVICE")
            && !device.is_empty()
        {
            init.set_option("audio-device", device)?;
        }
        // Video pacing: the UI's frame callback is the only present clock, so
        // resample the picture to the display. Everything else is left at mpv's
        // defaults (scale/cscale/dscale, dithering, debanding, HDR analysis,
        // readahead) so playback looks and paces like plain `mpv`; the greeter
        // must not be the softest player on the machine.
        init.set_option("video-sync", "display-resample")?;
        // Shader compile is the biggest first-frame cost. Keep it in a
        // dedicated, persistent cache so a second player (and later runs) reuse
        // it, independent of the poster cache.
        init.set_option("gpu-shader-cache", true)?;
        if let Some(dir) = mpv_cache {
            init.set_option("gpu-shader-cache-dir", dir.to_string_lossy().into_owned())?;
        }
        Ok(())
    })?;
    Ok(mpv)
}

/// How long the worker waits for a pre-created mpv handle before giving up and
/// building one in place. A stuck libmpv must never hang the worker.
const PREWARM_TIMEOUT: Duration = Duration::from_secs(15);

/// An mpv handle being built on a helper thread. libmpv's `Mpv` is `Send`, so
/// the worker takes it over and only pays render-context creation on its own
/// thread. Keeping the handle off the worker's critical path removes the
/// tens-of-ms stall a second `mpv_create` would add mid-playback.
pub(crate) struct MpvPrewarm {
    rx: Receiver<Result<Mpv, String>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl MpvPrewarm {
    pub(crate) fn start(hwdec: &str, cache_dir: &Option<PathBuf>) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let hwdec = hwdec.to_owned();
        let cache_dir = mpv_cache_dir(cache_dir);
        let builder = std::thread::Builder::new().name("mpv-prewarm".into());
        match builder.spawn(move || {
            let result = create_mpv(&hwdec, cache_dir).map_err(|error| error.to_string());
            ignore_result(tx.send(result));
        }) {
            Ok(join) => Some(Self {
                rx,
                join: Some(join),
            }),
            Err(error) => {
                tracing::warn!(%error, "cannot start the mpv prewarm thread");
                None
            }
        }
    }

    /// The handle if the helper thread has already finished, else `None`.
    pub(crate) fn try_take(&mut self) -> Option<Result<Mpv, String>> {
        match self.rx.try_recv() {
            Ok(result) => {
                self.join();
                Some(result)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.join();
                Some(Err("the mpv prewarm thread stopped".to_owned()))
            }
        }
    }

    /// Block until the handle is ready, bounded so a stuck libmpv cannot hang.
    pub(crate) fn take(mut self) -> Result<Mpv, String> {
        let result = match self.rx.recv_timeout(PREWARM_TIMEOUT) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err("the mpv prewarm timed out".to_owned()),
            Err(RecvTimeoutError::Disconnected) => Err("the mpv prewarm thread stopped".to_owned()),
        };
        self.join();
        result
    }

    fn join(&mut self) {
        if let Some(join) = self.join.take() {
            ignore_result(join.join());
        }
    }
}

impl Drop for MpvPrewarm {
    /// A detached helper thread must never outlive the renderer. On an early
    /// setup failure (no Wayland display, no layer-shell, ...) `connect` drops
    /// the prewarm before the worker can take the handle; without this `Drop`
    /// the thread would still be inside libmpv while the process exits, and
    /// libmpv would free process-global state from under it — observed as
    /// `double free or corruption` and SIGABRT instead of exit code 10.
    ///
    /// Wait (bounded, like `take`) for the handle to arrive or the thread to
    /// stop, drop the handle here, then join. A stuck libmpv is abandoned
    /// rather than allowed to hang the exit.
    fn drop(&mut self) {
        let Some(join) = self.join.take() else {
            return;
        };
        match self.rx.recv_timeout(PREWARM_TIMEOUT) {
            Ok(handle) => {
                drop(handle);
                ignore_result(join.join());
            }
            Err(RecvTimeoutError::Disconnected) => ignore_result(join.join()),
            Err(RecvTimeoutError::Timeout) => {
                tracing::warn!("mpv prewarm did not stop in time; detaching at exit");
                drop(join);
            }
        }
    }
}

/// Spawn the worker. Returns its command channel and the thread handle.
/// The worker's mpv inputs: the shader-cache directory and an optional
/// pre-created first handle. Bundled so `spawn` keeps a readable parameter list.
pub(super) struct MpvInit {
    pub(super) cache_dir: Option<PathBuf>,
    pub(super) prewarm: Option<MpvPrewarm>,
}

pub(super) fn spawn(
    context: glutin::context::NotCurrentContext,
    display: &'static glutin::display::Display,
    display_ptr: usize,
    mpv_init: MpvInit,
    shared: Arc<Shared>,
    events: Sender<Event>,
    wakeup: Wakeup,
) -> Result<(Sender<Command>, std::thread::JoinHandle<()>), std::io::Error> {
    let MpvInit { cache_dir, prewarm } = mpv_init;
    let (command_tx, command_rx) = std::sync::mpsc::channel();
    let worker_tx = command_tx.clone();
    let handle = std::thread::Builder::new()
        .name("mpv-worker".into())
        .spawn(move || {
            // The worker builds mpv and its render context on its own thread:
            // neither type is moved across threads.
            //
            // glow reads GL_VERSION while creating its context, so the EGL
            // context must already be current on this thread.
            let _current = match gl::make_surfaceless_current(context) {
                Ok(current) => current,
                Err(error) => {
                    tracing::error!(%error, "mpv worker has no current GL context");
                    ignore_result(events.send(Event::InitFailed(error.to_string())));
                    wakeup.notify();
                    return;
                }
            };
            // SAFETY: the context above is current on this thread.
            let gl = unsafe {
                glow::Context::from_loader_function_cstr(|name| {
                    let name = name.to_string_lossy();
                    gl::proc_address(display, &name)
                })
            };
            let worker = Worker {
                gl,
                display,
                display_ptr,
                cache_dir,
                command_tx: worker_tx,
                slots: [None, None],
                active: None,
                incoming: None,
                handover: false,
                crossfade: None,
                retire_at: None,
                retire_slot: None,
                queued_next: None,
                shared,
                events: events.clone(),
                wakeup,
                audio: Audio::new(),
                audio_allowed: false,
                dry_volume: std::env::var_os("QGREET_DRY_VOLUME").is_some(),
                hwdec: "auto-safe".to_owned(),
                last_published: None,
                last_watchdog: Instant::now(),
                last_audio_push: Instant::now(),
                max_service_ms: 0.0,
                slow_services: 0,
                first_video_published: false,
                prewarm,
                slot1_init: None,
                trace: Vec::new(),
            };
            let events = worker.events.clone();
            let wakeup = worker.wakeup.clone();
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run(command_rx)));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::error!(%error, "mpv worker stopped");
                    ignore_result(events.send(Event::InitFailed(error.to_string())));
                    wakeup.notify();
                }
                Err(_) => {
                    tracing::error!("mpv worker panicked");
                    ignore_result(events.send(Event::InitFailed("mpv worker panicked".to_owned())));
                    wakeup.notify();
                }
            }
        })?;
    Ok((command_tx, handle))
}

#[cfg(test)]
mod tests {
    use super::{
        MpvPrewarm, boundary_due, boundary_remaining, crossfade_gains, more_plays,
        retired_serial_to_report, second_player_due,
    };

    #[test]
    fn the_second_player_is_only_due_near_the_end_of_a_repeating_clip() {
        // A single-play clip with no named next never needs it.
        assert!(!second_player_due(Some(3000), 500, false, false));
        // A repeating clip mid-play is not due yet.
        assert!(!second_player_due(Some(3000), 400, true, false));
        // Within the lead of the end, it is.
        assert!(second_player_due(Some(3000), 600, true, false));
        // Exactly at the lead boundary counts.
        assert!(second_player_due(Some(3000), 500, true, false));
        // An unknown duration never triggers it: the clip has not reported its
        // length, so the second player would be created during startup.
        assert!(!second_player_due(None, 0, true, false));
        // A negative (unknown) position is never due.
        assert!(!second_player_due(Some(3000), -1, true, false));
        // Already created (or being created): never again.
        assert!(!second_player_due(Some(3000), 2900, true, true));
        // A named next file still waits for the lead, not the whole clip.
        assert!(!second_player_due(Some(3000), 0, true, false));
    }

    #[test]
    fn dropping_a_prewarm_waits_for_its_helper_thread() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let (tx, rx) = std::sync::mpsc::channel::<Result<super::Mpv, String>>();
        let finished = Arc::new(AtomicUsize::new(0));
        let flag = Arc::clone(&finished);
        let join = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            super::ignore_result(tx.send(Err("test".to_owned())));
            flag.store(1, Ordering::SeqCst);
        });
        let started = Instant::now();
        // Dropping without taking must join the helper: a detached thread would
        // still be inside libmpv while the process exits.
        drop(MpvPrewarm {
            rx,
            join: Some(join),
        });
        assert_eq!(
            finished.load(Ordering::SeqCst),
            1,
            "drop left the prewarm helper running"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(20),
            "drop must wait for the helper to finish"
        );
    }

    #[test]
    fn plays_remaining_matches_the_playback_setting() {
        // One play: never repeat.
        assert!(!more_plays(1, 0));
        // Two plays: repeat once, then stop.
        assert!(more_plays(2, 0));
        assert!(!more_plays(2, 1));
        // Three plays: repeat twice.
        assert!(more_plays(3, 0));
        assert!(more_plays(3, 1));
        assert!(!more_plays(3, 2));
        // Zero loops means forever.
        assert!(more_plays(0, 0));
        assert!(more_plays(0, u32::MAX - 1));
    }

    #[test]
    fn the_audio_crossfade_is_equal_power_and_has_no_click_at_either_end() {
        let (out, into) = crossfade_gains(0.0);
        assert!((out - 1.0).abs() < 1e-6, "outgoing at 0 was {out}");
        assert!(into.abs() < 1e-6, "incoming at 0 was {into}");

        let (out, into) = crossfade_gains(1.0);
        assert!(out.abs() < 1e-6, "outgoing at 1 was {out}");
        assert!((into - 1.0).abs() < 1e-6, "incoming at 1 was {into}");

        for step in 0..=100 {
            let mix = step as f32 / 100.0;
            let (out, into) = crossfade_gains(mix);
            let power = out * out + into * into;
            assert!((power - 1.0).abs() < 1e-4, "power at {mix} was {power}");
        }
    }

    #[test]
    fn an_unknown_duration_defers_to_the_end_of_file_fallback() {
        // No early boundary without both a duration and a start time; the EOF
        // hand-over in `after_ended` is the fallback.
        assert_eq!(boundary_remaining(None, Some(2.9)), None);
        assert_eq!(boundary_remaining(Some(3.0), None), None);
        assert_eq!(boundary_remaining(Some(3.0), Some(2.5)), Some(0.5));

        // The early boundary starts at the last `CROSSFADE` of the play.
        assert!(!boundary_due(0.5));
        assert!(!boundary_due(0.206));
        assert!(boundary_due(0.205));
        assert!(boundary_due(0.2));
        assert!(boundary_due(0.0));
        // A late poll (position already past the end) must still hand over once.
        assert!(boundary_due(-0.1));
    }

    #[test]
    fn a_retired_play_reports_its_end_only_when_nothing_continues_it() {
        // The end-of-file event was swallowed while this thread rendered: the
        // serial must be reported, or the greeter holds the last frame.
        assert_eq!(retired_serial_to_report(1, false, false, Some(0)), Some(1));
        // Nothing visible yet.
        assert_eq!(retired_serial_to_report(1, false, false, None), Some(1));

        // A repeat keeps the serial: the incoming already carries it.
        assert_eq!(retired_serial_to_report(1, false, true, Some(1)), None);
        // The end-of-file event already reported it.
        assert_eq!(retired_serial_to_report(1, true, false, Some(0)), None);
        // The never-adopted serial 0 is not the supervisor's to hear.
        assert_eq!(retired_serial_to_report(0, false, false, Some(1)), None);
        // A replacement already carries the same serial forward.
        assert_eq!(retired_serial_to_report(2, false, false, Some(2)), None);
    }
}
