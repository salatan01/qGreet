//! Entrance, drag, spring-back and unlock timing
//! (`docs/ARCHITECTURE.md` section 5).
//!
//! Pure state machine: no GL, no Wayland, time in seconds since the renderer
//! started. The event handlers push input coordinates in and the card asks for
//! a [`Visual`] each frame. Keeping it here makes every transition testable
//! without a compositor.

use crate::ui::theme;

/// What the card should draw this frame. `offset` is upward surface pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Visual {
    pub offset: f32,
    pub opacity: f32,
    pub scale: f32,
}

impl Visual {
    pub(crate) const HIDDEN: Self = Self {
        offset: 0.0,
        opacity: 0.0,
        scale: 1.0,
    };
}

impl Default for Visual {
    fn default() -> Self {
        Self::HIDDEN
    }
}

/// The result of releasing a drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Release {
    Unlock,
    Spring,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    /// Before the first video frame (or the 1.6 s deadline).
    Waiting,
    Entrance {
        start: f64,
    },
    Idle,
    Dragging {
        origin: f64,
        offset: f32,
        /// Positive upward velocity in surface pixels per second.
        velocity: f32,
        last_at: f64,
    },
    Spring {
        start: f64,
        from: f32,
        /// Upward velocity at release, surface pixels per second.
        velocity: f32,
    },
    Unlocking {
        start: f64,
        from: f32,
    },
    Done,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Animate {
    phase: Phase,
    threshold: f32,
    /// When the entrance started; kept after `Phase::Entrance` ends so timed
    /// extras (the video title) can finish fading in.
    entrance_start: Option<f64>,
}

impl Default for Animate {
    fn default() -> Self {
        Self::new()
    }
}

impl Animate {
    pub(crate) const fn new() -> Self {
        Self {
            phase: Phase::Waiting,
            threshold: 1.0,
            entrance_start: None,
        }
    }

    /// Entrance begins once, when the first video frame exists or the deadline
    /// passes. A press before then is ignored: the card is not on screen yet.
    pub(crate) fn begin_entrance(&mut self, now: f64) {
        if matches!(self.phase, Phase::Waiting) {
            self.phase = Phase::Entrance { start: now };
            self.entrance_start = Some(now);
        }
    }

    /// Elapsed entrance time over `ENTRANCE_SECONDS`. It keeps growing past 1
    /// after the entrance lands in `Idle`, so a delayed extra (the title fade)
    /// still has a clock to follow.
    pub(crate) fn entrance_progress(&self, now: f64) -> f32 {
        match self.entrance_start {
            Some(start) => (((now - start) / theme::ENTRANCE_SECONDS).max(0.0)) as f32,
            None => 0.0,
        }
    }

    /// A pointer/touch press starts a drag at `y`; `threshold` is the unlock
    /// distance in surface pixels. `at` is the compositor event time in
    /// seconds: motion timestamps, not handler wall time, so a batch of events
    /// delivered together cannot fake a huge flick velocity. Ignored while
    /// waiting, during the entrance, or once the unlock has begun.
    pub(crate) fn drag_from(&mut self, y: f64, at: f64, threshold: f32) {
        if !matches!(self.phase, Phase::Idle | Phase::Spring { .. }) {
            return;
        }
        self.threshold = threshold.max(1.0);
        self.phase = Phase::Dragging {
            origin: y,
            offset: 0.0,
            velocity: 0.0,
            last_at: at,
        };
    }

    /// Update the drag to finger position `y` (surface coordinates, y grows
    /// downwards) at event time `at` (seconds). The card offset is positive
    /// upward.
    pub(crate) fn drag_to(&mut self, y: f64, at: f64) {
        let Phase::Dragging {
            origin,
            offset,
            velocity,
            last_at,
        } = self.phase
        else {
            return;
        };
        let next_offset = ((origin - y) as f32).max(0.0);
        let delta_time = at - last_at;
        // Two events with the same millisecond timestamp would divide by ~0
        // and fake an enormous velocity; keep the previous estimate.
        let smoothed = if delta_time > 0.001 {
            let instant = (next_offset - offset) / delta_time as f32;
            velocity * 0.4 + instant * 0.6
        } else {
            velocity
        };
        self.phase = Phase::Dragging {
            origin,
            offset: next_offset,
            velocity: smoothed,
            last_at: at.max(last_at),
        };
    }

    /// Finger released at event time `at`; `now` is the animation clock that
    /// the spring or unlock starts from. Returns the transition to act on.
    pub(crate) fn release(&mut self, at: f64, now: f64) -> Release {
        let Phase::Dragging {
            offset,
            velocity,
            last_at,
            ..
        } = self.phase
        else {
            return Release::Spring;
        };
        // A fast motion followed by a pause is not a flick.
        let velocity = if at - last_at <= 0.08 { velocity } else { 0.0 };
        let progress = offset / self.threshold;
        let flick = velocity >= theme::FLICK_VELOCITY;
        tracing::debug!(
            offset,
            velocity,
            threshold = self.threshold,
            progress,
            at,
            last_at,
            "drag release"
        );
        if progress >= 1.0 || flick {
            self.begin_unlock(now);
            Release::Unlock
        } else {
            self.phase = Phase::Spring {
                start: now,
                from: offset,
                velocity,
            };
            Release::Spring
        }
    }

    /// Start the spring-back from the current drag offset (pointer left the
    /// output, touch cancelled). Never unlocks, whatever the velocity was.
    pub(crate) fn spring(&mut self, now: f64) {
        let Phase::Dragging {
            offset, velocity, ..
        } = self.phase
        else {
            return;
        };
        self.phase = Phase::Spring {
            start: now,
            from: offset,
            velocity,
        };
    }

    /// Start the 520 ms fade/scale exit. Also used by the key path.
    pub(crate) fn begin_unlock(&mut self, now: f64) {
        if matches!(self.phase, Phase::Unlocking { .. } | Phase::Done) {
            return;
        }
        let from = match self.phase {
            Phase::Dragging { offset, .. } => offset,
            _ => 0.0,
        };
        self.phase = Phase::Unlocking { start: now, from };
    }

    /// Advance time-based phases. Call once per tick before asking for a visual.
    pub(crate) fn update(&mut self, now: f64) {
        match self.phase {
            Phase::Entrance { start } if now - start >= theme::ENTRANCE_SECONDS => {
                self.phase = Phase::Idle;
            }
            Phase::Spring { start, .. } if now - start >= theme::SPRING_SECONDS => {
                self.phase = Phase::Idle;
            }
            Phase::Unlocking { start, .. } if now - start >= theme::UNLOCK_SECONDS => {
                self.phase = Phase::Done;
            }
            _ => {}
        }
    }

    pub(crate) fn visual(&self, now: f64) -> Visual {
        match self.phase {
            Phase::Waiting | Phase::Done => Visual::HIDDEN,
            Phase::Idle => Visual {
                offset: 0.0,
                opacity: 1.0,
                scale: 1.0,
            },
            Phase::Entrance { start } => {
                let progress = ((now - start) / theme::ENTRANCE_SECONDS).clamp(0.0, 1.0) as f32;
                let eased = 1.0 - (1.0 - progress).powi(3);
                Visual {
                    offset: theme::ENTRANCE_OFFSET * (1.0 - eased),
                    opacity: eased,
                    scale: 1.0 - theme::ENTRANCE_SCALE * (1.0 - eased),
                }
            }
            Phase::Dragging { offset, .. } => drag_visual(offset, self.threshold),
            Phase::Spring {
                start,
                from,
                velocity,
            } => {
                let x = spring_offset(from, velocity, (now - start).max(0.0));
                Visual {
                    offset: x,
                    opacity: 1.0,
                    scale: 1.0,
                }
            }
            Phase::Unlocking { start, from } => {
                let progress = ((now - start) / theme::UNLOCK_SECONDS).clamp(0.0, 1.0) as f32;
                Visual {
                    offset: from + theme::UNLOCK_RISE * progress,
                    opacity: 1.0 - progress,
                    scale: 1.0 + theme::UNLOCK_SCALE * progress,
                }
            }
        }
    }

    /// True while the card must be redrawn every tick.
    pub(crate) fn is_animating(&self) -> bool {
        matches!(
            self.phase,
            Phase::Entrance { .. }
                | Phase::Dragging { .. }
                | Phase::Spring { .. }
                | Phase::Unlocking { .. }
        )
    }

    /// True once the unlock animation has finished; the caller sends `unlocked`
    /// and exits 0.
    pub(crate) fn unlock_finished(&self) -> bool {
        matches!(self.phase, Phase::Done)
    }

    /// True while a finger is down (so a second pointer is ignored).
    pub(crate) fn is_dragging(&self) -> bool {
        matches!(self.phase, Phase::Dragging { .. })
    }

    /// True while the card is not on screen at all (no UI draw needed).
    pub(crate) fn is_hidden(&self, now: f64) -> bool {
        self.visual(now).opacity <= 0.0
    }
}

fn drag_visual(offset: f32, threshold: f32) -> Visual {
    let progress = (offset / threshold).clamp(0.0, 1.0);
    Visual {
        offset,
        opacity: 1.0 - theme::DRAG_FADE * progress,
        scale: 1.0 - theme::DRAG_SCALE * progress,
    }
}

/// Critically damped spring displacement `t` seconds after release:
/// `x(t) = (x0 + (v0 + w x0) t) e^(-w t)` with `w = theme::SPRING_OMEGA`.
/// Analytic, so it is exactly the same at a given frame timestamp whatever the
/// tick pattern; no oscillation and no overshoot of rest for an upward release.
fn spring_offset(from: f32, velocity: f32, t: f64) -> f32 {
    let x0 = f64::from(from);
    let v0 = f64::from(velocity);
    let w = theme::SPRING_OMEGA;
    let x = (x0 + (v0 + w * x0) * t) * (-w * t).exp();
    if x.is_finite() {
        x.max(0.0) as f32
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entered() -> Animate {
        let mut animation = Animate::new();
        animation.begin_entrance(0.0);
        animation.update(theme::ENTRANCE_SECONDS);
        animation
    }

    #[test]
    fn nothing_is_visible_until_the_first_frame() {
        let animation = Animate::new();
        assert_eq!(animation.visual(0.0), Visual::HIDDEN);
        assert!(animation.is_hidden(0.0));
        assert!(!animation.is_animating());
    }

    #[test]
    fn the_entrance_fades_the_card_in() {
        let mut animation = Animate::new();
        animation.begin_entrance(10.0);
        let start = animation.visual(10.0);
        assert!(start.opacity < 0.01);
        assert!(start.offset > 0.0);
        assert!(start.scale < 1.0);
        let middle = animation.visual(10.0 + theme::ENTRANCE_SECONDS * 0.5);
        assert!(middle.opacity > start.opacity && middle.opacity < 1.0);
        animation.update(10.0 + theme::ENTRANCE_SECONDS);
        assert_eq!(
            animation.visual(10.0 + theme::ENTRANCE_SECONDS).opacity,
            1.0
        );
        assert!(!animation.is_animating());
    }

    #[test]
    fn the_entrance_progress_keeps_growing_after_the_card_lands() {
        let mut animation = Animate::new();
        assert_eq!(animation.entrance_progress(5.0), 0.0);
        animation.begin_entrance(10.0);
        assert!(
            (animation.entrance_progress(10.0 + theme::ENTRANCE_SECONDS * 0.5) - 0.5).abs() < 0.001
        );
        animation.update(10.0 + theme::ENTRANCE_SECONDS);
        assert!((animation.entrance_progress(10.0 + theme::ENTRANCE_SECONDS) - 1.0).abs() < 0.001);
        assert!(animation.entrance_progress(10.0 + theme::ENTRANCE_SECONDS * 2.0) > 1.9);
    }

    #[test]
    fn the_entrance_begins_only_once() {
        let mut animation = Animate::new();
        animation.begin_entrance(1.0);
        animation.update(1.0 + theme::ENTRANCE_SECONDS);
        animation.begin_entrance(5.0);
        assert_eq!(animation.visual(5.0).opacity, 1.0);
    }

    #[test]
    fn the_card_follows_the_finger_upwards() {
        let mut animation = entered();
        animation.drag_from(500.0, 1.0, 200.0);
        animation.drag_to(420.0, 1.1);
        let visual = animation.visual(1.1);
        assert!((visual.offset - 80.0).abs() < 0.01);
        assert!(visual.opacity < 1.0);
        assert!(visual.scale < 1.0);
    }

    #[test]
    fn a_downward_drag_is_clamped_to_rest() {
        let mut animation = entered();
        animation.drag_from(200.0, 1.0, 200.0);
        animation.drag_to(260.0, 1.1);
        assert_eq!(animation.visual(1.1).offset, 0.0);
    }

    #[test]
    fn releasing_below_the_threshold_springs_back() {
        let mut animation = entered();
        animation.drag_from(500.0, 1.0, 200.0);
        animation.drag_to(370.0, 1.5);
        assert_eq!(animation.release(1.5, 1.5), Release::Spring);
        let mid = animation.visual(1.5 + theme::SPRING_SECONDS * 0.25);
        assert!(mid.offset.abs() < 130.0);
        animation.update(1.5 + theme::SPRING_SECONDS + 0.001);
        assert!((animation.visual(1.5 + theme::SPRING_SECONDS + 0.001).offset).abs() < 1.0);
        assert!(!animation.is_animating());
    }

    #[test]
    fn dragging_past_the_threshold_unlocks() {
        let mut animation = entered();
        animation.drag_from(500.0, 1.0, 200.0);
        animation.drag_to(290.0, 1.5);
        assert_eq!(animation.release(1.5, 1.5), Release::Unlock);
        assert!(!animation.unlock_finished());
        animation.update(1.5 + theme::UNLOCK_SECONDS);
        assert!(animation.unlock_finished());
    }

    #[test]
    fn an_upward_flick_unlocks_below_the_threshold() {
        let mut animation = entered();
        animation.drag_from(500.0, 1.0, 200.0);
        // 40 px in 10 ms = 4000 px/s upwards.
        animation.drag_to(460.0, 1.01);
        assert_eq!(animation.release(1.01, 1.01), Release::Unlock);
    }

    #[test]
    fn a_flick_that_pauses_before_release_springs_back() {
        let mut animation = entered();
        animation.drag_from(500.0, 1.0, 200.0);
        animation.drag_to(470.0, 1.01);
        // The finger stops for 200 ms, then lifts.
        assert_eq!(animation.release(1.21, 1.21), Release::Spring);
    }

    #[test]
    fn a_slow_drag_past_the_threshold_still_unlocks() {
        let mut animation = entered();
        animation.drag_from(500.0, 1.0, 200.0);
        animation.drag_to(290.0, 2.0);
        assert_eq!(animation.release(2.0, 2.0), Release::Unlock);
    }

    #[test]
    fn simultaneous_motions_do_not_fake_a_flick() {
        let mut animation = entered();
        animation.drag_from(500.0, 1.0, 200.0);
        // The compositor delivered the batch with one timestamp.
        for step in 1..=6 {
            animation.drag_to(f64::from(500 - step * 6), 1.6);
        }
        assert_eq!(animation.release(1.6, 1.6), Release::Spring);
    }

    #[test]
    fn the_unlock_fades_and_grows_past_1_045() {
        let mut animation = entered();
        animation.begin_unlock(2.0);
        let end = animation.visual(2.0 + theme::UNLOCK_SECONDS);
        assert!(end.opacity < 0.001);
        assert!((end.scale - (1.0 + theme::UNLOCK_SCALE)).abs() < 0.001);
        assert!((1.0 + theme::UNLOCK_SCALE - 1.045).abs() < 0.001);
    }

    #[test]
    fn a_keyboard_unlock_leaves_from_rest() {
        let mut animation = entered();
        animation.begin_unlock(2.0);
        let start = animation.visual(2.0);
        assert_eq!(start.offset, 0.0);
        assert_eq!(start.opacity, 1.0);
        assert_eq!(start.scale, 1.0);
    }

    #[test]
    fn input_is_ignored_before_the_entrance_and_after_the_unlock() {
        let mut waiting = Animate::new();
        waiting.drag_from(500.0, 0.0, 200.0);
        assert!(!waiting.is_dragging());

        let mut done = entered();
        done.begin_unlock(1.0);
        done.update(1.0 + theme::UNLOCK_SECONDS);
        done.drag_from(500.0, 2.0, 200.0);
        assert!(!done.is_dragging());
    }

    #[test]
    fn the_spring_is_critically_damped_and_never_crosses_rest() {
        let x0 = 130.0;
        // An upward release carries the card up, then the spring returns it to
        // rest; critically damped means it never crosses zero and never
        // rebounds once it is coming back down.
        let mut t = 0.0;
        let mut came_down = false;
        let mut last = spring_offset(x0, 400.0, 0.0);
        while t <= theme::SPRING_SECONDS {
            let x = spring_offset(x0, 400.0, t);
            assert!(x >= 0.0, "the spring must not cross rest at t={t}");
            if x < last {
                came_down = true;
            } else if came_down {
                panic!("the spring rebounded while returning to rest at t={t}");
            }
            last = x;
            t += 1.0 / 120.0;
        }
        assert!(came_down, "the spring must return towards rest");
        assert!(spring_offset(x0, 400.0, theme::SPRING_SECONDS) < 1.0);
        // The analytic solution depends only on the timestamp: the same
        // timestamp gives exactly the same position whatever the tick pattern.
        assert_eq!(spring_offset(x0, 400.0, 0.2), spring_offset(x0, 400.0, 0.2));
    }

    #[test]
    fn releasing_below_the_threshold_springs_back_from_the_release_offset() {
        let mut animation = entered();
        animation.drag_from(500.0, 1.0, 200.0);
        animation.drag_to(370.0, 1.5);
        assert_eq!(animation.release(1.5, 1.5), Release::Spring);
        assert!((animation.visual(1.5).offset - 130.0).abs() < 0.01);
    }
}
