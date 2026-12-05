//! The UI-side video handle: no mpv or video-GL call ever runs here
//! (`docs/ARCHITECTURE.md` section 5).
//!
//! [`Video::new`] spawns the dedicated worker in [`worker`], which owns two
//! mpv handles, two render contexts and a fenced double-buffered texture per
//! slot. The UI only reads the published textures and drains value messages, so
//! a slow decode/import/shader compile cannot stall the 60 fps frame callback,
//! the entrance animation or the clock.
//!
//! mpv is locked down (`config=no`, `load-scripts=no`, `ytdl=no`, no terminal,
//! no input bindings, no OSC): the greeter plays the file it is told to play.
//! Every failure is a value: a broken video, a broken poster or a broken mpv
//! just means the gradient (or the last good frame) stays (fail open).

mod worker;

pub(crate) use worker::MpvPrewarm;

/// Start building slot 0's mpv handle on a helper thread, before the Wayland
/// connection and EGL come up. The handle is `Send`, so the worker takes it over
/// and pays only render-context creation on its own thread; the pre-warm
/// overlaps `Client::connect` and is what lets the first live frame land without
/// a `mpv_create` stall on the critical path. Returns `None` if the thread
/// cannot start (the worker then builds the handle inline).
pub(crate) fn start_prewarm(cache_dir: &Option<PathBuf>) -> Option<MpvPrewarm> {
    worker::MpvPrewarm::start(worker::DEFAULT_HWDEC, cache_dir)
}

use std::ffi::c_void;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use qgreet_proto::poster::{self, Poster};
use rustix::event::{EventfdFlags, eventfd};

use crate::gl::{Gl, GlError, TextureRef};
use crate::startup;
use worker::{CROSSFADE, Command, Event, Published, Shared};
/// Poster width (`docs/ARCHITECTURE.md` 5b): 640 px, aspect preserved.
pub(crate) const POSTER_WIDTH: u32 = 640;
/// Poster fade-in/out when the live video replaces it (5b).
pub(crate) const POSTER_DISSOLVE: Duration = Duration::from_millis(150);
/// No decoded frame for this long while playing means the decoder is stuck.
pub(super) const STALL: Duration = Duration::from_secs(4);

#[derive(Debug, thiserror::Error)]
pub(crate) enum VideoError {
    #[error("mpv: {0}")]
    Mpv(String),
    #[error("GL: {0}")]
    Gl(#[from] GlError),
    #[error("eventfd: {0}")]
    EventFd(#[from] rustix::io::Errno),
    #[error("worker: {0}")]
    Worker(String),
}

impl From<libmpv2::Error> for VideoError {
    fn from(error: libmpv2::Error) -> Self {
        Self::Mpv(error.to_string())
    }
}

/// Send a command to the worker. A closed channel means the worker already
/// exited (shutdown, or a panic caught in its thread); the UI keeps the last
/// published frame, so there is nothing to report.
fn send(command_tx: &Sender<Command>, command: Command) {
    if command_tx.send(command).is_err() {
        tracing::trace!("video worker has stopped");
    }
}

/// What the renderer must tell the supervisor after servicing the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VideoMsg {
    Started(u64),
    Ended(u64),
    Failed(u64, String),
}

/// One UI-side service pass: messages for the supervisor and whether a newly
/// published video frame is ready to draw.
#[derive(Debug, Default)]
pub(crate) struct Service {
    pub messages: Vec<VideoMsg>,
    pub drew_frame: bool,
}

/// The eventfd the worker pings. Writing is lock-free; the UI drains it through
/// calloop, so a video event wakes the main loop without any mpv call.
#[derive(Debug, Clone)]
pub(crate) struct Wakeup {
    fd: Arc<OwnedFd>,
}

impl Wakeup {
    pub(crate) fn new() -> Result<Self, rustix::io::Errno> {
        let fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        Ok(Self { fd: Arc::new(fd) })
    }

    /// Called from the worker and mpv's callbacks: notification only.
    pub(crate) fn notify(&self) {
        // EAGAIN means a notification is already pending, which is fine.
        match rustix::io::write(&*self.fd, &1u64.to_ne_bytes()) {
            Ok(_) | Err(_) => {}
        }
    }

    /// Drain the counter (level-triggered calloop source).
    pub(crate) fn drain(&self) {
        let mut buffer = [0u8; 8];
        match rustix::io::read(&*self.fd, &mut buffer) {
            Ok(_) => {}
            Err(error) => tracing::trace!(%error, "cannot drain the mpv wakeup"),
        }
    }

    /// A duplicate for the calloop source; both refer to the same counter.
    pub(crate) fn source_fd(&self) -> std::io::Result<OwnedFd> {
        self.fd.try_clone()
    }
}

/// The textures the UI draws this frame. `a` is current (outgoing during a
/// crossfade), `b` is the incoming video and `mix` is its opacity in `[0, 1]`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Frames {
    pub a: Option<TextureRef>,
    pub b: Option<TextureRef>,
    pub mix: f32,
    pub generation: u64,
    /// Playback position of `a`/`b` in milliseconds (`None` when unknown).
    pub a_time_ms: Option<i64>,
    pub b_time_ms: Option<i64>,
    /// The crossfade is mid-way: the UI must keep redrawing while the card is
    /// hidden too, otherwise the blend freezes until the old slot retires.
    pub crossfading: bool,
}

/// mpv's own playback counters for the frame currently on screen, copied out of
/// `Published`. Read only for logging/diagnostics: they come from observed
/// properties (`observe_property`), so the worker never blocks mpv's core to
/// fetch them. `pts_ms` is `None` until the first frame reports a timestamp.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct VideoCounters {
    /// Frames mpv dropped to keep sync (`frame-drop-count`).
    pub drop_count: i64,
    /// Frames the renderer was late for (`vo-delayed-frame-count`).
    pub delayed_count: i64,
    /// Frames shown at a time that missed the display (`mistimed-frame-count`).
    pub mistimed_count: i64,
    /// mpv's estimate of the video's decoded frame rate.
    pub vf_fps: f64,
    /// Presentation timestamp of the displayed frame, in milliseconds.
    pub pts_ms: Option<i64>,
}

/// The poster capture readback, one per video, dropped after the write starts.
struct Capture {
    path: PathBuf,
    target: glow::Framebuffer,
    texture: glow::Texture,
    pbo: glow::Buffer,
    width: u32,
    height: u32,
    bytes: usize,
    /// `read_pixels` was issued; map on the next service pass.
    fence: glow::Fence,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Capture")
            .field("path", &self.path)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fence", &self.fence)
            .finish_non_exhaustive()
    }
}

pub(crate) struct Video {
    commands: Sender<Command>,
    events: Receiver<Event>,
    shared: Arc<Shared>,
    wakeup: Wakeup,
    worker: Option<std::thread::JoinHandle<()>>,
    cache_dir: Option<PathBuf>,
    /// The `--first-video` path, until the supervisor's matching `play` adopts
    /// it instead of restarting it.
    primed: Option<String>,
    adopted: bool,
    serial: u64,
    title: Option<String>,
    started_any: bool,
    init_failed: bool,
    last_generation: u64,
    capture_dest: Option<PathBuf>,
    capture: Option<Capture>,
}

impl std::fmt::Debug for Video {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Video")
            .field("serial", &self.serial)
            .field("primed", &self.primed.is_some())
            .field("title", &self.title)
            .field("capture", &self.capture)
            .finish_non_exhaustive()
    }
}

impl Video {
    /// Create the worker context and thread. mpv starts loading in the worker
    /// immediately; this call only creates the EGL context and returns.
    pub(crate) fn new(
        gl: &mut Gl,
        display_ptr: *mut c_void,
        cache_dir: Option<PathBuf>,
        first_video: Option<(String, u32)>,
        prewarm: Option<worker::MpvPrewarm>,
    ) -> Result<Self, VideoError> {
        let wakeup = Wakeup::new()?;
        let shared = Arc::new(Shared::new());
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let context = gl.create_video_context()?;
        startup::mark("video context ready");
        let (commands, worker) = worker::spawn(
            context,
            gl.display(),
            display_ptr as usize,
            worker::MpvInit {
                cache_dir: cache_dir.clone(),
                prewarm,
            },
            shared.clone(),
            event_tx,
            wakeup.clone(),
        )
        .map_err(|error| VideoError::Worker(error.to_string()))?;
        let primed = first_video.as_ref().map(|(path, _)| path.clone());
        if let Some((path, loops)) = first_video {
            send(&commands, Command::Prime { path, loops });
        }
        Ok(Self {
            commands,
            events: event_rx,
            shared,
            wakeup,
            worker: Some(worker),
            cache_dir,
            primed,
            adopted: false,
            serial: 0,
            title: None,
            started_any: false,
            init_failed: false,
            last_generation: 0,
            capture_dest: None,
            capture: None,
        })
    }

    pub(crate) fn wakeup(&self) -> &Wakeup {
        &self.wakeup
    }

    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// Whether the worker says the idle second player is now needed (the active
    /// clip is within `SLOT1_PRELOAD_LEAD_MS` of its end or has a known next
    /// file). The UI sends `WarmSlot1` once, and only if this is set.
    pub(crate) fn needs_second_player(&self) -> bool {
        self.published().needs_second
    }

    /// The file the title should describe, or `None` after a playback failure.
    pub(crate) fn title_source(&self) -> Option<String> {
        self.title.clone()
    }

    /// Read the published textures once. The UI calls this while building a
    /// frame; it never touches a texture that is still being written.
    pub(crate) fn frames(&self, now: Instant) -> Frames {
        let published = self.published();
        let mix = published
            .crossfade
            .map(|start| progress(now, start, CROSSFADE))
            .unwrap_or(0.0);
        if published.b.is_some() {
            Frames {
                a: published.a,
                b: published.b,
                mix,
                generation: published.generation,
                a_time_ms: published.time_ms,
                b_time_ms: published.next_time_ms,
                crossfading: mix < 1.0,
            }
        } else {
            Frames {
                a: published.a,
                b: None,
                mix: 0.0,
                generation: published.generation,
                a_time_ms: published.time_ms,
                b_time_ms: None,
                crossfading: false,
            }
        }
    }

    /// True while the crossfade still needs frames (and therefore redraws).
    pub(crate) fn crossfading(&self, now: Instant) -> bool {
        self.frames(now).crossfading
    }

    /// mpv's counters for the displayed frame, for the frame-stats line. These
    /// are the last values observed by the worker; the call never blocks.
    pub(crate) fn counters(&self) -> VideoCounters {
        let published = self.published();
        VideoCounters {
            drop_count: published.drop_count,
            delayed_count: published.delayed_count,
            mistimed_count: published.mistimed_count,
            vf_fps: published.vf_fps,
            pts_ms: published.pts_ms,
        }
    }

    /// The first published texture, for `has_video` checks and the poster.
    pub(crate) fn texture(&self) -> Option<TextureRef> {
        let published = self.published();
        published.a.or(published.b)
    }

    fn published(&self) -> Published {
        self.shared
            .published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// `hwdec` comes from the config; the worker applies it to both players.
    pub(crate) fn set_hwdec(&self, hwdec: &str) {
        send(&self.commands, Command::SetHwdec(hwdec.to_owned()));
    }

    /// Standalone dev/tests only: deterministic frames for pixel comparisons.
    pub(crate) fn disable_dither(&self) {
        send(&self.commands, Command::DitherOff);
    }

    /// Create and warm the idle second player, deferred until the first live
    /// frame has held for `WARM_SLOT1_FLOOR` and the worker reports the second
    /// player is actually needed (see `wl::State::tick`). Slot 1 is only needed
    /// to preload the *next* video, which is never urgent at startup, so its mpv
    /// init must not compete with slot 0's first frame.
    pub(crate) fn warm_slot1(&self) {
        send(&self.commands, Command::WarmSlot1);
    }

    /// The config gate. Audio is only ever opened when the supervisor both
    /// allows it and sends `audio { enabled: true }`.
    pub(crate) fn set_audio_allowed(&self, allowed: bool) {
        send(&self.commands, Command::AudioAllowed(allowed));
    }

    /// Apply `SupervisorMsg::Audio`.
    pub(crate) fn set_audio_enabled(&self, enabled: bool, now: Instant) {
        send(&self.commands, Command::AudioEnabledAt(enabled, now));
    }

    /// Start `serial`, replacing whatever plays now. `next` is preloaded into
    /// the idle slot so a change never stops the current video before the next
    /// one has a fenced first frame.
    pub(crate) fn play(
        &mut self,
        serial: u64,
        path: &str,
        loops: u32,
        next: Option<&str>,
        _now: Instant,
    ) -> Result<(), VideoError> {
        self.serial = serial;
        self.title = Some(path.to_owned());
        let adopt = !self.adopted && self.primed.as_deref().is_some_and(|primed| primed == path);
        let command = if adopt {
            self.adopted = true;
            self.primed = None;
            Command::Adopt {
                serial,
                loops,
                next: next.map(str::to_owned),
            }
        } else {
            Command::Play {
                serial,
                path: path.to_owned(),
                loops,
                next: next.map(str::to_owned),
            }
        };
        send(&self.commands, command);
        Ok(())
    }

    /// Stop playback and release the worker (used when the greeter exits).
    pub(crate) fn shutdown(&mut self) {
        send(&self.commands, Command::Quit);
        let Some(worker) = self.worker.take() else {
            return;
        };
        // Bounded: a stuck decoder must not hold the exiting greeter forever.
        let deadline = Instant::now() + Duration::from_millis(600);
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if worker.is_finished() {
            if worker.join().is_err() {
                tracing::error!("video worker panicked");
            }
        } else {
            tracing::debug!("mpv worker did not stop in 600 ms; detaching");
        }
    }

    /// A media failure reported by the worker: keep the last frame and ask the
    /// supervisor to advance. The worker keeps its slots, so the next `play`
    /// can reuse them; tearing it down here would leave the next video dead.
    pub(crate) fn fail_playback(&self) {
        tracing::debug!("play failed; keeping the last published video frame");
    }

    /// Drain worker messages, notice newly published frames and run the poster
    /// capture. This never waits on mpv, the GPU or a fence: it is pure polling.
    pub(crate) fn service(&mut self, gl: &mut Gl, _now: Instant) -> Service {
        let mut service = Service::default();
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Started(serial) => {
                    self.serial = serial;
                    self.started_any = true;
                    self.plan_capture();
                    service.messages.push(VideoMsg::Started(serial));
                }
                Event::Ended(serial) => service.messages.push(VideoMsg::Ended(serial)),
                Event::Failed(serial, reason) => {
                    if serial == 0 {
                        self.init_failed = true;
                    }
                    service.messages.push(VideoMsg::Failed(serial, reason));
                }
                Event::Frame => {}
                Event::InitFailed(reason) => {
                    if !self.init_failed {
                        self.init_failed = true;
                        service.messages.push(VideoMsg::Failed(0, reason));
                    }
                }
            }
        }
        let published = self.published();
        if published.generation != self.last_generation {
            self.last_generation = published.generation;
            service.drew_frame = true;
            if let Some(title) = &published.title {
                self.title = Some(title.clone());
            }
        }
        if self.started_any {
            self.begin_capture(gl, &published);
        }
        self.finish_capture(gl);
        service
    }

    fn plan_capture(&mut self) {
        if self.capture.is_some() || self.capture_dest.is_some() {
            return;
        }
        let Some(cache_dir) = self.cache_dir.as_ref() else {
            return;
        };
        let Some(path) = self.title.as_deref() else {
            return;
        };
        let Ok(key) = poster::video_key(Path::new(path)) else {
            tracing::debug!(path, "cannot key the poster (metadata unavailable)");
            return;
        };
        let dest = cache_dir.join(format!("{key}.poster"));
        if !dest.is_file() {
            self.capture_dest = Some(dest);
        }
    }

    fn begin_capture(&mut self, gl: &mut Gl, published: &Published) {
        if self.capture.is_some() {
            return;
        }
        let Some(dest) = self.capture_dest.clone() else {
            return;
        };
        // During a crossfade `b` is the incoming (active) video; capture that, not
        // the outgoing frame that is still fading out.
        let Some(source) = published.b.or(published.a) else {
            return;
        };
        let width = source.width.clamp(1, POSTER_WIDTH);
        let height = ((u64::from(source.height) * u64::from(width))
            / u64::from(source.width.max(1)))
        .max(1) as u32;
        let bytes = width as usize * height as usize * 4;
        let (target_fbo, texture) = match gl.create_target(width, height) {
            Ok(target) => target,
            Err(error) => {
                tracing::warn!(%error, "cannot create the poster readback target");
                return;
            }
        };
        let pbo = match gl.create_pbo(bytes) {
            Ok(pbo) => pbo,
            Err(error) => {
                tracing::warn!(%error, "cannot create the poster readback buffer");
                gl.delete_target(target_fbo, texture);
                return;
            }
        };
        let result = gl
            .blit_texture(
                source.texture,
                source.width,
                source.height,
                target_fbo,
                width,
                height,
            )
            .and_then(|()| gl.read_to_pbo(target_fbo, width, height, pbo));
        if let Err(error) = result {
            tracing::warn!(%error, "cannot start the poster readback");
            gl.delete_pbo(pbo);
            gl.delete_target(target_fbo, texture);
            return;
        }
        self.capture_dest = None;
        self.capture = Some(Capture {
            path: dest,
            target: target_fbo,
            texture,
            pbo,
            width,
            height,
            bytes,
            fence: match gl.insert_fence() {
                Ok(fence) => fence,
                Err(error) => {
                    tracing::warn!(%error, "cannot fence the poster readback");
                    gl.delete_pbo(pbo);
                    gl.delete_target(target_fbo, texture);
                    return;
                }
            },
        });
    }

    fn finish_capture(&mut self, gl: &mut Gl) {
        let Some(capture) = self.capture.as_ref() else {
            return;
        };
        match gl.fence_signaled(capture.fence) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(%error, "cannot check the poster readback fence");
                self.discard_capture(gl);
                return;
            }
        }
        let Some(capture) = self.capture.as_ref() else {
            return;
        };
        let pixels = gl.map_pbo(capture.pbo, capture.bytes);
        let pbo = capture.pbo;
        let target = capture.target;
        let texture = capture.texture;
        let fence = capture.fence;
        gl.delete_fence(fence);
        gl.delete_pbo(pbo);
        gl.delete_target(target, texture);
        let Some(capture) = self.capture.take() else {
            return;
        };
        let pixels = match pixels {
            Ok(pixels) => pixels,
            Err(error) => {
                tracing::warn!(%error, "cannot map the poster readback");
                return;
            }
        };
        let path = capture.path;
        let (width, height) = (capture.width, capture.height);
        let spawned = std::thread::Builder::new()
            .name("poster-write".into())
            .spawn(move || write_poster(&pixels, width, height, &path));
        if let Err(error) = spawned {
            tracing::warn!(%error, "cannot spawn the poster writer");
        }
    }

    fn discard_capture(&mut self, gl: &mut Gl) {
        if let Some(capture) = self.capture.take() {
            gl.delete_fence(capture.fence);
            gl.delete_pbo(capture.pbo);
            gl.delete_target(capture.target, capture.texture);
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        send(&self.commands, Command::Quit);
    }
}

/// Flip GL's bottom-first readback rows into the poster's top-first layout and
/// write atomically on a helper thread (the render thread never waits for I/O).
fn write_poster(bottom_up: &[u8], width: u32, height: u32, path: &Path) {
    let row = width as usize * 4;
    let mut top_down = vec![0u8; bottom_up.len()];
    for (index, chunk) in bottom_up.chunks_exact(row).enumerate() {
        let destination = (height as usize - 1 - index) * row;
        if let Some(slice) = top_down.get_mut(destination..destination + row) {
            slice.copy_from_slice(chunk);
        }
    }
    let poster = match Poster::new(width, height, top_down) {
        Ok(poster) => poster,
        Err(error) => {
            tracing::warn!(%error, "poster pixels are invalid");
            return;
        }
    };
    match poster.write_atomic(path) {
        Ok(()) => tracing::info!(path = %path.display(), width, height, "poster captured"),
        Err(error) => tracing::warn!(%error, path = %path.display(), "cannot write the poster"),
    }
}

/// `loop-file` counts *additional* plays; `loops` counts total plays.
/// Cover-fit UV transform `(scale.x, scale.y, offset.x, offset.y)` for a
/// `source_aspect` texture drawn into an `output_aspect` viewport.
pub(crate) fn cover_uv(source_aspect: f32, output_aspect: f32) -> [f32; 4] {
    if source_aspect > output_aspect {
        let scale = output_aspect / source_aspect;
        [scale, 1.0, (1.0 - scale) * 0.5, 0.0]
    } else if source_aspect < output_aspect {
        let scale = source_aspect / output_aspect;
        [1.0, scale, 0.0, (1.0 - scale) * 0.5]
    } else {
        [1.0, 1.0, 0.0, 0.0]
    }
}

/// The 350 ms dip: 0 -> 1 -> 0, drawn as the gradient over the video.
pub(crate) fn dip_alpha(elapsed: Duration, total: Duration) -> f32 {
    if total.is_zero() {
        return 0.0;
    }
    let progress = (elapsed.as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0);
    (1.0 - (2.0 * progress - 1.0).abs()).clamp(0.0, 1.0)
}

/// Fade progress in `[0, 1]` for an animation that started at `started`.
pub(crate) fn progress(now: Instant, started: Instant, total: Duration) -> f32 {
    if total.is_zero() {
        return 1.0;
    }
    (now.saturating_duration_since(started).as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0)
}

/// Poster opacity at `now`, or `None` when the poster must not be drawn.
///
/// The poster belongs only to the very first video frame of this process: it
/// may be drawn before that frame (full opacity) and while its one dissolve
/// runs. After that it is suppressed even if a stale texture is still loaded,
/// so a repeat or a switch can never flash it again.
pub(crate) fn poster_alpha(
    started_once: bool,
    poster_started: Option<Instant>,
    now: Instant,
) -> Option<f32> {
    if !started_once {
        return Some(1.0);
    }
    let started = poster_started?;
    let fade = progress(now, started, POSTER_DISSOLVE);
    (fade < 1.0).then_some(1.0 - fade)
}

/// mpv log namespaces that explain why a decoder was or was not selected.
/// Everything else stays at trace: mpv's debug log is very chatty.
pub(super) fn mpv_log_is_debug(prefix: &str, text: &str) -> bool {
    prefix == "hwdec"
        || prefix.starts_with("vd")
        || prefix.starts_with("vaapi")
        || text.contains("hardware decoding")
        || text.contains("hwdec")
        || text.contains("vaapi")
}

#[cfg(test)]
mod tests {
    use super::mpv_log_is_debug;

    #[test]
    fn forwards_hwdec_and_video_decoder_logs_at_debug() {
        assert!(mpv_log_is_debug("hwdec", "Using hardware decoding (vaapi)"));
        assert!(mpv_log_is_debug("vd", "Using decoder: h264"));
    }

    #[test]
    fn forwards_decoder_selection_reported_by_cplayer_at_debug() {
        assert!(mpv_log_is_debug(
            "cplayer",
            "Using hardware decoding (vaapi)."
        ));
        assert!(mpv_log_is_debug("cplayer", "hwdec: no"));
    }

    #[test]
    fn keeps_unrelated_mpv_debug_noise_at_trace() {
        assert!(!mpv_log_is_debug("cplayer", "starting playback"));
    }

    use super::{POSTER_DISSOLVE, cover_uv, dip_alpha, poster_alpha, progress};
    use std::time::{Duration, Instant};

    #[test]
    fn the_poster_is_only_drawn_before_the_first_video_frame_and_its_dissolve() {
        let now = Instant::now();
        assert_eq!(poster_alpha(false, None, now), Some(1.0));
        let start = now;
        assert_eq!(poster_alpha(true, Some(start), start), Some(1.0));
        let mid = poster_alpha(true, Some(start), start + POSTER_DISSOLVE / 2);
        assert!((mid.unwrap_or(-1.0) - 0.5).abs() < 0.05, "mid was {mid:?}");
        assert_eq!(
            poster_alpha(true, Some(start), start + POSTER_DISSOLVE),
            None
        );
        // A stale poster texture after the first frame is never drawn again:
        // this is what a replay or a switch would otherwise flash.
        assert_eq!(poster_alpha(true, None, now + Duration::from_secs(5)), None);
    }

    #[test]
    fn cover_uv_crops_the_wide_side_and_never_letterboxes() {
        // Source wider than the target: fit height, crop the sides.
        let uv = cover_uv(2.0, 1.0);
        assert!((uv[0] - 0.5).abs() < 1e-6, "scale_x was {}", uv[0]);
        assert!((uv[1] - 1.0).abs() < 1e-6, "scale_y was {}", uv[1]);
        assert!((uv[2] - 0.25).abs() < 1e-6, "offset_x was {}", uv[2]);
        assert!(uv[3].abs() < 1e-6);

        // Source narrower than the target: fit width, crop top and bottom.
        let uv = cover_uv(1.0, 2.0);
        assert!((uv[0] - 1.0).abs() < 1e-6);
        assert!((uv[1] - 0.5).abs() < 1e-6);
        assert!(uv[2].abs() < 1e-6);
        assert!((uv[3] - 0.25).abs() < 1e-6);

        // Equal aspects: the whole texture.
        assert_eq!(cover_uv(16.0 / 9.0, 16.0 / 9.0), [1.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn the_dip_is_a_triangle_through_the_gradient() {
        let d = Duration::from_millis(350);
        assert_eq!(dip_alpha(Duration::ZERO, d), 0.0);
        assert!((dip_alpha(Duration::from_millis(175), d) - 1.0).abs() < 1e-6);
        assert_eq!(dip_alpha(d, d), 0.0);
        assert_eq!(dip_alpha(Duration::from_secs(10), d), 0.0);
        // A zero-length dip must not divide by zero.
        assert_eq!(dip_alpha(Duration::from_millis(1), Duration::ZERO), 0.0);
    }

    #[test]
    fn fade_progress_is_clamped_and_zero_length_is_instant() {
        let start = Instant::now();
        assert_eq!(progress(start, start, Duration::from_millis(150)), 0.0);
        let half = progress(
            start + Duration::from_millis(75),
            start,
            Duration::from_millis(150),
        );
        assert!((half - 0.5).abs() < 1e-6);
        assert_eq!(
            progress(
                start + Duration::from_secs(5),
                start,
                Duration::from_millis(150)
            ),
            1.0
        );
        assert_eq!(progress(start, start, Duration::ZERO), 1.0);
    }
}
