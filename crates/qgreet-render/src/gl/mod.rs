//! EGL context group + the fallback gradient (`docs/ARCHITECTURE.md` section 5).
//!
//! One `glutin` EGL display owns every surface; each output surface gets its own
//! context, all sharing one surfaceless share context, and its own `glow` handle.
//! M3 only clears to the dark gradient; video and the glass card arrive in M4/M5.

use std::num::NonZeroU32;
use std::time::Instant;

use crate::startup;
use crate::ui::theme;
use glow::HasContext;
use glutin::config::{Config, ConfigTemplateBuilder, GlConfig};
use glutin::context::{ContextApi, ContextAttributesBuilder, NotCurrentContext, Version};
use glutin::display::{Display, DisplayApiPreference, GlDisplay};
use glutin::prelude::{GlSurface, NotCurrentGlContext, PossiblyCurrentGlContext};
use glutin::surface::{
    Surface as GlutinSurface, SurfaceAttributesBuilder, SwapInterval, WindowSurface,
};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};

mod timer;
use timer::{GpuTimers, Stage};

/// Which GL flavour the driver accepted; selects the shader header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Api {
    Gles,
    Gl,
}

/// Resolve a GL entry point through the live EGL display; mpv's render context
/// calls this through `OpenGLInitParams` while the share context is current.
pub(crate) fn proc_address(display: &'static Display, name: &str) -> *mut std::ffi::c_void {
    let Ok(name) = std::ffi::CString::new(name) else {
        return std::ptr::null_mut();
    };
    display.get_proc_address(&name).cast_mut()
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum GlError {
    #[error("EGL: {0}")]
    Egl(#[from] glutin::error::Error),
    #[error("no EGL config offers a window surface")]
    NoConfig,
    #[error("GL: {0}")]
    Gl(String),
    #[error("the GL context was lost")]
    ContextLost,
    #[error("null native {what} pointer")]
    NullHandle { what: &'static str },
}

/// The EGL display, the chosen config and the shared context.
pub(crate) struct Gl {
    /// Leaked: mpv's render context holds this pointer for the process lifetime.
    display: &'static Display,
    config: Config,
    /// `None` only while the share context is current (or after context loss).
    share: Option<NotCurrentContext>,
    /// Entry points loaded once while the share context was current.
    share_gl: glow::Context,
    /// Countdown to the next `glGetError` drain on the share context.
    share_error_countdown: u32,
    /// The `GL_RENDERER` string, kept so callers can log/report which renderer
    /// was chosen (hardware vs llvmpipe) without re-querying GL.
    renderer: String,
}

/// Check `glGetError` every this many frames and share-context calls. Doing it
/// every time would force a pipeline flush; an error stays latched until it is
/// read, so a slower cadence still catches every one.
const GL_ERROR_CHECK_INTERVAL: u32 = 30;

/// The six linked shader programs. A surface compiles them on its own context;
/// the struct keeps the six ids together so one VAO can serve every draw (every
/// vertex shader derives its corners from `gl_VertexID`).
#[derive(Clone, Copy)]
struct Programs {
    gradient: glow::Program,
    texture: glow::Program,
    ui_shape: glow::Program,
    ui_text: glow::Program,
    glass: glow::Program,
    blur: glow::Program,
}

/// Report latched GL errors. `glGetError` clears one error per call, so drain a
/// bounded number and never spin on a broken driver. Errors are never fatal:
/// the greeter must keep running, but they have to be visible in the log.
fn drain_gl_errors(gl: &glow::Context, context: &'static str) {
    for _ in 0..8 {
        // SAFETY: `gl` is the context current on this thread, which is what
        // `glGetError` requires.
        let code = unsafe { gl.get_error() };
        if code == glow::NO_ERROR {
            return;
        }
        tracing::warn!(code = format_args!("{code:#06x}"), context, "GL error");
    }
}

/// Pick an opaque window config: no alpha channel when the driver offers one,
/// otherwise the old 8-bit-alpha config. Both paths are window-surface configs.
fn find_opaque_config(display: &'static Display) -> Result<Config, GlError> {
    // Dev/evidence only: force the fallback so the alpha regression run can
    // prove the colour-mask discipline on drivers that offer an opaque config.
    let force_alpha = std::env::var("QGREET_ALPHA_EGL8").as_deref() == Ok("1");
    if !force_alpha {
        let opaque = ConfigTemplateBuilder::new().with_alpha_size(0).build();
        // SAFETY: `display` is the live EGL display leaked in `Gl::new`; the
        // iterator borrows it only for this call.
        let mut configs = unsafe { display.find_configs(opaque) }?;
        if let Some(config) = configs.find(|config| config.alpha_size() == 0) {
            return Ok(config);
        }
    }

    let fallback = ConfigTemplateBuilder::new().with_alpha_size(8).build();
    // SAFETY: as above.
    let config = unsafe { display.find_configs(fallback) }?
        .next()
        .ok_or(GlError::NoConfig)?;
    if force_alpha {
        tracing::info!("forcing an 8-bit alpha EGL config for the alpha check");
    } else {
        tracing::warn!(
            alpha_size = config.alpha_size(),
            "no opaque EGL config; keeping the window opaque with colour masking"
        );
    }
    Ok(config)
}

impl std::fmt::Debug for Gl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Gl")
            .field("has_share", &self.share.is_some())
            .finish_non_exhaustive()
    }
}

impl Gl {
    /// Build the EGL display from the live `wl_display` pointer.
    pub(crate) fn new(display_ptr: *mut std::ffi::c_void) -> Result<Self, GlError> {
        let handle = WaylandDisplayHandle::new(
            std::ptr::NonNull::new(display_ptr)
                .ok_or(GlError::NullHandle { what: "wl_display" })?,
        );
        // SAFETY: `display_ptr` is the live `wl_display` owned by the Wayland
        // connection, which outlives every EGL object created here.
        let display =
            unsafe { Display::new(RawDisplayHandle::Wayland(handle), DisplayApiPreference::Egl) }?;
        // mpv keeps a `&'static Display` through its render context and the
        // process exits after the greeter, so leaking it is the simplest
        // lifetime that is actually true.
        let display: &'static Display = Box::leak(Box::new(display));
        startup::mark("egl display");

        // The greeter is an opaque window: prefer an EGL config with no alpha
        // channel so the compositor can never show the desktop through an
        // antialiased shadow or glass edge. Some drivers only offer alpha
        // configs; fall back to one and keep the window opaque with a colour
        // mask and an explicit opaque region.
        let config = find_opaque_config(display)?;
        tracing::info!(
            alpha_size = config.alpha_size(),
            color_buffer = ?config.color_buffer_type(),
            "EGL config"
        );
        startup::mark("egl config");

        // A context with no surface, used only as the share source. Creating it
        // first means every real context can share unconditionally.
        let (share, _api) = create_context(display, &config, None)?;
        let current = make_surfaceless_current(share)?;
        // SAFETY: the share context is current on this thread.
        let share_gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| display.get_proc_address(name))
        };
        // SAFETY: the share context is current; both are read-only queries.
        let (vendor, renderer, version) = unsafe {
            (
                share_gl.get_parameter_string(glow::VENDOR),
                share_gl.get_parameter_string(glow::RENDERER),
                share_gl.get_parameter_string(glow::VERSION),
            )
        };
        tracing::info!(%vendor, %renderer, %version, "OpenGL context");
        startup::mark("egl share current");
        let share = current.make_not_current()?;

        Ok(Self {
            display,
            config,
            share: Some(glutin::context::NotCurrentContext::Egl(share)),
            share_gl,
            share_error_countdown: 0,
            renderer,
        })
    }

    /// The leaked EGL display, for mpv's `get_proc_address` callback.
    pub(crate) fn display(&self) -> &'static Display {
        self.display
    }

    /// The `GL_RENDERER` string chosen at creation (e.g. an Intel/AMD driver or
    /// `llvmpipe`). Used to log which renderer the greeter settled on.
    pub(crate) fn renderer(&self) -> &str {
        &self.renderer
    }

    /// Run `f` with the surfaceless share context current. All mpv render calls
    /// and every shared-object creation go through here (render thread only).
    pub(crate) fn with_share_current<T>(
        &mut self,
        f: impl FnOnce(&glow::Context) -> T,
    ) -> Result<T, GlError> {
        let share = self.share.take().ok_or(GlError::ContextLost)?;
        let current = make_surfaceless_current(share)?;
        let out = f(&self.share_gl);
        self.share_error_countdown = self.share_error_countdown.saturating_sub(1);
        if self.share_error_countdown == 0 {
            self.share_error_countdown = GL_ERROR_CHECK_INTERVAL;
            drain_gl_errors(&self.share_gl, "share");
        }
        let share = current.make_not_current()?;
        self.share = Some(glutin::context::NotCurrentContext::Egl(share));
        Ok(out)
    }

    /// Create one window surface + context for an output surface.
    ///
    /// `wl_surface_ptr` is the raw `wl_surface`; `glutin` creates the
    /// `wl_egl_window` and resizes it later through [`SurfaceGl::resize`].
    pub(crate) fn create_surface(
        &self,
        wl_surface_ptr: *mut std::ffi::c_void,
        width: u32,
        height: u32,
        alpha_check: bool,
    ) -> Result<SurfaceGl, GlError> {
        let handle = WaylandWindowHandle::new(
            std::ptr::NonNull::new(wl_surface_ptr)
                .ok_or(GlError::NullHandle { what: "wl_surface" })?,
        );
        let (width, height) = nonzero_size(width, height)?;
        let attributes = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            RawWindowHandle::Wayland(handle),
            width,
            height,
        );
        // SAFETY: the `wl_surface` is live for as long as this surface object,
        // and the config was chosen for window surfaces.
        let surface = unsafe {
            self.display
                .create_window_surface(&self.config, &attributes)
        }?;

        // Share the group with the surfaceless context created in `new`.
        let (not_current, api) = create_context(self.display, &self.config, self.share.as_ref())?;
        let current = not_current.make_current(&surface)?;
        startup::mark("surface context");
        // Pace purely on `wl_surface.frame` callbacks: a non-zero swap interval
        // would throttle a second time and make a 60 Hz callback look like
        // 30 Hz. A failure only risks tearing, so it is logged, never fatal.
        if let Err(error) = surface.set_swap_interval(&current, SwapInterval::DontWait) {
            tracing::warn!(%error, "cannot disable the EGL swap interval; pacing may stutter");
        }
        // SAFETY: a context is current on this thread, so loading entry points
        // and creating objects is valid; the resources are owned by `SurfaceGl`.
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| self.display.get_proc_address(name))
        };
        // All six programs are built here, on the surface context that will draw
        // them. (An earlier attempt compiled them on a helper context in the
        // share group to overlap this; measured on the ADL GT2 it added ~40 ms:
        // the driver serialises the two contexts and the helper pays its own
        // lazy GL init, so the inline path is both shorter and simpler.)
        let programs = build_all_programs(&gl, api)?;
        let Programs {
            gradient: program,
            texture: texture_program,
            ui_shape: ui_shape_program,
            ui_text: ui_text_program,
            glass: glass_program,
            blur: blur_program,
        } = programs;
        // SAFETY: the surface context is current. Every vertex shader derives
        // its corners from `gl_VertexID`, so one empty VAO serves all draws.
        let vao = unsafe { gl.create_vertex_array().map_err(GlError::Gl)? };
        startup::mark("surface programs");
        // SAFETY: the context is current and all programs are linked.
        let (gradient_alpha, texture_tex, texture_uv, texture_alpha) = unsafe {
            (
                gl.get_uniform_location(program, "u_alpha"),
                gl.get_uniform_location(texture_program, "u_tex"),
                gl.get_uniform_location(texture_program, "u_uv"),
                gl.get_uniform_location(texture_program, "u_alpha"),
            )
        };
        // SAFETY: as above.
        let shape_uniforms = unsafe { ShapeUniforms::load(&gl, ui_shape_program) };
        // SAFETY: as above.
        let ui_text_uniforms = unsafe { TextUniforms::load(&gl, ui_text_program) };
        // SAFETY: as above.
        let glass_uniforms = unsafe { GlassUniforms::load(&gl, glass_program) };
        // SAFETY: as above.
        let blur_uniforms = unsafe { BlurUniforms::load(&gl, blur_program) };
        // Dev/evidence only: per-stage GL timer queries (`QGREET_GPU_TIMERS=1`).
        let gpu_timers = if std::env::var("QGREET_GPU_TIMERS").as_deref() == Ok("1") {
            let timers = GpuTimers::new(&gl);
            if timers.is_none() {
                tracing::warn!("GPU timer queries are not available on this driver");
            }
            timers
        } else {
            None
        };
        let not_current = current.make_not_current()?;
        startup::mark("surface ready");

        Ok(SurfaceGl {
            surface,
            context: Some(not_current),
            gl,
            program,
            texture_program,
            ui_shape_program,
            ui_text_program,
            glass_program,
            blur_program,
            vao,
            gradient_alpha,
            texture_tex,
            texture_uv,
            texture_alpha,
            shape_uniforms,
            ui_text_uniforms,
            glass_uniforms,
            blur_uniforms,
            glass: None,
            blur_key: None,
            blur_counts: BlurCounts::default(),
            gpu_timers,
            glass_failed: false,
            alpha_check,
            capture_first: std::env::var_os("QGREET_CAPTURE_FIRST_FRAME")
                .map(std::path::PathBuf::from)
                .filter(|path| !path.as_os_str().is_empty()),
            captured_first: false,
            alpha_frames: 0,
            alpha_failures: 0,
            alpha_min: 255,
            alpha_bad_logged: 0,
            error_countdown: 0,
            width,
            height,
        })
    }

    /// Create a surfaceless context in the share group for the mpv worker
    /// thread. The caller moves it to that thread and makes it current there.
    pub(crate) fn create_video_context(&self) -> Result<NotCurrentContext, GlError> {
        let (context, _api) = create_context(self.display, &self.config, self.share.as_ref())?;
        Ok(context)
    }

    /// Upload RGBA8 pixels (top row first) into a shared texture. The rows are
    /// reversed because the full-screen shader samples `v_uv.y = 0` at the
    /// bottom, and GL's first texture row is `v = 0`; the video FBO is already
    /// bottom-up, so only an uploaded image needs the flip.
    pub(crate) fn upload_texture(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<glow::Texture, GlError> {
        let (width, height) = nonzero_size(width, height)?;
        let bottom_up = rows_bottom_up(rgba, width.get());
        self.with_share_current(|gl| {
            // SAFETY: the share context is current; `bottom_up` is exactly
            // w*h*4 bytes (checked by the poster decoder).
            unsafe { create_rgba_texture(gl, width.get(), height.get(), Some(&bottom_up)) }
        })?
    }

    /// Upload an 8-bit coverage bitmap (top row first) as a shared R8 texture.
    /// `UNPACK_ALIGNMENT` is 1 because a run width is rarely a multiple of 4.
    pub(crate) fn upload_alpha(
        &mut self,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<glow::Texture, GlError> {
        let (width, height) = nonzero_size(width, height)?;
        let length = width.get() as usize * height.get() as usize;
        let Some(pixels) = data.get(..length) else {
            return Err(GlError::Gl(format!(
                "text bitmap is {} bytes, expected {length}",
                data.len()
            )));
        };
        self.with_share_current(|gl| {
            // SAFETY: the share context is current and `data` has at least
            // `width * height` bytes.
            unsafe {
                let texture = gl.create_texture().map_err(GlError::Gl)?;
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MAG_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_S,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_T,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::R8 as i32,
                    width.get() as i32,
                    height.get() as i32,
                    0,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(pixels)),
                );
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                gl.bind_texture(glow::TEXTURE_2D, None);
                Ok(texture)
            }
        })?
    }

    /// Delete a shared texture (a text run the card no longer shows).
    pub(crate) fn delete_texture(&mut self, texture: glow::Texture) {
        if let Err(error) = self.with_share_current(|gl| {
            // SAFETY: the share context is current and owns the texture.
            unsafe { gl.delete_texture(texture) };
        }) {
            tracing::debug!(%error, "cannot delete a text texture");
        }
    }

    /// Create an offscreen RGBA8 render target (poster capture).
    pub(crate) fn create_target(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<(glow::Framebuffer, glow::Texture), GlError> {
        let (width, height) = nonzero_size(width, height)?;
        self.with_share_current(|gl| {
            // SAFETY: the share context is current.
            unsafe {
                let texture = create_rgba_texture(gl, width.get(), height.get(), None)?;
                let fbo = gl.create_framebuffer().map_err(GlError::Gl)?;
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                if status != glow::FRAMEBUFFER_COMPLETE {
                    return Err(GlError::Gl(format!(
                        "poster FBO is incomplete (status {status:#x})"
                    )));
                }
                Ok((fbo, texture))
            }
        })?
    }

    /// GPU-downscale a shared video texture into `target`. The texture is
    /// owned by the mpv worker; the caller only passes a published (fenced)
    /// frame, so the read is safe without touching the worker's context.
    pub(crate) fn blit_texture(
        &mut self,
        texture: glow::Texture,
        source_width: u32,
        source_height: u32,
        target: glow::Framebuffer,
        width: u32,
        height: u32,
    ) -> Result<(), GlError> {
        self.with_share_current(|gl| {
            // SAFETY: the texture and target belong to the share group. A
            // temporary read FBO attaches the texture only for this blit.
            unsafe {
                let read = gl.create_framebuffer().map_err(GlError::Gl)?;
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(read));
                gl.framebuffer_texture_2d(
                    glow::READ_FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(target));
                gl.blit_framebuffer(
                    0,
                    0,
                    source_width as i32,
                    source_height as i32,
                    0,
                    0,
                    width as i32,
                    height as i32,
                    glow::COLOR_BUFFER_BIT,
                    glow::LINEAR,
                );
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
                gl.delete_framebuffer(read);
                Ok(())
            }
        })?
    }

    /// Start an asynchronous readback of `fbo` into a pixel-pack buffer.
    pub(crate) fn read_to_pbo(
        &mut self,
        fbo: glow::Framebuffer,
        width: u32,
        height: u32,
        pbo: glow::Buffer,
    ) -> Result<(), GlError> {
        self.with_share_current(|gl| {
            // SAFETY: the FBO is complete and the PBO was allocated for exactly
            // this read; `read_pixels` writes into the bound pack buffer.
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(pbo));
                gl.read_pixels(
                    0,
                    0,
                    width as i32,
                    height as i32,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::BufferOffset(0),
                );
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            }
        })?;
        Ok(())
    }

    /// Insert a GPU-completion fence after commands already queued on the share
    /// context, then poll it without waiting.
    pub(crate) fn insert_fence(&mut self) -> Result<glow::Fence, GlError> {
        self.with_share_current(|gl| {
            // SAFETY: the share context is current and supports sync objects.
            unsafe {
                gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0)
                    .map_err(GlError::Gl)
            }
        })?
    }

    /// Return whether the GPU has completed work before this fence. Zero timeout
    /// is essential: the renderer main loop must never block on the GPU.
    pub(crate) fn fence_signaled(&mut self, fence: glow::Fence) -> Result<bool, GlError> {
        self.with_share_current(|gl| {
            // SAFETY: the fence was created by this share group and remains live.
            unsafe {
                let status = gl.client_wait_sync(fence, 0, 0);
                poll_result(status)
                    .ok_or_else(|| GlError::Gl(format!("GPU fence wait failed ({status:#x})")))
            }
        })?
    }

    /// Delete a GPU fence once signaled or discarded.
    pub(crate) fn delete_fence(&mut self, fence: glow::Fence) {
        if let Err(error) = self.with_share_current(|gl| {
            // SAFETY: the share context is current and owns this sync object.
            unsafe {
                gl.delete_sync(fence);
            }
        }) {
            tracing::debug!(%error, "cannot delete the GPU fence");
        }
    }

    /// Allocate a pixel-pack buffer of `bytes`.
    pub(crate) fn create_pbo(&mut self, bytes: usize) -> Result<glow::Buffer, GlError> {
        self.with_share_current(|gl| {
            // SAFETY: the share context is current; the buffer is empty and only
            // sized, `read_pixels` fills it later.
            unsafe {
                let pbo = gl.create_buffer().map_err(GlError::Gl)?;
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(pbo));
                gl.buffer_data_size(glow::PIXEL_PACK_BUFFER, bytes as i32, glow::STREAM_READ);
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
                Ok(pbo)
            }
        })?
    }

    /// Map the PBO and copy it out. Callers must verify the inserted fence first,
    /// so the readback never blocks on unfinished GPU work.
    pub(crate) fn map_pbo(&mut self, pbo: glow::Buffer, bytes: usize) -> Result<Vec<u8>, GlError> {
        self.with_share_current(|gl| {
            // SAFETY: the PBO is bound, sized `bytes` and owned here. The map is
            // read-only and unmapped before the context is released.
            unsafe {
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(pbo));
                let pointer = gl.map_buffer_range(
                    glow::PIXEL_PACK_BUFFER,
                    0,
                    bytes as i32,
                    glow::MAP_READ_BIT,
                );
                if pointer.is_null() {
                    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
                    return Err(GlError::Gl("could not map the poster readback".into()));
                }
                let pixels = std::slice::from_raw_parts(pointer, bytes).to_vec();
                gl.unmap_buffer(glow::PIXEL_PACK_BUFFER);
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
                Ok(pixels)
            }
        })?
    }

    /// Delete a poster-capture target (FBO + its texture).
    pub(crate) fn delete_target(&mut self, fbo: glow::Framebuffer, texture: glow::Texture) {
        if let Err(error) = self.with_share_current(|gl| {
            // SAFETY: the share context is current and owns both objects.
            unsafe {
                gl.delete_framebuffer(fbo);
                gl.delete_texture(texture);
            }
        }) {
            tracing::debug!(%error, "cannot delete the poster target");
        }
    }

    /// Delete a poster-capture pixel-pack buffer.
    pub(crate) fn delete_pbo(&mut self, pbo: glow::Buffer) {
        if let Err(error) = self.with_share_current(|gl| {
            // SAFETY: the share context is current and owns the buffer.
            unsafe {
                gl.delete_buffer(pbo);
            }
        }) {
            tracing::debug!(%error, "cannot delete the poster readback buffer");
        }
    }
}

/// The shared FBO + texture mpv renders each frame into.
pub(crate) struct VideoFbo {
    fbo: glow::Framebuffer,
    texture: glow::Texture,
    width: u32,
    height: u32,
}

impl VideoFbo {
    pub(crate) fn fbo(&self) -> i32 {
        // SAFETY: `fbo` was created by this context group and is live.
        let raw = self.fbo.0;
        raw.get() as i32
    }

    pub(crate) fn texture(&self) -> glow::Texture {
        self.texture
    }

    pub(crate) fn aspect(&self) -> f32 {
        self.width as f32 / self.height as f32
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }
}

impl std::fmt::Debug for VideoFbo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VideoFbo")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Create a 2D RGBA8 texture, optionally uploading pixels.
///
/// # Safety
/// A GL context must be current on this thread.
/// Reverse the row order of top-first RGBA8 pixels so GL samples them upright
/// (`v = 0` is the bottom of a texture). A malformed length is returned
/// unchanged; the poster decoder already rejects those before upload.
fn rows_bottom_up(rgba: &[u8], width: u32) -> Vec<u8> {
    let row = width as usize * 4;
    if row == 0 || !rgba.len().is_multiple_of(row) {
        return rgba.to_vec();
    }
    let mut bottom_up = Vec::with_capacity(rgba.len());
    for chunk in rgba.chunks_exact(row).rev() {
        bottom_up.extend_from_slice(chunk);
    }
    bottom_up
}

unsafe fn create_rgba_texture(
    gl: &glow::Context,
    width: u32,
    height: u32,
    rgba: Option<&[u8]>,
) -> Result<glow::Texture, GlError> {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let texture = gl.create_texture().map_err(GlError::Gl)?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            width as i32,
            height as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(rgba),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
        Ok(texture)
    }
}

unsafe fn create_glass_level(
    gl: &glow::Context,
    width: u32,
    height: u32,
) -> Result<GlassLevel, GlError> {
    let (width, height) = nonzero_size(width, height)?;
    // SAFETY: guaranteed by the caller; the context is current.
    unsafe {
        let texture = create_rgba_texture(gl, width.get(), height.get(), None)?;
        let fbo = gl.create_framebuffer().map_err(GlError::Gl)?;
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(texture),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if status != glow::FRAMEBUFFER_COMPLETE {
            return Err(GlError::Gl(format!(
                "glass FBO is incomplete (status {status:#x})"
            )));
        }
        Ok(GlassLevel {
            fbo,
            texture,
            width: width.get(),
            height: height.get(),
        })
    }
}

fn nonzero_size(width: u32, height: u32) -> Result<(NonZeroU32, NonZeroU32), GlError> {
    let width = NonZeroU32::new(width.max(1)).ok_or(GlError::NoConfig)?;
    let height = NonZeroU32::new(height.max(1)).ok_or(GlError::NoConfig)?;
    Ok((width, height))
}

/// Make the EGL context current with no surface. mpv's render context only
/// needs the share group, not a window.
pub(crate) fn make_surfaceless_current(
    context: glutin::context::NotCurrentContext,
) -> Result<glutin::api::egl::context::PossiblyCurrentContext, GlError> {
    match context {
        glutin::context::NotCurrentContext::Egl(context) => Ok(context.make_current_surfaceless()?),
        #[allow(unreachable_patterns)]
        _ => Err(GlError::Gl("the EGL backend is required".into())),
    }
}

/// Create a video FBO + texture in the caller's current context.
///
/// # Safety
/// A GL context in the greeter's share group must be current on this thread.
pub(crate) unsafe fn create_shared_video_fbo(
    gl: &glow::Context,
    width: u32,
    height: u32,
) -> Result<VideoFbo, GlError> {
    let (width, height) = nonzero_size(width, height)?;
    // SAFETY: guaranteed by the caller.
    unsafe {
        let texture = create_rgba_texture(gl, width.get(), height.get(), None)?;
        let fbo = gl.create_framebuffer().map_err(GlError::Gl)?;
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(texture),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if status != glow::FRAMEBUFFER_COMPLETE {
            return Err(GlError::Gl(format!(
                "video FBO is incomplete (status {status:#x})"
            )));
        }
        Ok(VideoFbo {
            fbo,
            texture,
            width: width.get(),
            height: height.get(),
        })
    }
}

/// Delete a video FBO + texture in the caller's current context.
///
/// # Safety
/// A GL context in the greeter's share group must be current on this thread,
/// and `fbo` must not be used afterwards.
pub(crate) unsafe fn delete_shared_video_fbo(gl: &glow::Context, fbo: VideoFbo) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        gl.delete_framebuffer(fbo.fbo);
        gl.delete_texture(fbo.texture);
    }
}

fn create_context(
    display: &Display,
    config: &Config,
    share: Option<&NotCurrentContext>,
) -> Result<(NotCurrentContext, Api), GlError> {
    // Prefer GLES 3.0 (the common EGL case) and fall back to desktop GL 3.3.
    let mut builder = ContextAttributesBuilder::new()
        .with_context_api(ContextApi::Gles(Some(Version::new(3, 0))));
    if let Some(share) = share {
        builder = builder.with_sharing(share);
    }
    let attributes = builder.build(None);
    // SAFETY: the display/config are live and `attributes` owns the share
    // source for the duration of the call.
    match unsafe { display.create_context(config, &attributes) } {
        Ok(context) => Ok((context, Api::Gles)),
        Err(primary) => {
            let mut builder = ContextAttributesBuilder::new()
                .with_context_api(ContextApi::OpenGl(Some(Version::new(3, 3))));
            if let Some(share) = share {
                builder = builder.with_sharing(share);
            }
            let attributes = builder.build(None);
            // SAFETY: as above.
            match unsafe { display.create_context(config, &attributes) } {
                Ok(context) => Ok((context, Api::Gl)),
                Err(_) => Err(GlError::Egl(primary)),
            }
        }
    }
}

const VERTEX_BODY: &str = r"
out vec2 v_uv;
void main() {
    vec2 verts[3] = vec2[3](vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    vec2 p = verts[gl_VertexID];
    v_uv = (p + 1.0) * 0.5;
    gl_Position = vec4(p, 0.0, 1.0);
}
";

// Dark, slightly diagonal fallback. `v_uv.y` is 0 at the bottom edge and 1 at
// the top (GL clip space), so `mix(bottom, top, v_uv.y)`.
const FRAGMENT_BODY: &str = r"
in vec2 v_uv;
uniform float u_alpha;
void main() {
    vec3 bottom = vec3(0.106, 0.133, 0.188);
    vec3 top = vec3(0.043, 0.055, 0.078);
    vec3 color = mix(bottom, top, v_uv.y);
    color += vec3(0.018) * v_uv.x * (1.0 - v_uv.y);
    frag_color = vec4(color, u_alpha);
}
";

// One textured full-screen quad. `u_uv` is (scale.xy, offset.xy): cover-fit is
// a crop of the central sub-rect, so the video is never distorted and never
// letterboxed.
const TEXTURE_FRAGMENT_BODY: &str = r"
in vec2 v_uv;
uniform sampler2D u_tex;
uniform vec4 u_uv;
uniform float u_alpha;
void main() {
    vec4 color = texture(u_tex, v_uv * u_uv.xy + u_uv.zw);
    // The video texture may carry its own alpha; the window is opaque and the
    // only transparency is the fade uniform, so ignore the sampled alpha.
    frag_color = vec4(color.rgb, u_alpha);
}
";

fn vertex_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}{VERTEX_BODY}")
}

fn fragment_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\nprecision mediump float;\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}out vec4 frag_color;\n{FRAGMENT_BODY}")
}

fn texture_fragment_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\nprecision mediump float;\nprecision mediump sampler2D;\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}out vec4 frag_color;\n{TEXTURE_FRAGMENT_BODY}")
}

fn build_gradient(gl: &glow::Context, api: Api) -> Result<glow::Program, GlError> {
    build_program(gl, api, &fragment_source(api))
}

fn build_texture(gl: &glow::Context, api: Api) -> Result<glow::Program, GlError> {
    build_program(gl, api, &texture_fragment_source(api))
}

/// Build all six programs on the current context. The caller owns the single
/// VAO every draw shares; these return programs only (a VAO is per-context and
/// not shared, so building one here would just leak it).
fn build_all_programs(gl: &glow::Context, api: Api) -> Result<Programs, GlError> {
    Ok(Programs {
        gradient: build_gradient(gl, api)?,
        texture: build_texture(gl, api)?,
        ui_shape: build_ui_shape(gl, api)?,
        ui_text: build_ui_text(gl, api)?,
        glass: build_glass(gl, api)?,
        blur: build_blur(gl, api)?,
    })
}

// --- Glass card and text quads -------------------------------------------------
//
// One six-vertex quad is generated from `gl_VertexID`; every draw sets the same
// quad uniforms, so there is no vertex buffer. The shape shader evaluates a
// rounded-box SDF (fill, hairline border, top veil, or a soft shadow when
// `u_softness > 0`); the text shader samples an R8 run bitmap.

const UI_VERTEX_BODY: &str = r"
out vec2 v_local;
out vec2 v_uv;
uniform vec2 u_viewport;
uniform vec2 u_center;
uniform vec2 u_quad;
uniform float u_rotation;
void main() {
    vec2 verts[6] = vec2[6](
        vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0),
        vec2(-1.0, 1.0), vec2(1.0, -1.0), vec2(1.0, 1.0));
    vec2 corner = verts[gl_VertexID];
    vec2 local = corner * u_quad;
    float c = cos(u_rotation);
    float s = sin(u_rotation);
    vec2 p = vec2(local.x * c - local.y * s, local.x * s + local.y * c);
    gl_Position = vec4((u_center + p) / u_viewport * 2.0 - 1.0, 0.0, 1.0);
    v_local = local;
    // The run bitmap is uploaded top row first; v_uv.y = 0 is its top.
    v_uv = vec2(corner.x * 0.5 + 0.5, 0.5 - corner.y * 0.5);
}
";

const SHAPE_FRAGMENT_BODY: &str = r"
in vec2 v_local;
uniform vec4 u_color;
uniform vec2 u_half;
uniform float u_radius;
uniform float u_border;
uniform vec4 u_border_color;
uniform float u_softness;
uniform float u_veil_alpha;
uniform float u_veil_height;
float sd_round_box(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - b + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2(0.0))) - r;
}
void main() {
    float d = sd_round_box(v_local, u_half, u_radius);
    float aa = 1.0;
    if (u_softness > 0.0) {
        // One-quad soft shadow: opaque at the card edge, gone `u_softness` out.
        frag_color = vec4(u_color.rgb, u_color.a * (1.0 - smoothstep(0.0, u_softness, d)));
        return;
    }
    float mask = 1.0 - smoothstep(-aa, aa, d);
    float border_a = 0.0;
    if (u_border > 0.0) {
        border_a = mask * smoothstep(-u_border - aa, -u_border + aa, d);
    }
    float fill_a = u_color.a * mask;
    float edge_a = u_border_color.a * border_a;
    vec3 rgb = u_border_color.rgb * edge_a + u_color.rgb * fill_a * (1.0 - edge_a);
    float a = edge_a + fill_a * (1.0 - edge_a);
    if (u_veil_alpha > 0.0) {
        float t = clamp((u_half.y - v_local.y) / (2.0 * u_half.y), 0.0, 1.0);
        float veil = u_veil_alpha * (1.0 - smoothstep(0.0, u_veil_height, t));
        rgb = mix(rgb, vec3(1.0), veil);
        a = max(a, veil);
    }
    frag_color = vec4(rgb, a);
}
";

const UI_TEXT_FRAGMENT_BODY: &str = r"
in vec2 v_uv;
uniform sampler2D u_tex;
uniform vec4 u_color;
void main() {
    float alpha = texture(u_tex, v_uv).r;
    frag_color = vec4(u_color.rgb, u_color.a * alpha);
}
";

fn ui_vertex_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}{UI_VERTEX_BODY}")
}

fn shape_fragment_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\nprecision highp float;\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}out vec4 frag_color;\n{SHAPE_FRAGMENT_BODY}")
}

fn ui_text_fragment_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\nprecision highp float;\nprecision highp sampler2D;\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}out vec4 frag_color;\n{UI_TEXT_FRAGMENT_BODY}")
}

fn build_ui_shape(gl: &glow::Context, api: Api) -> Result<glow::Program, GlError> {
    build_program_with(gl, &ui_vertex_source(api), &shape_fragment_source(api))
}

fn build_ui_text(gl: &glow::Context, api: Api) -> Result<glow::Program, GlError> {
    build_program_with(gl, &ui_vertex_source(api), &ui_text_fragment_source(api))
}

// --- Glass (dual-Kawase blur + composite) --------------------------------------
//
// The card region of the shared video texture is copied at half size into
// `level[0]`, blurred by alternating down/up passes (each halving the
// resolution), then composited with the rounded-rect mask, tint, veil, border
// and a saturation/brightness lift. Nothing outside the card quad is touched.

const GLASS_VERTEX_BODY: &str = r"
out vec2 v_local;
out vec2 v_uv;
uniform vec2 u_viewport;
uniform vec2 u_center;
uniform vec2 u_quad;
uniform float u_rotation;
void main() {
    vec2 verts[6] = vec2[6](
        vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0),
        vec2(-1.0, 1.0), vec2(1.0, -1.0), vec2(1.0, 1.0));
    vec2 corner = verts[gl_VertexID];
    vec2 local = corner * u_quad;
    float c = cos(u_rotation);
    float s = sin(u_rotation);
    vec2 p = vec2(local.x * c - local.y * s, local.x * s + local.y * c);
    gl_Position = vec4((u_center + p) / u_viewport * 2.0 - 1.0, 0.0, 1.0);
    v_local = local;
    // Blur targets are filled bottom-up (full-screen triangle), so v = 0 is the
    // bottom of the region: no flip here, unlike the top-row-first text bitmaps.
    v_uv = vec2(corner.x * 0.5 + 0.5, corner.y * 0.5 + 0.5);
}
";

const GLASS_FRAGMENT_BODY: &str = r"
in vec2 v_local;
in vec2 v_uv;
uniform sampler2D u_tex;
uniform vec4 u_tint;
uniform vec2 u_half;
uniform float u_radius;
uniform float u_border;
uniform vec4 u_border_color;
uniform float u_veil_alpha;
uniform float u_veil_height;
uniform float u_saturation;
uniform float u_brightness;
float sd_round_box(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - b + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2(0.0))) - r;
}
void main() {
    vec3 color = texture(u_tex, v_uv).rgb;
    float luma = dot(color, vec3(0.2126, 0.7152, 0.0722));
    color = mix(vec3(luma), color, u_saturation) * u_brightness;
    color = mix(color, u_tint.rgb, u_tint.a);
    float d = sd_round_box(v_local, u_half, u_radius);
    float mask = 1.0 - smoothstep(-1.0, 1.0, d);
    float border_a = 0.0;
    if (u_border > 0.0) {
        border_a = mask * smoothstep(-u_border - 1.0, -u_border + 1.0, d);
    }
    color = mix(color, u_border_color.rgb, border_a * u_border_color.a);
    float t = clamp((u_half.y - v_local.y) / (2.0 * u_half.y), 0.0, 1.0);
    float veil = u_veil_alpha * (1.0 - smoothstep(0.0, u_veil_height, t));
    color = mix(color, vec3(1.0), veil);
    frag_color = vec4(color, mask);
}
";

const BLUR_FRAGMENT_BODY: &str = r"
in vec2 v_uv;
uniform sampler2D u_tex;
uniform vec2 u_texel;
void main() {
    vec4 sum = texture(u_tex, v_uv) * 4.0;
    sum += texture(u_tex, v_uv + vec2(u_texel.x, 0.0)) * 2.0;
    sum += texture(u_tex, v_uv - vec2(u_texel.x, 0.0)) * 2.0;
    sum += texture(u_tex, v_uv + vec2(0.0, u_texel.y)) * 2.0;
    sum += texture(u_tex, v_uv - vec2(0.0, u_texel.y)) * 2.0;
    sum += texture(u_tex, v_uv + u_texel);
    sum += texture(u_tex, v_uv - u_texel);
    sum += texture(u_tex, v_uv + vec2(u_texel.x, -u_texel.y));
    sum += texture(u_tex, v_uv + vec2(-u_texel.x, u_texel.y));
    frag_color = sum / 16.0;
}
";

fn glass_vertex_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}{GLASS_VERTEX_BODY}")
}

fn glass_fragment_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\nprecision highp float;\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}out vec4 frag_color;\n{GLASS_FRAGMENT_BODY}")
}

fn blur_fragment_source(api: Api) -> String {
    let header = match api {
        Api::Gles => "#version 300 es\nprecision highp float;\n",
        Api::Gl => "#version 330 core\n",
    };
    format!("{header}out vec4 frag_color;\n{BLUR_FRAGMENT_BODY}")
}

fn build_glass(gl: &glow::Context, api: Api) -> Result<glow::Program, GlError> {
    build_program_with(gl, &glass_vertex_source(api), &glass_fragment_source(api))
}

fn build_blur(gl: &glow::Context, api: Api) -> Result<glow::Program, GlError> {
    build_program_with(gl, &vertex_source(api), &blur_fragment_source(api))
}

fn build_program(
    gl: &glow::Context,
    api: Api,
    fragment_source: &str,
) -> Result<glow::Program, GlError> {
    build_program_with(gl, &vertex_source(api), fragment_source)
}

fn build_program_with(
    gl: &glow::Context,
    vertex_source: &str,
    fragment_source: &str,
) -> Result<glow::Program, GlError> {
    // SAFETY: a context is current, and the shader sources are static strings.
    unsafe {
        let program = gl.create_program().map_err(GlError::Gl)?;
        let vertex = gl.create_shader(glow::VERTEX_SHADER).map_err(GlError::Gl)?;
        gl.shader_source(vertex, vertex_source);
        gl.compile_shader(vertex);
        if !gl.get_shader_compile_status(vertex) {
            return Err(GlError::Gl(gl.get_shader_info_log(vertex)));
        }
        let fragment = gl
            .create_shader(glow::FRAGMENT_SHADER)
            .map_err(GlError::Gl)?;
        gl.shader_source(fragment, fragment_source);
        gl.compile_shader(fragment);
        if !gl.get_shader_compile_status(fragment) {
            return Err(GlError::Gl(gl.get_shader_info_log(fragment)));
        }
        gl.attach_shader(program, vertex);
        gl.attach_shader(program, fragment);
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            return Err(GlError::Gl(gl.get_program_info_log(program)));
        }
        gl.detach_shader(program, vertex);
        gl.detach_shader(program, fragment);
        gl.delete_shader(vertex);
        gl.delete_shader(fragment);

        Ok(program)
    }
}

/// One quad in pixels, bottom-left origin. `quad` is the drawn extent; `half`
/// is the SDF shape's half-size (the shadow's quad is larger than its shape).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Quad {
    pub center: [f32; 2],
    pub quad: [f32; 2],
    pub half: [f32; 2],
    pub rotation: f32,
}

impl Quad {
    pub(crate) fn rect(x: f32, y: f32, width: f32, height: f32) -> Self {
        let half = [width * 0.5, height * 0.5];
        Self {
            center: [x + half[0], y + half[1]],
            quad: half,
            half,
            rotation: 0.0,
        }
    }

    /// A quad whose drawn extent is `expand` pixels larger than the SDF shape.
    pub(crate) fn shadow(x: f32, y: f32, width: f32, height: f32, expand: f32) -> Self {
        let mut quad = Self::rect(x, y, width, height);
        quad.quad = [quad.half[0] + expand, quad.half[1] + expand];
        quad
    }
}

/// One rounded-box/quad draw for the card, avatar, shadow or chevron.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShapeDraw {
    pub quad: Quad,
    pub color: theme::Rgba,
    pub radius: f32,
    pub border: f32,
    pub border_color: theme::Rgba,
    pub softness: f32,
    pub veil_alpha: f32,
    pub veil_height: f32,
}

impl ShapeDraw {
    pub(crate) fn fill(quad: Quad, color: theme::Rgba, radius: f32) -> Self {
        Self {
            quad,
            color,
            radius,
            border: 0.0,
            border_color: theme::Rgba::new(0.0, 0.0, 0.0, 0.0),
            softness: 0.0,
            veil_alpha: 0.0,
            veil_height: 0.0,
        }
    }
}

/// The blurred card surface: sampled from the video behind it and masked to the
/// rounded rectangle.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GlassDraw {
    pub quad: Quad,
    pub radius: f32,
    pub tint: theme::Rgba,
    pub border: f32,
    pub border_color: theme::Rgba,
    pub veil_alpha: f32,
    pub veil_height: f32,
}

impl GlassDraw {
    /// The tint-only fallback when there is no video to blur (`blur: false` or
    /// the first frame before the video exists).
    pub(crate) fn fallback(self) -> ShapeDraw {
        let mut shape = ShapeDraw::fill(self.quad, self.tint, self.radius);
        shape.border = self.border;
        shape.border_color = self.border_color;
        shape.veil_alpha = self.veil_alpha;
        shape.veil_height = self.veil_height;
        shape
    }
}

/// One textured-quad draw for a text run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TextDraw {
    pub quad: Quad,
    pub texture: glow::Texture,
    pub color: theme::Rgba,
}

/// Everything the UI pass draws over the video, in device pixels.
#[derive(Debug, Default)]
pub(crate) struct Scene {
    /// The soft shadow, drawn before the glass so the card sits in it.
    pub shadow: Option<ShapeDraw>,
    /// The blurred glass card, if `blur` is on.
    pub glass: Option<GlassDraw>,
    /// Highlight, avatar, chevron and (for `blur: false`) the tinted card.
    pub shapes: Vec<ShapeDraw>,
    pub texts: Vec<TextDraw>,
    /// The video title layer. It is deliberately outside `apply_visual`: the
    /// card transform moves and scales the card only, while the title fades with
    /// the card's opacity.
    pub titles: Vec<TextDraw>,
}

impl Scene {
    /// Apply the entrance/drag/unlock transform to a card built for this
    /// output: shift up, scale about the card centre and fade every layer.
    /// Everything is in device pixels, so `scale` converts the visual's
    /// surface-pixel offset.
    pub(crate) fn apply_visual(
        &mut self,
        visual: crate::ui::animation::Visual,
        card: theme::Rect,
        scale: f32,
    ) {
        if visual.offset == 0.0 && visual.opacity == 1.0 && visual.scale == 1.0 {
            return;
        }
        let factor = if visual.scale.is_finite() {
            visual.scale.clamp(0.5, 2.0)
        } else {
            1.0
        };
        let opacity = if visual.opacity.is_finite() {
            visual.opacity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let origin = [
            (card.x + card.width * 0.5) * scale,
            (card.y + card.height * 0.5) * scale,
        ];
        let shift = [0.0, visual.offset * scale];
        let transform = |quad: &mut Quad,
                         radius: &mut f32,
                         border: &mut f32,
                         softness: &mut f32,
                         veil_height: &mut f32| {
            quad.center[0] = origin[0] + (quad.center[0] - origin[0]) * factor + shift[0];
            quad.center[1] = origin[1] + (quad.center[1] - origin[1]) * factor + shift[1];
            quad.quad[0] *= factor;
            quad.quad[1] *= factor;
            quad.half[0] *= factor;
            quad.half[1] *= factor;
            *radius *= factor;
            *border *= factor;
            *softness *= factor;
            *veil_height *= factor;
        };
        let fade = |color: &mut theme::Rgba| color.a *= opacity;

        if let Some(shadow) = self.shadow.as_mut() {
            transform(
                &mut shadow.quad,
                &mut shadow.radius,
                &mut shadow.border,
                &mut shadow.softness,
                &mut shadow.veil_height,
            );
            fade(&mut shadow.color);
            fade(&mut shadow.border_color);
        }
        if let Some(glass) = self.glass.as_mut() {
            let mut softness = 0.0;
            transform(
                &mut glass.quad,
                &mut glass.radius,
                &mut glass.border,
                &mut softness,
                &mut glass.veil_height,
            );
            glass.tint.a *= opacity;
            glass.border_color.a *= opacity;
            glass.veil_alpha *= opacity;
        }
        for shape in &mut self.shapes {
            transform(
                &mut shape.quad,
                &mut shape.radius,
                &mut shape.border,
                &mut shape.softness,
                &mut shape.veil_height,
            );
            fade(&mut shape.color);
            fade(&mut shape.border_color);
            shape.veil_alpha *= opacity;
        }
        for text in &mut self.texts {
            let mut radius = 0.0;
            let mut border = 0.0;
            let mut softness = 0.0;
            let mut veil_height = 0.0;
            transform(
                &mut text.quad,
                &mut radius,
                &mut border,
                &mut softness,
                &mut veil_height,
            );
            fade(&mut text.color);
        }
    }
}

struct UiUniforms {
    viewport: Option<glow::UniformLocation>,
    center: Option<glow::UniformLocation>,
    quad: Option<glow::UniformLocation>,
    rotation: Option<glow::UniformLocation>,
}

impl UiUniforms {
    /// SAFETY: `program` is linked on a current context.
    unsafe fn load(gl: &glow::Context, program: glow::Program) -> Self {
        // SAFETY: guaranteed by the caller.
        unsafe {
            Self {
                viewport: gl.get_uniform_location(program, "u_viewport"),
                center: gl.get_uniform_location(program, "u_center"),
                quad: gl.get_uniform_location(program, "u_quad"),
                rotation: gl.get_uniform_location(program, "u_rotation"),
            }
        }
    }

    /// SAFETY: the UI program is current.
    unsafe fn set(&self, gl: &glow::Context, viewport: [f32; 2], quad: &Quad) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            gl.uniform_2_f32(self.viewport.as_ref(), viewport[0], viewport[1]);
            gl.uniform_2_f32(self.center.as_ref(), quad.center[0], quad.center[1]);
            gl.uniform_2_f32(self.quad.as_ref(), quad.quad[0], quad.quad[1]);
            gl.uniform_1_f32(self.rotation.as_ref(), quad.rotation);
        }
    }
}

struct ShapeUniforms {
    common: UiUniforms,
    color: Option<glow::UniformLocation>,
    half: Option<glow::UniformLocation>,
    radius: Option<glow::UniformLocation>,
    border: Option<glow::UniformLocation>,
    border_color: Option<glow::UniformLocation>,
    softness: Option<glow::UniformLocation>,
    veil_alpha: Option<glow::UniformLocation>,
    veil_height: Option<glow::UniformLocation>,
}

impl ShapeUniforms {
    /// SAFETY: `program` is linked on a current context.
    unsafe fn load(gl: &glow::Context, program: glow::Program) -> Self {
        // SAFETY: guaranteed by the caller.
        unsafe {
            Self {
                common: UiUniforms::load(gl, program),
                color: gl.get_uniform_location(program, "u_color"),
                half: gl.get_uniform_location(program, "u_half"),
                radius: gl.get_uniform_location(program, "u_radius"),
                border: gl.get_uniform_location(program, "u_border"),
                border_color: gl.get_uniform_location(program, "u_border_color"),
                softness: gl.get_uniform_location(program, "u_softness"),
                veil_alpha: gl.get_uniform_location(program, "u_veil_alpha"),
                veil_height: gl.get_uniform_location(program, "u_veil_height"),
            }
        }
    }
}

struct TextUniforms {
    common: UiUniforms,
    texture: Option<glow::UniformLocation>,
    color: Option<glow::UniformLocation>,
}

impl TextUniforms {
    /// SAFETY: `program` is linked on a current context.
    unsafe fn load(gl: &glow::Context, program: glow::Program) -> Self {
        // SAFETY: guaranteed by the caller.
        unsafe {
            Self {
                common: UiUniforms::load(gl, program),
                texture: gl.get_uniform_location(program, "u_tex"),
                color: gl.get_uniform_location(program, "u_color"),
            }
        }
    }
}

struct GlassUniforms {
    common: UiUniforms,
    texture: Option<glow::UniformLocation>,
    tint: Option<glow::UniformLocation>,
    half: Option<glow::UniformLocation>,
    radius: Option<glow::UniformLocation>,
    border: Option<glow::UniformLocation>,
    border_color: Option<glow::UniformLocation>,
    veil_alpha: Option<glow::UniformLocation>,
    veil_height: Option<glow::UniformLocation>,
    saturation: Option<glow::UniformLocation>,
    brightness: Option<glow::UniformLocation>,
}

impl GlassUniforms {
    /// SAFETY: `program` is linked on a current context.
    unsafe fn load(gl: &glow::Context, program: glow::Program) -> Self {
        // SAFETY: guaranteed by the caller.
        unsafe {
            Self {
                common: UiUniforms::load(gl, program),
                texture: gl.get_uniform_location(program, "u_tex"),
                tint: gl.get_uniform_location(program, "u_tint"),
                half: gl.get_uniform_location(program, "u_half"),
                radius: gl.get_uniform_location(program, "u_radius"),
                border: gl.get_uniform_location(program, "u_border"),
                border_color: gl.get_uniform_location(program, "u_border_color"),
                veil_alpha: gl.get_uniform_location(program, "u_veil_alpha"),
                veil_height: gl.get_uniform_location(program, "u_veil_height"),
                saturation: gl.get_uniform_location(program, "u_saturation"),
                brightness: gl.get_uniform_location(program, "u_brightness"),
            }
        }
    }
}

struct BlurUniforms {
    texture: Option<glow::UniformLocation>,
    texel: Option<glow::UniformLocation>,
}

impl BlurUniforms {
    /// SAFETY: `program` is linked on a current context.
    unsafe fn load(gl: &glow::Context, program: glow::Program) -> Self {
        // SAFETY: guaranteed by the caller.
        unsafe {
            Self {
                texture: gl.get_uniform_location(program, "u_tex"),
                texel: gl.get_uniform_location(program, "u_texel"),
            }
        }
    }
}

/// One blur level: a colour render target and its texture.
struct GlassLevel {
    fbo: glow::Framebuffer,
    texture: glow::Texture,
    width: u32,
    height: u32,
}

/// The down/up chain for one output. `levels[0]` is the half-size copy and the
/// composite source; each following level is half the previous size.
struct GlassTargets {
    width: u32,
    height: u32,
    levels: Vec<GlassLevel>,
}

/// What the cached blur was computed from: a new video frame, a moved/resized
/// card region or a resized output invalidates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlurKey {
    video_frame: u64,
    region: [i32; 4],
    output: [u32; 2],
}

/// Cumulative counters the frame stats read: how often the blur chain was
/// recomputed rather than reused.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BlurCounts {
    pub computes: u64,
    pub reuses: u64,
}

/// Whether the cached blur may be reused for a new frame: only when the video
/// frame, card region and output size are all unchanged.
fn blur_reusable(previous: Option<BlurKey>, next: BlurKey) -> bool {
    previous == Some(next)
}

/// One EGL surface + context for one output (or the dev window).
pub(crate) struct SurfaceGl {
    surface: GlutinSurface<WindowSurface>,
    /// `None` only while a draw/resize is in progress or after context loss.
    context: Option<NotCurrentContext>,
    gl: glow::Context,
    program: glow::Program,
    texture_program: glow::Program,
    ui_shape_program: glow::Program,
    ui_text_program: glow::Program,
    glass_program: glow::Program,
    blur_program: glow::Program,
    vao: glow::VertexArray,
    gradient_alpha: Option<glow::UniformLocation>,
    texture_tex: Option<glow::UniformLocation>,
    texture_uv: Option<glow::UniformLocation>,
    texture_alpha: Option<glow::UniformLocation>,
    shape_uniforms: ShapeUniforms,
    ui_text_uniforms: TextUniforms,
    glass_uniforms: GlassUniforms,
    blur_uniforms: BlurUniforms,
    /// The per-output down/up chain; allocated on the first blurred frame and
    /// rebuilt if the card size changes.
    glass: Option<GlassTargets>,
    /// What the blur in `glass` was computed from. While the key is unchanged
    /// (same video frame, same card region and output) the down/up chain is
    /// skipped and only the composite is drawn.
    blur_key: Option<BlurKey>,
    /// How many frames recomputed the blur chain vs reused it (evidence for the
    /// frame stats).
    blur_counts: BlurCounts,
    /// Dev/evidence only: per-stage GL timer queries; `None` unless
    /// `QGREET_GPU_TIMERS=1` and the driver supports them.
    gpu_timers: Option<GpuTimers>,
    /// A failed allocation is logged once and the tint fallback is used from
    /// then on: a blur problem must never take the greeter down.
    glass_failed: bool,
    /// Dev/evidence only: read default-framebuffer alpha after each frame.
    alpha_check: bool,
    /// Dev/evidence only: write the first committed frame here as a binary PPM
    /// (`QGREET_CAPTURE_FIRST_FRAME`); `None` disables it. This is what proves
    /// the clean first swap from real pixels, not just a log label.
    capture_first: Option<std::path::PathBuf>,
    /// Whether `capture_first` has been written already.
    captured_first: bool,
    alpha_frames: u64,
    alpha_failures: u64,
    /// Lowest alpha seen since the last summary.
    alpha_min: u8,
    /// Cap per-frame warning spam; summaries keep counting after it.
    alpha_bad_logged: u32,
    /// Countdown to the next `glGetError` drain after a frame.
    error_countdown: u32,
    width: NonZeroU32,
    height: NonZeroU32,
}

/// One output's frame: the gradient, the poster and the video, each faded.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Frame {
    /// The first committed frame of a surface is the solid dark clear alone:
    /// no gradient, poster, video or UI. It keeps the very first compositor
    /// swap cheap and trustworthy regardless of how early media is ready.
    pub solid: bool,
    pub poster: Option<TextureRef>,
    pub video: Option<TextureRef>,
    /// The incoming video during a crossfade (`docs/ARCHITECTURE.md` 5c).
    pub video_next: Option<TextureRef>,
    pub poster_alpha: f32,
    pub video_alpha: f32,
    /// Opacity of `video_next` over `video` in `[0, 1]`.
    pub video_mix: f32,
    /// Gradient drawn over the video (the 350 ms entrance dip).
    pub dip_alpha: f32,
    /// Dip-only fade for the title: a replacement crossfades the video and
    /// fades the title out/in so its texture swap stays invisible.
    pub title_dip_alpha: f32,
    /// Monotonic count of video frames rendered so far; the glass blur is only
    /// recomputed when this changes (or the card moved), otherwise the previous
    /// blur is reused.
    pub video_frame: u64,
    /// Playback position of `video` (the outgoing clip during a crossfade) in
    /// milliseconds; `None` when unknown. Debug/trace only.
    pub video_time_ms: Option<i64>,
    /// Playback position of `video_next` in milliseconds; `None` outside a
    /// crossfade. Debug/trace only.
    pub video_next_time_ms: Option<i64>,
}

impl Frame {
    /// Gradient only, the M3 behaviour and the fallback for every failure.
    pub(crate) fn gradient() -> Self {
        Self::default()
    }

    /// The clean dark first swap: the clear colour and nothing else.
    pub(crate) fn solid_dark() -> Self {
        Self {
            solid: true,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TextureRef {
    pub texture: glow::Texture,
    pub aspect: f32,
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Debug for SurfaceGl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SurfaceGl")
            .field("has_context", &self.context.is_some())
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl SurfaceGl {
    /// Blur computes and reuses so far (cumulative).
    pub(crate) fn blur_counts(&self) -> BlurCounts {
        self.blur_counts
    }

    /// The per-stage GPU times completed since the last call, as
    /// `[video, glass, ui, swap]` milliseconds; `None` when timers are off.
    pub(crate) fn take_gpu_times(&mut self) -> Option<[Option<f64>; 4]> {
        self.gpu_timers.as_mut().map(GpuTimers::take)
    }

    fn gpu_begin(&mut self, stage: Stage) {
        if let Some(timers) = self.gpu_timers.as_mut() {
            timers.begin(&self.gl, stage);
        }
    }

    fn gpu_end(&mut self, stage: Stage) {
        if let Some(timers) = self.gpu_timers.as_mut() {
            timers.end(&self.gl, stage);
        }
    }

    /// Resize the EGL window; the compositor sends the authoritative size.
    pub(crate) fn resize(&mut self, width: u32, height: u32) -> Result<(), GlError> {
        let (width, height) = nonzero_size(width, height)?;
        let context = self.context.take().ok_or(GlError::ContextLost)?;
        let current = context.make_current(&self.surface)?;
        self.surface.resize(&current, width, height);
        let not_current = current.make_not_current()?;
        self.context = Some(not_current);
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Draw one frame (gradient + poster + video + dip + UI) and swap it.
    pub(crate) fn draw(&mut self, frame: &Frame, scene: Option<&Scene>) -> Result<(), GlError> {
        let context = self.context.take().ok_or(GlError::ContextLost)?;
        let current = context.make_current(&self.surface)?;
        self.draw_current(frame, scene);
        let swap_started = Instant::now();
        let swapped = self.surface.swap_buffers(&current).map_err(GlError::Egl);
        if let Some(timers) = self.gpu_timers.as_mut() {
            timers.set_swap(swap_started.elapsed());
        }
        let not_current = current.make_not_current()?;
        self.context = Some(not_current);
        swapped
    }

    fn draw_current(&mut self, frame: &Frame, scene: Option<&Scene>) {
        let output_aspect = self.width.get() as f32 / self.height.get() as f32;
        let viewport = [self.width.get() as f32, self.height.get() as f32];
        // SAFETY: this context is current on this thread and owns
        // `program`/`texture_program`/`vao`; the texture names belong to the
        // share group this context was created with.
        unsafe {
            self.gl
                .viewport(0, 0, self.width.get() as i32, self.height.get() as i32);
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
            // Keep the window's alpha at the cleared 1.0: an alpha channel
            // config would otherwise write partial alpha from every shadow,
            // border, dissolve and dip draw and let the desktop show through.
            self.gl.color_mask(true, true, true, false);
            self.gl.enable(glow::BLEND);
            self.gl
                .blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            self.gl.bind_vertex_array(Some(self.vao));

            if !frame.solid {
                self.gpu_begin(Stage::Video);
                self.draw_gradient(1.0);
                if let Some(poster) = frame.poster
                    && frame.poster_alpha > 0.0
                {
                    self.draw_texture(poster, frame.poster_alpha, output_aspect);
                }
                if let Some(video) = frame.video
                    && frame.video_alpha > 0.0
                {
                    self.draw_texture(video, frame.video_alpha, output_aspect);
                }
                if let Some(next) = frame.video_next
                    && frame.video_mix > 0.0
                {
                    // Fade the incoming video in over the outgoing one; the worker
                    // only retires the old slot after this window.
                    self.draw_texture(next, frame.video_alpha * frame.video_mix, output_aspect);
                }
                if frame.dip_alpha > 0.0 {
                    // The dip is the gradient itself fading in and out over the
                    // video, so a hard cut at the midpoint is never visible.
                    self.draw_gradient(frame.dip_alpha);
                }
                self.gpu_end(Stage::Video);
                if let Some(scene) = scene {
                    self.gpu_begin(Stage::UiBefore);
                    if let Some(shadow) = &scene.shadow {
                        self.draw_shape(shadow, viewport);
                    }
                    self.gpu_end(Stage::UiBefore);
                    if let Some(glass) = &scene.glass {
                        self.gpu_begin(Stage::Glass);
                        let blurred =
                            frame
                                .video
                                .filter(|_| frame.video_alpha > 0.0)
                                .is_some_and(|video| {
                                    self.draw_glass(glass, video, output_aspect, frame.video_frame)
                                });
                        if !blurred {
                            self.draw_shape(&glass.fallback(), viewport);
                        }
                        self.gpu_end(Stage::Glass);
                    }
                    self.gpu_begin(Stage::UiAfter);
                    for shape in &scene.shapes {
                        self.draw_shape(shape, viewport);
                    }
                    self.draw_texts(&scene.texts, viewport);
                    self.draw_texts(&scene.titles, viewport);
                    self.gpu_end(Stage::UiAfter);
                }
            }

            self.check_alpha(scene);

            // Leave the colour mask all-true; the next frame re-arms the
            // window alpha mask right after its clear.
            self.gl.color_mask(true, true, true, true);
            self.gl.bind_vertex_array(None);
            self.gl.disable(glow::BLEND);
        }
        if frame.solid {
            self.capture_first_frame();
        }
        // Cheap enough every 30 frames and still catches anything a draw
        // command dropped. Never fails the frame: fail open.
        self.error_countdown = self.error_countdown.saturating_sub(1);
        if self.error_countdown == 0 {
            self.error_countdown = GL_ERROR_CHECK_INTERVAL;
            drain_gl_errors(&self.gl, "draw");
        }
    }

    /// Probe points for the alpha regression check: window corners, the shadow
    /// ring, the card interior/edge and the video centre. All coordinates are
    /// framebuffer pixels with GL's bottom-left origin.
    fn alpha_probe_points(
        width: u32,
        height: u32,
        scene: Option<&Scene>,
    ) -> Vec<(&'static str, i32, i32)> {
        let (w, h) = (width as i32, height as i32);
        let mut points = vec![
            ("corner-bl", 1, 1),
            ("corner-br", w - 2, 1),
            ("corner-tl", 1, h - 2),
            ("corner-tr", w - 2, h - 2),
            ("video-centre", w / 2, h / 2),
        ];
        let Some(scene) = scene else {
            points.retain(|(_, x, y)| *x >= 0 && *y >= 0 && *x < w && *y < h);
            return points;
        };

        if let Some(shadow) = &scene.shadow {
            let centre = shadow.quad.center;
            let half = shadow.quad.half;
            let expand = (shadow.quad.quad[0] - half[0]).max(1.0);
            // Halfway through the soft shadow, where the card edge would leak.
            let ring_x = (centre[0] - half[0] - expand * 0.5).round() as i32;
            let ring_y = (centre[1] - half[1] - expand * 0.5).round() as i32;
            points.push(("shadow-left", ring_x, centre[1].round() as i32));
            points.push(("shadow-bottom", centre[0].round() as i32, ring_y));
            points.push((
                "shadow-top",
                centre[0].round() as i32,
                (centre[1] + half[1] + expand * 0.5).round() as i32,
            ));
            points.push((
                "shadow-right",
                (centre[0] + half[0] + expand * 0.5).round() as i32,
                centre[1].round() as i32,
            ));
        }

        if let Some(glass) = &scene.glass {
            let centre = glass.quad.center;
            let half = glass.quad.half;
            points.push((
                "card-centre",
                centre[0].round() as i32,
                centre[1].round() as i32,
            ));
            points.push((
                "card-edge-top",
                centre[0].round() as i32,
                (centre[1] + half[1] - 1.0).round() as i32,
            ));
            points.push((
                "card-edge-left",
                (centre[0] - half[0] + 1.0).round() as i32,
                centre[1].round() as i32,
            ));
        }

        points.retain(|(_, x, y)| *x >= 0 && *y >= 0 && *x < w && *y < h);
        points
    }

    /// Dev/evidence only: write the first committed frame to `capture_first` as
    /// a binary PAM (P7, RGBA, top row first). Proves the clean first swap from
    /// real pixels, alpha included. A failure is logged and never fails the
    /// frame.
    fn capture_first_frame(&mut self) {
        let Some(path) = self.capture_first.clone() else {
            return;
        };
        if self.captured_first {
            return;
        }
        self.captured_first = true;
        let (width, height) = (self.width.get(), self.height.get());
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        // SAFETY: the default framebuffer is bound and this context is current;
        // the slice is exactly width*height*4 bytes for an RGBA/UNSIGNED_BYTE
        // read at the origin.
        unsafe {
            self.gl.read_pixels(
                0,
                0,
                width as i32,
                height as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(rgba.as_mut_slice())),
            );
        }
        let mut pam = Vec::with_capacity(rgba.len() + 64);
        pam.extend_from_slice(
            format!(
                "P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH 4\nMAXVAL 255\n\
                 TUPLTYPE RGB_ALPHA\nENDHDR\n"
            )
            .as_bytes(),
        );
        // GL's origin is bottom-left; PAM stores rows top-down.
        let row_bytes = width as usize * 4;
        for row in (0..height as usize).rev() {
            let Some(row_px) = rgba.get(row * row_bytes..(row + 1) * row_bytes) else {
                continue;
            };
            pam.extend_from_slice(row_px);
        }
        match std::fs::write(&path, &pam) {
            Ok(()) => tracing::info!(
                path = %path.display(),
                width,
                height,
                "captured the first committed frame"
            ),
            Err(error) => tracing::warn!(
                %error,
                path = %path.display(),
                "cannot write the first-frame capture"
            ),
        }
    }

    /// Dev/evidence only: verify the window framebuffer stayed opaque. A
    /// compositor only sees the desktop through this surface when its alpha is
    /// below 255, so every probe must be 255 in every state.
    fn check_alpha(&mut self, scene: Option<&Scene>) {
        if !self.alpha_check {
            return;
        }
        let points = Self::alpha_probe_points(self.width.get(), self.height.get(), scene);
        let mut min = 255u8;
        for (label, x, y) in points {
            let mut pixel = [0u8; 4];
            // SAFETY: the default framebuffer is bound and this context is
            // current; RGBA8 readback into one 4-byte pixel is in bounds.
            unsafe {
                self.gl.read_pixels(
                    x,
                    y,
                    1,
                    1,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::Slice(Some(&mut pixel)),
                );
            }
            let alpha = pixel[3];
            min = min.min(alpha);
            if alpha != 255 {
                self.alpha_failures = self.alpha_failures.saturating_add(1);
                if self.alpha_bad_logged < 40 {
                    self.alpha_bad_logged = self.alpha_bad_logged.saturating_add(1);
                    tracing::warn!(point = label, x, y, alpha, "window alpha is not opaque");
                }
            }
        }
        self.alpha_min = self.alpha_min.min(min);
        self.alpha_frames = self.alpha_frames.saturating_add(1);
        if self.alpha_frames.is_multiple_of(60) {
            tracing::info!(
                frames = self.alpha_frames,
                failures = self.alpha_failures,
                min_alpha = self.alpha_min,
                "alpha check summary"
            );
            self.alpha_min = 255;
        }
    }

    /// SAFETY: the context is current and `vao` is bound.
    unsafe fn draw_shape(&self, shape: &ShapeDraw, viewport: [f32; 2]) {
        // SAFETY: guaranteed by the caller; the shape program belongs to this
        // context.
        unsafe {
            self.gl.use_program(Some(self.ui_shape_program));
            self.shape_uniforms
                .common
                .set(&self.gl, viewport, &shape.quad);
            self.gl.uniform_4_f32(
                self.shape_uniforms.color.as_ref(),
                shape.color.r,
                shape.color.g,
                shape.color.b,
                shape.color.a,
            );
            self.gl.uniform_2_f32(
                self.shape_uniforms.half.as_ref(),
                shape.quad.half[0],
                shape.quad.half[1],
            );
            self.gl
                .uniform_1_f32(self.shape_uniforms.radius.as_ref(), shape.radius);
            self.gl
                .uniform_1_f32(self.shape_uniforms.border.as_ref(), shape.border);
            self.gl.uniform_4_f32(
                self.shape_uniforms.border_color.as_ref(),
                shape.border_color.r,
                shape.border_color.g,
                shape.border_color.b,
                shape.border_color.a,
            );
            self.gl
                .uniform_1_f32(self.shape_uniforms.softness.as_ref(), shape.softness);
            self.gl
                .uniform_1_f32(self.shape_uniforms.veil_alpha.as_ref(), shape.veil_alpha);
            self.gl
                .uniform_1_f32(self.shape_uniforms.veil_height.as_ref(), shape.veil_height);
            self.gl.draw_arrays(glow::TRIANGLES, 0, 6);
        }
    }

    /// SAFETY: the context is current and `vao` is bound.
    unsafe fn draw_texts(&self, texts: &[TextDraw], viewport: [f32; 2]) {
        if texts.is_empty() {
            return;
        }
        // SAFETY: guaranteed by the caller; the text particles live in the
        // share group.
        unsafe {
            self.gl.use_program(Some(self.ui_text_program));
            self.gl.active_texture(glow::TEXTURE0);
            self.gl
                .uniform_1_i32(self.ui_text_uniforms.texture.as_ref(), 0);
            for text in texts {
                self.ui_text_uniforms
                    .common
                    .set(&self.gl, viewport, &text.quad);
                self.gl.uniform_4_f32(
                    self.ui_text_uniforms.color.as_ref(),
                    text.color.r,
                    text.color.g,
                    text.color.b,
                    text.color.a,
                );
                self.gl.bind_texture(glow::TEXTURE_2D, Some(text.texture));
                self.gl.draw_arrays(glow::TRIANGLES, 0, 6);
            }
            self.gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    /// Copy the card region of the video, blur it through the dual-Kawase
    /// chain and composite it. Returns false (caller falls back to the tint)
    /// when the targets cannot be allocated.
    ///
    /// SAFETY: the context is current and `vao` is bound.
    unsafe fn draw_glass(
        &mut self,
        glass: &GlassDraw,
        video: TextureRef,
        output_aspect: f32,
        video_frame: u64,
    ) -> bool {
        let level_width = (glass.quad.quad[0].round() as u32).max(1);
        let level_height = (glass.quad.quad[1].round() as u32).max(1);
        if let Err(error) = self.ensure_glass(level_width, level_height) {
            if !self.glass_failed {
                tracing::warn!(%error, "cannot allocate the blur targets; using the tint");
                self.glass_failed = true;
            }
            return false;
        }
        let Some(targets) = self.glass.as_ref() else {
            return false;
        };
        let output = [self.width.get() as f32, self.height.get() as f32];
        let region = [
            glass.quad.center[0] - glass.quad.quad[0],
            glass.quad.center[1] - glass.quad.quad[1],
            glass.quad.quad[0] * 2.0,
            glass.quad.quad[1] * 2.0,
        ];
        let key = BlurKey {
            video_frame,
            region: [
                region[0].round().max(0.0) as i32,
                region[1].round().max(0.0) as i32,
                region[2].round().max(1.0) as i32,
                region[3].round().max(1.0) as i32,
            ],
            output: [self.width.get(), self.height.get()],
        };
        let uv = crate::video::cover_uv(video.aspect, output_aspect);
        // Map the target's [0,1] UV to the video UV behind the card region.
        let source = [
            uv[0] * region[2] / output[0],
            uv[1] * region[3] / output[1],
            uv[0] * region[0] / output[0] + uv[2],
            uv[1] * region[1] / output[1] + uv[3],
        ];

        // SAFETY: guaranteed by the caller. Every target was created complete.
        unsafe {
            self.gl.disable(glow::BLEND);
            // The blur passes render into their own FBOs: their alpha must be
            // written normally, unlike the opaque window framebuffer.
            self.gl.color_mask(true, true, true, true);

            let Some(first) = targets.levels.first() else {
                return false;
            };
            let (first_fbo, first_width, first_height) = (first.fbo, first.width, first.height);

            // Reuse the previous blur when no video frame arrived and the card
            // did not move: the down/up chain is the expensive part, and the
            // composite below is all a static frame needs.
            if !blur_reusable(self.blur_key, key) {
                self.blur_counts.computes = self.blur_counts.computes.saturating_add(1);
                // Copy the region into level 0 at half resolution.
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(first_fbo));
                self.gl
                    .viewport(0, 0, first_width as i32, first_height as i32);
                self.gl.use_program(Some(self.texture_program));
                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(video.texture));
                self.gl.uniform_1_i32(self.texture_tex.as_ref(), 0);
                self.gl.uniform_4_f32(
                    self.texture_uv.as_ref(),
                    source[0],
                    source[1],
                    source[2],
                    source[3],
                );
                self.gl.uniform_1_f32(self.texture_alpha.as_ref(), 1.0);
                self.gl.draw_arrays(glow::TRIANGLES, 0, 3);

                // Down: each level is the filtered previous one at half size.
                self.gl.use_program(Some(self.blur_program));
                self.gl.active_texture(glow::TEXTURE0);
                for index in 1..targets.levels.len() {
                    let (Some(previous), Some(target)) = (
                        targets.levels.get(index.saturating_sub(1)),
                        targets.levels.get(index),
                    ) else {
                        continue;
                    };
                    self.gl
                        .bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
                    self.gl
                        .viewport(0, 0, target.width as i32, target.height as i32);
                    self.gl
                        .bind_texture(glow::TEXTURE_2D, Some(previous.texture));
                    self.gl
                        .uniform_1_i32(self.blur_uniforms.texture.as_ref(), 0);
                    self.gl.uniform_2_f32(
                        self.blur_uniforms.texel.as_ref(),
                        1.0 / previous.width as f32,
                        1.0 / previous.height as f32,
                    );
                    self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
                }

                // Up: add each smaller level back onto the next larger one.
                self.gl.enable(glow::BLEND);
                self.gl.blend_func(glow::ONE, glow::ONE);
                for index in (0..targets.levels.len().saturating_sub(1)).rev() {
                    let (Some(source), Some(target)) = (
                        targets.levels.get(index.saturating_add(1)),
                        targets.levels.get(index),
                    ) else {
                        continue;
                    };
                    self.gl
                        .bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
                    self.gl
                        .viewport(0, 0, target.width as i32, target.height as i32);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(source.texture));
                    self.gl
                        .uniform_1_i32(self.blur_uniforms.texture.as_ref(), 0);
                    self.gl.uniform_2_f32(
                        self.blur_uniforms.texel.as_ref(),
                        1.0 / source.width as f32,
                        1.0 / source.height as f32,
                    );
                    self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
                }
                self.gl
                    .blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            } else {
                self.blur_counts.reuses = self.blur_counts.reuses.saturating_add(1);
            }

            // Composite the blurred level 0 through the rounded-rect mask.
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            // Back on the window framebuffer: blending must be on (a reused
            // blur skips the pass that used to re-enable it) and alpha must
            // stay at the cleared value.
            self.gl.enable(glow::BLEND);
            self.gl
                .blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            self.gl.color_mask(true, true, true, false);
            self.gl
                .viewport(0, 0, self.width.get() as i32, self.height.get() as i32);
            self.gl.use_program(Some(self.glass_program));
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(first.texture));
            self.gl
                .uniform_1_i32(self.glass_uniforms.texture.as_ref(), 0);
            self.glass_uniforms
                .common
                .set(&self.gl, output, &glass.quad);
            self.gl.uniform_4_f32(
                self.glass_uniforms.tint.as_ref(),
                glass.tint.r,
                glass.tint.g,
                glass.tint.b,
                glass.tint.a,
            );
            self.gl.uniform_2_f32(
                self.glass_uniforms.half.as_ref(),
                glass.quad.half[0],
                glass.quad.half[1],
            );
            self.gl
                .uniform_1_f32(self.glass_uniforms.radius.as_ref(), glass.radius);
            self.gl
                .uniform_1_f32(self.glass_uniforms.border.as_ref(), glass.border);
            self.gl.uniform_4_f32(
                self.glass_uniforms.border_color.as_ref(),
                glass.border_color.r,
                glass.border_color.g,
                glass.border_color.b,
                glass.border_color.a,
            );
            self.gl
                .uniform_1_f32(self.glass_uniforms.veil_alpha.as_ref(), glass.veil_alpha);
            self.gl
                .uniform_1_f32(self.glass_uniforms.veil_height.as_ref(), glass.veil_height);
            self.gl.uniform_1_f32(
                self.glass_uniforms.saturation.as_ref(),
                theme::GLASS_SATURATION,
            );
            self.gl.uniform_1_f32(
                self.glass_uniforms.brightness.as_ref(),
                theme::GLASS_BRIGHTNESS,
            );
            self.gl.draw_arrays(glow::TRIANGLES, 0, 6);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
        }
        // The chain in `targets` now matches this key; later frames reuse it.
        self.blur_key = Some(key);
        true
    }

    /// Allocate (or reuse) the blur chain for one card size.
    fn ensure_glass(&mut self, width: u32, height: u32) -> Result<(), GlError> {
        // Quantise so a continuously shrinking drag does not reallocate the
        // chain every frame.
        let width = width.max(1).div_ceil(16) * 16;
        let height = height.max(1).div_ceil(16) * 16;
        if self
            .glass
            .as_ref()
            .is_some_and(|targets| targets.width == width && targets.height == height)
        {
            return Ok(());
        }
        if let Some(old) = self.glass.take() {
            // SAFETY: the context is current and owns every target.
            unsafe {
                for level in old.levels {
                    self.gl.delete_framebuffer(level.fbo);
                    self.gl.delete_texture(level.texture);
                }
            }
        }
        // A fresh chain holds no blur yet.
        self.blur_key = None;
        let mut levels = Vec::new();
        let (mut level_width, mut level_height) = (width, height);
        for _ in 0..4 {
            // SAFETY: the context is current.
            levels.push(unsafe { create_glass_level(&self.gl, level_width, level_height)? });
            if level_width <= 1 && level_height <= 1 {
                break;
            }
            level_width = (level_width / 2).max(1);
            level_height = (level_height / 2).max(1);
        }
        self.glass = Some(GlassTargets {
            width,
            height,
            levels,
        });
        Ok(())
    }

    /// SAFETY: the context is current and `vao` is bound.
    unsafe fn draw_gradient(&self, alpha: f32) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            self.gl.use_program(Some(self.program));
            self.gl.uniform_1_f32(self.gradient_alpha.as_ref(), alpha);
            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
    }

    /// SAFETY: the context is current and `vao` is bound.
    unsafe fn draw_texture(&self, texture: TextureRef, alpha: f32, output_aspect: f32) {
        let uv = crate::video::cover_uv(texture.aspect, output_aspect);
        // SAFETY: guaranteed by the caller; the texture lives in the share group.
        unsafe {
            self.gl.use_program(Some(self.texture_program));
            self.gl.active_texture(glow::TEXTURE0);
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(texture.texture));
            self.gl.uniform_1_i32(self.texture_tex.as_ref(), 0);
            self.gl
                .uniform_4_f32(self.texture_uv.as_ref(), uv[0], uv[1], uv[2], uv[3]);
            self.gl.uniform_1_f32(self.texture_alpha.as_ref(), alpha);
            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }
}

/// Decode a `client_wait_sync` status. `Some(true)` means the fence signaled,
/// `Some(false)` means still in flight at the zero timeout, `None` is a real
/// error (never a block, never a false "ready").
fn poll_result(status: u32) -> Option<bool> {
    match status {
        glow::ALREADY_SIGNALED | glow::CONDITION_SATISFIED => Some(true),
        glow::TIMEOUT_EXPIRED => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Api, BlurKey, Frame, GlassDraw, Quad, Scene, ShapeDraw, SurfaceGl, TextDraw, blur_reusable,
        fragment_source, poll_result, rows_bottom_up, vertex_source,
    };
    use crate::ui::animation::Visual;
    use crate::ui::theme;

    #[test]
    fn solid_dark_frame_carries_no_media_or_ui() {
        let frame = Frame::solid_dark();
        assert!(frame.solid, "the clean first swap must be the solid clear");
        assert!(frame.poster.is_none());
        assert!(frame.video.is_none());
        assert!(frame.video_next.is_none());
        assert_eq!(frame.dip_alpha, 0.0);
        assert!(
            !Frame::gradient().solid,
            "every later frame draws the gradient"
        );
    }

    #[test]
    fn alpha_probes_cover_corners_shadow_and_card() {
        let scene = Scene {
            shadow: Some(ShapeDraw::fill(
                Quad::shadow(100.0, 100.0, 50.0, 40.0, 10.0),
                theme::SHADOW_COLOR,
                4.0,
            )),
            glass: Some(GlassDraw {
                quad: Quad::rect(100.0, 100.0, 50.0, 40.0),
                radius: 4.0,
                tint: theme::TINT,
                border: 1.0,
                border_color: theme::BORDER,
                veil_alpha: 0.0,
                veil_height: 0.0,
            }),
            ..Scene::default()
        };

        let points = SurfaceGl::alpha_probe_points(200, 200, Some(&scene));
        let labels: Vec<_> = points.iter().map(|(label, _, _)| *label).collect();
        for expected in [
            "corner-bl",
            "corner-tr",
            "video-centre",
            "shadow-left",
            "shadow-right",
            "shadow-top",
            "shadow-bottom",
            "card-centre",
            "card-edge-top",
        ] {
            assert!(labels.contains(&expected), "missing probe {expected}");
        }
        assert!(
            points
                .iter()
                .all(|(_, x, y)| *x >= 0 && *y >= 0 && *x < 200 && *y < 200)
        );
    }

    fn shape(x: f32, y: f32) -> ShapeDraw {
        let mut shape = ShapeDraw::fill(
            Quad::rect(x, y, 40.0, 40.0),
            theme::Rgba::new(1.0, 1.0, 1.0, 0.8),
            4.0,
        );
        shape.border = 2.0;
        shape.softness = 6.0;
        shape.veil_alpha = 0.4;
        shape.veil_height = 20.0;
        shape
    }

    #[test]
    fn the_blur_is_reused_only_for_the_same_video_frame_and_region() {
        let key = BlurKey {
            video_frame: 7,
            region: [10, 20, 300, 200],
            output: [930, 970],
        };
        // Nothing cached yet: the first frame must compute the blur.
        assert!(!blur_reusable(None, key));
        assert!(blur_reusable(Some(key), key));
        // A new video frame invalidates it.
        assert!(!blur_reusable(
            Some(key),
            BlurKey {
                video_frame: 8,
                ..key
            }
        ));
        // So does a moved card or a resized output.
        assert!(!blur_reusable(
            Some(key),
            BlurKey {
                region: [10, 21, 300, 200],
                ..key
            }
        ));
        assert!(!blur_reusable(
            Some(key),
            BlurKey {
                output: [744, 776],
                ..key
            }
        ));
    }

    #[test]
    fn a_clock_only_redraw_reuses_the_blur_until_a_video_frame_changes() {
        let key = BlurKey {
            video_frame: 7,
            region: [10, 20, 300, 200],
            output: [930, 970],
        };
        // The clock text changed, but the video frame and card/output geometry
        // did not: the frame key is unchanged, so the chain is reused.
        assert!(blur_reusable(Some(key), key));
        // A new decoded frame invalidates it even if no text changed.
        assert!(!blur_reusable(
            Some(key),
            BlurKey {
                video_frame: 8,
                ..key
            }
        ));
    }

    #[test]
    fn the_identity_visual_leaves_the_scene_untouched() {
        let mut scene = Scene {
            shadow: Some(shape(0.0, 0.0)),
            shapes: vec![shape(10.0, 20.0)],
            ..Scene::default()
        };
        let before = scene.shapes[0];
        scene.apply_visual(
            Visual {
                offset: 0.0,
                opacity: 1.0,
                scale: 1.0,
            },
            theme::Rect {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            1.0,
        );
        assert_eq!(scene.shapes[0].quad.center, before.quad.center);
        assert_eq!(scene.shapes[0].color.a, 0.8);
    }

    #[test]
    fn the_visual_scales_about_the_card_centre_and_shifts_up() {
        let card = theme::Rect {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 300.0,
        };
        let mut scene = Scene {
            shapes: vec![shape(80.0, 120.0)],
            ..Scene::default()
        };
        scene.apply_visual(
            Visual {
                offset: 30.0,
                opacity: 0.5,
                scale: 0.9,
            },
            card,
            1.0,
        );
        let drawn = scene.shapes[0];
        // Centre (100, 140) pulls to (200 + (100-200)*0.9, 150 + (140-150)*0.9)
        // then rises by 30.
        assert!((drawn.quad.center[0] - 110.0).abs() < 0.001);
        assert!((drawn.quad.center[1] - 171.0).abs() < 0.001);
        assert!((drawn.quad.half[0] - 18.0).abs() < 0.001);
        assert!((drawn.radius - 3.6).abs() < 0.001);
        assert!((drawn.border - 1.8).abs() < 0.001);
        assert!((drawn.veil_height - 18.0).abs() < 0.001);
        assert!((drawn.color.a - 0.4).abs() < 0.001);
        assert!((drawn.veil_alpha - 0.2).abs() < 0.001);
    }

    #[test]
    fn the_visual_fades_the_glass_and_its_text() {
        let Some(texture) = std::num::NonZeroU32::new(1).map(glow::NativeTexture) else {
            return;
        };
        let quad = Quad::rect(10.0, 10.0, 40.0, 40.0);
        let mut scene = Scene {
            glass: Some(GlassDraw {
                quad,
                radius: 8.0,
                tint: theme::Rgba::new(0.0, 0.0, 0.0, 0.6),
                border: 1.0,
                border_color: theme::Rgba::new(1.0, 1.0, 1.0, 0.2),
                veil_alpha: 0.1,
                veil_height: 30.0,
            }),
            texts: vec![TextDraw {
                quad,
                texture,
                color: theme::Rgba::new(1.0, 1.0, 1.0, 1.0),
            }],
            ..Scene::default()
        };
        scene.apply_visual(
            Visual {
                offset: 0.0,
                opacity: 0.25,
                scale: 1.0,
            },
            theme::Rect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            2.0,
        );
        let glass = scene.glass;
        assert!(glass.is_some_and(|glass| (glass.tint.a - 0.15).abs() < 0.001));
        assert!(
            scene
                .texts
                .first()
                .is_some_and(|text| (text.color.a - 0.25).abs() < 0.001)
        );
    }

    #[test]
    fn uploaded_rows_are_reversed_for_gl_sampling() {
        // 2x2, top row 1,2 and bottom row 3,4 -> bottom row first.
        let rgba = [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4];
        assert_eq!(
            rows_bottom_up(&rgba, 2),
            vec![3, 3, 3, 3, 4, 4, 4, 4, 1, 1, 1, 1, 2, 2, 2, 2]
        );
        // A width that does not divide the buffer is passed through.
        assert_eq!(rows_bottom_up(&rgba, 3), rgba.to_vec());
    }

    #[test]
    fn fence_poll_treats_only_signaled_as_ready() {
        assert_eq!(poll_result(glow::ALREADY_SIGNALED), Some(true));
        assert_eq!(poll_result(glow::CONDITION_SATISFIED), Some(true));
        assert_eq!(poll_result(glow::TIMEOUT_EXPIRED), Some(false));
        assert_eq!(poll_result(glow::WAIT_FAILED), None);
    }

    #[test]
    fn shaders_use_the_api_version_header() {
        assert!(vertex_source(Api::Gles).starts_with("#version 300 es"));
        assert!(vertex_source(Api::Gl).starts_with("#version 330 core"));
        assert!(fragment_source(Api::Gles).contains("precision mediump float"));
        assert!(fragment_source(Api::Gl).contains("out vec4 frag_color"));
    }

    #[test]
    fn the_vertex_shader_draws_one_full_screen_triangle() {
        let source = vertex_source(Api::Gles);
        // One triangle with no vertex buffer: three vertices indexed by
        // `gl_VertexID`, extending past the clip volume so it covers the output.
        assert!(source.contains("vec2[3]"));
        assert!(source.contains("verts[gl_VertexID]"));
        assert!(source.contains("vec2(3.0, -1.0)"));
        assert!(source.contains("gl_Position"));
    }
}
