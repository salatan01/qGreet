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

/// Crossfade between two videos (`docs/ARCHITECTURE.md` 5c).
pub(super) const CROSSFADE: Duration = Duration::from_millis(200);
/// The worker wakes at least this often: a slow mpv call only delays the next
/// video frame, never a UI present.
const IDLE_WAIT: Duration = Duration::from_millis(2);
/// `observe_property` ids, so a `PropertyChange` event can be routed without
/// comparing names.
const OBS_DWIDTH: u64 = 1;
const OBS_DHEIGHT: u64 = 2;
const OBS_PTS: u64 = 3;
const OBS_DROP: u64 = 4;
const OBS_DELAYED: u64 = 5;
const OBS_MISTIMED: u64 = 6;
const OBS_VF_FPS: u64 = 7;
/// Keep an outgoing texture published this long after the crossfade ends, so a
/// frame the UI already read is never deleted underneath it.
const RETIRE_GRACE: Duration = Duration::from_millis(80);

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
    /// mpv's reported duration, read once the file is actually playing.
    duration: Option<f64>,
    /// When the current play started; the position is derived from this clock
    /// instead of polling mpv. Property calls on a paused preload can stop its
    /// `frame-step` from producing the first fenced frame, so the only property
    /// the worker reads while a slot plays is `duration`, once.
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
    /// A paused preload was advanced one frame so its first frame exists
    /// before the supervisor asks for it.
    stepped: bool,
    last_progress: Instant,
    dims_dirty: bool,
    pending_publish: bool,
    audio_logged: bool,
    /// Video size from the observed `dwidth`/`dheight` properties. Reading the
    /// property directly on the render path blocked for ~200 ms while mpv's
    /// core was reconfiguring the video chain.
    video_width: u32,
    video_height: u32,
    /// The last `volume`/`mute` written to mpv. The audio tick runs up to 500
    /// times a second; rewriting identical values takes mpv's core lock for no
    /// reason.
    sent_volume: Option<f64>,
    sent_mute: Option<bool>,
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

    /// Position of the current play in ms, from the worker's own start clock.
    /// A paused preload is held on the file's first frame; an unknown slot
    /// reports `-1`.
    fn time_pos_ms(&self, now: Instant) -> i64 {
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
    /// The `ao` driver currently written to the slots; `None` until applied.
    /// Writing `ao` every worker pass reconfigured the audio output constantly.
    ao_driver: Option<&'static str>,
    shared: Arc<Shared>,
    events: Sender<Event>,
    wakeup: Wakeup,
    audio: Audio,
    audio_allowed: bool,
    dry_volume: bool,
    hwdec: String,
    last_published: Option<Instant>,
    last_watchdog: Instant,
    last_pos_poll: Instant,
    last_audio_push: Instant,
    max_service_ms: f64,
    slow_services: u64,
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
        if !self.create_slot(0)? {
            // The UI already got `InitFailed`; there is nothing to play.
            return Ok(());
        }
        // Start the primed first video before the second (idle) player costs
        // any startup time. Commands that arrive this early are handled in
        // order; a `play` that needs a preload gets it once slot 1 exists.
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
        self.create_slot(1)?;
        if self.incoming.is_none()
            && let Some(next) = self.queued_next.clone()
        {
            self.preload(&next);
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
            self.poll_playback(Instant::now());
            self.phase("poll_playback", stage);
            let stage = Instant::now();
            self.service_slots();
            self.phase("service_slots", stage);
            let stage = Instant::now();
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
            if ms > 33.0 {
                self.slow_services = self.slow_services.saturating_add(1);
                tracing::warn!(
                    service_ms = format_args!("{ms:.1}"),
                    active = ?self.active,
                    incoming = ?self.incoming,
                    phases = ?self.trace,
                    "mpv worker pass took longer than 33 ms (UI thread unaffected)"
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

    fn create_slot(&mut self, index: usize) -> Result<bool, GlError> {
        match self.new_slot() {
            Ok(slot) => {
                tracing::info!(slot = index, "mpv slot ready");
                if let Some(entry) = self.slots.get_mut(index) {
                    *entry = Some(slot);
                }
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

    fn new_slot(&mut self) -> Result<Slot, VideoError> {
        let wake_tx = self.command_tx.clone();
        let hwdec = self.hwdec.clone();
        let mpv_cache = self.mpv_cache_dir();
        let mut mpv = Mpv::with_initializer(|init| {
            // Isolation: no user config, no scripts, no network, no terminal,
            // no key bindings, no OSC. The greeter is not a general player.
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
            // The UI frame callback is the only clock: never block inside
            // `render` waiting for a display time.
            init.set_option("video-timing-offset", 0.0)?;
            init.set_option("audio-display", false)?;
            // Audio is not opened until the supervisor's gate opens.
            init.set_option("ao", "null")?;
            init.set_option("audio", "no")?;
            init.set_option("mute", true)?;
            init.set_option("volume", 0i64)?;
            // Video pacing: the UI's frame callback is the only present clock,
            // so resample the picture to the display. Everything else is left
            // at mpv's defaults (scale/cscale/dscale, dithering, debanding,
            // HDR analysis, readahead) so playback looks and paces like plain
            // `mpv`; the greeter must not be the softest player on the machine.
            init.set_option("video-sync", "display-resample")?;
            // Shader compile is the biggest first-frame cost. Keep it in a
            // dedicated, persistent cache so a second player (and later runs)
            // reuse it, independent of the poster cache.
            init.set_option("gpu-shader-cache", true)?;
            if let Some(dir) = mpv_cache {
                init.set_option("gpu-shader-cache-dir", dir.to_string_lossy().into_owned())?;
            }
            Ok(())
        })?;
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
        ] {
            if let Err(error) = mpv.observe_property(name, format, id) {
                tracing::debug!(%error, name, "mpv rejected the counter observation");
            }
        }
        let notify = wake_tx.clone();
        mpv.set_wakeup_callback(move || {
            ignore_result(notify.send(Command::Wake));
        });

        // SAFETY: `mpv.ctx` is the live handle owned by `mpv` until process
        // exit, and `c"debug"` is a valid NUL-terminated string.
        let requested =
            unsafe { libmpv2_sys::mpv_request_log_messages(mpv.ctx.as_ptr(), c"debug".as_ptr()) };
        tracing::debug!(code = requested, "requested mpv debug log messages");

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
        tracing::info!("mpv initialised");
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
            stepped: false,
            last_progress: Instant::now(),
            dims_dirty: true,
            pending_publish: false,
            audio_logged: false,
            video_width: 0,
            video_height: 0,
            sent_volume: None,
            sent_mute: None,
            pts_ms: None,
            drop_count: 0,
            delayed_count: 0,
            mistimed_count: 0,
            vf_fps: 0.0,
        })
    }

    fn mpv_cache_dir(&self) -> Option<PathBuf> {
        // A dedicated shader-cache directory, independent of the poster cache
        // (which is only present when posters are enabled). Slot 1 must hit the
        // same cache slot 0 wrote, whatever the poster setting, or every
        // hand-over recompiles mpv's shaders inside the worker pass.
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")));
        match base {
            Some(base) => Some(base.join("qgreet/mpv")),
            None => self.cache_dir.clone(),
        }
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
            Command::Quit => true,
        }
    }

    fn prime(&mut self, path: String, loops: u32) {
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
            ignore_result(slot.mpv.set_property("pause", false));
            if let Err(error) = slot.mpv.command("loadfile", &[&path, "replace"]) {
                tracing::warn!(%error, %path, "mpv rejected the primed file");
                slot.failed = true;
            }
        }
        // The primed slot is what the UI draws before the supervisor's `play`
        // arrives; its first frames must be published like any active video.
        self.active = Some(0);
        self.incoming = None;
        self.publish();
        self.publish_title(Some(path));
    }

    fn play(&mut self, serial: u64, path: String, loops: u32, next: Option<String>) {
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
                ignore_result(slot.mpv.command("stop", &[]));
            }
            if let Some(fence) = slot
                .fbos
                .get_mut(slot.front)
                .and_then(|fbo| fbo.fence.take())
            {
                // SAFETY: worker context is current and the fence is ours.
                unsafe { self.gl.delete_sync(fence) };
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
            slot.stepped = false;
            slot.has_frame = false;
            slot.pending_publish = false;
            slot.dims_dirty = true;
            slot.last_progress = Instant::now();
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
            ignore_result(slot.mpv.command("stop", &[]));
        }
        if let Some(fence) = slot
            .fbos
            .get_mut(slot.front)
            .and_then(|fbo| fbo.fence.take())
        {
            // SAFETY: worker context is current and the fence is ours.
            unsafe { self.gl.delete_sync(fence) };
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
        slot.stepped = false;
        slot.has_frame = false;
        slot.pending_publish = false;
        slot.dims_dirty = true;
        slot.last_progress = Instant::now();
        slot.sent_volume = None;
        slot.sent_mute = None;
        ignore_result(slot.mpv.set_property("pause", true));
        if let Err(error) = slot.mpv.command("loadfile", &[path, "replace"]) {
            tracing::warn!(%error, %path, "mpv rejected the preloaded file");
            slot.failed = true;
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
            let rendered = self
                .slots
                .get_mut(index)
                .map(|slot| render_frame(&self.gl, slot));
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
                    // A paused player does not decode until something asks
                    // for a frame. Step one now so the preloaded slot already
                    // has a fenced frame when the supervisor switches to it.
                    if slot.preloaded && slot.paused && !slot.stepped {
                        slot.stepped = true;
                        let step = Instant::now();
                        if let Err(error) = slot.mpv.command("frame-step", &[]) {
                            tracing::debug!(%error, slot = index, "mpv rejected frame-step");
                        }
                        let step_ms = step.elapsed().as_secs_f64() * 1000.0;
                        if step_ms > 2.0 {
                            tracing::debug!(
                                slot = index,
                                step_ms = format_args!("{step_ms:.2}"),
                                "frame-step command returned"
                            );
                        }
                    }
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
                            if !slot.audio_logged {
                                slot.audio_logged = true;
                                if let Ok(current) =
                                    slot.mpv.get_property::<String>("hwdec-current")
                                {
                                    tracing::info!(hwdec = %current, "video decoding");
                                }
                            }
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
                Ok(MpvEvent::Shutdown) => tracing::debug!(slot = index, "mpv shut down"),
                Ok(other) => tracing::trace!(slot = index, event = ?other, "mpv event"),
                Err(error) => {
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

    /// Read the playing file's duration once so the worker can start the
    /// overlap before end-of-file instead of reacting to `END_FILE` after the
    /// picture has stopped. The position itself comes from `started_at`, so no
    /// other property is polled (a paused preload must be left alone).
    fn poll_playback(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_pos_poll) < Duration::from_millis(10) {
            return;
        }
        self.last_pos_poll = now;
        for slot in self.slots.iter_mut().flatten() {
            if !slot.playing || slot.preloaded || slot.paused || slot.duration.is_some() {
                continue;
            }
            if let Ok(duration) = slot.mpv.get_property::<f64>("duration")
                && duration.is_finite()
                && duration > 0.0
            {
                slot.duration = Some(duration);
            }
        }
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
        let position = slot
            .started_at
            .map(|started_at| now.saturating_duration_since(started_at).as_secs_f64());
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
        let Some(incoming_slot) = self.slots.get(incoming).and_then(Option::as_ref) else {
            return;
        };
        if !incoming_slot.has_frame {
            return;
        }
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
        }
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
        if self.active != Some(index)
            && let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut)
        {
            ignore_result(slot.mpv.command("stop", &[]));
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
            self.set_ao("auto");
            for slot in self.slots.iter_mut().flatten() {
                ignore_result(slot.mpv.set_property("audio", "auto".to_owned()));
                set_mute(slot, false);
                if let Err(error) = slot.mpv.command("ao-reload", &[]) {
                    tracing::debug!(%error, "mpv could not reload the audio output");
                }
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

    fn set_ao(&mut self, driver: &'static str) {
        // Applying `ao` reconfigures the audio output, so only do it when the
        // driver actually changes (the tick used to rewrite it every pass).
        if self.ao_driver == Some(driver) {
            return;
        }
        self.ao_driver = Some(driver);
        for slot in self.slots.iter_mut().flatten() {
            ignore_result(slot.mpv.set_property("ao", driver.to_owned()));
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

/// `loops` counts total plays (`0` = forever); `plays_done` counts the plays
/// already finished before the current one.
fn more_plays(loops: u32, plays_done: u32) -> bool {
    loops == 0 || plays_done.saturating_add(1) < loops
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

enum End {
    Ended(u64),
    Failed(u64, String),
}

fn render_frame(gl: &glow::Context, slot: &mut Option<Slot>) -> Result<bool, VideoError> {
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
    if slot.video_width == 0 || slot.video_height == 0 {
        // mpv has not reported the video size yet (the `dwidth`/`dheight`
        // observations have not been delivered). Rendering now would size the
        // FBO from the fallback, downscaling a larger video into it; the UI
        // would then upscale the result back to the output, a visible softness.
        // Wait for the observation, which wakes the worker, and retry.
        slot.frame_ready.store(true, Ordering::Release);
        return Ok(false);
    }
    let fbo_started = Instant::now();
    ensure_fbo(gl, slot)?;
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

fn ensure_fbo(gl: &glow::Context, slot: &mut Slot) -> Result<(), VideoError> {
    if !slot.dims_dirty {
        return Ok(());
    }
    // Dimensions come from the `dwidth`/`dheight` observations, never a
    // blocking `get_property` on this path (it stalled the worker ~200 ms
    // while mpv reconfigured the video chain).
    let (width, height) = if slot.video_width > 0 && slot.video_height > 0 {
        (slot.video_width, slot.video_height)
    } else {
        (1280, 720)
    };
    if slot
        .fbos
        .iter()
        .all(|fbo| fbo.fbo.width() == width && fbo.fbo.height() == height)
    {
        slot.dims_dirty = false;
        return Ok(());
    }
    // Never pull textures the UI may still sample. The slot is inactive or
    // preloaded whenever this happens in normal playback.
    if slot.has_frame {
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

/// Spawn the worker. Returns its command channel and the thread handle.
pub(super) fn spawn(
    context: glutin::context::NotCurrentContext,
    display: &'static glutin::display::Display,
    display_ptr: usize,
    cache_dir: Option<PathBuf>,
    shared: Arc<Shared>,
    events: Sender<Event>,
    wakeup: Wakeup,
) -> Result<(Sender<Command>, std::thread::JoinHandle<()>), std::io::Error> {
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
                ao_driver: None,
                shared,
                events: events.clone(),
                wakeup,
                audio: Audio::new(),
                audio_allowed: false,
                dry_volume: std::env::var_os("QGREET_DRY_VOLUME").is_some(),
                hwdec: "auto-safe".to_owned(),
                last_published: None,
                last_watchdog: Instant::now(),
                last_pos_poll: Instant::now(),
                last_audio_push: Instant::now(),
                max_service_ms: 0.0,
                slow_services: 0,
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
    use super::{boundary_due, boundary_remaining, crossfade_gains, more_plays};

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
}
