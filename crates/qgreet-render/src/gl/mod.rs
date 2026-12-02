//! EGL context group + the fallback gradient (`docs/ARCHITECTURE.md` section 5).
//!
//! One `glutin` EGL display owns every surface; each output surface gets its own
//! context, all sharing one surfaceless share context, and its own `glow` handle.
//! M3 only clears to the dark gradient; video and the glass card arrive in M4/M5.

use std::num::NonZeroU32;

use glow::HasContext;
use glutin::config::{Config, ConfigTemplateBuilder};
use glutin::context::{ContextApi, ContextAttributesBuilder, NotCurrentContext, Version};
use glutin::display::{Display, DisplayApiPreference, GlDisplay};
use glutin::prelude::{GlSurface, NotCurrentGlContext, PossiblyCurrentGlContext};
use glutin::surface::{Surface as GlutinSurface, SurfaceAttributesBuilder, WindowSurface};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};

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

        // SAFETY: the display is live; the template asks only for a config that
        // can back a window surface with an 8-bit alpha channel.
        let template = ConfigTemplateBuilder::new().with_alpha_size(8).build();
        // SAFETY: as above; the returned iterator borrows the live display.
        let config = unsafe { display.find_configs(template) }?
            .next()
            .ok_or(GlError::NoConfig)?;

        // A context with no surface, used only as the share source. Creating it
        // first means every real context can share unconditionally.
        let (share, _api) = create_context(display, &config, None)?;
        let current = make_surfaceless_current(share)?;
        // SAFETY: the share context is current on this thread.
        let share_gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| display.get_proc_address(name))
        };
        let share = current.make_not_current()?;

        Ok(Self {
            display,
            config,
            share: Some(glutin::context::NotCurrentContext::Egl(share)),
            share_gl,
        })
    }

    /// The leaked EGL display, for mpv's `get_proc_address` callback.
    pub(crate) fn display(&self) -> &'static Display {
        self.display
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
        // SAFETY: a context is current on this thread, so loading entry points
        // and creating objects is valid; the resources are owned by `SurfaceGl`.
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| self.display.get_proc_address(name))
        };
        let (program, vao) = build_gradient(&gl, api)?;
        let texture_program = build_texture(&gl, api)?;
        // SAFETY: the context is current and both programs are linked.
        let (gradient_alpha, texture_tex, texture_uv, texture_alpha) = unsafe {
            (
                gl.get_uniform_location(program, "u_alpha"),
                gl.get_uniform_location(texture_program, "u_tex"),
                gl.get_uniform_location(texture_program, "u_uv"),
                gl.get_uniform_location(texture_program, "u_alpha"),
            )
        };
        let not_current = current.make_not_current()?;

        Ok(SurfaceGl {
            surface,
            context: Some(not_current),
            gl,
            program,
            texture_program,
            vao,
            gradient_alpha,
            texture_tex,
            texture_uv,
            texture_alpha,
            width,
            height,
        })
    }

    /// Create the shared video FBO + RGBA texture mpv renders into. The texture
    /// is shared with every output context (they share with `share_gl`).
    pub(crate) fn create_video_fbo(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<VideoFbo, GlError> {
        let (width, height) = nonzero_size(width, height)?;
        self.with_share_current(|gl| {
            // SAFETY: the share context is current and owns the new objects.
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
        })?
    }

    /// Delete a video FBO and its texture (with the share context current).
    pub(crate) fn delete_video_fbo(&mut self, fbo: VideoFbo) {
        if let Err(error) = self.with_share_current(|gl| {
            // SAFETY: the share context is current and owns both objects.
            unsafe {
                gl.delete_framebuffer(fbo.fbo);
                gl.delete_texture(fbo.texture);
            }
        }) {
            tracing::debug!(%error, "cannot delete the video FBO");
        }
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

    /// GPU-downscale `source` into `target` (linear, whole image).
    pub(crate) fn blit(
        &mut self,
        source: &VideoFbo,
        target: glow::Framebuffer,
        width: u32,
        height: u32,
    ) -> Result<(), GlError> {
        self.with_share_current(|gl| {
            // SAFETY: both FBOs belong to the current share group and are
            // complete; the blit reads and writes disjoint attachments.
            unsafe {
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(source.fbo));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(target));
                gl.blit_framebuffer(
                    0,
                    0,
                    source.width as i32,
                    source.height as i32,
                    0,
                    0,
                    width as i32,
                    height as i32,
                    glow::COLOR_BUFFER_BIT,
                    glow::LINEAR,
                );
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
            }
        })?;
        Ok(())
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

fn nonzero_size(width: u32, height: u32) -> Result<(NonZeroU32, NonZeroU32), GlError> {
    let width = NonZeroU32::new(width.max(1)).ok_or(GlError::NoConfig)?;
    let height = NonZeroU32::new(height.max(1)).ok_or(GlError::NoConfig)?;
    Ok((width, height))
}

/// Make the EGL context current with no surface. mpv's render context only
/// needs the share group, not a window.
fn make_surfaceless_current(
    context: glutin::context::NotCurrentContext,
) -> Result<glutin::api::egl::context::PossiblyCurrentContext, GlError> {
    match context {
        glutin::context::NotCurrentContext::Egl(context) => Ok(context.make_current_surfaceless()?),
        #[allow(unreachable_patterns)]
        _ => Err(GlError::Gl("the EGL backend is required".into())),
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
    frag_color = vec4(color.rgb, color.a * u_alpha);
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

fn build_gradient(
    gl: &glow::Context,
    api: Api,
) -> Result<(glow::Program, glow::VertexArray), GlError> {
    build_program(gl, api, &fragment_source(api))
}

fn build_texture(gl: &glow::Context, api: Api) -> Result<glow::Program, GlError> {
    let (program, _vao) = build_program(gl, api, &texture_fragment_source(api))?;
    Ok(program)
}

fn build_program(
    gl: &glow::Context,
    api: Api,
    fragment_source: &str,
) -> Result<(glow::Program, glow::VertexArray), GlError> {
    let vertex_source = vertex_source(api);
    // SAFETY: a context is current, and the shader sources are static strings.
    unsafe {
        let program = gl.create_program().map_err(GlError::Gl)?;
        let vertex = gl.create_shader(glow::VERTEX_SHADER).map_err(GlError::Gl)?;
        gl.shader_source(vertex, &vertex_source);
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

        let vao = gl.create_vertex_array().map_err(GlError::Gl)?;
        Ok((program, vao))
    }
}

/// One EGL surface + context for one output (or the dev window).
pub(crate) struct SurfaceGl {
    surface: GlutinSurface<WindowSurface>,
    /// `None` only while a draw/resize is in progress or after context loss.
    context: Option<NotCurrentContext>,
    gl: glow::Context,
    program: glow::Program,
    texture_program: glow::Program,
    vao: glow::VertexArray,
    gradient_alpha: Option<glow::UniformLocation>,
    texture_tex: Option<glow::UniformLocation>,
    texture_uv: Option<glow::UniformLocation>,
    texture_alpha: Option<glow::UniformLocation>,
    width: NonZeroU32,
    height: NonZeroU32,
}

/// One output's frame: the gradient, the poster and the video, each faded.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Frame {
    pub poster: Option<TextureRef>,
    pub video: Option<TextureRef>,
    pub poster_alpha: f32,
    pub video_alpha: f32,
    /// Gradient drawn over the video (the 350 ms dip on a video change).
    pub dip_alpha: f32,
}

impl Frame {
    /// Gradient only, the M3 behaviour and the fallback for every failure.
    pub(crate) fn gradient() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TextureRef {
    pub texture: glow::Texture,
    pub aspect: f32,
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

    /// Draw one frame (gradient + poster + video + dip) and swap it.
    pub(crate) fn draw(&mut self, frame: &Frame) -> Result<(), GlError> {
        let context = self.context.take().ok_or(GlError::ContextLost)?;
        let current = context.make_current(&self.surface)?;
        self.draw_current(frame);
        let swapped = self.surface.swap_buffers(&current).map_err(GlError::Egl);
        let not_current = current.make_not_current()?;
        self.context = Some(not_current);
        swapped
    }

    fn draw_current(&self, frame: &Frame) {
        let output_aspect = self.width.get() as f32 / self.height.get() as f32;
        // SAFETY: this context is current on this thread and owns
        // `program`/`texture_program`/`vao`; the texture names belong to the
        // share group this context was created with.
        unsafe {
            self.gl
                .viewport(0, 0, self.width.get() as i32, self.height.get() as i32);
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
            self.gl.enable(glow::BLEND);
            self.gl
                .blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            self.gl.bind_vertex_array(Some(self.vao));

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
            if frame.dip_alpha > 0.0 {
                // The dip is the gradient itself fading in and out over the
                // video, so a hard cut at the midpoint is never visible.
                self.draw_gradient(frame.dip_alpha);
            }

            self.gl.bind_vertex_array(None);
            self.gl.disable(glow::BLEND);
        }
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
    use super::{Api, fragment_source, poll_result, rows_bottom_up, vertex_source};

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
