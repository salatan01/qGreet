//! Shared monotonic startup trace clock.
//!
//! The supervisor passes its `CLOCK_MONOTONIC` origin to the renderer, so
//! milestones in both processes can be compared without wall-clock changes.

use rustix::time::{ClockId, clock_gettime};
use std::sync::OnceLock;

static ORIGIN_NS: OnceLock<u128> = OnceLock::new();

fn tick_ns(seconds: i64, nanoseconds: i64) -> u128 {
    (seconds.max(0) as u128)
        .saturating_mul(1_000_000_000)
        .saturating_add(nanoseconds.max(0) as u128)
}

fn elapsed_ms_between(origin_ns: u128, now_ns: u128) -> u128 {
    now_ns.saturating_sub(origin_ns) / 1_000_000
}

fn monotonic_now_ns() -> u128 {
    let now = clock_gettime(ClockId::Monotonic);
    tick_ns(now.tv_sec, now.tv_nsec as i64)
}

/// Capture the inherited supervisor origin, or use this process's monotonic
/// tick when running standalone. Call at renderer entry before any slow setup.
pub(crate) fn init() {
    let fallback = monotonic_now_ns();
    let origin = std::env::var("QGREET_START_MONO_NS")
        .ok()
        .and_then(|value| value.parse::<u128>().ok())
        .unwrap_or(fallback);
    if ORIGIN_NS.set(origin).is_err() {
        tracing::debug!("startup monotonic origin was already initialized");
    }
}

/// Milliseconds since the shared qgreetd origin (or renderer start standalone).
pub(crate) fn elapsed_ms() -> u128 {
    let origin = ORIGIN_NS.get().copied().unwrap_or_else(monotonic_now_ns);
    elapsed_ms_between(origin, monotonic_now_ns())
}

/// Record a startup stage on the shared monotonic timeline.
pub(crate) fn mark(stage: &'static str) {
    tracing::info!(stage, t_ms = elapsed_ms(), "startup");
}

#[cfg(test)]
mod tests {
    use super::{elapsed_ms_between, tick_ns};

    #[test]
    fn monotonic_tick_conversion_preserves_seconds_and_nanoseconds() {
        assert_eq!(tick_ns(12, 345_678_901), 12_345_678_901);
    }

    #[test]
    fn elapsed_tick_conversion_clamps_when_now_precedes_origin() {
        assert_eq!(elapsed_ms_between(2_000_000_000, 1_999_999_999), 0);
        assert_eq!(elapsed_ms_between(1_250_000_000, 3_751_000_000), 2_501);
    }
}
