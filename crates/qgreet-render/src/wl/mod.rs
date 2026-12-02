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
use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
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
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
};

use qgreet_proto::{RendererMsg, SupervisorMsg, exit};

use crate::cli;
use crate::faults::{self, Fault};
use crate::gl::{Gl, GlError, SurfaceGl};
use crate::ipc::Ipc;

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

impl Pane {
    fn wl_surface(&self) -> &wl_surface::WlSurface {
        match &self.kind {
            PaneSurface::Layer(layer) => layer.wl_surface(),
            PaneSurface::Xdg(window) => window.wl_surface(),
        }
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

pub(crate) struct State {
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    compositor: CompositorState,
    layer_shell: Option<LayerShell>,
    xdg_shell: Option<XdgShell>,
    gl: Option<Gl>,
    ipc: Option<Ipc>,
    panes: Vec<Pane>,
    keyboards: Vec<wl_keyboard::WlKeyboard>,
    pointers: Vec<wl_pointer::WlPointer>,
    windowed: bool,
    fault: Option<Fault>,
    start: Instant,
    first_frame_sent: bool,
    /// The protocol version we announced in `hello`; the supervisor's only
    /// mismatch signal is a plain `quit`, so this is how we recognise one.
    hello_protocol: u32,
    any_input: bool,
    input_deadline: Instant,
    next_heartbeat: Instant,
    /// Start creating panes for hot-plugged outputs once setup is finished.
    hotplug: bool,
    exit: Option<Exit>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("State")
            .field("panes", &self.panes.len())
            .field("windowed", &self.windowed)
            .field("has_ipc", &self.ipc.is_some())
            .finish_non_exhaustive()
    }
}

/// Connect, start the greeter and run until it exits. Returns the process exit
/// code. Every setup failure that is not a `NO_RETRY` case returns 0.
pub(crate) fn run(args: cli::Args, start: Instant) -> i32 {
    let fault = faults::from_env();
    faults::arm(fault);

    let mut client = match Client::connect(&args, fault, start) {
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
    fn connect(args: &cli::Args, fault: Option<Fault>, start: Instant) -> Result<Self, Setup> {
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
        let qh = event_queue.handle();

        let compositor = match CompositorState::bind(&globals, &qh) {
            Ok(compositor) => compositor,
            Err(error) => {
                tracing::warn!(%error, "wl_compositor is missing; exiting so the desktop can start");
                return Err(Setup::Clean);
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
        let gl = match Gl::new(display_ptr) {
            Ok(gl) => gl,
            Err(error) => {
                tracing::error!(%error, "EGL/GL is unavailable; this host cannot run the greeter");
                return Err(Setup::Exit(Exit::NoEgl));
            }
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
                    "standalone mode (no --ipc-fd); playback lands in M4"
                );
                None
            }
        };

        let state = State {
            registry: RegistryState::new(&globals),
            outputs: OutputState::new(&globals, &qh),
            seats: SeatState::new(&globals, &qh),
            compositor,
            layer_shell,
            xdg_shell,
            gl: Some(gl),
            ipc,
            panes: Vec::new(),
            keyboards: Vec::new(),
            pointers: Vec::new(),
            windowed: args.windowed,
            fault,
            start,
            first_frame_sent: false,
            hello_protocol: qgreet_proto::PROTOCOL_VERSION,
            any_input: false,
            input_deadline: start + NO_INPUT_GRACE,
            next_heartbeat: start + HEARTBEAT,
            hotplug: false,
            exit: None,
        };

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

        self.state.send_hello();
        self.state.note_existing_capabilities();

        let qh = self.event_queue.handle();
        if args.windowed {
            self.state.create_window(&qh);
        } else {
            self.state.create_layer_panes(&qh);
        }

        if let Err(error) = self.event_queue.roundtrip(&mut self.state) {
            tracing::warn!(%error, "Wayland roundtrip failed while mapping surfaces");
            return Err(Setup::Clean);
        }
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

        let wayland = calloop_wayland_source::WaylandSource::new(self.conn, self.event_queue);
        if let Err(error) = wayland.insert(handle) {
            tracing::error!(%error, "cannot watch the Wayland connection; failing open");
            return exit::CLEAN;
        }

        let mut code = exit::CLEAN;
        loop {
            if let Some(exit) = state.exit.take() {
                code = exit.code();
                break;
            }
            // Every frame and every event handler runs inside this catch: a
            // panic becomes one error log and a non-zero exit (the supervisor
            // restarts), never a hang (`docs/ARCHITECTURE.md` section 9).
            let dispatched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                event_loop.dispatch(Some(Duration::from_millis(100)), &mut state)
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
            if let Some(exit) = state.check_timers() {
                state.finish(exit);
                if let Some(exit) = state.exit.take() {
                    code = exit.code();
                }
                break;
            }
        }

        tracing::info!(code, "renderer exiting");
        code
    }
}

impl State {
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
                        audio = ui.audio,
                        "config received (UI arrives in M5)"
                    );
                }
                SupervisorMsg::Play { serial, path, .. } => {
                    tracing::debug!(serial, %path, "play received; video arrives in M4");
                }
                SupervisorMsg::Audio { enabled } => {
                    tracing::debug!(enabled, "audio gate received; audio arrives in M4");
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

        if self.windowed {
            let Some(xdg_shell) = self.xdg_shell.as_ref() else {
                return;
            };
            let fallback = (
                fallback.0.min(MAX_WINDOW.0).max(320),
                fallback.1.min(MAX_WINDOW.1).max(240),
            );
            let surface = self.compositor.create_surface(qh);
            let window = xdg_shell.create_window(surface, WindowDecorations::ServerDefault, qh);
            window.set_title("qgreet (windowed)");
            window.set_app_id("qgreet");
            window.set_min_size(Some((320, 240)));
            window.commit();
            self.panes.push(Pane {
                kind: PaneSurface::Xdg(window),
                output,
                gl: None,
                fallback,
            });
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
            layer.commit();
            self.panes.push(Pane {
                kind: PaneSurface::Layer(layer),
                output,
                gl: None,
                fallback,
            });
        }
    }

    fn create_layer_panes(&mut self, qh: &QueueHandle<Self>) {
        let outputs: Vec<_> = self.outputs.outputs().collect();
        if outputs.is_empty() {
            tracing::warn!("the compositor advertises no outputs yet; waiting for one");
            return;
        }
        for output in outputs {
            self.add_pane(qh, Some(output));
        }
    }

    fn create_window(&mut self, qh: &QueueHandle<Self>) {
        let output = self.outputs.outputs().next();
        self.add_pane(qh, output);
    }

    /// Create or resize the EGL surface for `surface`, draw one gradient frame
    /// and report the first presented frame once.
    fn draw_pane(
        &mut self,
        surface: &wl_surface::WlSurface,
        _qh: &QueueHandle<Self>,
        width: u32,
        height: u32,
    ) {
        let mut creation_failed = false;
        let mut draw_failed = false;

        if let Some(pane) = self
            .panes
            .iter_mut()
            .find(|pane| pane.wl_surface() == surface)
        {
            let (width, height) = if width == 0 || height == 0 {
                pane.fallback
            } else {
                (width, height)
            };
            let (width, height) = (width.max(1), height.max(1));

            if pane.gl.is_none() {
                let ptr = surface.id().as_ptr().cast::<c_void>();
                let gl = self.gl.as_ref();
                match gl.map(|gl| gl.create_surface(ptr, width, height)) {
                    Some(Ok(surface_gl)) => pane.gl = Some(surface_gl),
                    Some(Err(error)) => {
                        tracing::error!(%error, "cannot create the EGL surface for an output");
                        creation_failed = true;
                    }
                    None => creation_failed = true,
                }
            }

            if !creation_failed && let Some(gl) = pane.gl.as_mut() {
                let result: Result<(), GlError> = gl.resize(width, height).and_then(|()| gl.draw());
                if let Err(error) = result {
                    tracing::error!(%error, "EGL draw failed");
                    draw_failed = true;
                }
            }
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
        let first_frame_ms = self.start.elapsed().as_millis();
        // "Presented" here means the first EGL swap was committed to the
        // compositor; without wp_presentation this is the closest observable
        // point (`docs/PERF.md` records it).
        tracing::info!(first_frame_ms, "first frame presented");
        if let Some(ipc) = self.ipc.as_mut() {
            ipc.send(&RendererMsg::FirstFrame);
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
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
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
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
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
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        tracing::info!("output appeared");
        if self.hotplug {
            self.add_pane(qh, Some(output));
        }
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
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
        if self.panes.is_empty() {
            self.finish(Exit::CompositorGone);
        }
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
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let surface = layer.wl_surface().clone();
        let (width, height) = configure.new_size;
        self.draw_pane(&surface, qh, width, height);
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
        qh: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let surface = window.wl_surface().clone();
        let width = configure.new_size.0.map(std::num::NonZeroU32::get);
        let height = configure.new_size.1.map(std::num::NonZeroU32::get);
        self.draw_pane(&surface, qh, width.unwrap_or(0), height.unwrap_or(0));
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
                if capability_counts(capability, false) {
                    self.any_input = true;
                }
                tracing::debug!("touch capability present; drag unlock arrives in M5");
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
            Capability::Touch => {}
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
        let unlock_keys = [Keysym::Return, Keysym::KP_Enter, Keysym::space, Keysym::Up];
        if unlock_keys.contains(&event.keysym) {
            tracing::info!(keysym = ?event.keysym, "unlock key pressed");
            self.finish(Exit::Unlocked);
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
            if let PointerEventKind::Enter { serial } = event.kind {
                // The cursor is never visible over the greeter.
                pointer.set_cursor(serial, None, 0, 0);
                tracing::debug!(
                    x = event.position.0,
                    y = event.position.1,
                    "pointer entered; cursor hidden"
                );
            }
        }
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
    use super::{Exit, batch_exit, capability_counts, first_exit, ipc_reader};
    use crate::ipc::Ipc;
    use qgreet_proto::{PROTOCOL_VERSION, SupervisorMsg, exit};
    use smithay_client_toolkit::seat::Capability;
    use std::io;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;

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
    fn a_capability_counts_only_when_its_handler_exists() {
        assert!(capability_counts(Capability::Keyboard, true));
        assert!(!capability_counts(Capability::Keyboard, false));
        assert!(capability_counts(Capability::Pointer, true));
        assert!(!capability_counts(Capability::Pointer, false));
        // Touch needs no handler in M3, so it always counts.
        assert!(capability_counts(Capability::Touch, false));
    }
}
