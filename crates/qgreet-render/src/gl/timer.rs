//! Optional GL timer-query instrumentation (`QGREET_GPU_TIMERS=1`).
//!
//! The renderer is judged on the real GPU, so a software-GL number from the
//! headless rig says nothing about per-stage cost. When enabled, each draw is
//! bracketed by `GL_TIME_ELAPSED` queries for the video pass, the frost glass
//! pass (blur recompute plus composite) and the UI (shadow, shapes, text), plus
//! a wall-clock measurement of the buffer swap. A finished query is read back
//! with a zero-timeout poll on a later frame; the render loop never waits for
//! the GPU. `FrameStats` turns the samples into the per-second p50/p95/max
//! report.
//!
//! A single `TIME_ELAPSED` query cannot be nested, and the glass pass sits
//! between the shadow and the shapes/text, so the UI is measured as two
//! disjoint segments that are summed (shadow; then shapes + text).

use std::time::Duration;

use glow::HasContext;

/// One measured stage of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Background gradient, poster, video and the crossfade's incoming video.
    Video,
    /// The frost glass pass (blur recompute when needed, plus the composite).
    Glass,
    /// Shadow, shapes and text (summed over two segments around the glass pass).
    UiBefore,
    UiAfter,
}

impl Stage {
    const fn index(self) -> usize {
        match self {
            Self::Video => 0,
            Self::Glass => 1,
            Self::UiBefore => 2,
            Self::UiAfter => 3,
        }
    }
}

struct Timer {
    query: glow::Query,
    /// A query was ended and its result is not read yet.
    pending: bool,
    /// A query is open right now.
    active: bool,
}

/// One output's stage timers. `None` (no `GpuTimers`) when the driver has no
/// timer-query support; the draw path is then exactly as before.
pub(crate) struct GpuTimers {
    timers: [Timer; 4],
    latest: [Option<f64>; 4],
    swap_ms: Option<f64>,
}

impl GpuTimers {
    /// Create the queries, or `None` when timer queries are not available.
    pub(crate) fn new(gl: &glow::Context) -> Option<Self> {
        if !has_timer_query(gl) {
            return None;
        }
        let mut timers = Vec::with_capacity(4);
        for _ in 0..4 {
            // SAFETY: this context is current on this thread.
            let query = unsafe { gl.create_query() }.ok()?;
            timers.push(Timer {
                query,
                pending: false,
                active: false,
            });
        }
        let [video, glass, ui_before, ui_after] = <[Timer; 4]>::try_from(timers).ok()?;
        Some(Self {
            timers: [video, glass, ui_before, ui_after],
            latest: [None; 4],
            swap_ms: None,
        })
    }

    /// Read back the stage's previous query if it has finished, then open a new
    /// one. A query still in flight means this frame's sample is skipped (the
    /// GPU has not passed the previous one yet — never a wait).
    pub(crate) fn begin(&mut self, gl: &glow::Context, stage: Stage) {
        let index = stage.index();
        // SAFETY: the context is current; `poll` only reads timer state.
        unsafe { self.poll(gl, index) };
        let Some(timer) = self.timers.get_mut(index) else {
            return;
        };
        if !timer.pending {
            // SAFETY: `timer.query` is a live query object and `TIME_ELAPSED`
            // is supported (checked in `new`).
            unsafe { gl.begin_query(glow::TIME_ELAPSED, timer.query) };
            timer.active = true;
        }
    }

    /// Close the stage's query.
    pub(crate) fn end(&mut self, gl: &glow::Context, stage: Stage) {
        let Some(timer) = self.timers.get_mut(stage.index()) else {
            return;
        };
        if timer.active {
            // SAFETY: a matching `begin` was issued on this context.
            unsafe { gl.end_query(glow::TIME_ELAPSED) };
            timer.active = false;
            timer.pending = true;
        }
    }

    /// SAFETY: the caller guarantees the GL context is current on this thread.
    unsafe fn poll(&mut self, gl: &glow::Context, index: usize) {
        let Some(timer) = self.timers.get(index) else {
            return;
        };
        if !timer.pending {
            return;
        }
        let query = timer.query;
        // SAFETY: current context; `query` is live.
        let available = unsafe { gl.get_query_parameter_u32(query, glow::QUERY_RESULT_AVAILABLE) };
        if available != 0 {
            // SAFETY: available, so the result is defined.
            let ns = unsafe { gl.get_query_parameter_u32(query, glow::QUERY_RESULT) };
            if let Some(slot) = self.latest.get_mut(index) {
                *slot = Some(ns as f64 / 1_000_000.0);
            }
            if let Some(timer) = self.timers.get_mut(index) {
                timer.pending = false;
            }
        }
    }

    pub(crate) fn set_swap(&mut self, elapsed: Duration) {
        self.swap_ms = Some(elapsed.as_secs_f64() * 1000.0);
    }

    /// The stage values since the last call, as `[video, glass, ui, swap]`. The
    /// UI is the sum of its two segments; `None` when neither was measured.
    pub(crate) fn take(&mut self) -> [Option<f64>; 4] {
        let mut stages = self.latest.iter_mut().map(|slot| slot.take());
        let video = stages.next().flatten();
        let glass = stages.next().flatten();
        let before = stages.next().flatten();
        let after = stages.next().flatten();
        let ui = match (before, after) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        [video, glass, ui, self.swap_ms.take()]
    }
}

/// Whether `GL_TIME_ELAPSED` queries can be used on this context.
fn has_timer_query(gl: &glow::Context) -> bool {
    let extensions = gl.supported_extensions();
    if extensions.contains("GL_ARB_timer_query")
        || extensions.contains("GL_EXT_disjoint_timer_query")
    {
        return true;
    }
    // Desktop GL 3.3 core has `TIME_ELAPSED` without an extension string.
    let version = gl.version();
    !version.is_embedded && (version.major, version.minor) >= (3, 3)
}
