//! One `libmpv2` handle, its render context and the shared video FBO
//! (`docs/ARCHITECTURE.md` section 5).
//!
//! Threading: the mpv wakeup/update callbacks only ping one eventfd. Every mpv
//! and GL call happens on the render thread (the main loop), with the shared
//! EGL context current. mpv renders into one FBO texture that every output
//! samples cover-fitted, so two outputs always show the same frame.
//!
//! mpv is locked down (`config=no`, `load-scripts=no`, `ytdl=no`, no terminal,
//! no input bindings, no OSC): the greeter plays the file it is told to play.
//! Every failure is a value: a broken video, a broken poster or a broken mpv
//! just means the gradient stays (fail open).

use std::ffi::c_void;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use libmpv2::events::Event;
use libmpv2::render::{
    OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType, mpv_render_update,
};
use libmpv2::{EndFileReason, Mpv, mpv_end_file_reason};
use qgreet_proto::poster::{self, Poster};
use rustix::event::{EventfdFlags, eventfd};

use crate::audio::Audio;
use crate::gl::{Gl, GlError, TextureRef, VideoFbo};

/// Poster width (`docs/ARCHITECTURE.md` 5b): 640 px, aspect preserved.
pub(crate) const POSTER_WIDTH: u32 = 640;
/// Poster fade-in/out when the live video replaces it (5b).
pub(crate) const POSTER_DISSOLVE: Duration = Duration::from_millis(150);
/// No decoded frame for this long while playing means the decoder is stuck.
pub(crate) const STALL: Duration = Duration::from_secs(4);

#[derive(Debug, thiserror::Error)]
pub(crate) enum VideoError {
    #[error("mpv: {0}")]
    Mpv(String),
    #[error("GL: {0}")]
    Gl(#[from] GlError),
    #[error("eventfd: {0}")]
    EventFd(#[from] rustix::io::Errno),
}

impl From<libmpv2::Error> for VideoError {
    fn from(error: libmpv2::Error) -> Self {
        Self::Mpv(error.to_string())
    }
}

/// What the renderer must tell the supervisor after servicing mpv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VideoMsg {
    Started(u64),
    Ended(u64),
    Failed(u64, String),
}

/// One service pass: messages for the supervisor, and whether a new frame was
/// rendered into the shared FBO (so the panes must be redrawn).
#[derive(Debug, Default)]
pub(crate) struct Service {
    pub messages: Vec<VideoMsg>,
    pub drew_frame: bool,
}

/// The eventfd mpv pings from its own threads. Writing is lock-free; the render
/// thread drains it through calloop.
#[derive(Debug, Clone)]
pub(crate) struct Wakeup {
    fd: Arc<OwnedFd>,
}

impl Wakeup {
    fn new() -> Result<Self, rustix::io::Errno> {
        let fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        Ok(Self { fd: Arc::new(fd) })
    }

    /// Called from mpv's update/wakeup callbacks: notification only.
    fn notify(&self) {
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
    mpv: &'static Mpv,
    render: RenderContext<'static>,
    wakeup: Wakeup,
    /// The shared texture mpv draws into, recreated when the video size changes.
    fbo: Option<VideoFbo>,
    dims_dirty: bool,
    /// A frame was rendered for the current file (texture is not garbage).
    has_frame: bool,
    /// Current `play` serial, echoed in every message.
    serial: u64,
    /// The `loop-file` value we last wrote (property writes can block, and the
    /// supervisor uses one playback count for every video).
    loop_file_value: Option<String>,
    current_path: Option<String>,
    /// The preloaded playlist entry that will auto-advance when this file ends.
    preloaded: Option<String>,
    /// The current file ended; the next `play` may adopt the preloaded file.
    ended: bool,
    /// mpv auto-advanced to `current_path` after the previous file ended.
    auto_advanced: bool,
    /// A `play` load is in flight; the next playback restart is its `started`.
    expect_started: bool,
    started: bool,
    playing: bool,
    failed: bool,
    last_progress: Instant,
    capture_dest: Option<PathBuf>,
    capture: Option<Capture>,
    service_tick: u64,
    /// Monotonic count of frames mpv actually rendered, used to decide when the
    /// blurred card must be recomputed. Never reset, so a new video cannot
    /// collide with a cached blur from the previous one.
    frame_count: u64,
    audio: Audio,
    audio_allowed: bool,
    dry_volume: bool,
    /// The `ao` driver currently requested (mpv property writes block, so only
    /// write it when it actually changes).
    ao_driver: &'static str,
    last_volume: f32,
    last_mute: bool,
    cache_dir: Option<PathBuf>,
    hwdec_logged: bool,
}

impl std::fmt::Debug for Video {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Video")
            .field("serial", &self.serial)
            .field("playing", &self.playing)
            .field("started", &self.started)
            .field("has_fbo", &self.fbo.is_some())
            .finish_non_exhaustive()
    }
}

/// `get_proc_address` for mpv's render context: glutin's EGL display is the
/// authority, and the share context is current while mpv initialises.
fn get_proc_address(display: &&'static glutin::display::Display, name: &str) -> *mut c_void {
    crate::gl::proc_address(display, name)
}

impl Video {
    /// Create the single mpv handle and its render context. The render context
    /// is created with the surfaceless share context current, so every output
    /// context in the share group can sample its FBO.
    pub(crate) fn new(
        gl: &mut Gl,
        display_ptr: *mut c_void,
        cache_dir: Option<PathBuf>,
    ) -> Result<Self, VideoError> {
        let wakeup = Wakeup::new()?;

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
            init.set_option("hwdec", "auto-safe")?;
            // libmpv otherwise blocks inside `render` until the frame's display
            // time, which double-throttles the UI to the video rate. The frame
            // callbacks are the only clock here; audio is never synced.
            init.set_option("video-timing-offset", 0.0)?;
            init.set_option("audio-display", false)?;
            init.set_option("ao", "null")?;
            init.set_option("mute", true)?;
            init.set_option("volume", 0i64)?;
            Ok(())
        })?;

        // The callbacks may only notify; they run on arbitrary mpv threads.
        let notify = wakeup.clone();
        mpv.set_wakeup_callback(move || notify.notify());

        // mpv explains decoder selection in its own log. libmpv2 exposes the
        // event but not `mpv_request_log_messages`, so this one call goes
        // through the sys crate.
        // SAFETY: `mpv.ctx` is the live handle owned by `mpv` until process
        // exit, and `c"debug"` is a valid NUL-terminated string.
        let requested =
            unsafe { libmpv2_sys::mpv_request_log_messages(mpv.ctx.as_ptr(), c"debug".as_ptr()) };
        tracing::debug!(code = requested, "requested mpv debug log messages");

        // The render context borrows the handle for the process lifetime. The
        // greeter is a one-shot process and the supervisor kills the group on
        // exit, so leaking the handle is the honest lifetime (and lets the
        // render context be `'static` without a self-referential struct).
        let mpv: &'static Mpv = Box::leak(Box::new(mpv));
        let display = gl.display();
        let render = gl.with_share_current(|_| {
            mpv.create_render_context([
                RenderParam::ApiType(RenderParamApiType::OpenGl),
                RenderParam::InitParams(OpenGLInitParams {
                    get_proc_address,
                    ctx: display,
                }),
                // VAAPI/EGL zero-copy interop needs the live wl_display.
                RenderParam::WaylandDisplay(display_ptr),
            ])
        })??;
        let notify = wakeup.clone();
        let mut render = render;
        render.set_update_callback(move || notify.notify());

        tracing::info!("mpv initialised");
        tracing::debug!(width = 1280, height = 720, "video FBO prewarmed");
        Ok(Self {
            mpv,
            render,
            wakeup,
            fbo: Some(gl.create_video_fbo(1280, 720)?),
            dims_dirty: true,
            has_frame: false,
            serial: 0,
            loop_file_value: None,
            current_path: None,
            preloaded: None,
            ended: false,
            auto_advanced: false,
            expect_started: false,
            started: false,
            playing: false,
            failed: false,
            last_progress: Instant::now(),
            capture_dest: None,
            capture: None,
            service_tick: 0,
            frame_count: 0,
            audio: Audio::new(),
            audio_allowed: false,
            dry_volume: std::env::var_os("QGREET_DRY_VOLUME").is_some(),
            ao_driver: "null",
            last_volume: 0.0,
            last_mute: true,
            cache_dir,
            hwdec_logged: false,
        })
    }

    pub(crate) fn wakeup(&self) -> &Wakeup {
        &self.wakeup
    }

    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// The file the title should describe, or `None` after a playback failure
    /// (the gradient is showing, so there is no video to name).
    pub(crate) fn title_source(&self) -> Option<&str> {
        if self.failed {
            None
        } else {
            self.current_path.as_deref()
        }
    }

    /// How many frames mpv has rendered since startup (monotonic).
    pub(crate) fn frame_count(&self) -> u64 {
        self.frame_count
    }

    /// The cover-fit texture for the panes, once a frame exists.
    pub(crate) fn texture(&self) -> Option<TextureRef> {
        if !self.has_frame || self.failed {
            return None;
        }
        self.fbo.as_ref().map(|fbo| TextureRef {
            texture: fbo.texture(),
            aspect: fbo.aspect(),
        })
    }

    /// `hwdec` comes from the config; mpv applies it to the next file.
    pub(crate) fn set_hwdec(&self, hwdec: &str) {
        if let Err(error) = self.mpv.set_property("hwdec", hwdec.to_owned()) {
            tracing::warn!(%error, hwdec, "mpv rejected the hwdec setting");
        }
    }

    /// Standalone dev/tests only: libmpv's temporal dither makes two
    /// presentations of the same still frame differ by a few LSB, and the M5
    /// pixel tests compare runs frame for frame. The supervisor-driven greeter
    /// keeps mpv's default dithering.
    pub(crate) fn disable_dither(&self) {
        if let Err(error) = self.mpv.set_property("dither-depth", "no".to_owned()) {
            tracing::warn!(%error, "mpv rejected dither-depth=no");
        }
        if let Err(error) = self.mpv.set_property("temporal-dither", false) {
            tracing::warn!(%error, "mpv rejected temporal-dither=no");
        }
    }

    /// The config gate. Audio is only ever opened when the supervisor both
    /// allows it and sends `audio { enabled: true }`.
    pub(crate) fn set_audio_allowed(&mut self, allowed: bool) {
        self.audio_allowed = allowed;
        if !allowed || self.dry_volume {
            self.set_ao("null");
        }
    }

    /// Apply `SupervisorMsg::Audio`; the ramp runs even with `ao=null` so the
    /// logic is exercised without making a sound.
    pub(crate) fn set_audio_enabled(&mut self, enabled: bool, now: Instant) {
        if enabled && self.audio_allowed && !self.dry_volume {
            self.set_ao("auto");
            // `ao` only takes effect on the next audio init; reload it so the
            // gate opens on the already-playing video.
            if let Err(error) = self.mpv.command("ao-reload", &[]) {
                tracing::debug!(%error, "mpv could not reload the audio output");
            }
        }
        self.audio.set_enabled(enabled, now);
        self.push_audio();
    }

    /// Start `serial`, replacing whatever plays now. `next` is preloaded as the
    /// second playlist entry for a gapless hand-over.
    pub(crate) fn play(
        &mut self,
        serial: u64,
        path: &str,
        loops: u32,
        next: Option<&str>,
        now: Instant,
    ) -> Result<Option<VideoMsg>, VideoError> {
        // After the previous file ended, mpv auto-advanced to the preloaded
        // entry. Adopting it (instead of reloading) is what makes the hand-over
        // gapless: the supervisor's `play` lands while it is already decoding.
        let adopt = self.auto_advanced && self.current_path.as_deref() == Some(path);

        self.serial = serial;
        self.ended = false;
        self.failed = false;
        self.expect_started = !adopt;
        self.playing = true;
        self.started = adopt;
        self.auto_advanced = false;
        self.current_path = Some(path.to_owned());
        self.preloaded = next.map(str::to_owned);
        self.capture_dest = None;
        self.capture = None;
        self.last_progress = now;
        let value = loop_file(loops);
        if self.loop_file_value.as_deref() != Some(value.as_str()) {
            self.mpv.set_property("loop-file", value.clone())?;
            self.loop_file_value = Some(value);
        }

        if adopt {
            tracing::debug!(serial, %path, "adopting the preloaded video (gapless)");
            if let Some(next) = next {
                self.mpv.command("loadfile", &[next, "append"])?;
            }
            return Ok(Some(VideoMsg::Started(serial)));
        }

        // The old FBO is reused when the new video has the same size (mpv
        // overwrites it); `ensure_fbo` recreates and frees it otherwise.
        self.has_frame = false;
        self.dims_dirty = true;
        self.hwdec_logged = false;
        self.mpv.command("loadfile", &[path, "replace"])?;
        if let Some(next) = next {
            self.mpv.command("loadfile", &[next, "append"])?;
        }
        Ok(None)
    }

    /// Stop playback and release the FBO (used when the greeter exits).
    pub(crate) fn shutdown(&mut self) {
        if let Err(error) = self.mpv.command("stop", &[]) {
            tracing::debug!(%error, "cannot stop mpv");
        }
        self.playing = false;
    }

    /// Drain events, render a new mpv frame, run the watchdog, audio ramp and
    /// poster capture. Returns the messages the supervisor must receive.
    pub(crate) fn service(&mut self, gl: &mut Gl, now: Instant) -> Service {
        self.service_tick = self.service_tick.saturating_add(1);
        let mut service = Service::default();
        self.drain_events(now, &mut service.messages);
        tracing::trace!(messages = service.messages.len(), "mpv events drained");

        match self.render_frame(gl, now) {
            Ok(drew) => {
                service.drew_frame = drew;
                if drew {
                    self.frame_count = self.frame_count.saturating_add(1);
                }
            }
            Err(error) => {
                tracing::error!(%error, "mpv render failed; falling back to the gradient");
                service.messages.push(VideoMsg::Failed(
                    self.serial,
                    format!("mpv render failed: {error}"),
                ));
                self.fail_playback();
            }
        }
        tracing::trace!(drew = service.drew_frame, "mpv frame step done");

        self.finish_capture(gl);
        self.watchdog(now, &mut service.messages);
        self.tick_audio(now);
        service
    }

    fn drain_events(&mut self, now: Instant, messages: &mut Vec<VideoMsg>) {
        while let Some(event) = self.mpv.wait_event(0.0) {
            match event {
                Ok(Event::StartFile) => {
                    // With `next` appended, mpv advances on its own at EOF.
                    // That entry is now the current file; the supervisor's
                    // `play` for it will adopt it instead of reloading.
                    if self.ended
                        && !self.playing
                        && let Some(path) = self.preloaded.take()
                    {
                        tracing::debug!(%path, "mpv auto-advanced to the preloaded video");
                        self.current_path = Some(path);
                        self.auto_advanced = true;
                    }
                    self.last_progress = now;
                }
                Ok(Event::FileLoaded) | Ok(Event::VideoReconfig) => {
                    self.dims_dirty = true;
                    self.last_progress = now;
                }
                Ok(Event::PlaybackRestart) => {
                    self.last_progress = now;
                    if self.expect_started && !self.started {
                        self.started = true;
                        self.expect_started = false;
                        self.plan_capture();
                        self.log_hwdec();
                        messages.push(VideoMsg::Started(self.serial));
                    }
                }
                Ok(Event::EndFile(reason)) => self.end_file(reason, messages),
                Ok(Event::LogMessage {
                    prefix,
                    level,
                    text,
                    log_level,
                }) => {
                    if mpv_log_is_debug(prefix, text) {
                        tracing::debug!(prefix, level, ?log_level, text, "mpv log");
                    } else {
                        tracing::trace!(prefix, level, text, "mpv log");
                    }
                }
                Ok(Event::Shutdown) => {
                    tracing::debug!("mpv shut down");
                }
                Ok(other) => {
                    tracing::trace!(event = ?other, "mpv event");
                }
                Err(error) => {
                    // libmpv2 turns an `MPV_EVENT_END_FILE` carrying an error
                    // (e.g. `-17`, unknown format) into `Err` instead of an
                    // `EndFile` event. While playing, that is a media failure,
                    // not a transient hiccup; skipping it would stall the
                    // supervisor on a broken file forever.
                    tracing::warn!(%error, "mpv event error");
                    self.report_failed(format!("mpv event error: {error}"), messages);
                }
            }
        }
    }

    fn end_file(&mut self, reason: EndFileReason, messages: &mut Vec<VideoMsg>) {
        match reason {
            mpv_end_file_reason::Eof => {
                if self.playing && self.started {
                    self.playing = false;
                    self.started = false;
                    self.ended = true;
                    tracing::info!(serial = self.serial, "video ended");
                    messages.push(VideoMsg::Ended(self.serial));
                }
            }
            // A new loadfile stopped the previous file; that is the normal
            // replacement path, not an error.
            mpv_end_file_reason::Stop | mpv_end_file_reason::Quit => {}
            other => {
                let reason = if other == mpv_end_file_reason::Error {
                    "mpv could not decode the file".to_owned()
                } else {
                    format!("mpv end-file reason {other}")
                };
                self.report_failed(reason, messages);
            }
        }
    }

    /// A media failure is reported once, only while a video is playing; a stray
    /// error outside playback is ignored. The supervisor then marks the file bad
    /// and advances, so one broken item cannot stall the playlist.
    fn report_failed(&mut self, reason: String, messages: &mut Vec<VideoMsg>) {
        if !event_error_fails_video(self.playing) {
            return;
        }
        tracing::warn!(serial = self.serial, %reason, "video failed");
        messages.push(VideoMsg::Failed(self.serial, reason));
        self.fail_playback();
    }

    pub(crate) fn fail_playback(&mut self) {
        self.playing = false;
        self.started = false;
        self.failed = true;
        if let Err(error) = self.mpv.command("stop", &[]) {
            tracing::debug!(%error, "cannot stop mpv");
        }
    }

    fn log_hwdec(&mut self) {
        if self.hwdec_logged {
            return;
        }
        self.hwdec_logged = true;
        match self.mpv.get_property::<String>("hwdec-current") {
            Ok(current) => tracing::info!(hwdec = %current, "video decoding"),
            Err(error) => tracing::debug!(%error, "hwdec-current is not available"),
        }
    }

    /// `MPV_RENDER_UPDATE_FRAME` means "render now": mpv has a new frame (or
    /// asks for a redraw). Everything stays on the render thread.
    fn render_frame(&mut self, gl: &mut Gl, now: Instant) -> Result<bool, VideoError> {
        let flags = self.render.update()?;
        if flags & mpv_render_update::Frame == 0 || !self.playing {
            return Ok(false);
        }
        self.ensure_fbo(gl)?;
        let Some(fbo) = self.fbo.as_ref() else {
            return Ok(false);
        };
        let (fbo_id, width, height) = (fbo.fbo(), fbo.width(), fbo.height());
        gl.with_share_current(|_| {
            self.render
                .render::<c_void>(fbo_id, width as i32, height as i32, true)
        })??;
        self.has_frame = true;
        self.last_progress = now;
        self.begin_capture(gl);
        Ok(true)
    }

    fn ensure_fbo(&mut self, gl: &mut Gl) -> Result<(), VideoError> {
        if !self.dims_dirty && self.fbo.is_some() {
            return Ok(());
        }
        let width = self
            .mpv
            .get_property::<i64>("dwidth")
            .unwrap_or_default()
            .max(0) as u32;
        let height = self
            .mpv
            .get_property::<i64>("dheight")
            .unwrap_or_default()
            .max(0) as u32;
        let (width, height) = if width > 0 && height > 0 {
            (width, height)
        } else {
            (1280, 720)
        };
        if self
            .fbo
            .as_ref()
            .is_some_and(|fbo| fbo.width() == width && fbo.height() == height)
        {
            self.dims_dirty = false;
            return Ok(());
        }
        if let Some(old) = self.fbo.take() {
            gl.delete_video_fbo(old);
        }
        self.fbo = Some(gl.create_video_fbo(width, height)?);
        self.dims_dirty = false;
        tracing::debug!(width, height, "video FBO created");
        Ok(())
    }

    fn watchdog(&mut self, now: Instant, messages: &mut Vec<VideoMsg>) {
        if self.playing && self.started && stall_expired(self.last_progress, now) {
            tracing::warn!(
                serial = self.serial,
                "no video frames for 4 s; failing the video"
            );
            messages.push(VideoMsg::Failed(
                self.serial,
                "no video frames for 4 s".to_owned(),
            ));
            self.fail_playback();
        }
    }

    fn tick_audio(&mut self, now: Instant) {
        if let Some(volume) = self.audio.tick(now) {
            self.push_audio_with(volume);
        }
        if self.audio.is_muted() && !self.audio_allowed {
            // Nothing can play; keep the device closed.
            self.set_ao("null");
        }
    }

    fn push_audio(&mut self) {
        let volume = self.audio.volume_at(Instant::now());
        self.push_audio_with(volume);
    }

    fn push_audio_with(&mut self, volume: f32) {
        let mute = self.audio.is_muted();
        if (volume - self.last_volume).abs() > f32::EPSILON {
            if let Err(error) = self.mpv.set_property("volume", f64::from(volume)) {
                tracing::debug!(%error, "mpv rejected the volume");
            }
            self.last_volume = volume;
            tracing::trace!(volume, "audio volume");
        }
        if mute != self.last_mute {
            if let Err(error) = self.mpv.set_property("mute", mute) {
                tracing::debug!(%error, "mpv rejected the mute state");
            }
            self.last_mute = mute;
            tracing::debug!(mute, volume, "audio gate");
        }
    }

    fn set_ao(&mut self, driver: &'static str) {
        if self.ao_driver == driver {
            return;
        }
        self.ao_driver = driver;
        if let Err(error) = self.mpv.set_property("ao", driver.to_owned()) {
            tracing::debug!(%error, driver, "mpv rejected the audio output");
        }
    }

    /// A poster is captured on the first frame of a video that has none.
    fn plan_capture(&mut self) {
        let Some(cache_dir) = self.cache_dir.as_ref() else {
            return;
        };
        let Some(path) = self.current_path.as_deref() else {
            return;
        };
        let Ok(key) = poster::video_key(Path::new(path)) else {
            tracing::debug!(path, "cannot key the poster (metadata unavailable)");
            return;
        };
        let dest = cache_dir.join(format!("{key}.poster"));
        if dest.is_file() {
            return;
        }
        self.capture_dest = Some(dest);
    }

    fn begin_capture(&mut self, gl: &mut Gl) {
        if self.capture.is_some() {
            return;
        }
        let Some(path) = self.capture_dest.take() else {
            return;
        };
        let Some(fbo) = self.fbo.as_ref() else {
            return;
        };
        let width = fbo.width().clamp(1, POSTER_WIDTH);
        let height =
            ((u64::from(fbo.height()) * u64::from(width)) / u64::from(fbo.width())).max(1) as u32;
        let bytes = width as usize * height as usize * 4;
        let target = match gl.create_target(width, height) {
            Ok((fbo, texture)) => (fbo, texture),
            Err(error) => {
                tracing::warn!(%error, "cannot create the poster readback target");
                return;
            }
        };
        let pbo = match gl.create_pbo(bytes) {
            Ok(pbo) => pbo,
            Err(error) => {
                tracing::warn!(%error, "cannot create the poster readback buffer");
                let (fbo, texture) = target;
                gl.delete_target(fbo, texture);
                return;
            }
        };
        let (target_fbo, texture) = target;
        let source = self.fbo.as_ref();
        let result = source.map_or(Ok(()), |source| {
            gl.blit(source, target_fbo, width, height)
                .and_then(|()| gl.read_to_pbo(target_fbo, width, height, pbo))
        });
        if let Err(error) = result {
            tracing::warn!(%error, "cannot start the poster readback");
            gl.delete_pbo(pbo);
            gl.delete_target(target_fbo, texture);
            return;
        }
        self.capture = Some(Capture {
            path,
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

    fn discard_capture(&mut self, gl: &mut Gl) {
        if let Some(capture) = self.capture.take() {
            gl.delete_fence(capture.fence);
            gl.delete_pbo(capture.pbo);
            gl.delete_target(capture.target, capture.texture);
        }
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
fn loop_file(loops: u32) -> String {
    match loops {
        0 => "inf".to_owned(),
        1 => "no".to_owned(),
        loops => (loops - 1).to_string(),
    }
}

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

fn stall_expired(last_progress: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_progress) >= STALL
}

/// An `mpv_wait_event` error is a media failure only while a video is playing;
/// outside playback it is a stray reply and must not fail anything.
fn event_error_fails_video(playing: bool) -> bool {
    playing
}

/// Fade progress in `[0, 1]` for an animation that started at `started`.
pub(crate) fn progress(now: Instant, started: Instant, total: Duration) -> f32 {
    if total.is_zero() {
        return 1.0;
    }
    (now.saturating_duration_since(started).as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0)
}

/// mpv log namespaces that explain why a decoder was or was not selected.
/// Everything else stays at trace: mpv's debug log is very chatty.
fn mpv_log_is_debug(prefix: &str, text: &str) -> bool {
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

    use super::{cover_uv, dip_alpha, event_error_fails_video, loop_file, progress, stall_expired};
    use std::time::{Duration, Instant};

    #[test]
    fn an_mpv_event_error_fails_only_a_playing_video() {
        // `wait_event` surfaces `EndFile` with an error (e.g. an unknown
        // format) as `Err`; while playing that must end the video so the
        // supervisor can skip it, but a stray error outside playback must not.
        assert!(event_error_fails_video(true));
        assert!(!event_error_fails_video(false));
    }

    #[test]
    fn loop_file_maps_the_play_count_to_mpv_semantics() {
        // `loops` counts total plays: 3 plays = 2 extra loops.
        assert_eq!(loop_file(1), "no");
        assert_eq!(loop_file(2), "1");
        assert_eq!(loop_file(3), "2");
        assert_eq!(loop_file(0), "inf");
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
    fn the_stall_watchdog_needs_four_seconds_without_progress() {
        let start = Instant::now();
        assert!(!stall_expired(start, start + Duration::from_millis(3999)));
        assert!(stall_expired(start, start + Duration::from_secs(4)));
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
