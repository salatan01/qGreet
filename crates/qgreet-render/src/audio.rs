//! Audio gate with a volume ramp (`docs/ARCHITECTURE.md` section 5).
//!
//! The renderer starts muted. `Audio { enabled: true }` from the supervisor
//! unmutes and ramps the volume up over 400 ms; `false` ramps down and mutes
//! again when the ramp ends. With `audio: false` the player keeps the null audio
//! output, so the whole gate still runs without making a sound (the audio track
//! stays *selected*; see `video::worker::create_mpv`).

use std::time::{Duration, Instant};

/// Ramp length for both directions (`docs/ARCHITECTURE.md` section 5).
pub(crate) const RAMP: Duration = Duration::from_millis(400);
const MAX_VOLUME: f32 = 100.0;

/// One linear volume ramp.
#[derive(Debug, Clone, Copy)]
struct Ramp {
    from: f32,
    to: f32,
    started: Instant,
}

/// The audio gate state. Pure: the caller pushes the volume/mute to mpv.
#[derive(Debug, Clone)]
pub(crate) struct Audio {
    enabled: bool,
    muted: bool,
    ramp: Option<Ramp>,
    /// Volume when no ramp is running.
    settled: f32,
}

impl Audio {
    pub(crate) fn new() -> Self {
        Self {
            enabled: false,
            muted: true,
            ramp: None,
            settled: 0.0,
        }
    }

    /// Whether mpv should currently have `mute=yes`.
    pub(crate) fn is_muted(&self) -> bool {
        self.muted
    }

    /// The target volume (100 when enabled, 0 when disabled).
    #[cfg(test)]
    pub(crate) fn volume(&self) -> f32 {
        self.ramp.map_or(self.settled, |ramp| ramp.to)
    }

    /// Volume at an instant, clamped to the ramp ends.
    pub(crate) fn volume_at(&self, now: Instant) -> f32 {
        match self.ramp {
            None => self.settled,
            Some(ramp) => {
                let progress = progress(ramp.started, now);
                ramp.from + (ramp.to - ramp.from) * progress
            }
        }
    }

    /// Whether the gate should be muted at `now` (true after a down-ramp ends).
    #[cfg(test)]
    pub(crate) fn muted_after(&self, now: Instant) -> bool {
        if self.enabled {
            return false;
        }
        match self.ramp {
            None => true,
            Some(ramp) => progress(ramp.started, now) >= 1.0,
        }
    }

    /// Apply a supervisor `audio` gate change.
    pub(crate) fn set_enabled(&mut self, enabled: bool, now: Instant) {
        let from = self.volume_at(now);
        self.enabled = enabled;
        if enabled {
            // Unmute at once so the ramp is audible from zero.
            self.muted = false;
        }
        let to = if enabled { MAX_VOLUME } else { 0.0 };
        self.ramp = Some(Ramp {
            from,
            to,
            started: now,
        });
        self.settled = to;
    }

    /// Advance the ramp. Returns the volume/mute to push to mpv while a ramp is
    /// running, or `None` when nothing changed.
    pub(crate) fn tick(&mut self, now: Instant) -> Option<f32> {
        let ramp = self.ramp?;
        if progress(ramp.started, now) < 1.0 {
            return Some(self.volume_at(now));
        }
        self.ramp = None;
        self.settled = ramp.to;
        if !self.enabled {
            self.muted = true;
        }
        Some(self.settled)
    }
}

fn progress(started: Instant, now: Instant) -> f32 {
    let elapsed = now.saturating_duration_since(started).as_secs_f32();
    (elapsed / RAMP.as_secs_f32()).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::{Audio, RAMP};
    use std::time::{Duration, Instant};

    #[test]
    fn starts_muted_and_silent() {
        let audio = Audio::new();
        assert!(audio.is_muted());
        assert_eq!(audio.volume(), 0.0);
    }

    #[test]
    fn enabling_unmutes_and_ramps_up_over_400_ms() {
        let start = Instant::now();
        let mut audio = Audio::new();
        audio.set_enabled(true, start);
        assert!(!audio.is_muted(), "unmute is immediate, the volume ramps");

        let at = |ms: u64| start + Duration::from_millis(ms);
        assert_eq!(audio.volume_at(at(0)), 0.0);
        let mid = audio.volume_at(at(200));
        assert!((mid - 50.0).abs() < 1.0, "mid-ramp volume was {mid}");
        assert_eq!(audio.volume_at(at(400)), 100.0);
        assert_eq!(audio.volume_at(at(10_000)), 100.0, "clamped at the top");
        assert_eq!(RAMP, Duration::from_millis(400));
    }

    #[test]
    fn disabling_ramps_down_then_mutes() {
        let start = Instant::now();
        let mut audio = Audio::new();
        audio.set_enabled(true, start);
        let off = start + Duration::from_secs(1);
        audio.set_enabled(false, off);
        // Still unmuted while the ramp runs, so the tail is audible.
        assert!(!audio.is_muted());
        let mid = audio.volume_at(off + Duration::from_millis(200));
        assert!((mid - 50.0).abs() < 1.0, "mid-ramp volume was {mid}");
        assert_eq!(audio.volume_at(off + Duration::from_millis(400)), 0.0);
        assert!(audio.muted_after(off + Duration::from_millis(400)));
    }

    #[test]
    fn re_enabling_mid_ramp_starts_from_the_current_volume() {
        let start = Instant::now();
        let mut audio = Audio::new();
        audio.set_enabled(true, start);
        let off = start + Duration::from_millis(200);
        audio.set_enabled(false, off);
        let back = off + Duration::from_millis(100);
        // The value just before the switch is the ramp's current value; the
        // re-enable must continue from there, not jump to 0 or 100.
        let before = audio.volume_at(back);
        audio.set_enabled(true, back);
        let after = audio.volume_at(back);
        assert!(
            (after - before).abs() < 0.5,
            "volume jumped from {before} to {after}"
        );
    }
}
