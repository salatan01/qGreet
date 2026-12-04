//! Opt-in frame pacing instrumentation (`QGREET_FRAME_STATS=1`).
//!
//! The renderer is a layer-shell overlay on a real GPU, so software-GL
//! numbers from the headless rig say nothing about smoothness. With the
//! variable set, every presented frame is recorded and one summary line is
//! logged per second: what drove the redraw, the interval distribution and how
//! often it missed 1.5x the display's refresh interval.
//!
//! Off by default: the normal greeter does no timing bookkeeping beyond the
//! existing debug log. `QGREET_FRAME_STATS` is inherited by the renderer from
//! `qgreetd`, so `QGREET_FRAME_STATS=1 just dev` is enough.

use std::time::{Duration, Instant};

use crate::video::VideoCounters;

/// Why a frame was drawn. A frame can have several reasons at once (a video
/// frame during the entrance, an input event just before a clock change).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Reasons(u8);

impl Reasons {
    pub(crate) const VIDEO: Self = Self(1 << 0);
    pub(crate) const ANIMATION: Self = Self(1 << 1);
    pub(crate) const CLOCK: Self = Self(1 << 2);
    pub(crate) const INPUT: Self = Self(1 << 3);
    pub(crate) const INITIAL: Self = Self(1 << 4);

    const COUNT: usize = 5;

    #[cfg(test)]
    pub(crate) const fn contains(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOr for Reasons {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOrAssign for Reasons {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// A one-second summary. Pure so the maths is unit-tested without a clock.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Summary {
    samples: u32,
    avg_ms: f64,
    p95_ms: f64,
    max_ms: f64,
    over_1_5x: u32,
}

/// Percentile with the nearest-rank method: the smallest interval at or above
/// 95 % of the samples. `None` for an empty window.
fn summarise(intervals: &[f64], refresh_ms: f64) -> Option<Summary> {
    if intervals.is_empty() {
        return None;
    }
    let mut sorted = intervals.to_vec();
    sorted.sort_by(f64::total_cmp);
    let count = sorted.len();
    let index = (count * 95).div_ceil(100).saturating_sub(1).min(count - 1);
    let sum: f64 = sorted.iter().sum();
    let over = intervals
        .iter()
        .filter(|interval| **interval > refresh_ms * 1.5)
        .count();
    Some(Summary {
        samples: u32::try_from(count).unwrap_or(u32::MAX),
        avg_ms: sum / count as f64,
        p95_ms: sorted.get(index).copied().unwrap_or(0.0),
        max_ms: sorted.last().copied().unwrap_or(0.0),
        over_1_5x: u32::try_from(over).unwrap_or(u32::MAX),
    })
}

/// The p50/p95/max of one stage's samples, nearest-rank; `None` when empty.
fn stage_percentiles(samples: &[f64]) -> Option<(f64, f64, f64)> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let count = sorted.len();
    let at = |percent: usize| {
        let index = (count * percent)
            .div_ceil(100)
            .saturating_sub(1)
            .min(count - 1);
        sorted.get(index).copied().unwrap_or(0.0)
    };
    Some((at(50), at(95), sorted.last().copied().unwrap_or(0.0)))
}

/// The per-second accumulator. Lives in `State` and is inert unless enabled.
pub(crate) struct FrameStats {
    enabled: bool,
    announced: bool,
    window_start: Instant,
    /// `None` after a window reset so the cross-window gap is not counted.
    last_present: Option<Instant>,
    intervals: Vec<f64>,
    over_1_5x: u32,
    frames: u32,
    /// Frame callbacks received in this window (presents must not exceed it).
    callbacks: u32,
    reason_counts: [u32; Reasons::COUNT],
    refresh_hz: f64,
    /// Blur-chain recomputations and reuses in this window (from the panes).
    blur_computes: u64,
    blur_reuses: u64,
    /// Text textures uploaded in this window.
    texture_uploads: u64,
    /// mpv's counters at the last present in this window (cumulative drop /
    /// delayed / mistimed counts, decoded fps and the displayed frame's pts).
    drop_count: i64,
    delayed_count: i64,
    mistimed_count: i64,
    vf_fps: f64,
    pts_ms: Option<i64>,
    /// Per-stage GPU milliseconds in this window: `[video, glass, ui, swap]`
    /// (`QGREET_GPU_TIMERS=1`). Empty when the timers are off.
    gpu: [Vec<f64>; 4],
}

impl std::fmt::Debug for FrameStats {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrameStats")
            .field("enabled", &self.enabled)
            .field("frames", &self.frames)
            .finish_non_exhaustive()
    }
}

impl FrameStats {
    const WINDOW: Duration = Duration::from_secs(1);

    pub(crate) fn new(now: Instant) -> Self {
        let enabled = std::env::var("QGREET_FRAME_STATS")
            .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes"));
        Self {
            enabled,
            announced: false,
            window_start: now,
            last_present: None,
            intervals: Vec::new(),
            over_1_5x: 0,
            frames: 0,
            callbacks: 0,
            reason_counts: [0; Reasons::COUNT],
            refresh_hz: 60.0,
            blur_computes: 0,
            blur_reuses: 0,
            texture_uploads: 0,
            drop_count: 0,
            delayed_count: 0,
            mistimed_count: 0,
            vf_fps: 0.0,
            pts_ms: None,
            gpu: std::array::from_fn(|_| Vec::new()),
        }
    }

    pub(crate) fn set_refresh_hz(&mut self, hz: f64) {
        if hz.is_finite() && hz >= 1.0 {
            self.refresh_hz = hz;
        }
    }

    /// Record one presented frame. The interval is measured between presents,
    /// i.e. the pacing the compositor actually saw, not a sleep interval.
    /// `video` carries mpv's counters for the frame (cumulative drop/delayed/
    /// mistimed counts, decoded fps, pts) for the summary line.
    pub(crate) fn present(&mut self, now: Instant, reasons: Reasons, video: VideoCounters) {
        if !self.enabled {
            return;
        }
        self.drop_count = video.drop_count;
        self.delayed_count = video.delayed_count;
        self.mistimed_count = video.mistimed_count;
        self.vf_fps = video.vf_fps;
        self.pts_ms = video.pts_ms;
        if !self.announced {
            self.announced = true;
            // The first frame starts the first window; otherwise the ~1 s of
            // startup before it would be logged as an empty window.
            self.window_start = now;
            tracing::info!(
                refresh_hz = format_args!("{:.2}", self.refresh_hz),
                "frame stats enabled (QGREET_FRAME_STATS=1)"
            );
        }
        if now.saturating_duration_since(self.window_start) >= Self::WINDOW {
            self.emit(now);
            self.reset(now);
        }
        if let Some(last) = self.last_present {
            let interval = now.saturating_duration_since(last).as_secs_f64() * 1000.0;
            self.intervals.push(interval);
            if interval > 1500.0 / self.refresh_hz {
                self.over_1_5x = self.over_1_5x.saturating_add(1);
            }
        }
        self.last_present = Some(now);
        self.frames = self.frames.saturating_add(1);
        for index in 0..Reasons::COUNT {
            let Some(bit) = 1u8.checked_shl(index as u32) else {
                continue;
            };
            if reasons.0 & bit != 0
                && let Some(count) = self.reason_counts.get_mut(index)
            {
                *count = count.saturating_add(1);
            }
        }
    }

    /// Log a window even when presents stopped (the loop is still alive), so a
    /// frozen UI is visible as `frames=0` instead of silence.
    pub(crate) fn tick(&mut self, now: Instant) {
        if !self.enabled || !self.announced {
            return;
        }
        if now.saturating_duration_since(self.window_start) >= Self::WINDOW {
            self.emit(now);
            self.reset(now);
        }
    }

    /// Count one received `wl_surface.frame` callback.
    pub(crate) fn add_callback(&mut self) {
        if self.enabled {
            self.callbacks = self.callbacks.saturating_add(1);
        }
    }

    /// Count the blur work of one drawn pane: how many times the chain was
    /// recomputed and how many times the previous blur was reused.
    pub(crate) fn add_blur(&mut self, computes: u64, reuses: u64) {
        self.blur_computes = self.blur_computes.saturating_add(computes);
        self.blur_reuses = self.blur_reuses.saturating_add(reuses);
    }

    /// Count text textures uploaded since the last call.
    pub(crate) fn add_uploads(&mut self, uploads: u64) {
        self.texture_uploads = self.texture_uploads.saturating_add(uploads);
    }

    /// Record one frame's completed per-stage GPU times (`[video, glass, ui,
    /// swap]`, milliseconds). Stages without a sample are skipped.
    pub(crate) fn add_gpu(&mut self, times: [Option<f64>; 4]) {
        if !self.enabled {
            return;
        }
        for (samples, value) in self.gpu.iter_mut().zip(times) {
            if let Some(ms) = value
                && ms.is_finite()
                && ms >= 0.0
            {
                samples.push(ms);
            }
        }
    }

    /// One line per window with the per-stage GPU p50/p95/max when the timer
    /// instrumentation is on. A stage with no completed sample in the window
    /// reports `-1` (e.g. `glass` when no card is drawn).
    fn emit_gpu(&self) {
        if self.gpu.iter().all(Vec::is_empty) {
            return;
        }
        let stats: [Option<(f64, f64, f64)>; 4] = std::array::from_fn(|index| {
            self.gpu
                .get(index)
                .and_then(|samples| stage_percentiles(samples))
        });
        let at = |index: usize, part: fn((f64, f64, f64)) -> f64| {
            stats.get(index).copied().flatten().map_or(-1.0, part)
        };
        let p50 = |index: usize| at(index, |triple| triple.0);
        let p95 = |index: usize| at(index, |triple| triple.1);
        let max = |index: usize| at(index, |triple| triple.2);
        tracing::info!(
            video_p50 = format_args!("{:.2}", p50(0)),
            video_p95 = format_args!("{:.2}", p95(0)),
            video_max = format_args!("{:.2}", max(0)),
            glass_p50 = format_args!("{:.2}", p50(1)),
            glass_p95 = format_args!("{:.2}", p95(1)),
            glass_max = format_args!("{:.2}", max(1)),
            ui_p50 = format_args!("{:.2}", p50(2)),
            ui_p95 = format_args!("{:.2}", p95(2)),
            ui_max = format_args!("{:.2}", max(2)),
            swap_p50 = format_args!("{:.2}", p50(3)),
            swap_p95 = format_args!("{:.2}", p95(3)),
            swap_max = format_args!("{:.2}", max(3)),
            samples = self.gpu.first().map_or(0, Vec::len),
            "gpu stage stats"
        );
    }

    fn reset(&mut self, now: Instant) {
        self.window_start = now;
        self.intervals.clear();
        self.over_1_5x = 0;
        self.frames = 0;
        self.callbacks = 0;
        self.reason_counts = [0; Reasons::COUNT];
        self.blur_computes = 0;
        self.blur_reuses = 0;
        self.texture_uploads = 0;
        for samples in &mut self.gpu {
            samples.clear();
        }
        // Do not count the cross-window gap as an interval.
        self.last_present = None;
    }

    fn emit(&self, now: Instant) {
        self.emit_gpu();
        let window_ms = now
            .saturating_duration_since(self.window_start)
            .as_secs_f64()
            * 1000.0;
        let [video, animation, clock, input, initial] = self.reason_counts;
        let Some(summary) = summarise(&self.intervals, 1000.0 / self.refresh_hz) else {
            tracing::info!(
                frames = self.frames,
                callbacks = self.callbacks,
                window_ms,
                over_1_5x = 0,
                refresh_hz = format_args!("{:.2}", self.refresh_hz),
                video,
                animation,
                clock,
                input,
                initial,
                blur_computed = self.blur_computes,
                blur_reused = self.blur_reuses,
                textures_uploaded = self.texture_uploads,
                pts_ms = self.pts_ms.unwrap_or(-1),
                vf_fps = format_args!("{:.2}", self.vf_fps),
                mpv_drop = self.drop_count,
                mpv_delayed = self.delayed_count,
                mpv_mistimed = self.mistimed_count,
                "frame stats: no interval sample this window"
            );
            return;
        };
        tracing::info!(
            frames = self.frames,
            callbacks = self.callbacks,
            window_ms,
            samples = summary.samples,
            avg_ms = format_args!("{:.2}", summary.avg_ms),
            p95_ms = format_args!("{:.2}", summary.p95_ms),
            max_ms = format_args!("{:.2}", summary.max_ms),
            over_1_5x = summary.over_1_5x,
            refresh_hz = format_args!("{:.2}", self.refresh_hz),
            video,
            animation,
            clock,
            input,
            initial,
            blur_computed = self.blur_computes,
            blur_reused = self.blur_reuses,
            textures_uploaded = self.texture_uploads,
            pts_ms = self.pts_ms.unwrap_or(-1),
            vf_fps = format_args!("{:.2}", self.vf_fps),
            mpv_drop = self.drop_count,
            mpv_delayed = self.delayed_count,
            mpv_mistimed = self.mistimed_count,
            "frame stats"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(now: Instant) -> FrameStats {
        let mut stats = FrameStats::new(now);
        stats.enabled = true;
        stats.set_refresh_hz(60.0);
        stats
    }

    #[test]
    fn interval_summary_uses_nearest_rank_p95() {
        let summary = summarise(&[10.0, 20.0, 30.0, 40.0], 100.0 / 6.0);
        let Some(summary) = summary else {
            panic!("four samples must summarise");
        };
        assert_eq!(summary.samples, 4);
        assert!((summary.avg_ms - 25.0).abs() < f64::EPSILON);
        assert!((summary.p95_ms - 40.0).abs() < f64::EPSILON);
        assert!((summary.max_ms - 40.0).abs() < f64::EPSILON);
        // 1.5 x 16.67 ms = 25 ms: the 30 and 40 ms intervals miss.
        assert_eq!(summary.over_1_5x, 2);
    }

    #[test]
    fn an_empty_window_has_no_summary() {
        assert!(summarise(&[], 1000.0 / 60.0).is_none());
    }

    #[test]
    fn stage_percentiles_use_nearest_rank() {
        assert!(stage_percentiles(&[]).is_none());
        let triple = stage_percentiles(&[1.0, 2.0, 3.0, 4.0]);
        let Some((p50, p95, max)) = triple else {
            panic!("four samples must summarise");
        };
        assert!((p50 - 2.0).abs() < f64::EPSILON);
        assert!((p95 - 4.0).abs() < f64::EPSILON);
        assert!((max - 4.0).abs() < f64::EPSILON);
    }

    #[test]
    fn gpu_samples_accumulate_until_reset() {
        let now = Instant::now();
        let mut stats = stats(now);
        stats.add_gpu([Some(1.0), None, Some(3.0), Some(0.5)]);
        stats.add_gpu([Some(2.0), Some(4.0), None, Some(1.5)]);
        assert_eq!(stats.gpu.first().map(Vec::len), Some(2));
        assert_eq!(stats.gpu.get(1).map(Vec::len), Some(1));
        assert_eq!(stats.gpu.get(2).map(Vec::len), Some(1));
        assert_eq!(stats.gpu.get(3).map(Vec::len), Some(2));
        stats.reset(now);
        assert!(stats.gpu.iter().all(Vec::is_empty));
    }

    #[test]
    fn reasons_are_counted_per_bit() {
        let now = Instant::now();
        let mut stats = stats(now);
        let step = Duration::from_millis(16);
        stats.present(
            now,
            Reasons::VIDEO | Reasons::ANIMATION,
            VideoCounters::default(),
        );
        stats.present(
            now + step,
            Reasons::VIDEO | Reasons::ANIMATION | Reasons::CLOCK,
            VideoCounters::default(),
        );
        stats.present(now + step * 2, Reasons::INPUT, VideoCounters::default());
        assert_eq!(stats.frames, 3);
        assert_eq!(stats.reason_counts, [2, 2, 1, 1, 0]);
        assert!((Reasons::VIDEO | Reasons::CLOCK).contains(Reasons::CLOCK));
        assert!(!Reasons::VIDEO.contains(Reasons::CLOCK));
    }

    #[test]
    fn the_first_present_has_no_interval() {
        let now = Instant::now();
        let mut stats = stats(now);
        stats.present(now, Reasons::INITIAL, VideoCounters::default());
        assert!(stats.intervals.is_empty());
        stats.present(
            now + Duration::from_millis(16),
            Reasons::VIDEO,
            VideoCounters::default(),
        );
        assert_eq!(stats.intervals.len(), 1);
        assert!((stats.intervals[0] - 16.0).abs() < 0.001);
    }

    #[test]
    fn present_keeps_the_latest_mpv_counters() {
        // The counters belong to the frame on screen, so a later present in the
        // same window replaces them; the summary reports the newest.
        let now = Instant::now();
        let mut stats = stats(now);
        stats.present(
            now,
            Reasons::VIDEO,
            VideoCounters {
                drop_count: 1,
                delayed_count: 2,
                mistimed_count: 3,
                vf_fps: 24.0,
                pts_ms: Some(40),
            },
        );
        stats.present(
            now + Duration::from_millis(16),
            Reasons::VIDEO,
            VideoCounters {
                drop_count: 4,
                delayed_count: 5,
                mistimed_count: 6,
                vf_fps: 60.0,
                pts_ms: Some(56),
            },
        );
        assert_eq!(stats.drop_count, 4);
        assert_eq!(stats.delayed_count, 5);
        assert_eq!(stats.mistimed_count, 6);
        assert!((stats.vf_fps - 60.0).abs() < f64::EPSILON);
        assert_eq!(stats.pts_ms, Some(56));
    }
}
