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
#[derive(Debug)]
pub(crate) struct Gl {
    display: Display,
    config: Config,
    share: NotCurrentContext,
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

        // SAFETY: the display is live; the template asks only for a config that
        // can back a window surface with an 8-bit alpha channel.
        let template = ConfigTemplateBuilder::new().with_alpha_size(8).build();
        // SAFETY: as above; the returned iterator borrows the live display.
        let config = unsafe { display.find_configs(template) }?
            .next()
            .ok_or(GlError::NoConfig)?;

        // A context with no surface, used only as the share source. Creating it
        // first means every real context can share unconditionally.
        let (share, _api) = create_context(&display, &config, None)?;

        Ok(Self {
            display,
            config,
            share,
        })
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
        let (not_current, api) = create_context(&self.display, &self.config, Some(&self.share))?;
        let current = not_current.make_current(&surface)?;
        // SAFETY: a context is current on this thread, so loading entry points
        // and creating objects is valid; the resources are owned by `SurfaceGl`.
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| self.display.get_proc_address(name))
        };
        let (program, vao) = build_gradient(&gl, api)?;
        let not_current = current.make_not_current()?;

        Ok(SurfaceGl {
            surface,
            context: Some(not_current),
            gl,
            program,
            vao,
            width,
            height,
        })
    }
}

fn nonzero_size(width: u32, height: u32) -> Result<(NonZeroU32, NonZeroU32), GlError> {
    let width = NonZeroU32::new(width.max(1)).ok_or(GlError::NoConfig)?;
    let height = NonZeroU32::new(height.max(1)).ok_or(GlError::NoConfig)?;
    Ok((width, height))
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
void main() {
    vec3 bottom = vec3(0.106, 0.133, 0.188);
    vec3 top = vec3(0.043, 0.055, 0.078);
    vec3 color = mix(bottom, top, v_uv.y);
    color += vec3(0.018) * v_uv.x * (1.0 - v_uv.y);
    frag_color = vec4(color, 1.0);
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

fn build_gradient(
    gl: &glow::Context,
    api: Api,
) -> Result<(glow::Program, glow::VertexArray), GlError> {
    let vertex_source = vertex_source(api);
    let fragment_source = fragment_source(api);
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
        gl.shader_source(fragment, &fragment_source);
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
    vao: glow::VertexArray,
    width: NonZeroU32,
    height: NonZeroU32,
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

    /// Clear one frame to the gradient and swap it onto the surface.
    pub(crate) fn draw(&mut self) -> Result<(), GlError> {
        let context = self.context.take().ok_or(GlError::ContextLost)?;
        let current = context.make_current(&self.surface)?;
        self.draw_current();
        let swapped = self.surface.swap_buffers(&current).map_err(GlError::Egl);
        let not_current = current.make_not_current()?;
        self.context = Some(not_current);
        swapped
    }

    fn draw_current(&self) {
        // SAFETY: this context is current on this thread and owns `program`/`vao`.
        unsafe {
            self.gl
                .viewport(0, 0, self.width.get() as i32, self.height.get() as i32);
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
            self.gl.use_program(Some(self.program));
            self.gl.bind_vertex_array(Some(self.vao));
            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
            self.gl.bind_vertex_array(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Api, fragment_source, vertex_source};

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
