//! Wayland connection, outputs, layer surfaces / dev window, seat and cursor
//! (`docs/ARCHITECTURE.md` section 5). `calloop` drives the connection from
//! `main`.
//!
//! Fail-open rules: a missing compositor, a dead connection or an empty output
//! list never traps the user; only "this host can never work" (no layer-shell,
//! no EGL, protocol mismatch) exits with `EXIT_NO_RETRY`.

use std::ffi::c_void;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    delegate_dispatch2, delegate_registry,
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym},
        pointer::{BTN_LEFT, PointerEvent, PointerEventKind, PointerHandler},
        touch::TouchHandler,
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface, wl_touch},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::{self, WpViewporter},
};

use qgreet_proto::{Monitors, RendererMsg, SupervisorMsg, exit, poster::Poster};

use crate::cli;
use crate::faults::{self, Fault};
use crate::frame_stats::{FrameStats, Reasons};
use crate::gl::{Frame, Gl, GlError, Scene, SurfaceGl, TextureRef};
use crate::ipc::Ipc;
use crate::startup;
use crate::video::{self, Video, VideoMsg};

/// How long the greeter waits for any input capability before failing open.
const NO_INPUT_GRACE: Duration = Duration::from_secs(5);
/// Heartbeat period (`docs/PROTOCOL.md`: every 1 s).
const HEARTBEAT: Duration = Duration::from_secs(1);
/// Fallback size when neither a configure nor an output tells us the size.
const FALLBACK_SIZE: (u32, u32) = (1280, 720);
/// Largest dev window created with `--windowed`.
const MAX_WINDOW: (u32, u32) = (1280, 720);
/// How long the unlock exit path waits for `unlocked` to leave the socket
/// (`PROTOCOL.md`: a close without it is a crash to the supervisor).
const UNLOCK_FLUSH: Duration = Duration::from_millis(100);
/// Main-loop tick: audio ramps, the dip, the poster dissolve and the watchdog.
const TICK: Duration = Duration::from_millis(16);
/// If no frame callback arrives this long after the last present, draw anyway
/// and re-arm: a compositor may stop callbacks for an occluded surface, and
/// the card must not freeze when it becomes visible again.
const CALLBACK_STALL: Duration = Duration::from_millis(200);
/// How long the first live video must hold before a lazy slot-1 warm-up is even
/// considered (the design's 0.5 s lower bound; see
/// `docs/superpowers/specs/2026-12-05-startup-critical-path-design.md`). This is
/// a safety floor for a very short clip, not the trigger: the worker decides
/// when the second player is *needed* (within `SLOT1_PRELOAD_LEAD_MS` of the
/// clip's end). Creating it only then keeps a second mpv init and render-context
/// creation out of slot 0's first decode and out of the first seconds of
/// playback.
const WARM_SLOT1_FLOOR: Duration = Duration::from_millis(500);
/// When to start the off-thread card-text prewarm at the latest. The prewarm
/// waits for the first live video frame so its CPU burst cannot compete with
/// mpv's startup (measured to push a startup frame past the two-interval
/// bound); a missing or slow video still starts it by this time so the entrance
/// deadline never finds the card un-prewarmed. The first live frame normally
/// arrives well before this.
const PREWARM_START_DELAY: Duration = Duration::from_millis(1000);

/// Why the renderer leaves its event loop. Only `NoLayerShell`, `NoEgl` and
/// `ProtocolMismatch` are `EXIT_NO_RETRY`; everything else is a clean exit
/// (fail open, `docs/PROTOCOL.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    /// A key unlocked; `unlocked` was sent.
    Unlocked,
    /// The supervisor sent `quit` after accepting our `hello`.
    Quit,
    /// The supervisor closed the socket: it is gone, so we are too.
    SupervisorGone,
    /// The compositor closed the connection.
    CompositorGone,
    /// No seat offered keyboard, pointer or touch within the grace period.
    NoInput,
    /// The layer-shell global is missing, so this can never work here.
    NoLayerShell,
    /// EGL/GL could not be initialised, so this can never work here.
    NoEgl,
    /// A live surface failed to draw (lost context): restart us, the greeter
    /// must not end with no desktop behind it.
    RenderFailed,
    /// `hello.protocol` was rejected; the supervisor sent `quit` before `config`.
    ProtocolMismatch,
}

impl Exit {
    pub(crate) fn code(self) -> i32 {
        match self {
            Exit::NoLayerShell | Exit::NoEgl | Exit::ProtocolMismatch => exit::NO_RETRY,
            Exit::Unlocked
            | Exit::Quit
            | Exit::SupervisorGone
            | Exit::CompositorGone
            | Exit::NoInput => exit::CLEAN,
            // Crash code: `qgreetd` restarts the renderer with backoff.
            Exit::RenderFailed => 70,
        }
    }
}

/// Setup failed: either fail open now, or exit with a specific code.
enum Setup {
    Clean,
    Exit(Exit),
}

impl Setup {
    fn code(self) -> i32 {
        match self {
            Setup::Clean => exit::CLEAN,
            Setup::Exit(exit) => exit.code(),
        }
    }
}

enum PaneSurface {
    Layer(LayerSurface),
    Xdg(Window),
}

impl std::fmt::Debug for PaneSurface {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PaneSurface::Layer(_) => formatter.write_str("Layer"),
            PaneSurface::Xdg(_) => formatter.write_str("Xdg"),
        }
    }
}

/// One drawn surface: a layer-shell overlay or the dev window.
struct Pane {
    kind: PaneSurface,
    output: Option<wl_output::WlOutput>,
    gl: Option<SurfaceGl>,
    /// Size used when the compositor's configure says "you choose".
    fallback: (u32, u32),
    /// The last logical (surface) size the compositor configured.
    size: (u32, u32),
    /// Physical pixels per logical pixel: `wp_fractional_scale_v1`'s preferred
    /// scale, else the output's integer scale, else 1.
    scale: f32,
    /// `wp_viewport` for this surface when the compositor has viewporter: it
    /// maps the native-resolution buffer back onto the logical surface size.
    viewport: Option<WpViewport>,
    /// `wp_fractional_scale_v1` for this surface, kept so its
    /// `preferred_scale` events can be matched back to this pane.
    fractional: Option<WpFractionalScaleV1>,
    /// The (logical width, height, scale) the whole-surface opaque region was
    /// last set for; just enough to avoid a request per frame.
    opaque: Option<(u32, u32, f32)>,
    /// When this pane last presented a frame (per-output frame timing).
    last_present: Instant,
    /// A `wl_surface.frame` callback is in flight; do not draw until it fires.
    callback_armed: bool,
    /// The armed callback fired: this pane is due to draw on the next tick.
    frame_ready: bool,
    /// The compositor has sent this surface's initial configure. A buffer must
    /// not be attached before then: the layer-shell and xdg-shell protocols both
    /// make attaching before the first configure (ack) a protocol error, and the
    /// compositor closes the connection. `add_pane` creates the surface and
    /// commits it empty to ask for the configure; the first real draw waits here.
    configured: bool,
    /// The surface has committed at least one frame. Until it has, every draw
    /// is the clean solid dark swap: no gradient, media or UI.
    first_committed: bool,
}

impl std::fmt::Debug for Pane {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Pane")
            .field("kind", &self.kind)
            .field("has_gl", &self.gl.is_some())
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

impl PaneSurface {
    fn wl_surface(&self) -> &wl_surface::WlSurface {
        match self {
            PaneSurface::Layer(layer) => layer.wl_surface(),
            PaneSurface::Xdg(window) => window.wl_surface(),
        }
    }
}

impl Pane {
    fn wl_surface(&self) -> &wl_surface::WlSurface {
        self.kind.wl_surface()
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        // `Drop::drop` runs before the fields, so taking `gl` here destroys the
        // EGL surface (which refers to this pane's wl_surface) while the
        // wl_surface is still alive, whatever the field order is.
        self.gl.take();
    }
}

/// How a pane's logical surface size maps onto its physical buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ScaleMode {
    /// Physical pixels per logical pixel.
    factor: f32,
    /// `wp_viewport` maps the buffer back onto the logical size (fractional).
    viewport: bool,
    /// `wl_surface.set_buffer_scale` for the integer fallback (always >= 1).
    buffer_scale: i32,
}

impl ScaleMode {
    /// No scaling protocol at all: one buffer pixel per logical pixel.
    const PLAIN: Self = Self {
        factor: 1.0,
        viewport: false,
        buffer_scale: 1,
    };

    /// The physical buffer size and the factor to lay the card out with.
    fn buffer(self, width: u32, height: u32) -> ((u32, u32), f32) {
        let factor = if self.factor.is_finite() && self.factor > 0.0 {
            self.factor
        } else {
            1.0
        };
        let physical = (
            (width as f32 * factor).round().max(1.0) as u32,
            (height as f32 * factor).round().max(1.0) as u32,
        );
        (physical, factor)
    }
}

impl Pane {
    /// Fractional scale through the viewport when both protocols are there;
    /// otherwise the output's integer scale through `set_buffer_scale`.
    fn scale_mode(&self) -> ScaleMode {
        if self.fractional.is_some() && self.viewport.is_some() {
            return ScaleMode {
                factor: self.scale,
                viewport: true,
                buffer_scale: 1,
            };
        }
        let integer = self.scale.round().max(1.0) as i32;
        ScaleMode {
            factor: integer as f32,
            viewport: false,
            buffer_scale: integer,
        }
    }
}

/// User data of the viewporter objects: neither interface has events, so the
/// marker only exists to give them a dispatch target.
#[derive(Debug, Clone, Copy)]
struct ViewporterData;

impl Dispatch2<WpFractionalScaleManagerV1, State> for ViewporterData {
    fn event(
        &self,
        _: &mut State,
        _: &WpFractionalScaleManagerV1,
        _event: wp_fractional_scale_manager_v1::Event,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch2<WpViewporter, State> for ViewporterData {
    fn event(
        &self,
        _: &mut State,
        _: &WpViewporter,
        _event: wp_viewporter::Event,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch2<WpViewport, State> for ViewporterData {
    fn event(
        &self,
        _: &mut State,
        _: &WpViewport,
        _event: wp_viewport::Event,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

/// User data of one `wp_fractional_scale_v1`: the surface it was created for,
/// so a `preferred_scale` event can be written to the matching pane.
#[derive(Debug, Clone)]
struct FractionalScaleData(wl_surface::WlSurface);

impl Dispatch2<WpFractionalScaleV1, State> for FractionalScaleData {
    fn event(
        &self,
        state: &mut State,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        // `preferred_scale` is 120ths of a logical pixel, e.g. 150 for 1.25.
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            let factor = scale as f32 / 120.0;
            if factor.is_finite()
                && factor > 0.0
                && let Some(pane) = state
                    .panes
                    .iter_mut()
                    .find(|pane| pane.wl_surface() == &self.0)
            {
                tracing::debug!(factor, "compositor preferred fractional scale");
                let changed = (pane.scale - factor).abs() > 0.01;
                pane.scale = factor;
                if changed {
                    pane.frame_ready = true;
                    state.prewarm_card();
                    state.prepare_titles();
                }
            }
        }
    }
}

/// Everything `init_gl` needs to bring EGL, mpv and the poster up, stashed by
/// `connect` and consumed once, when the compositor first has an output
/// (item 3). Deferring EGL until then is what keeps a boot-time greeter off
/// llvmpipe: niri advertises no output (and no usable render device) for the
/// first seconds, and creating EGL before that settles on the software driver.
struct Bootstrap {
    display_ptr: *mut c_void,
    cache_dir: Option<PathBuf>,
    prewarm: Option<video::MpvPrewarm>,
    first_video: Option<(String, u32)>,
    poster_path: Option<PathBuf>,
    /// Standalone dev path: mpv's dither is disabled for deterministic frames,
    /// but only once the handle exists (which may be after `connect`).
    disable_dither: bool,
}

pub(crate) struct State {
    registry: RegistryState,
    /// A clone of the live connection, kept only so the loop can ask it for a
    /// protocol error. `calloop` owns the other clone in its Wayland source,
    /// which swallows the error the wayland backend stores; polling this is the
    /// only reliable way to notice a dead connection.
    conn: Connection,
    outputs: OutputState,
    seats: SeatState,
    compositor: CompositorState,
    /// The event-queue handle panes need; cloned cheaply when a pane is added.
    qh: QueueHandle<State>,
    layer_shell: Option<LayerShell>,
    xdg_shell: Option<XdgShell>,
    gl: Option<Gl>,
    /// What EGL and mpv need, stashed until the compositor has an output to draw
    /// on (item 3). `connect` fills it; the first tick that sees an output
    /// consumes it in `init_gl`, so EGL never settles on llvmpipe before the
    /// compositor (and its GPU) is up.
    bootstrap: Option<Bootstrap>,
    ipc: Option<Ipc>,
    panes: Vec<Pane>,
    keyboards: Vec<wl_keyboard::WlKeyboard>,
    pointers: Vec<wl_pointer::WlPointer>,
    windowed: bool,
    /// Dev/evidence only (`--no-ui`): never build or draw the card scene.
    dev_no_ui: bool,
    /// Dev/evidence only (`--alpha-check` / `QGREET_ALPHA_CHECK=1`): read the
    /// default framebuffer alpha after each frame and log any opaque-window
    /// violation. Safe to leave off; only enabled by the alpha regression run.
    alpha_check: bool,
    fault: Option<Fault>,
    start: Instant,
    first_frame_sent: bool,
    first_video_frame_sent: bool,
    /// When the first live video frame was presented; the deferred slot-1
    /// warm-up cannot start before `WARM_SLOT1_FLOOR` after this.
    first_video_at: Option<Instant>,
    /// The deferred slot-1 warm-up request has been sent to the worker.
    warm_slot1_sent: bool,
    /// The supervisor's first `play`, held until the first swap is committed so
    /// decode does not compete with the compositor configure round-trip.
    pending_play: Option<(u64, String, u32, Option<String>)>,
    /// The protocol version we announced in `hello`; the supervisor's only
    /// mismatch signal is a plain `quit`, so this is how we recognise one.
    hello_protocol: u32,
    any_input: bool,
    input_deadline: Instant,
    next_heartbeat: Instant,
    /// Start creating panes for hot-plugged outputs once setup is finished.
    hotplug: bool,
    exit: Option<Exit>,
    /// The one mpv handle; `None` when mpv/EGL init failed (gradient stays).
    video: Option<Video>,
    /// The audio gate as last seen from the supervisor, retained across the
    /// deferred `Video` creation (`docs/FAILURES.md`: with a late output the
    /// `Config` and `Audio` messages arrive before mpv exists). `audio_allowed`
    /// mirrors the config's `audio` flag; `audio_gate` is the last
    /// `SupervisorMsg::Audio`.
    audio_allowed: bool,
    audio_gate: Option<bool>,
    /// The poster that belongs to the pre-picked first video, uploaded before
    /// the first frame (`docs/ARCHITECTURE.md` 5b).
    poster: Option<TextureRef>,
    /// When the first live video started; drives the 150 ms poster dissolve.
    poster_started: Option<Instant>,
    /// When the current video change started; drives the 350 ms entrance dip.
    dip: Option<Instant>,
    /// When a replacement's title fade started; the video crossfades, but the
    /// title still fades out over the dip so its texture swap stays invisible.
    title_dip: Option<Instant>,
    dip_ms: Duration,
    /// The physical size the card text was last prewarmed at (device pixels). A
    /// pane hidden before the entrance prewarms at the size the compositor
    /// actually gave it, so the first visible card frame does not rasterise
    /// every text run mid-animation.
    card_prewarmed: Option<(u32, u32)>,
    /// When the old title may be replaced at the dip midpoint. `None` once the
    /// swap has happened (or when there is no replacement to show).
    title_swap: Option<Instant>,
    /// Which outputs get a pane (`docs/CONFIG.md`). Starts as all and is
    /// replaced the first time the supervisor's config arrives.
    monitors: Monitors,
    /// Re-apply `monitors` after an output disappears; the removal handler runs
    /// before `OutputState` forgets the output, so it cannot reconcile itself.
    reconcile: bool,
    started_once: bool,
    /// The frosted-glass card: text cache and the config-driven strings.
    card: crate::ui::card::Card,
    /// Shapes the card's startup runs off the render thread (`ui::prewarm`).
    /// `None` if the thread could not start: the startup prewarm then falls back
    /// to the synchronous `prewarm_card` path, still after the first swap.
    prewarm: Option<crate::ui::prewarm::TextPrewarm>,
    /// The physical size and scale the off-thread prewarm was requested for, so
    /// a scale change re-requests and the completion check knows the target.
    prewarm_target: Option<((u32, u32), f32)>,
    /// Entry / drag / spring / unlock timing (`ui/animation.rs`).
    animation: crate::ui::animation::Animate,
    /// `wp_viewporter` when advertised: lets a fractional-scale buffer be
    /// mapped onto the logical surface size.
    viewporter: Option<WpViewporter>,
    /// `wp_fractional_scale_manager_v1` when advertised: tells each surface the
    /// compositor's preferred (possibly fractional) scale.
    fractional_scale: Option<WpFractionalScaleManagerV1>,
    /// `unlockThreshold`: drag distance that unlocks, as a fraction of the
    /// output height (`docs/CONFIG.md`).
    unlock_threshold: f64,
    /// Touch handles, kept alive so the drag events keep arriving.
    touches: Vec<wl_touch::WlTouch>,
    /// Set by an input handler; the next drawn frame is attributed to input.
    pending_input: bool,
    /// A video frame arrived since the last present; the next drawn frame is
    /// attributed to video.
    video_due: bool,
    /// Opt-in pacing instrumentation (`QGREET_FRAME_STATS=1`).
    stats: FrameStats,
    /// The last compositor frame-callback timestamp in ms (the compositor's
    /// monotonic clock, shared by pointer and touch event times).
    frame_clock_ms: Option<u32>,
    /// Milliseconds between the last two frame callbacks, from the compositor's
    /// own clock: shows whether a jittery cadence is ours or the compositor's.
    callback_delta_ms: u32,
    /// When the previous frame callback was handled, and the wall-clock spacing
    /// to this one: a gap larger than `callback_delta_ms` means the main loop
    /// was busy when the callback arrived (e.g. servicing mpv).
    last_callback_at: Option<Instant>,
    callback_wall_ms: u128,
    /// Base of the animation clock: the first callback's timestamp and the
    /// renderer's elapsed time when it arrived, so the clock is continuous from
    /// before the first frame.
    clock_base_ms: Option<u32>,
    clock_base_elapsed: f64,
    /// Standalone `--video` playlist (no `--ipc-fd`).
    standalone: Option<Standalone>,
    /// The standalone playlist has started; set once so the deferred GL path
    /// (item 3) starts it exactly once when the video handle appears.
    standalone_played: bool,
}

/// `--video PATH... --loops N` playback without a supervisor.
struct Standalone {
    videos: Vec<PathBuf>,
    index: usize,
    loops: u32,
    serial: u64,
}

impl std::fmt::Debug for State {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("State")
            .field("panes", &self.panes.len())
            .field("windowed", &self.windowed)
            .field("has_ipc", &self.ipc.is_some())
            .field("video", &self.video)
            .finish_non_exhaustive()
    }
}

/// Connect, start the greeter and run until it exits. Returns the process exit
/// code. Every setup failure that is not a `NO_RETRY` case returns 0.
pub(crate) fn run(args: cli::Args, start: Instant) -> i32 {
    let fault = faults::from_env();
    faults::arm(fault);

    // Start building the first mpv handle on a helper thread before Wayland and
    // EGL come up: `Client::connect` is where the ~100 ms EGL display and
    // round-trip happen, and the handle would otherwise be created after them,
    // serially. The worker takes it over and only creates the render context.
    startup::mark("mpv prewarm started");
    let prewarm = video::start_prewarm(&args.cache_dir);

    let mut client = match Client::connect(&args, fault, start, prewarm) {
        Ok(client) => client,
        Err(setup) => return setup.code(),
    };
    if let Err(setup) = client.start(&args) {
        return setup.code();
    }

    // Faults that need a live socket are applied now; `hang` never enters the
    // loop, so the supervisor's heartbeat watchdog is what notices it.
    faults::apply_after_startup(fault);
    client.event_loop()
}

/// The connected client: connection, queue and state.
struct Client {
    conn: Connection,
    event_queue: wayland_client::EventQueue<State>,
    state: State,
}

impl Client {
    fn connect(
        args: &cli::Args,
        fault: Option<Fault>,
        start: Instant,
        prewarm: Option<video::MpvPrewarm>,
    ) -> Result<Self, Setup> {
        let conn = match Connection::connect_to_env() {
            Ok(conn) => conn,
            Err(error) => {
                tracing::warn!(%error, "no Wayland display; exiting so the desktop can start");
                return Err(Setup::Clean);
            }
        };
        let (globals, event_queue) = match registry_queue_init(&conn) {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(%error, "could not enumerate Wayland globals");
                return Err(Setup::Clean);
            }
        };
        startup::mark("wayland connected");
        let qh = event_queue.handle();

        let compositor = match CompositorState::bind(&globals, &qh) {
            Ok(compositor) => compositor,
            Err(error) => {
                tracing::warn!(%error, "wl_compositor is missing; exiting so the desktop can start");
                return Err(Setup::Clean);
            }
        };

        // Native-pixel rendering on a fractional output needs both: viewporter
        // to map a bigger buffer onto the logical size, fractional-scale to
        // learn that size's factor. Missing either is a fallback, never fatal.
        let viewporter = match globals.bind::<WpViewporter, _, _>(&qh, 1..=1, ViewporterData) {
            Ok(viewporter) => Some(viewporter),
            Err(error) => {
                tracing::info!(%error, "wp_viewporter is unavailable; scaling falls back");
                None
            }
        };
        let fractional_scale =
            match globals.bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ViewporterData) {
                Ok(manager) => Some(manager),
                Err(error) => {
                    tracing::info!(
                        %error,
                        "wp_fractional_scale_v1 is unavailable; using integer scales"
                    );
                    None
                }
            };

        let layer_shell = if args.windowed {
            None
        } else {
            match LayerShell::bind(&globals, &qh) {
                Ok(shell) => Some(shell),
                Err(error) => {
                    tracing::error!(
                        %error,
                        "zwlr_layer_shell_v1 is missing; this compositor cannot run the greeter"
                    );
                    return Err(Setup::Exit(Exit::NoLayerShell));
                }
            }
        };
        let xdg_shell = if args.windowed {
            match XdgShell::bind(&globals, &qh) {
                Ok(shell) => Some(shell),
                Err(error) => {
                    tracing::error!(%error, "xdg_wm_base is missing; cannot open the dev window");
                    return Err(Setup::Exit(Exit::NoLayerShell));
                }
            }
        } else {
            None
        };

        // EGL talks to the real libwayland display; the pointer is valid for as
        // long as the connection lives, which outlives every GL object.
        let display_ptr = conn.backend().display_ptr().cast::<c_void>();
        // Flush the registry binds before the (100 ms+) EGL display comes up so
        // the compositor sends output/seat events while EGL initializes; the
        // round-trip in `start` then has nothing left to wait for. A flush that
        // fails is not fatal: the connection is checked again on the round-trip.
        if let Err(error) = conn.flush() {
            tracing::warn!(%error, "could not flush the Wayland connection before EGL init");
        }
        startup::mark("globals bound");

        // Item 3: EGL, mpv and the poster are NOT created here. At boot niri
        // advertises no output (and no usable render device) for the first
        // seconds, and an EGL display created then settles on llvmpipe on a
        // machine that does have a GPU. Stash everything and create them in
        // `init_gl`, once the compositor has an output to draw on.
        let bootstrap = Bootstrap {
            display_ptr,
            cache_dir: args.cache_dir.clone(),
            prewarm,
            first_video: args
                .first_video
                .as_ref()
                .map(|path| (path.to_string_lossy().into_owned(), args.loops)),
            poster_path: args.poster.clone(),
            disable_dither: false,
        };

        let ipc = match args.ipc_fd {
            Some(fd) => match Ipc::from_fd(fd) {
                Ok(ipc) => Some(ipc),
                Err(error) => {
                    tracing::error!(%error, "cannot use the inherited IPC socket; failing open");
                    return Err(Setup::Clean);
                }
            },
            None => {
                tracing::info!(
                    videos = args.videos.len(),
                    loops = args.loops,
                    "standalone mode (no --ipc-fd)"
                );
                None
            }
        };
        startup::mark("ipc ready");

        let mut state = State {
            registry: RegistryState::new(&globals),
            conn: conn.clone(),
            outputs: OutputState::new(&globals, &qh),
            seats: SeatState::new(&globals, &qh),
            compositor,
            qh: qh.clone(),
            viewporter,
            fractional_scale,
            layer_shell,
            xdg_shell,
            gl: None,
            bootstrap: Some(bootstrap),
            ipc,
            panes: Vec::new(),
            keyboards: Vec::new(),
            pointers: Vec::new(),
            windowed: args.windowed,
            dev_no_ui: false,
            alpha_check: false,
            fault,
            start,
            first_frame_sent: false,
            first_video_frame_sent: false,
            first_video_at: None,
            warm_slot1_sent: false,
            pending_play: None,
            hello_protocol: qgreet_proto::PROTOCOL_VERSION,
            any_input: false,
            input_deadline: start + NO_INPUT_GRACE,
            next_heartbeat: start + HEARTBEAT,
            hotplug: false,
            exit: None,
            video: None,
            audio_allowed: false,
            audio_gate: None,
            poster: None,
            poster_started: None,
            dip: None,
            title_dip: None,
            dip_ms: Duration::from_millis(350),
            card_prewarmed: None,
            title_swap: None,
            monitors: Monitors::All,
            reconcile: false,
            started_once: false,
            card: crate::ui::card::Card::new(),
            prewarm: crate::ui::prewarm::TextPrewarm::new(),
            prewarm_target: None,
            animation: crate::ui::animation::Animate::new(),
            unlock_threshold: 0.2,
            touches: Vec::new(),
            pending_input: false,
            video_due: false,
            stats: FrameStats::new(start),
            frame_clock_ms: None,
            callback_delta_ms: 0,
            last_callback_at: None,
            callback_wall_ms: 0,
            clock_base_ms: None,
            clock_base_elapsed: 0.0,
            standalone: None,
            standalone_played: false,
        };

        // The alpha check runs in both modes: `qgreetd` inherits the environment,
        // so the supervisor-driven path can be checked without a CLI flag.
        state.alpha_check =
            args.alpha_check || std::env::var("QGREET_ALPHA_CHECK").as_deref() == Ok("1");
        if state.alpha_check {
            tracing::info!("window alpha readback check active");
        }

        // The dev visual flags exist only so the M5 evidence script can capture
        // a no-UI baseline and the `blur:false` card. The supervisor owns the
        // real config, so they are ignored (with a warning) in IPC mode.
        if args.ipc_fd.is_none() {
            state.dev_no_ui = args.no_ui;
            state.card.blur &= !args.no_blur;
            state.card.set_show_title(!args.no_title);
            // Standalone is the dev/test path: deterministic frames are worth
            // more there than mpv's dither, which the tests would measure as
            // noise. The supervisor-driven greeter keeps the default. The video
            // handle may not exist yet (deferred GL), so record it on the
            // bootstrap and let `init_gl` apply it once mpv is up.
            if let Some(bootstrap) = state.bootstrap.as_mut() {
                bootstrap.disable_dither = true;
            }
            if args.no_ui || args.no_blur || args.no_title {
                tracing::info!(
                    no_ui = args.no_ui,
                    no_blur = args.no_blur,
                    no_title = args.no_title,
                    "dev visual flags active"
                );
            }
        } else if args.no_ui || args.no_blur || args.no_title {
            tracing::warn!(
                "--no-ui/--no-blur/--no-title are standalone dev flags; ignoring them with --ipc-fd"
            );
        }

        Ok(Self {
            conn,
            event_queue,
            state,
        })
    }

    /// The first roundtrip: learn outputs and seats, then say `hello`. Create
    /// the surfaces and draw the first frame.
    fn start(&mut self, args: &cli::Args) -> Result<(), Setup> {
        if let Err(error) = self.event_queue.roundtrip(&mut self.state) {
            tracing::warn!(%error, "Wayland roundtrip failed; the compositor is gone");
            return Err(Setup::Clean);
        }
        startup::mark("first roundtrip");

        self.state.send_hello();
        startup::mark("hello sent");
        self.state.note_existing_capabilities();

        let qh = self.event_queue.handle();
        // Item 3: only create EGL once the compositor has an output. At boot
        // there is none for a few seconds; creating EGL before that picks
        // llvmpipe even on a machine with a GPU. `tick` retries this as soon as
        // an output appears.
        self.state.start_standalone(args);
        if self.state.gl_ready_to_init() {
            self.state.init_gl();
        }
        if self.state.gl.is_some() {
            if args.windowed {
                self.state.create_window(&qh);
            } else {
                self.state.apply_monitors();
            }
        }
        startup::mark("surfaces created");
        // The pane now exists and holds the output's integer scale and size.
        // Text is prewarmed later, at the active physical scale, once the first
        // commit is on screen (see `draw_pane`): rasterising glyphs here would
        // delay the first compositor swap for no visible benefit.

        if let Err(error) = self.event_queue.roundtrip(&mut self.state) {
            tracing::warn!(%error, "Wayland roundtrip failed while mapping surfaces");
            return Err(Setup::Clean);
        }
        startup::mark("mapped");
        self.state.hotplug = true;

        if let Some(exit) = self.state.exit {
            return Err(Setup::Exit(exit));
        }
        Ok(())
    }

    fn event_loop(self) -> i32 {
        let mut event_loop: calloop::EventLoop<State> = match calloop::EventLoop::try_new() {
            Ok(event_loop) => event_loop,
            Err(error) => {
                tracing::error!(%error, "cannot create the calloop event loop; failing open");
                return exit::CLEAN;
            }
        };
        let handle = event_loop.handle();
        let mut state = self.state;

        // The IPC read side is registered as a level-triggered source; the
        // buffer lives in `state.ipc` so the callback just drains it.
        let reader = match ipc_reader(state.ipc.as_ref(), Ipc::reader_clone) {
            Ok(reader) => reader,
            Err(exit) => {
                tracing::error!(
                    ?exit,
                    "cannot duplicate the IPC read side; exiting so the supervisor restarts us"
                );
                return exit.code();
            }
        };
        if let Some(reader) = reader {
            let source = calloop::generic::Generic::new(
                reader,
                calloop::Interest::READ,
                calloop::Mode::Level,
            );
            if let Err(error) = handle.insert_source(source, |_, _, state: &mut State| {
                state.on_ipc_readable();
                Ok(calloop::PostAction::Continue)
            }) {
                tracing::error!(%error, "cannot watch the IPC socket; failing open");
                return exit::CLEAN;
            }
        }

        // mpv's update/wakeup callbacks ping this eventfd; the render thread
        // drains it here. A failure to duplicate it is not fatal: the 16 ms
        // tick still calls `update()`, only with more latency.
        if let Some(source_fd) = state
            .video
            .as_ref()
            .and_then(|video| video.wakeup().source_fd().ok())
        {
            let source = calloop::generic::Generic::new(
                source_fd,
                calloop::Interest::READ,
                calloop::Mode::Level,
            );
            if let Err(error) = handle.insert_source(source, |_, _, state: &mut State| {
                state.on_video_wakeup();
                Ok(calloop::PostAction::Continue)
            }) {
                tracing::warn!(%error, "cannot watch the mpv eventfd");
            }
        }

        // The off-thread text shaper pings this when a startup prewarm finishes.
        if let Some(source_fd) = state
            .prewarm
            .as_ref()
            .and_then(|prewarm| prewarm.wakeup().source_fd().ok())
        {
            let source = calloop::generic::Generic::new(
                source_fd,
                calloop::Interest::READ,
                calloop::Mode::Level,
            );
            if let Err(error) = handle.insert_source(source, |_, _, state: &mut State| {
                state.on_prewarm_ready();
                Ok(calloop::PostAction::Continue)
            }) {
                tracing::warn!(%error, "cannot watch the prewarm eventfd");
            }
        }

        let wayland = calloop_wayland_source::WaylandSource::new(self.conn, self.event_queue);
        if let Err(error) = wayland.insert(handle) {
            tracing::error!(%error, "cannot watch the Wayland connection; failing open");
            return exit::CLEAN;
        }

        #[cfg(feature = "fault-injection")]
        let mut protocol_error_fired = false;
        let code;
        loop {
            if let Some(exit) = state.exit.take() {
                code = exit.code();
                break;
            }
            // A protocol error kills the connection, but `calloop-wayland-source`
            // swallows the error the wayland backend stores (its `flush_queue`
            // only matches `WaylandError::Io`, and `dispatch_pending` ignores
            // `dispatch_inner_queue`), so `dispatch` returns `Ok` and the loop
            // would spin on the dead connection forever. Poll the connection and
            // exit within one iteration (<= TICK) so the supervisor restarts us.
            if let Some(error) = state.conn.protocol_error() {
                tracing::error!(
                    %error,
                    "Wayland protocol error; the connection is dead, exiting so the supervisor restarts us"
                );
                code = Exit::RenderFailed.code();
                break;
            }
            // Every frame and every event handler runs inside this catch: a
            // panic becomes one error log and a non-zero exit (the supervisor
            // restarts), never a hang (`docs/ARCHITECTURE.md` section 9).
            let dispatched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                event_loop.dispatch(Some(TICK), &mut state)
            }));
            match dispatched {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "Wayland dispatch failed; the compositor is gone");
                    code = exit::CLEAN;
                    break;
                }
                Err(_) => {
                    tracing::error!("panic escaped a Wayland/IPC handler; exiting non-zero");
                    code = 70;
                    break;
                }
            }
            // The outbox is flushed every loop iteration (`ipc.rs` contract): a
            // full socket buffer can leave bytes queued, and they must not wait
            // for the next `send`.
            if let Some(ipc) = state.ipc.as_mut() {
                ipc.tick();
            }
            if let Some(exit) = state.exit.take() {
                code = exit.code();
                break;
            }
            state.tick();
            if let Some(exit) = state.exit.take() {
                code = exit.code();
                break;
            }
            // Item 4: provoke a real protocol error once, on the first surface
            // that exists, so the test can check the renderer exits fast.
            #[cfg(feature = "fault-injection")]
            if !protocol_error_fired && matches!(state.fault, Some(Fault::ProtocolError)) {
                protocol_error_fired = state.inject_protocol_error();
            }
        }

        // Stop mpv, then drop its render context with the share context
        // current: its GL resources belong to that context group.
        if let Some(video) = state.video.as_mut() {
            video.shutdown();
        }
        if let Some(video) = state.video.take()
            && let Some(gl) = state.gl.as_mut()
            && let Err(error) = gl.with_share_current(|_| drop(video))
        {
            tracing::debug!(%error, "could not release the mpv render context cleanly");
        }

        tracing::info!(code, "renderer exiting");
        code
    }
}

impl State {
    /// The compositor's initial configure arrived for `surface`: unlock the
    /// first draw (`Pane::configured`). smithay-client-toolkit already acked the
    /// configure before calling the handler.
    fn mark_configured(&mut self, surface: &wl_surface::WlSurface) {
        if let Some(pane) = self
            .panes
            .iter_mut()
            .find(|pane| pane.wl_surface() == surface)
        {
            pane.configured = true;
            tracing::debug!(first = !pane.first_committed, "surface configured");
        }
    }

    /// Fault injection (item 4): send a request the server must reject, so the
    /// renderer sees a real protocol error and must exit fast. Returns whether
    /// the fault fired (it needs a committed surface to exist first).
    #[cfg(feature = "fault-injection")]
    fn inject_protocol_error(&mut self) -> bool {
        let Some(pane) = self.panes.first() else {
            return false;
        };
        // `wl_surface.set_buffer_scale` requires a positive scale; 0 is a real
        // server-side protocol error on every compositor.
        tracing::error!("injecting protocol-error fault: wl_surface.set_buffer_scale(0)");
        pane.wl_surface().set_buffer_scale(0);
        if let Err(error) = self.conn.flush() {
            tracing::debug!(%error, "flush after the injected request");
        }
        true
    }

    fn finish(&mut self, exit: Exit) {
        if !first_exit(&mut self.exit, exit) {
            return;
        }
        if exit == Exit::Unlocked
            && let Some(ipc) = self.ipc.as_mut()
        {
            ipc.send(&RendererMsg::Unlocked);
            // Give the line a bounded chance to leave a full buffer; otherwise
            // the supervisor sees "closed without unlocked" and restarts us.
            ipc.flush_for(UNLOCK_FLUSH);
        }
        tracing::info!(?exit, "leaving the greeter");
    }

    fn send_hello(&mut self) {
        let outputs: Vec<String> = self
            .outputs
            .outputs()
            .filter_map(|output| self.outputs.info(&output).and_then(|info| info.name))
            .collect();
        if let Some(ipc) = self.ipc.as_mut() {
            let protocol = faults::protocol_version(self.fault);
            self.hello_protocol = protocol;
            ipc.send(&RendererMsg::Hello {
                protocol,
                pid: std::process::id(),
                outputs,
            });
        }
    }

    /// Whether the compositor has an output to draw on, so EGL may be created.
    /// The dev window needs no output (it sizes from one when present).
    fn gl_ready_to_init(&self) -> bool {
        self.windowed || self.outputs.outputs().next().is_some()
    }

    /// Create EGL, mpv and the poster the first time the compositor has an
    /// output (item 3). Before that, EGL on a booting compositor settles on
    /// llvmpipe; here it is created once the GPU/output exists, so the hardware
    /// driver is chosen. Logs which renderer was chosen and why. Returns true
    /// only when this call created the GL state.
    fn init_gl(&mut self) -> bool {
        if self.gl.is_some() {
            return false;
        }
        let Some(bootstrap) = self.bootstrap.take() else {
            return false;
        };
        let outputs = self.outputs.outputs().count();
        let mut gl = match Gl::new(bootstrap.display_ptr) {
            Ok(gl) => gl,
            Err(error) => {
                tracing::error!(%error, "EGL/GL is unavailable; this host cannot run the greeter");
                self.finish(Exit::NoEgl);
                return false;
            }
        };
        tracing::info!(
            outputs,
            renderer = %gl.renderer(),
            "EGL created after the compositor had an output"
        );
        startup::mark("egl ready");

        // mpv is optional: without it the greeter still draws the gradient and
        // can be unlocked. The supervisor is told once (`failed` serial 0).
        let (video, video_init_error) = match Video::new(
            &mut gl,
            bootstrap.display_ptr,
            bootstrap.cache_dir,
            bootstrap.first_video,
            bootstrap.prewarm,
        ) {
            Ok(video) => (Some(video), None),
            Err(error) => {
                tracing::error!(%error, "mpv is unavailable; keeping the gradient");
                (None, Some(error.to_string()))
            }
        };
        startup::mark("video handle ready");
        if bootstrap.disable_dither
            && let Some(video) = video.as_ref()
        {
            video.disable_dither();
        }

        // The poster is loaded before the first frame so the video looks
        // instant (5b). A missing or corrupt file just means the gradient.
        let poster = bootstrap
            .poster_path
            .as_deref()
            .and_then(|path| load_poster(&mut gl, path));
        startup::mark("poster ready");

        self.gl = Some(gl);
        self.video = video;
        self.poster = poster;
        // The supervisor sends `Config` and the audio gate as soon as it can,
        // which at a real boot is before the compositor advertises an output and
        // therefore before this deferred `Video` exists. Apply the audio state
        // that arrived in the meantime: otherwise mpv is born with `ao=null` and
        // the greeter plays its video silently (`docs/FAILURES.md`).
        if (self.audio_allowed || self.audio_gate.is_some())
            && let Some(video) = self.video.as_ref()
        {
            video.set_audio_allowed(self.audio_allowed);
            if let Some(enabled) = self.audio_gate {
                video.set_audio_enabled(enabled, Instant::now());
            }
        }
        if let Some(error) = video_init_error
            && let Some(ipc) = self.ipc.as_mut()
        {
            // serial 0: "mpv itself failed to init", not tied to a video
            // (`docs/PROTOCOL.md`); the supervisor keeps the gradient.
            ipc.send(&RendererMsg::Failed {
                serial: 0,
                reason: error,
            });
        }
        self.maybe_play_standalone();
        true
    }

    fn note_existing_capabilities(&mut self) {
        // `new_capability` creates the handles during the first roundtrip and is
        // the only authority for `any_input`; counting a capability here would
        // re-introduce the hole where a failed handle suppresses fail-open.
        if !self.any_input {
            tracing::debug!(
                grace_s = NO_INPUT_GRACE.as_secs(),
                "no usable input capability yet"
            );
        }
    }

    /// Seconds since the renderer started: the animation clock. Before the
    /// first frame callback it falls back to `Instant`; the first callback
    /// rebases it (`clock_base_*`) so it stays continuous.
    fn animation_now(&self) -> f64 {
        match (self.frame_clock_ms, self.clock_base_ms) {
            (Some(now), Some(base)) => {
                self.clock_base_elapsed + f64::from(now.wrapping_sub(base)) / 1000.0
            }
            _ => self.start.elapsed().as_secs_f64(),
        }
    }

    /// Remember a compositor timestamp and rebase the animation clock on the
    /// first one. Callback and input event times share this clock.
    fn note_frame_clock(&mut self, time: u32) {
        if self.clock_base_ms.is_none() {
            self.clock_base_ms = Some(time);
            self.clock_base_elapsed = self.start.elapsed().as_secs_f64();
        }
        self.callback_delta_ms = self
            .frame_clock_ms
            .map_or(0, |previous| time.wrapping_sub(previous));
        self.frame_clock_ms = Some(time);
    }

    /// Arm the surface's frame callback; the next draw waits for it. Called
    /// after every present so the UI paces on the compositor, not a sleep.
    /// The unlock distance in surface pixels for the output `surface` is on
    /// (`unlockThreshold` is a fraction of the output height).
    fn threshold_for(&self, surface: &wl_surface::WlSurface) -> f32 {
        let height = self
            .panes
            .iter()
            .find(|pane| pane.wl_surface() == surface)
            .map_or(FALLBACK_SIZE.1, |pane| pane.size.1.max(1));
        (self.unlock_threshold * f64::from(height)) as f32
    }

    fn check_timers(&mut self) -> Option<Exit> {
        let now = Instant::now();
        if now >= self.next_heartbeat {
            self.next_heartbeat = now + HEARTBEAT;
            if let Some(ipc) = self.ipc.as_mut() {
                ipc.send(&RendererMsg::Heartbeat);
            }
        }
        if !self.windowed && !self.any_input && now >= self.input_deadline {
            tracing::warn!(
                grace_s = NO_INPUT_GRACE.as_secs(),
                "no keyboard, pointer or touch capability; failing open (cannot be unlocked)"
            );
            return Some(Exit::NoInput);
        }
        None
    }

    fn on_ipc_readable(&mut self) {
        let messages = match self.ipc.as_mut() {
            Some(ipc) => ipc.read_messages(),
            None => return,
        };
        let closed = self.ipc.as_ref().is_some_and(Ipc::is_closed);

        // Decide the exit *before* the side effects, but from the whole batch:
        // a `quit` decoded alongside EOF must still win over "supervisor gone".
        let exit = batch_exit(&messages, closed, self.hello_protocol);

        for message in messages {
            match message {
                SupervisorMsg::Config { ui } => {
                    tracing::info!(
                        user_name = ?ui.user_name,
                        blur = ui.blur,
                        show_title = ui.show_title,
                        audio = ui.audio,
                        hwdec = %ui.hwdec,
                        dip_ms = ui.dip_ms,
                        "config received"
                    );
                    self.dip_ms = Duration::from_millis(u64::from(ui.dip_ms));
                    self.monitors = ui.monitors.clone();
                    self.unlock_threshold = ui.unlock_threshold;
                    self.card.set_config(&ui);
                    // The config can change the greeting's name or formats, so
                    // the runs collected and uploaded before it are stale: drop
                    // the prepared size and the target so the next
                    // `prewarm_card` re-collects (a newer request supersedes any
                    // still in flight).
                    self.prewarm_target = None;
                    self.card_prewarmed = None;
                    if ui.show_title && self.title_swap.is_none() {
                        if let Some(path) = self.video.as_ref().and_then(Video::title_source) {
                            self.card.request_title(Some(&path));
                            self.prepare_titles();
                            if self.card.swap_title() {
                                self.title_swap = None;
                            }
                        }
                    } else if !ui.show_title {
                        self.title_swap = None;
                    }
                    // The deferred `Video` may not exist yet (late output), so
                    // retain the audio flag: `init_gl` applies it when mpv is
                    // created (`docs/FAILURES.md`).
                    self.audio_allowed = ui.audio;
                    self.prewarm_card();
                    self.apply_monitors();
                    if let Some(video) = self.video.as_mut() {
                        video.set_hwdec(&ui.hwdec);
                        video.set_audio_allowed(ui.audio);
                    }
                }
                SupervisorMsg::Play {
                    serial,
                    path,
                    loops,
                    next,
                } => {
                    if self.first_frame_sent {
                        self.play_video(serial, &path, loops, next, Instant::now());
                    } else {
                        // Hold the very first play until the first swap is on
                        // screen (`mark_first_frame`): decoding competes for the
                        // CPU/GPU with the compositor configure round-trip and
                        // measurably delays the first frame. The entrance waits
                        // for the video anyway, so this only reorders startup.
                        startup::mark("first play held for first swap");
                        self.pending_play = Some((serial, path, loops, next));
                    }
                }
                SupervisorMsg::Audio { enabled } => {
                    tracing::debug!(enabled, "audio gate received");
                    // Retain the gate even when the deferred `Video` does not
                    // exist yet (late output); `init_gl` applies it.
                    self.audio_gate = Some(enabled);
                    if let Some(video) = self.video.as_mut() {
                        video.set_audio_enabled(enabled, Instant::now());
                    }
                }
                SupervisorMsg::Quit => {
                    // PROTOCOL.md: a rejected `hello` is answered with `quit`,
                    // and the renderer exits `EXIT_NO_RETRY`. A normal shutdown
                    // (max lifetime, SIGTERM) is also `quit` but exits 0.
                    if self.hello_protocol != qgreet_proto::PROTOCOL_VERSION {
                        tracing::error!(
                            announced = self.hello_protocol,
                            expected = qgreet_proto::PROTOCOL_VERSION,
                            "quit after a mismatched hello (protocol mismatch)"
                        );
                    }
                }
            }
        }

        if let Some(exit) = exit {
            self.finish(exit);
        }
    }

    /// `play` from the supervisor (or the standalone playlist). A load failure
    /// is a `failed` message, never a crash: the gradient stays.
    fn play_video(
        &mut self,
        serial: u64,
        path: &str,
        loops: u32,
        next: Option<String>,
        now: Instant,
    ) {
        let replacement = self.started_once;
        let Some(video) = self.video.as_mut() else {
            self.send_renderer(RendererMsg::Failed {
                serial,
                reason: "mpv is not available".to_owned(),
            });
            return;
        };
        match video.play(serial, path, loops, next.as_deref(), now) {
            Ok(()) => {
                // A normal video change no longer dips through the gradient:
                // the worker crossfades once the next video has a fenced first
                // frame (`docs/ARCHITECTURE.md` 5c).
                if !replacement {
                    self.dip = Some(now);
                } else if !self.dip_ms.is_zero() {
                    // The video crossfades, but the title's texture is swapped
                    // at `dip_ms / 2`; fade the old one out around that point.
                    self.title_dip = Some(now);
                }
                self.update_title(path, replacement, now);
            }
            Err(error) => {
                tracing::error!(%error, serial, %path, "cannot start the video");
                video.fail_playback();
                self.send_renderer(RendererMsg::Failed {
                    serial,
                    reason: error.to_string(),
                });
            }
        }
    }

    /// Point the title layer at the video that just started. A replacement is
    /// prewarmed now and swapped at the dip midpoint, when the old title has
    /// faded out; the first video (no dip) swaps immediately.
    fn update_title(&mut self, path: &str, replacement: bool, now: Instant) {
        self.card.request_title(Some(path));
        if !self.card.show_title() {
            self.title_swap = None;
            return;
        }
        self.prepare_titles();
        if replacement && !self.dip_ms.is_zero() {
            self.title_swap = Some(now + self.dip_ms / 2);
        } else if self.card.swap_title() {
            self.title_swap = None;
        } else {
            // Keep trying on the tick without delaying the card.
            self.title_swap = Some(now);
        }
    }

    /// Swap a prewarmed title once the dip has faded the old one out. Returns
    /// true when the visible title changed this call.
    fn maybe_swap_title(&mut self, now: Instant) -> bool {
        let Some(deadline) = self.title_swap else {
            return false;
        };
        if now < deadline {
            return false;
        }
        if !self.card.show_title() {
            self.title_swap = None;
            return false;
        }
        self.prepare_titles();
        if self.card.swap_title() {
            self.title_swap = None;
            true
        } else {
            self.title_swap = Some(now);
            false
        }
    }

    /// Upload the current and pending title for every output, so the swap at
    /// the dip midpoint cannot stall the frame callback.
    fn prepare_titles(&mut self) {
        let targets: Vec<((u32, u32), f32)> = self
            .panes
            .iter()
            .map(|pane| pane.scale_mode().buffer(pane.size.0, pane.size.1))
            .collect();
        let Some(gl) = self.gl.as_mut() else {
            return;
        };
        for (physical, scale) in targets {
            self.card.prepare_title(gl, physical, scale);
        }
    }

    fn on_video_msg(&mut self, message: VideoMsg, now: Instant, redraw: &mut bool) {
        match message {
            VideoMsg::Started(serial) => {
                tracing::info!(serial, "video started");
                self.send_renderer(RendererMsg::Started { serial });
            }
            VideoMsg::Ended(serial) => {
                tracing::info!(serial, "video ended");
                self.send_renderer(RendererMsg::Ended { serial });
                if self.standalone.is_some() {
                    self.advance_standalone(now);
                }
            }
            VideoMsg::Failed(serial, reason) => {
                tracing::warn!(serial, %reason, "video failed");
                self.send_renderer(RendererMsg::Failed { serial, reason });
                *redraw = true;
            }
        }
    }

    fn send_renderer(&mut self, message: RendererMsg) {
        if let Some(ipc) = self.ipc.as_mut() {
            ipc.send(&message);
        }
    }

    /// The eventfd only wakes the loop; `tick` does the mpv/GL work.
    fn on_video_wakeup(&mut self) {
        if let Some(video) = self.video.as_ref() {
            video.wakeup().drain();
        }
    }

    /// The off-thread text shaper finished: inject its rasters into the card
    /// cache. The next `scene` build then only uploads them, so no presented
    /// frame pays the shaping cost. Called from the calloop source and from
    /// `tick`, so a missed notification cannot stall the entrance.
    fn on_prewarm_ready(&mut self) {
        let Some(prewarm) = self.prewarm.as_mut() else {
            return;
        };
        prewarm.wakeup().drain();
        let Some(shaped) = prewarm.take() else {
            return;
        };
        let shaped_len = shaped.len();
        self.card.accept_shaped(shaped);
        let target = self.prewarm_target;
        // Upload now, on the render thread, so the entrance frame draws with
        // textures ready (uploads are cheap; shaping was the cost).
        if let (Some((physical, scale)), Some(gl)) = (target, self.gl.as_mut()) {
            self.card
                .prepare(gl, physical, scale, &jiff::Zoned::now(), 0.0);
        }
        if let Some((physical, _)) = target {
            self.card_prewarmed = Some(physical);
        }
        startup::mark("card text prewarmed (off-thread)");
        tracing::info!(
            runs = shaped_len,
            "card text prewarmed off the render thread"
        );
    }

    /// Ask for the card's runs at `physical`/`scale`. With the worker available
    /// the shaping happens off the render thread; without it, synchronously
    /// (fail-open: a hitch, never a broken greeter). A changed scale or config
    /// supersedes an in-flight request.
    fn request_prewarm(&mut self, physical: (u32, u32), scale: f32) {
        if self.card_prewarmed == Some(physical) {
            return;
        }
        // Wait for the first live video frame (or a bounded delay) before
        // shaping: starting it at the first swap runs the ~55 ms first-shape
        // burst on top of mpv's startup and can push a startup frame over two
        // intervals. Both callers re-invoke this every frame, so the prewarm
        // starts as soon as the condition holds.
        if !self.first_video_frame_sent && self.start.elapsed() < PREWARM_START_DELAY {
            return;
        }
        if let Some(prewarm) = self.prewarm.as_mut() {
            if self.prewarm_target == Some((physical, scale)) {
                return;
            }
            let runs = self
                .card
                .collect_runs(physical, scale, &jiff::Zoned::now(), 0.0);
            tracing::info!(runs = runs.len(), "asking the text shaper to prewarm");
            prewarm.request(runs);
            self.prewarm_target = Some((physical, scale));
        } else if let Some(gl) = self.gl.as_mut() {
            self.card
                .prepare(gl, physical, scale, &jiff::Zoned::now(), 0.0);
            self.card_prewarmed = Some(physical);
            startup::mark("card text prewarmed (synchronous)");
        }
    }

    /// One main-loop tick: timers, mpv events/frames, animations, redraws.
    fn tick(&mut self) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.start).as_secs_f64();
        // Item 3: EGL is created lazily, the first tick the compositor has an
        // output. `start` does this too when an output already exists; here it
        // covers the boot race (no output yet) without blocking the heartbeat.
        if self.gl.is_none() && self.gl_ready_to_init() && self.init_gl() {
            let qh = self.qh.clone();
            if self.windowed {
                self.create_window(&qh);
            } else {
                self.apply_monitors();
            }
        }
        if self.reconcile {
            self.reconcile = false;
            self.apply_monitors();
            if self.panes.is_empty() && self.outputs.outputs().next().is_none() {
                self.finish(Exit::CompositorGone);
            }
        }
        if let Some(exit) = self.check_timers() {
            self.finish(exit);
            return;
        }

        // Pick up a finished off-thread prewarm even if its eventfd edge was
        // missed; `take` is idempotent once injected.
        self.on_prewarm_ready();

        // The card waits for the first video frame, but never longer than the
        // deadline: a broken video must not hide the way to unlock. The
        // video-triggered entrance additionally waits for the card's text to be
        // prewarmed (`card_prewarmed`), so the first visible frame never shapes
        // every glyph run at once; the deadline still fires regardless, so a
        // stuck shaper can never hide the way to unlock.
        let animation_now = self.animation_now();
        let video_ready = self.video.as_ref().and_then(Video::texture).is_some();
        if (video_ready && self.card_prewarm_done())
            || elapsed >= crate::ui::theme::ENTRANCE_DEADLINE_SECONDS
        {
            self.animation.begin_entrance(animation_now);
        }
        self.animation.update(animation_now);

        // The chevron bobs forever, so a visible card is always an animation:
        // every frame callback draws, whether or not the video produced a frame.
        let card_visible = !self.animation.is_hidden(animation_now);
        // The frame callback is the only draw clock while its chain is armed and
        // fresh (see `CompositorHandler::frame`); a second, tick-driven draw
        // would race it and miss every other vblank. The tick draws when the
        // chain has stalled, and whenever no pane has a callback armed (setup,
        // or a callback skipped by a hidden phase), so a hidden card can never
        // leave the surface with no frames and the chain dead.
        let stalled = self
            .panes
            .iter()
            .any(|pane| now.saturating_duration_since(pane.last_present) >= CALLBACK_STALL);
        let armed = self.panes.iter().any(|pane| pane.callback_armed);
        let callback_drives = !stalled && armed;

        // mpv is serviced where the frame clock is: after the present inside
        // the frame callback. Only when that clock is idle (hidden card, a
        // stalled chain, nothing armed) does the tick service it, so an mpv
        // render can never start just before a callback and delay the present.
        let mut drew_frame = false;
        let mut video_redraw = false;
        if !callback_drives {
            (drew_frame, video_redraw) = self.service_video(now);
        }

        let title_changed = self.maybe_swap_title(now);
        let mut redraw = self.animation.is_animating()
            || video_redraw
            || title_changed
            || self.title_swap.is_some();
        let mut reasons = Reasons::default();
        if self.animation.is_animating() || title_changed {
            reasons |= Reasons::ANIMATION;
        }
        if drew_frame {
            reasons |= Reasons::VIDEO;
            self.video_due = true;
        }

        // The poster dissolves into the first live frame (5b); it is only
        // shown until a video frame actually exists.
        if !self.started_once && self.video.as_ref().and_then(Video::texture).is_some() {
            self.started_once = true;
            startup::mark("first live video published to UI");
            if self.poster.is_some() {
                self.poster_started = Some(now);
                redraw = true;
            }
        }
        if self.poster_started.is_some() || self.dip.is_some() || self.title_dip.is_some() {
            redraw = true;
        }
        // Slot 1 (the idle second player) is created only when the worker says
        // it is actually needed — the active clip is within
        // `SLOT1_PRELOAD_LEAD_MS` of its end (or the supervisor named a next
        // file) — and only once. The worker gates this on the clip's own
        // reported duration, so the second mpv init never competes with slot 0's
        // first decode; the floor is only a guard for a sub-second clip.
        if let Some(video) = self.video.as_ref()
            && slot1_due(
                self.first_video_at,
                self.warm_slot1_sent,
                video.needs_second_player(),
                now,
            )
        {
            video.warm_slot1();
            self.warm_slot1_sent = true;
            startup::mark("slot 1 warm requested");
            tracing::info!("requesting the deferred slot 1 warm-up");
        }
        if card_visible {
            reasons |= Reasons::ANIMATION;
            redraw = true;
        }
        if redraw {
            if std::mem::take(&mut self.pending_input) {
                reasons |= Reasons::INPUT;
            }
            if !callback_drives {
                if std::mem::take(&mut self.video_due) {
                    reasons |= Reasons::VIDEO;
                }
                self.redraw_panes(now, animation_now, reasons);
            }
        }
        self.stats.tick(now);

        // Retire finished animations after they were drawn once at their end.
        if self
            .dip
            .is_some_and(|start| now.saturating_duration_since(start) >= self.dip_ms)
        {
            self.dip = None;
        }
        if self
            .title_dip
            .is_some_and(|start| now.saturating_duration_since(start) >= self.dip_ms)
        {
            self.title_dip = None;
        }
        if self
            .poster_started
            .is_some_and(|start| now.saturating_duration_since(start) >= video::POSTER_DISSOLVE)
        {
            self.poster_started = None;
            self.poster = None;
        }

        if self.animation.unlock_finished() {
            self.finish(Exit::Unlocked);
        }
    }

    /// Service mpv once: render a new frame if it is ready and handle the
    /// messages that produced. Returns `(drew_frame, wants_redraw)`; the latter
    /// also covers a message that changed what is on screen (`ended`, `failed`,
    /// a gapless `play`).
    fn service_video(&mut self, now: Instant) -> (bool, bool) {
        let mut drew_frame = false;
        let mut messages = Vec::new();
        if let Some(video) = self.video.as_mut()
            && let Some(gl) = self.gl.as_mut()
        {
            let service_started = Instant::now();
            let service = video.service(gl, now);
            let service_ms = service_started.elapsed().as_millis();
            if service_ms >= 20 {
                tracing::warn!(service_ms, "video service is slow");
            }
            drew_frame = service.drew_frame;
            messages = service.messages;
        }
        let mut redraw = drew_frame;
        for message in messages {
            tracing::trace!(?message, "handling video message");
            self.on_video_msg(message, now, &mut redraw);
        }
        // The blend changes every frame even when no new video frame arrived.
        redraw |= self
            .video
            .as_ref()
            .is_some_and(|video| video.crossfading(now));
        (drew_frame, redraw)
    }

    fn current_frame(&self, now: Instant) -> Frame {
        let mut frame = Frame::gradient();
        if let Some(video) = self.video.as_ref() {
            let frames = video.frames(now);
            frame.video = frames.a;
            frame.video_next = frames.b;
            frame.video_mix = frames.mix;
            frame.video_frame = frames.generation;
            frame.video_time_ms = frames.a_time_ms;
            frame.video_next_time_ms = frames.b_time_ms;
        }
        frame.video_alpha = 1.0;
        if let Some(poster) = self.poster
            && let Some(alpha) = video::poster_alpha(self.started_once, self.poster_started, now)
        {
            frame.poster = Some(poster);
            frame.poster_alpha = alpha;
            frame.video_alpha = if frame.video.is_some() {
                1.0 - alpha
            } else {
                0.0
            };
        }
        if let Some(start) = self.dip {
            frame.dip_alpha = video::dip_alpha(now.saturating_duration_since(start), self.dip_ms);
        }
        if let Some(start) = self.title_dip.or(self.dip) {
            frame.title_dip_alpha =
                video::dip_alpha(now.saturating_duration_since(start), self.dip_ms);
        }
        frame
    }

    fn redraw_panes(&mut self, now: Instant, animation_now: f64, reasons: Reasons) {
        let frame = self.current_frame(now);
        let panes: Vec<(wl_surface::WlSurface, (u32, u32), bool, bool)> = self
            .panes
            .iter()
            .enumerate()
            .map(|(index, pane)| {
                let ready = pane_may_draw(
                    pane.configured,
                    pane.frame_ready,
                    pane.callback_armed,
                    now.saturating_duration_since(pane.last_present),
                );
                (pane.wl_surface().clone(), pane.size, index == 0, ready)
            })
            .collect();
        for (surface, (width, height), first, ready) in panes {
            if !ready {
                continue;
            }
            self.draw_pane(
                &surface,
                width,
                height,
                &frame,
                animation_now,
                reasons,
                first,
            );
        }
    }

    /// The display's refresh rate from the current output mode (mHz), or 60 Hz
    /// when the compositor does not report one (virtual outputs).
    fn refresh_hz(&self) -> f64 {
        let mhz = self.outputs.outputs().find_map(|output| {
            let info = self.outputs.info(&output)?;
            let mode = info
                .modes
                .iter()
                .find(|mode| mode.current)
                .or_else(|| info.modes.first())?;
            Some(mode.refresh_rate)
        });
        mhz.filter(|rate| *rate > 0)
            .map_or(60.0, |rate| f64::from(rate) / 1000.0)
    }

    /// `--video PATH... --loops N` without a supervisor.
    fn start_standalone(&mut self, args: &cli::Args) {
        if self.ipc.is_some() || args.videos.is_empty() {
            return;
        }
        self.standalone = Some(Standalone {
            videos: args.videos.clone(),
            index: 0,
            loops: args.loops,
            serial: 0,
        });
        self.maybe_play_standalone();
    }

    /// Start the standalone playlist once, when the video handle exists. With
    /// deferred GL (item 3) `start_standalone` runs before EGL is up, so the
    /// first play waits until `init_gl` calls this.
    fn maybe_play_standalone(&mut self) {
        if self.standalone_played || self.standalone.is_none() || self.video.is_none() {
            return;
        }
        self.standalone_played = true;
        self.play_standalone(Instant::now());
    }

    fn play_standalone(&mut self, now: Instant) {
        let Some(standalone) = self.standalone.as_mut() else {
            return;
        };
        let Some(path) = standalone.videos.get(standalone.index).cloned() else {
            return;
        };
        let next = standalone
            .videos
            .get(standalone.index + 1)
            .map(|path| path.to_string_lossy().into_owned());
        standalone.serial = standalone.serial.saturating_add(1);
        let serial = standalone.serial;
        let loops = standalone.loops;
        self.play_video(serial, &path.to_string_lossy(), loops, next, now);
    }

    fn advance_standalone(&mut self, now: Instant) {
        let Some(standalone) = self.standalone.as_mut() else {
            return;
        };
        standalone.index += 1;
        if standalone.index >= standalone.videos.len() {
            tracing::info!("standalone playlist finished");
            return;
        }
        self.play_standalone(now);
    }

    fn output_size(&self, output: &wl_output::WlOutput) -> (u32, u32) {
        let Some(info) = self.outputs.info(output) else {
            return FALLBACK_SIZE;
        };
        if let Some((width, height)) = info.logical_size
            && width > 0
            && height > 0
        {
            return (width as u32, height as u32);
        }
        if let Some(mode) = info
            .modes
            .iter()
            .find(|mode| mode.current)
            .or_else(|| info.modes.first())
            && mode.dimensions.0 > 0
            && mode.dimensions.1 > 0
        {
            return (mode.dimensions.0 as u32, mode.dimensions.1 as u32);
        }
        FALLBACK_SIZE
    }

    fn add_pane(&mut self, qh: &QueueHandle<Self>, output: Option<wl_output::WlOutput>) {
        let fallback = output
            .as_ref()
            .map(|output| self.output_size(output))
            .unwrap_or(FALLBACK_SIZE);
        let scale = output
            .as_ref()
            .map_or(1.0, |output| self.integer_scale(output));

        let kind = if self.windowed {
            let Some(xdg_shell) = self.xdg_shell.as_ref() else {
                return;
            };
            let surface = self.compositor.create_surface(qh);
            let window = xdg_shell.create_window(surface, WindowDecorations::ServerDefault, qh);
            window.set_title("qgreet (windowed)");
            window.set_app_id("qgreet");
            window.set_min_size(Some((320, 240)));
            PaneSurface::Xdg(window)
        } else {
            let Some(layer_shell) = self.layer_shell.as_ref() else {
                return;
            };
            let surface = self.compositor.create_surface(qh);
            let layer = layer_shell.create_layer_surface(
                qh,
                surface,
                Layer::Overlay,
                Some("qgreet"),
                output.as_ref(),
            );
            layer.set_anchor(Anchor::all());
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
            layer.set_size(0, 0);
            PaneSurface::Layer(layer)
        };
        let fallback = if self.windowed {
            (
                fallback.0.min(MAX_WINDOW.0).max(320),
                fallback.1.min(MAX_WINDOW.1).max(240),
            )
        } else {
            fallback
        };

        // `wp_fractional_scale_v1` must be created before the surface's first
        // commit, so both scale objects are made here and the commit follows.
        let surface = kind.wl_surface().clone();
        let viewport = self
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(&surface, qh, ViewporterData));
        let fractional = match (self.fractional_scale.as_ref(), viewport.as_ref()) {
            (Some(manager), Some(_)) => Some(manager.get_fractional_scale(
                &surface,
                qh,
                FractionalScaleData(surface.clone()),
            )),
            _ => None,
        };
        surface.commit();

        tracing::info!(
            integer_scale = scale,
            fractional = fractional.is_some(),
            viewporter = viewport.is_some(),
            windowed = self.windowed,
            "pane created"
        );

        self.panes.push(Pane {
            kind,
            output,
            gl: None,
            fallback,
            size: fallback,
            scale,
            viewport,
            fractional,
            opaque: None,
            last_present: Instant::now(),
            callback_armed: false,
            frame_ready: true,
            configured: false,
            first_committed: false,
        });
    }

    /// The output's integer scale factor, or 1 when it is unknown.
    fn integer_scale(&self, output: &wl_output::WlOutput) -> f32 {
        self.outputs.info(output).map_or(1.0, |info| {
            if info.scale_factor > 0 {
                info.scale_factor as f32
            } else {
                1.0
            }
        })
    }

    /// Reconcile the panes with `self.monitors`: one pane per selected output, and
    /// none for the outputs the config leaves out. New outputs are picked up by
    /// `new_output`; a disappearing primary sets `reconcile` for the next tick.
    fn apply_monitors(&mut self) {
        // Pane creation needs EGL (item 3): the deferred init builds the
        // surfaces itself once an output exists.
        if self.windowed || self.gl.is_none() {
            return;
        }
        let outputs: Vec<_> = self.outputs.outputs().collect();
        if outputs.is_empty() {
            tracing::warn!("the compositor advertises no outputs yet; waiting for one");
            return;
        }
        let names: Vec<Option<String>> = outputs
            .iter()
            .map(|output| self.outputs.info(output).and_then(|info| info.name))
            .collect();
        let selected = selected_indices(&self.monitors, &names);

        self.panes.retain(|pane| {
            pane.output
                .as_ref()
                .and_then(|output| outputs.iter().position(|candidate| candidate == output))
                .is_some_and(|index| selected.contains(&index))
        });
        let qh = self.qh.clone();
        for (index, output) in outputs.iter().enumerate() {
            if !selected.contains(&index) {
                continue;
            }
            if !self
                .panes
                .iter()
                .any(|pane| pane.output.as_ref() == Some(output))
            {
                self.add_pane(&qh, Some(output.clone()));
            }
        }
    }

    fn create_window(&mut self, qh: &QueueHandle<Self>) {
        if self.gl.is_none() {
            return;
        }
        let output = self.outputs.outputs().next();
        self.add_pane(qh, output);
    }

    /// Whether the card's text is already shaped and uploaded at the first
    /// pane's active physical size. The deferral in `draw_pane` sets
    /// `card_prewarmed` only when every run is cached, so this is the "prewarm
    /// finished" signal the entrance waits for.
    fn card_prewarm_done(&self) -> bool {
        if self.dev_no_ui {
            return true;
        }
        match self.panes.first() {
            Some(pane) => {
                let (physical, _) = pane.scale_mode().buffer(pane.size.0, pane.size.1);
                self.card_prewarmed == Some(physical)
            }
            // No pane yet (surface not configured): nothing can be visible.
            None => true,
        }
    }

    /// Rasterise the card's text at the pane's current active physical scale.
    /// Called after a configure, a scale change or a config reload. While the
    /// card is still hidden (the startup path) the shaping is handed to the
    /// off-thread worker; once it is visible a scale change resizes it before the
    /// next frame, so that one stays synchronous.
    fn prewarm_card(&mut self) {
        // Never before the first commit: rasterising text here would delay the
        // first compositor swap. The path below runs once the first frame is on
        // screen.
        if !self.first_frame_sent {
            return;
        }
        let Some(pane) = self.panes.first() else {
            return;
        };
        let (physical, scale) = pane.scale_mode().buffer(pane.size.0, pane.size.1);
        if !self.animation.is_hidden(self.animation_now()) {
            // Visible: the next frame draws the card at the new scale, so shape
            // it now rather than let that frame stall.
            let Some(gl) = self.gl.as_mut() else {
                return;
            };
            self.card
                .prepare(gl, physical, scale, &jiff::Zoned::now(), 0.0);
            self.card_prewarmed = Some(physical);
            tracing::info!(
                scale,
                width = physical.0,
                height = physical.1,
                "card text prewarmed at the active scale"
            );
            return;
        }
        self.request_prewarm(physical, scale);
    }

    /// Create or resize the EGL surface for `surface`, draw one frame and
    /// report the first presented frame once.
    #[allow(clippy::too_many_arguments)]
    fn draw_pane(
        &mut self,
        surface: &wl_surface::WlSurface,
        width: u32,
        height: u32,
        frame: &Frame,
        animation_now: f64,
        reasons: Reasons,
        record_stats: bool,
    ) {
        let serial = self.video.as_ref().map_or(0, Video::serial);
        let qh = self.qh.clone();
        let mut creation_failed = false;
        let mut draw_failed = false;
        let mut presented: Option<Instant> = None;
        let mut reasons = reasons;

        // The compositor's configure size is in surface (logical) coordinates;
        // the card lays out in those units, while the buffer itself is sized in
        // physical pixels. `wp_viewport` maps the bigger buffer back onto the
        // logical size, or `wl_surface.set_buffer_scale` does it for an integer
        // scale. Without either protocol the surface stays at 1x.
        let (width, height) = if width == 0 || height == 0 {
            self.panes
                .iter()
                .find(|pane| pane.wl_surface() == surface)
                .map_or((width, height), |pane| pane.fallback)
        } else {
            (width, height)
        };
        let (width, height) = (width.max(1), height.max(1));
        let scale_mode = self
            .panes
            .iter()
            .find(|pane| pane.wl_surface() == surface)
            .map_or(ScaleMode::PLAIN, Pane::scale_mode);
        let (physical, render_scale) = scale_mode.buffer(width, height);

        // Text textures live in the share group, so the card is built once and
        // every pane can draw it. The scene's animation clock is the compositor
        // frame callback time, not a renderer-local timer.
        // The very first commit on a surface is the clean solid dark swap: no
        // gradient, poster, video or UI, so the first compositor frame stays
        // cheap and trustworthy no matter how early media is ready.
        let first_commit = self
            .panes
            .iter()
            .find(|pane| pane.wl_surface() == surface)
            .is_some_and(|pane| !pane.first_committed);
        // Fully transparent (before the entrance, after the unlock), the first
        // commit, or a dev `--no-ui` run: draw the video alone, exactly as if
        // there were no UI.
        let hidden = first_commit || self.dev_no_ui || self.animation.is_hidden(animation_now);
        let visual = self.animation.visual(animation_now);
        let mut scene = Scene::default();
        if !hidden && let Some(gl) = self.gl.as_mut() {
            scene = self.card.scene(
                gl,
                physical,
                render_scale,
                visual,
                &jiff::Zoned::now(),
                animation_now,
            );
            let has_video = self
                .video
                .as_ref()
                .is_some_and(|video| video.title_source().is_some());
            let opacity = crate::ui::title::title_opacity(
                visual,
                self.animation.entrance_progress(animation_now),
                frame.title_dip_alpha,
                has_video,
                self.card.show_title(),
            );
            self.card
                .add_title(&mut scene, gl, physical, render_scale, opacity);
        } else if !self.dev_no_ui && !first_commit && self.card_prewarmed != Some(physical) {
            // The card is hidden (waiting for the first video frame). Shape its
            // text at the size the compositor actually gave us, off the render
            // thread (`ui::prewarm`), so the first visible entrance frame neither
            // shapes every glyph run nor stalls a present. A pane whose configure
            // size differs from the startup fallback (the dev `--windowed` window
            // is tiled by the compositor) hits this too: the shape happens at the
            // active physical scale only.
            self.request_prewarm(physical, render_scale);
        }
        let scene = if hidden { None } else { Some(&scene) };
        if self.card.take_clock_rasterised() {
            reasons |= Reasons::CLOCK;
        }

        if let Some(pane) = self
            .panes
            .iter_mut()
            .find(|pane| pane.wl_surface() == surface)
        {
            pane.size = (width, height);

            // Scale state rides in the same commit as the buffer (`swap_buffers`
            // commits the surface), before the callback is armed and the frame
            // is drawn. The viewport destination is the logical size.
            if let Some(viewport) = pane.viewport.as_ref() {
                viewport.set_destination(width as i32, height as i32);
            }
            if !scale_mode.viewport {
                surface.set_buffer_scale(scale_mode.buffer_scale);
            }

            // The greeter paints an opaque window: tell the compositor that
            // the whole surface is opaque so it never treats a partial-alpha
            // shadow or glass edge as transparent (and can skip blending).
            // Surface-local coordinates, so the logical size is the destination.
            let opaque = (width, height, render_scale);
            if pane.opaque != Some(opaque) {
                match Region::new(&self.compositor) {
                    Ok(region) => {
                        region.add(0, 0, width as i32, height as i32);
                        surface.set_opaque_region(Some(region.wl_region()));
                        pane.opaque = Some(opaque);
                    }
                    Err(error) => tracing::warn!(%error, "cannot set the opaque region"),
                }
            }

            if pane.gl.is_none() {
                let ptr = surface.id().as_ptr().cast::<c_void>();
                let gl = self.gl.as_ref();
                match gl.map(|gl| gl.create_surface(ptr, physical.0, physical.1, self.alpha_check))
                {
                    Some(Ok(surface_gl)) => pane.gl = Some(surface_gl),
                    Some(Err(error)) => {
                        tracing::error!(%error, "cannot create the EGL surface for an output");
                        creation_failed = true;
                    }
                    None => creation_failed = true,
                }
            }

            if !creation_failed && !pane.callback_armed {
                // Request the callback before the commit below: a callback
                // requested after the commit would only fire after the *next*
                // one, capping the UI at the stall timeout.
                pane.callback_armed = true;
                surface.frame(&qh, FrameCallbackData(surface.clone()));
            }

            if !creation_failed && let Some(gl) = pane.gl.as_mut() {
                let before = gl.blur_counts();
                let uploads_before = self.card.uploads();
                let draw_started = Instant::now();
                let clean = if first_commit {
                    Some(Frame::solid_dark())
                } else {
                    None
                };
                let frame = clean.as_ref().unwrap_or(frame);
                let result: Result<(), GlError> = gl
                    .resize(physical.0, physical.1)
                    .and_then(|()| gl.draw(frame, scene));
                let draw_ms = draw_started.elapsed().as_millis();
                let after = gl.blur_counts();
                let gpu_times = gl.take_gpu_times();
                if record_stats {
                    self.stats.add_blur(
                        after.computes.saturating_sub(before.computes),
                        after.reuses.saturating_sub(before.reuses),
                    );
                    self.stats
                        .add_uploads(self.card.uploads().saturating_sub(uploads_before));
                    if let Some(times) = gpu_times {
                        self.stats.add_gpu(times);
                    }
                }
                match result {
                    Ok(()) => {
                        let now = Instant::now();
                        let frame_ms = now.saturating_duration_since(pane.last_present).as_millis();
                        pane.last_present = now;
                        presented = Some(now);
                        pane.frame_ready = false;
                        pane.first_committed = true;
                        if frame.video.is_some()
                            && frame.video_alpha > 0.0
                            && !self.first_video_frame_sent
                        {
                            self.first_video_frame_sent = true;
                            self.first_video_at = Some(now);
                            tracing::info!(
                                first_video_ms = self.start.elapsed().as_millis(),
                                t_ms = startup::elapsed_ms(),
                                "first live video presented"
                            );
                        }
                        let callback_delta_ms = self.callback_delta_ms;
                        let callback_wall_ms = self.callback_wall_ms;
                        tracing::debug!(
                            frame_ms,
                            draw_ms,
                            callback_delta_ms,
                            callback_wall_ms,
                            serial,
                            scale = render_scale,
                            "frame"
                        );
                        if std::env::var("QGREET_FRAME_TRACE").as_deref() == Ok("1") {
                            tracing::info!(
                                elapsed_ms = startup::elapsed_ms(),
                                frame_ms,
                                callback_wall_ms,
                                serial,
                                hidden,
                                poster = frame.poster.is_some(),
                                poster_alpha = format_args!("{:.3}", frame.poster_alpha),
                                video = frame.video.is_some(),
                                video_next = frame.video_next.is_some(),
                                video_mix = format_args!("{:.3}", frame.video_mix),
                                video_alpha = format_args!("{:.3}", frame.video_alpha),
                                dip_alpha = format_args!("{:.3}", frame.dip_alpha),
                                title_dip_alpha = format_args!("{:.3}", frame.title_dip_alpha),
                                video_frame = frame.video_frame,
                                video_time_ms = frame.video_time_ms.unwrap_or(-1),
                                video_next_time_ms = frame.video_next_time_ms.unwrap_or(-1),
                                "frame trace"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, "EGL draw failed");
                        draw_failed = true;
                    }
                }
            }
        }

        if record_stats && let Some(now) = presented {
            self.stats.set_refresh_hz(self.refresh_hz());
            let counters = self
                .video
                .as_ref()
                .map_or_else(video::VideoCounters::default, Video::counters);
            self.stats.present(now, reasons, counters);
        }

        if creation_failed {
            self.finish(Exit::NoEgl);
        } else if draw_failed {
            // A transient draw failure is not "the compositor is gone": exit 0
            // here would end the greeter without a desktop behind it.
            self.finish(Exit::RenderFailed);
        } else {
            self.mark_first_frame();
        }
    }

    fn mark_first_frame(&mut self) {
        if self.first_frame_sent {
            return;
        }
        self.first_frame_sent = true;
        // The startup target is measured from the renderer's own start to the
        // first presented frame (`docs/ARCHITECTURE.md` section 7, the metric
        // recorded in `docs/PERF.md`). `t_ms` is the same instant on the shared
        // CLOCK_MONOTONIC origin, for the cross-process stage trace.
        let first_frame_ms = self.start.elapsed().as_millis();
        let t_ms = startup::elapsed_ms();
        // "Presented" here means the first EGL swap was committed to the
        // compositor; without wp_presentation this is the closest observable
        // point (`docs/PERF.md` records it).
        startup::mark("first compositor swap");
        tracing::info!(first_frame_ms, t_ms, "first frame presented");
        if let Some(ipc) = self.ipc.as_mut() {
            ipc.send(&RendererMsg::FirstFrame);
        }
        // Now that the first swap is on screen, start the held first video so
        // its decode does not contend with the configure round-trip.
        if let Some((serial, path, loops, next)) = self.pending_play.take() {
            self.play_video(serial, &path, loops, next, Instant::now());
        }
    }
}

/// Upload the pre-captured poster (`--poster`) before the first frame. Any
/// failure is logged once and falls back to the gradient: the poster is an
/// optimisation, never a requirement.
fn load_poster(gl: &mut Gl, path: &Path) -> Option<TextureRef> {
    let poster = match Poster::read(path) {
        Ok(poster) => poster,
        Err(error) => {
            tracing::warn!(
                %error,
                path = %path.display(),
                "cannot read the poster; using the gradient"
            );
            return None;
        }
    };
    match gl.upload_texture(poster.width, poster.height, &poster.rgba) {
        Ok(texture) => {
            tracing::info!(
                path = %path.display(),
                width = poster.width,
                height = poster.height,
                "poster loaded"
            );
            Some(TextureRef {
                texture,
                aspect: poster.width as f32 / poster.height as f32,
                width: poster.width,
                height: poster.height,
            })
        }
        Err(error) => {
            tracing::warn!(%error, "cannot upload the poster; using the gradient");
            None
        }
    }
}

/// Duplicate the IPC read side for the calloop source. A failure here is fatal:
/// without the source the renderer would ignore `quit` forever, so it exits
/// with a crash code the supervisor restarts instead of running deaf.
fn ipc_reader(
    ipc: Option<&Ipc>,
    clone: impl FnOnce(&Ipc) -> io::Result<UnixStream>,
) -> Result<Option<UnixStream>, Exit> {
    match ipc {
        None => Ok(None),
        Some(ipc) => clone(ipc).map(Some).map_err(|error| {
            tracing::error!(%error, "cannot duplicate the IPC read side");
            Exit::RenderFailed
        }),
    }
}

/// The exit a batch of supervisor messages implies. A decoded `quit` must win
/// over the EOF that may follow it in the same read: the supervisor's last word
/// is the difference between `EXIT_NO_RETRY` and a clean 0.
fn batch_exit(messages: &[SupervisorMsg], closed: bool, announced: u32) -> Option<Exit> {
    if messages
        .iter()
        .any(|message| matches!(message, SupervisorMsg::Quit))
    {
        return Some(if announced == qgreet_proto::PROTOCOL_VERSION {
            Exit::Quit
        } else {
            Exit::ProtocolMismatch
        });
    }
    closed.then_some(Exit::SupervisorGone)
}

/// Record an exit reason only when none is set. The first reason wins: a later
/// hot-plug EGL failure may never turn an unlock (0) into a retry-block (10).
fn first_exit(slot: &mut Option<Exit>, exit: Exit) -> bool {
    if slot.is_some() {
        return false;
    }
    *slot = Some(exit);
    true
}

/// Whether a pane may draw now: it has been configured *and* its frame-callback
/// gate is open. A pane that has not yet received the compositor's initial
/// configure must never draw: attaching a buffer before the first configure
/// (ack) is a protocol error that kills the connection, which is exactly what
/// the late output / hotplug path used to do (see `Pane::configured`). The
/// configure handler draws the first frame itself.
fn pane_may_draw(
    configured: bool,
    frame_ready: bool,
    callback_armed: bool,
    since_present: Duration,
) -> bool {
    configured && pane_is_ready(frame_ready, callback_armed, since_present)
}

/// Whether a pane may draw now. A frame callback is the normal gate; without
/// one in flight (or after a long stall) drawing is allowed so the card can
/// appear and a stopped callback chain can be restarted.
fn pane_is_ready(frame_ready: bool, callback_armed: bool, since_present: Duration) -> bool {
    frame_ready || !callback_armed || since_present >= CALLBACK_STALL
}

/// Whether the lazy second player should be created now. `needs_second` is the
/// worker's decision that the active clip is close enough to its end (or has a
/// known next file) that slot 1 must exist; the UI only adds the one-shot latch
/// and a small floor after the first live frame. An unlock or a switch tears the
/// greeter down or re-plays, so a first-frame time that never advances means the
/// warm-up was never needed and never happens.
fn slot1_due(
    first_video_at: Option<Instant>,
    already_sent: bool,
    needs_second: bool,
    now: Instant,
) -> bool {
    !already_sent
        && needs_second
        && first_video_at.is_some_and(|at| now.saturating_duration_since(at) >= WARM_SLOT1_FLOOR)
}

/// Indices of the advertised outputs the `monitors` config asks for, in
/// advertised order. `primary` is the first output the compositor advertises
/// (`docs/ARCHITECTURE.md` section 5), which is also the fallback for an
/// unmatched named list: a misnamed monitor must never hide the greeter.
fn selected_indices(monitors: &Monitors, names: &[Option<String>]) -> Vec<usize> {
    match monitors {
        Monitors::All => (0..names.len()).collect(),
        Monitors::Primary => (0..names.len()).take(1).collect(),
        Monitors::Named(wanted) => {
            let picked: Vec<usize> = names
                .iter()
                .enumerate()
                .filter(|(_, name)| {
                    name.as_deref()
                        .is_some_and(|name| wanted.iter().any(|want| want == name))
                })
                .map(|(index, _)| index)
                .collect();
            if picked.is_empty() && !names.is_empty() {
                tracing::warn!(
                    ?wanted,
                    "no advertised output matches monitors; showing the greeter on all outputs"
                );
                (0..names.len()).collect()
            } else {
                picked
            }
        }
    }
}

/// A seat capability suppresses the no-input fail-open only once its handler
/// exists: a broken keymap that fails `get_keyboard` must not leave a greeter no
/// key can dismiss. Touch needs no handler in M3, so it always counts.
fn capability_counts(capability: Capability, handler_created: bool) -> bool {
    match capability {
        Capability::Touch => true,
        _ => handler_created,
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let factor = new_factor as f32;
        if !(factor.is_finite() && factor > 0.0) {
            return;
        }
        let Some(pane) = self
            .panes
            .iter_mut()
            .find(|pane| pane.wl_surface() == surface)
        else {
            return;
        };
        // With fractional scaling the compositor's `preferred_scale` is the
        // authority; the integer factor here is only the fallback.
        if pane.fractional.is_some() && pane.viewport.is_some() {
            return;
        }
        if (pane.scale - factor).abs() > 0.01 {
            pane.scale = factor;
            pane.frame_ready = true;
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        time: u32,
    ) {
        let arrived = Instant::now();
        self.callback_wall_ms = self.last_callback_at.map_or(0, |last| {
            arrived.saturating_duration_since(last).as_millis()
        });
        self.last_callback_at = Some(arrived);
        self.note_frame_clock(time);
        self.stats.add_callback();
        if let Some(pane) = self
            .panes
            .iter_mut()
            .find(|pane| pane.wl_surface() == surface)
        {
            pane.callback_armed = false;
            pane.frame_ready = true;
        }
        // Draw now, in the callback: a draw deferred to the next 16 ms tick
        // lands one vblank late and presents every other refresh. The tick
        // still handles video frames and state changes.
        //
        // The draw is unconditional, hidden card included: `draw_pane` paints
        // the gradient (and the video alone) before the entrance, and skipping
        // it would leave the frame-callback chain disarmed until the entrance
        // deadline, i.e. the 1.6 s startup stall (`docs/DECISIONS.md`).
        let animation_now = self.animation_now();
        self.animation.update(animation_now);
        let now = Instant::now();
        self.maybe_swap_title(now);
        let mut reasons = Reasons::ANIMATION;
        if std::mem::take(&mut self.pending_input) {
            reasons |= Reasons::INPUT;
        }
        if std::mem::take(&mut self.video_due) {
            reasons |= Reasons::VIDEO;
        }
        self.redraw_panes(now, animation_now, reasons);
        self.stats.tick(now);
        // Prepare the next video frame only after this one is presented:
        // mpv's render then never sits between a callback and its draw,
        // where it would delay the commit by however long it blocks.
        if self.service_video(Instant::now()).0 {
            self.video_due = true;
        }
        self.mark_first_frame();
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        tracing::info!("output appeared");
        if self.hotplug {
            // The new output is already in `OutputState`, so reconcile decides
            // from the current `monitors` whether it gets a pane.
            self.apply_monitors();
        }
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let scale = self.integer_scale(&output);
        for pane in &mut self.panes {
            if pane.output.as_ref() != Some(&output) {
                continue;
            }
            if pane.fractional.is_some() && pane.viewport.is_some() {
                continue;
            }
            if (pane.scale - scale).abs() > 0.01 {
                pane.scale = scale;
                pane.frame_ready = true;
            }
        }
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        tracing::info!("an output disappeared");
        self.panes
            .retain(|pane| pane.output.as_ref() != Some(&output));
        // `OutputState` still lists this output during the handler; reconcile on
        // the next tick so a surviving output can become `primary`. Finishing
        // here would be wrong when `monitors` left this output as the only pane.
        self.reconcile = true;
    }
}

impl LayerShellHandler for State {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        tracing::info!("the compositor closed the layer surface");
        self.finish(Exit::CompositorGone);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let surface = layer.wl_surface().clone();
        let (width, height) = configure.new_size;
        self.mark_configured(&surface);
        let frame = self.current_frame(Instant::now());
        let animation_now = self.animation_now();
        self.draw_pane(
            &surface,
            width,
            height,
            &frame,
            animation_now,
            Reasons::INITIAL,
            true,
        );
    }
}

impl WindowHandler for State {
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _window: &Window) {
        tracing::info!("the dev window was closed");
        self.finish(Exit::Quit);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let surface = window.wl_surface().clone();
        let width = configure.new_size.0.map(std::num::NonZeroU32::get);
        let height = configure.new_size.1.map(std::num::NonZeroU32::get);
        self.mark_configured(&surface);
        let frame = self.current_frame(Instant::now());
        let animation_now = self.animation_now();
        self.draw_pane(
            &surface,
            width.unwrap_or(0),
            height.unwrap_or(0),
            &frame,
            animation_now,
            Reasons::INITIAL,
            true,
        );
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
        tracing::debug!("a seat appeared");
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard => {
                let created = match self.seats.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => {
                        self.keyboards.push(keyboard);
                        true
                    }
                    Err(error) => {
                        tracing::warn!(%error, "cannot create the keyboard handle");
                        false
                    }
                };
                if capability_counts(capability, created) {
                    self.any_input = true;
                }
            }
            Capability::Pointer => {
                let created = match self.seats.get_pointer(qh, &seat) {
                    Ok(pointer) => {
                        self.pointers.push(pointer);
                        true
                    }
                    Err(error) => {
                        tracing::warn!(%error, "cannot create the pointer handle");
                        false
                    }
                };
                if capability_counts(capability, created) {
                    self.any_input = true;
                }
            }
            Capability::Touch => {
                let created = match self.seats.get_touch(qh, &seat) {
                    Ok(touch) => {
                        self.touches.push(touch);
                        true
                    }
                    Err(error) => {
                        tracing::warn!(%error, "cannot create the touch handle");
                        false
                    }
                };
                if capability_counts(capability, created) {
                    self.any_input = true;
                }
                tracing::debug!(created, "touch capability present; drag unlock is active");
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard => {
                if let Some(keyboard) = self.keyboards.pop() {
                    keyboard.release();
                }
            }
            Capability::Pointer => {
                if let Some(pointer) = self.pointers.pop() {
                    pointer.release();
                }
            }
            Capability::Touch => {
                if let Some(touch) = self.touches.pop() {
                    touch.release();
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
    }
}

impl KeyboardHandler for State {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
        tracing::debug!("keyboard focus entered the greeter");
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        tracing::debug!("keyboard focus left the greeter");
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.pending_input = true;
        let unlock_keys = [Keysym::Return, Keysym::KP_Enter, Keysym::space, Keysym::Up];
        if unlock_keys.contains(&event.keysym) {
            tracing::info!(keysym = ?event.keysym, "unlock key pressed");
            let now = Instant::now()
                .saturating_duration_since(self.start)
                .as_secs_f64();
            self.animation.begin_unlock(now);
        }
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _modifiers: smithay_client_toolkit::seat::keyboard::Modifiers,
        _raw_modifiers: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _layout: u32,
    ) {
    }
}

impl PointerHandler for State {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            tracing::trace!(?event.kind, x = event.position.0, y = event.position.1, "pointer event");
            self.pending_input = true;
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    // The cursor is never visible over the greeter.
                    pointer.set_cursor(serial, None, 0, 0);
                    tracing::debug!(
                        x = event.position.0,
                        y = event.position.1,
                        "pointer entered; cursor hidden"
                    );
                }
                PointerEventKind::Press {
                    time,
                    button: BTN_LEFT,
                    ..
                } => {
                    let at = f64::from(time) / 1000.0;
                    let threshold = self.threshold_for(&event.surface);
                    self.animation.drag_from(event.position.1, at, threshold);
                }
                PointerEventKind::Motion { time } if self.animation.is_dragging() => {
                    let at = f64::from(time) / 1000.0;
                    self.animation.drag_to(event.position.1, at);
                }
                PointerEventKind::Release {
                    time,
                    button: BTN_LEFT,
                    ..
                } if self.animation.is_dragging() => {
                    let at = f64::from(time) / 1000.0;
                    let now = self.animation_now();
                    let release = self.animation.release(at, now);
                    tracing::debug!(?release, "pointer released");
                }
                // The pointer left the output: spring back rather than leaving
                // a card stuck half-dragged.
                PointerEventKind::Leave { .. } if self.animation.is_dragging() => {
                    let now = self.animation_now();
                    self.animation.spring(now);
                    tracing::debug!("pointer left the greeter; springing back");
                }
                _ => {}
            }
        }
    }
}

impl TouchHandler for State {
    fn down(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _touch: &wl_touch::WlTouch,
        _serial: u32,
        time: u32,
        surface: wl_surface::WlSurface,
        _id: i32,
        position: (f64, f64),
    ) {
        self.pending_input = true;
        let at = f64::from(time) / 1000.0;
        let threshold = self.threshold_for(&surface);
        self.animation.drag_from(position.1, at, threshold);
    }

    fn up(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _touch: &wl_touch::WlTouch,
        _serial: u32,
        time: u32,
        _id: i32,
    ) {
        self.pending_input = true;
        if self.animation.is_dragging() {
            let at = f64::from(time) / 1000.0;
            let now = self.animation_now();
            let release = self.animation.release(at, now);
            tracing::debug!(?release, "touch released");
        }
    }

    fn motion(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _touch: &wl_touch::WlTouch,
        time: u32,
        _id: i32,
        position: (f64, f64),
    ) {
        self.pending_input = true;
        if self.animation.is_dragging() {
            let at = f64::from(time) / 1000.0;
            self.animation.drag_to(position.1, at);
        }
    }

    fn cancel(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _touch: &wl_touch::WlTouch) {
        if self.animation.is_dragging() {
            let now = self.animation_now();
            self.animation.spring(now);
            tracing::debug!("touch cancelled; springing back");
        }
    }

    fn shape(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _touch: &wl_touch::WlTouch,
        _id: i32,
        _major: f64,
        _minor: f64,
    ) {
    }

    fn orientation(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _touch: &wl_touch::WlTouch,
        _id: i32,
        _orientation: f64,
    ) {
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(State);
delegate_dispatch2!(State);

#[cfg(test)]
mod tests {
    use super::{
        Exit, ScaleMode, WARM_SLOT1_FLOOR, batch_exit, capability_counts, first_exit, ipc_reader,
        pane_is_ready, pane_may_draw, selected_indices, slot1_due,
    };
    use crate::ipc::Ipc;
    use qgreet_proto::{Monitors, PROTOCOL_VERSION, SupervisorMsg, exit};
    use smithay_client_toolkit::seat::Capability;
    use std::io;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    #[test]
    fn slot1_waits_until_the_worker_says_it_is_needed() {
        let t0 = Instant::now();
        // No live frame yet: never create it, even if the worker asked, or its
        // mpv init would sit on top of slot 0's first decode.
        assert!(!slot1_due(None, false, true, t0));
        // Live, but the worker does not need a second player yet: still not due.
        assert!(!slot1_due(
            Some(t0),
            false,
            false,
            t0 + Duration::from_secs(20)
        ));
        // The worker now needs it, but the floor has not elapsed: not due.
        assert!(!slot1_due(
            Some(t0),
            false,
            true,
            t0 + WARM_SLOT1_FLOOR - Duration::from_millis(1)
        ));
        // Needed, live, floor elapsed: its warm-up may start.
        assert!(slot1_due(Some(t0), false, true, t0 + WARM_SLOT1_FLOOR));
        // Already warmed: never a second time.
        assert!(!slot1_due(Some(t0), true, true, t0 + WARM_SLOT1_FLOOR * 10));
    }

    #[test]
    fn a_quit_that_ends_the_batch_wins_over_the_eof() {
        // The supervisor writes `quit` and may close in the same read; the
        // decoded quit must still decide the exit code.
        assert_eq!(
            batch_exit(&[SupervisorMsg::Quit], true, PROTOCOL_VERSION),
            Some(Exit::Quit)
        );
        assert_eq!(
            batch_exit(&[SupervisorMsg::Quit], true, PROTOCOL_VERSION + 1),
            Some(Exit::ProtocolMismatch)
        );
        // EOF with no quit is a supervisor that vanished.
        assert_eq!(
            batch_exit(
                &[SupervisorMsg::Audio { enabled: true }],
                true,
                PROTOCOL_VERSION
            ),
            Some(Exit::SupervisorGone)
        );
        // Still connected, nothing terminal in the batch.
        assert_eq!(
            batch_exit(
                &[SupervisorMsg::Audio { enabled: true }],
                false,
                PROTOCOL_VERSION
            ),
            None
        );
    }

    #[test]
    fn the_first_exit_reason_is_kept() {
        // An unlock (0) must never be overwritten by a later retry-block (10).
        let mut exit = Some(Exit::Unlocked);
        assert!(!first_exit(&mut exit, Exit::NoEgl));
        assert_eq!(exit, Some(Exit::Unlocked));

        let mut exit = None;
        assert!(first_exit(&mut exit, Exit::NoEgl));
        assert_eq!(exit, Some(Exit::NoEgl));
    }

    #[test]
    fn fail_open_exits_are_clean_and_only_unsupportable_ones_skip_retry() {
        // Failure-matrix rows: unlock, SIGTERM/quit, the supervisor going away,
        // the compositor going away and no-input must all leave the desktop
        // usable (exit 0). Only a missing layer-shell/EGL or a protocol mismatch
        // may stop the supervisor retrying (exit 10).
        for exit in [
            Exit::Unlocked,
            Exit::Quit,
            Exit::SupervisorGone,
            Exit::CompositorGone,
            Exit::NoInput,
        ] {
            assert_eq!(exit.code(), exit::CLEAN, "{exit:?} must exit 0");
        }
        for exit in [Exit::NoLayerShell, Exit::NoEgl, Exit::ProtocolMismatch] {
            assert_eq!(exit.code(), exit::NO_RETRY, "{exit:?} must be no-retry");
        }
    }

    #[test]
    fn a_transient_draw_failure_asks_for_a_restart() {
        // A draw that fails on a live surface is a lost GL context, not "the
        // compositor is gone". Exit 0 would end the greeter with no desktop
        // behind it, and 10 would stop the supervisor retrying: it must be a
        // crash code (`docs/PROTOCOL.md`, exit codes).
        assert_eq!(Exit::RenderFailed.code(), 70);
        assert_ne!(Exit::RenderFailed.code(), exit::CLEAN);
        assert_ne!(Exit::RenderFailed.code(), exit::NO_RETRY);
    }

    #[test]
    fn a_failed_reader_clone_is_fatal_not_silently_deaf() {
        // `try_clone` failing used to drop the IPC source: the renderer then
        // ignored `quit` and every config forever. It must exit non-zero so the
        // supervisor restarts it (or fails open) instead.
        let failure = || io::Error::from(io::ErrorKind::BrokenPipe);
        assert!(matches!(ipc_reader(None, |_| Err(failure())), Ok(None)));

        let (stream, _peer) = UnixStream::pair().expect("socketpair");
        let ipc = Ipc::from_fd(stream.into_raw_fd()).expect("ipc");
        assert!(matches!(
            ipc_reader(Some(&ipc), |_| Err(failure())),
            Err(Exit::RenderFailed)
        ));
        assert_eq!(Exit::RenderFailed.code(), 70);
        // The healthy path still hands back a readable duplicate.
        assert!(matches!(
            ipc_reader(Some(&ipc), Ipc::reader_clone),
            Ok(Some(_))
        ));
    }

    #[test]
    fn a_pane_tears_down_with_an_explicit_drop() {
        // `Drop::drop` runs before the fields, which is what lets `Pane::drop`
        // destroy the EGL surface while the wl_surface is still alive. If the
        // impl is ever removed this test stops compiling.
        #[allow(drop_bounds)]
        fn assert_drop<T: Drop>() {}
        assert_drop::<super::Pane>();
    }

    #[test]
    fn a_scale_mode_sizes_the_buffer_in_physical_pixels() {
        // A 1.25 output: 1536x864 logical must become a 1920x1080 buffer that
        // the viewport maps back onto the logical size.
        let fractional = ScaleMode {
            factor: 1.25,
            viewport: true,
            buffer_scale: 1,
        };
        assert_eq!(fractional.buffer(1536, 864), ((1920, 1080), 1.25));
        // Rounding must never produce an empty buffer for a thin surface.
        assert_eq!(fractional.buffer(1, 1), ((1, 1), 1.25));
        // The integer fallback doubles the buffer and the surface scale.
        let integer = ScaleMode {
            factor: 2.0,
            viewport: false,
            buffer_scale: 2,
        };
        assert_eq!(integer.buffer(800, 600), ((1600, 1200), 2.0));
        assert_eq!(ScaleMode::PLAIN.buffer(800, 600), ((800, 600), 1.0));
    }

    #[test]
    fn a_non_finite_scale_falls_back_to_one_to_one() {
        // A compositor bug must never divide a layout by NaN/zero.
        for factor in [f32::NAN, f32::INFINITY, 0.0, -1.5] {
            let broken = ScaleMode {
                factor,
                viewport: true,
                buffer_scale: 1,
            };
            assert_eq!(broken.buffer(640, 480), ((640, 480), 1.0));
        }
    }

    fn names(list: &[&str]) -> Vec<Option<String>> {
        list.iter().map(|name| Some((*name).to_owned())).collect()
    }

    #[test]
    fn all_outputs_are_selected_for_all() {
        assert_eq!(
            selected_indices(&Monitors::All, &names(&["DP-1", "HDMI-A-1"])),
            vec![0, 1]
        );
        assert!(selected_indices(&Monitors::All, &[]).is_empty());
    }

    #[test]
    fn primary_is_the_first_advertised_output() {
        // ARCHITECTURE 5: primary = the first output the compositor advertises.
        assert_eq!(
            selected_indices(&Monitors::Primary, &names(&["DP-1", "HDMI-A-1"])),
            vec![0]
        );
        assert!(selected_indices(&Monitors::Primary, &[]).is_empty());
    }

    #[test]
    fn named_selects_only_matching_outputs_in_advertised_order() {
        assert_eq!(
            selected_indices(
                &Monitors::Named(vec!["HDMI-A-1".into(), "DP-1".into()]),
                &names(&["DP-1", "HDMI-A-1", "eDP-1"])
            ),
            vec![0, 1]
        );
        // A name that no output reports is ignored, not fatal.
        assert_eq!(
            selected_indices(
                &Monitors::Named(vec!["DP-1".into()]),
                &names(&["eDP-1", "DP-1"])
            ),
            vec![1]
        );
    }

    #[test]
    fn a_named_list_that_matches_nothing_falls_back_to_all() {
        // Fail open: showing the greeter everywhere beats showing it nowhere and
        // leaving the user on a session they cannot leave.
        assert_eq!(
            selected_indices(&Monitors::Named(vec!["DP-9".into()]), &names(&["DP-1"])),
            vec![0]
        );
        // No outputs at all is not a fallback case; there is nothing to show.
        assert!(selected_indices(&Monitors::Named(vec!["DP-9".into()]), &[]).is_empty());
    }

    #[test]
    fn an_output_without_a_name_never_matches_a_named_list() {
        let anonymous = vec![None, Some("DP-1".to_owned())];
        assert_eq!(
            selected_indices(&Monitors::Named(vec!["DP-1".into()]), &anonymous),
            vec![1]
        );
    }

    #[test]
    fn a_capability_counts_only_when_its_handler_exists() {
        assert!(capability_counts(Capability::Keyboard, true));
        assert!(!capability_counts(Capability::Keyboard, false));
        assert!(capability_counts(Capability::Pointer, true));
        assert!(!capability_counts(Capability::Pointer, false));
        // Touch needs no handler in M3, so it always counts.
        assert!(capability_counts(Capability::Touch, false));
    }

    #[test]
    fn a_pane_draws_only_on_its_frame_callback_or_when_the_chain_stalls() {
        // A fired callback always allows a draw.
        assert!(pane_is_ready(
            true,
            true,
            std::time::Duration::from_millis(1)
        ));
        // An armed callback that has not fired gates the draw...
        assert!(!pane_is_ready(
            false,
            true,
            std::time::Duration::from_millis(1)
        ));
        // ...until the chain stalls, or none is in flight.
        assert!(pane_is_ready(
            false,
            true,
            std::time::Duration::from_secs(1)
        ));
        assert!(pane_is_ready(false, false, std::time::Duration::ZERO));
    }

    #[test]
    fn a_pane_never_draws_before_its_initial_configure() {
        let zero = std::time::Duration::ZERO;
        // The hotplug bug: a fresh pane has frame_ready=true and no armed
        // callback, so pane_is_ready() alone says "draw". The configure gate
        // must veto it until the compositor has configured the surface.
        assert!(pane_is_ready(true, false, zero));
        assert!(!pane_may_draw(false, true, false, zero));
        // Once configured, the normal gate applies again.
        assert!(pane_may_draw(true, true, false, zero));
        assert!(!pane_may_draw(true, false, true, zero));
    }
}
