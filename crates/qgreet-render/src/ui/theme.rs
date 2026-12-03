//! The frosted-glass card: one home for every tunable number and the pure
//! layout/formatting logic (`docs/ARCHITECTURE.md` section 5).
//!
//! The owner tunes the look here; no other file carries UI constants. Sizes are
//! logical pixels computed from the output's logical size, so the card keeps
//! its physical size on HiDPI outputs.

use chrono::format::{Item, StrftimeItems};
use chrono::{DateTime, Local};
use std::fmt::Write;

/// Card width = clamp(0.18 x output width, 300, 460) logical px.
const CARD_WIDTH_FRACTION: f32 = 0.18;
const CARD_WIDTH_MIN: f32 = 300.0;
const CARD_WIDTH_MAX: f32 = 460.0;
/// Card height = 0.72 x card width.
const CARD_ASPECT: f32 = 0.72;
/// Margin from the right and bottom edges = 0.03 x output height.
const MARGIN_FRACTION: f32 = 0.03;
/// Video title size = 0.017 x output height (logical px).
const TITLE_SIZE_FRACTION: f32 = 0.017;
/// The title never occupies more than 0.40 x output width (logical px).
const TITLE_MAX_WIDTH_FRACTION: f32 = 0.40;

// Inner sizes are fractions of the card width so the card scales as one piece.
const RADIUS: f32 = 0.055;
const PADDING: f32 = 0.075;
const SHADOW: f32 = 0.10;
const WELCOME_SIZE: f32 = 0.040;
const CLOCK_SIZE: f32 = 0.230;
const DATE_SIZE: f32 = 0.045;
const AVATAR_SIZE: f32 = 0.100;
const USERNAME_SIZE: f32 = 0.052;
const HINT_SIZE: f32 = 0.034;
const CHEVRON_SIZE: f32 = 0.032;

// --- Motion (`ui/animation.rs`) ------------------------------------------------
/// The entrance: the card rises this far (logical px) while it fades in.
pub const ENTRANCE_OFFSET: f32 = 26.0;
pub const ENTRANCE_SCALE: f32 = 0.015;
pub const ENTRANCE_SECONDS: f64 = 0.55;
/// If no video frame arrives, the card still appears after this long.
pub const ENTRANCE_DEADLINE_SECONDS: f64 = 1.6;
/// Drag progress towards the unlock threshold fades and shrinks the card.
pub const DRAG_FADE: f32 = 0.35;
pub const DRAG_SCALE: f32 = 0.045;
/// An upward flick faster than this (logical px/s) unlocks before the full
/// threshold. A pause before release is not a flick.
pub const FLICK_VELOCITY: f32 = 900.0;
/// Spring-back: a critically damped spring (no oscillation, no overshoot of
/// rest beyond what the release velocity carries), integrated analytically from
/// the release position and velocity. `SPRING_OMEGA` is the undamped angular
/// frequency in rad/s; `SPRING_SECONDS` is how long the visual is drawn before
/// it is retired (omega x seconds ~ 8, i.e. the residual is ~0.3 %).
pub const SPRING_OMEGA: f64 = 18.0;
pub const SPRING_SECONDS: f64 = 0.45;
/// Unlock: fade out while growing 1.045x and rising, in 520 ms.
pub const UNLOCK_SECONDS: f64 = 0.52;
pub const UNLOCK_SCALE: f32 = 0.045;
pub const UNLOCK_RISE: f32 = 120.0;
/// The "Swipe up" chevron drifts by this many logical px at this frequency.
pub const CHEVRON_BOB: f32 = 3.5;
pub const CHEVRON_BOB_HZ: f32 = 0.7;

/// Default formats, also the safe fallback for an invalid user format.
pub const DEFAULT_TIME_FORMAT: &str = "%H:%M";
pub const DEFAULT_DATE_FORMAT: &str = "%A, %-d %B";

/// The card's dark tint. Sixty percent black is what keeps white text at WCAG
/// AA even over the brightest blurred frame (`clock_contrast_is_wcag_aa`).
const TINT_ALPHA: f32 = 0.60;
pub const TINT: Rgba = Rgba::new(0.035, 0.043, 0.055, TINT_ALPHA);
pub const TEXT_PRIMARY: Rgba = Rgba::new(0.965, 0.972, 0.985, 1.0);
pub const TEXT_MUTED: Rgba = Rgba::new(0.780, 0.815, 0.870, 0.85);
pub const BORDER: Rgba = Rgba::new(1.0, 1.0, 1.0, 0.16);
pub const TOP_HIGHLIGHT: Rgba = Rgba::new(1.0, 1.0, 1.0, 0.26);
pub const SHADOW_COLOR: Rgba = Rgba::new(0.0, 0.0, 0.0, 0.38);
pub const AVATAR_FILL: Rgba = Rgba::new(1.0, 1.0, 1.0, 0.13);
pub const AVATAR_RING: Rgba = Rgba::new(1.0, 1.0, 1.0, 0.30);

/// The title sits directly on the video: a quiet white with a soft, text-shaped
/// shadow. The shadow is made from a few offset copies of the same coverage
/// texture, so it never darkens a rectangle behind the title.
pub const TITLE_COLOR: Rgba = Rgba::new(1.0, 1.0, 1.0, 0.75);
pub const TITLE_SHADOW_COLOR: Rgba = Rgba::new(0.0, 0.0, 0.0, 0.24);
/// Logical-pixel offsets for the shadow copies (down is negative y).
pub const TITLE_SHADOW_OFFSETS: [(f32, f32); 3] = [(-1.0, -1.0), (0.0, -1.6), (1.0, -1.0)];
/// The title fades in over this fraction of the entrance duration after the
/// card's entrance ends.
pub const TITLE_FADE_FRACTION: f32 = 0.45;

/// Linear white veil over the top of the card, fading to nothing by 30 %.
pub const VEIL_ALPHA: f32 = 0.10;
pub const VEIL_HEIGHT: f32 = 0.30;
/// Saturation and brightness lift applied to the blurred pixels.
pub const GLASS_SATURATION: f32 = 1.18;
pub const GLASS_BRIGHTNESS: f32 = 1.06;

/// An sRGB colour with straight alpha, all components 0..=1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Composite this colour over an opaque background, returning the resulting
    /// opaque sRGB colour. Contrast maths only: the runtime composites in the
    /// fragment shader.
    #[cfg(test)]
    pub fn over(self, background: [f32; 3]) -> [f32; 3] {
        let a = self.a.clamp(0.0, 1.0);
        [
            self.r.mul_add(a, background[0] * (1.0 - a)),
            self.g.mul_add(a, background[1] * (1.0 - a)),
            self.b.mul_add(a, background[2] * (1.0 - a)),
        ]
    }

    /// The opaque sRGB channels, ignoring alpha (for contrast maths).
    #[cfg(test)]
    pub fn rgb(self) -> [f32; 3] {
        [self.r, self.g, self.b]
    }
}

/// A rectangle in logical pixels with a bottom-left origin (GL's convention).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    pub fn top(&self) -> f32 {
        self.y + self.height
    }
}

/// Everything the renderer draws, derived from the output's logical size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub output_width: f32,
    pub output_height: f32,
    pub card: Rect,
    pub radius: f32,
    pub padding: f32,
    pub shadow: f32,
    /// Output margin, shared by the card (right/bottom) and the title (left/bottom).
    pub margin: f32,
    pub welcome_size: f32,
    pub clock_size: f32,
    pub date_size: f32,
    pub avatar_size: f32,
    pub username_size: f32,
    pub hint_size: f32,
    pub chevron_size: f32,
    pub title_size: f32,
    pub title_max_width: f32,
}

impl Layout {
    pub fn new(output_width: f32, output_height: f32) -> Self {
        let output_width = output_width.max(1.0);
        let output_height = output_height.max(1.0);
        let width = (CARD_WIDTH_FRACTION * output_width).clamp(CARD_WIDTH_MIN, CARD_WIDTH_MAX);
        let height = CARD_ASPECT * width;
        let margin = MARGIN_FRACTION * output_height;
        // GL has a bottom-left origin, so the bottom margin is the card's `y`.
        let card = Rect {
            x: (output_width - margin - width).max(0.0),
            y: margin.min((output_height - height).max(0.0)),
            width,
            height,
        };
        Self {
            output_width,
            output_height,
            card,
            radius: RADIUS * width,
            padding: PADDING * width,
            shadow: SHADOW * width,
            margin,
            welcome_size: WELCOME_SIZE * width,
            clock_size: CLOCK_SIZE * width,
            date_size: DATE_SIZE * width,
            avatar_size: AVATAR_SIZE * width,
            username_size: USERNAME_SIZE * width,
            hint_size: HINT_SIZE * width,
            chevron_size: CHEVRON_SIZE * width,
            title_size: TITLE_SIZE_FRACTION * output_height,
            title_max_width: TITLE_MAX_WIDTH_FRACTION * output_width,
        }
    }

    /// The card rectangle expanded by the soft shadow, in pixels. Clamped to the
    /// output: the card is the only thing allowed to change pixels.
    #[cfg(test)]
    pub fn glass_bounds(&self) -> Rect {
        let x = (self.card.x - self.shadow).max(0.0);
        let y = (self.card.y - self.shadow).max(0.0);
        Rect {
            x,
            y,
            width: (self.card.right() + self.shadow - x).min(self.output_width - x),
            height: (self.card.top() + self.shadow - y).min(self.output_height - y),
        }
    }
}

/// WCAG relative luminance of an opaque sRGB colour.
#[cfg(test)]
pub fn relative_luminance(rgb: [f32; 3]) -> f32 {
    let channel = |value: f32| {
        let value = value.clamp(0.0, 1.0);
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(rgb[0]) + 0.7152 * channel(rgb[1]) + 0.0722 * channel(rgb[2])
}

/// WCAG contrast ratio between two opaque sRGB colours, in `1.0..=21.0`.
#[cfg(test)]
pub fn contrast_ratio(a: [f32; 3], b: [f32; 3]) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (bright, dark) = if la >= lb { (la, lb) } else { (lb, la) };
    (bright + 0.05) / (dark + 0.05)
}

/// The brightest background the card can show: the tint over a pure-white
/// blurred frame. If the clock wins here it wins over any video.
#[cfg(test)]
pub fn worst_case_card_background() -> [f32; 3] {
    TINT.over([1.0, 1.0, 1.0])
}

/// Format the clock with the user's format, falling back to `%H:%M` when the
/// format is invalid. Never panics on a bad config value.
pub fn format_clock(now: DateTime<Local>, format: &str) -> String {
    format_or(now, format, DEFAULT_TIME_FORMAT)
}

/// Format the date with the user's format, falling back to the default date.
pub fn format_date(now: DateTime<Local>, format: &str) -> String {
    format_or(now, format, DEFAULT_DATE_FORMAT)
}

fn format_or(now: DateTime<Local>, format: &str, fallback: &str) -> String {
    let format = if format.trim().is_empty() {
        fallback
    } else {
        format
    };
    let parsed: Vec<Item<'_>> = StrftimeItems::new(format).collect();
    let chosen: Vec<Item<'_>> = if parsed.iter().any(|item| matches!(item, Item::Error)) {
        StrftimeItems::new(fallback).collect()
    } else {
        parsed
    };
    let mut out = String::new();
    // Validated items cannot fail, but a failed write must still not panic.
    if write!(out, "{}", now.format_with_items(chosen.into_iter())).is_err() {
        out.clear();
        if write!(out, "{}", now.format(fallback)).is_err() {
            out.push_str("--");
        }
    }
    out
}

/// The shown name: the configured value, else `$USER`, else a neutral word.
pub fn display_name(configured: Option<&str>, env_user: Option<&str>) -> String {
    configured
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| env_user.map(str::trim).filter(|name| !name.is_empty()))
        .unwrap_or("there")
        .to_owned()
}

/// The avatar's initial: the first character of the shown name, upper-cased.
pub fn initial(name: &str) -> char {
    name.chars()
        .next()
        .map(|first| first.to_uppercase().next().unwrap_or(first))
        .unwrap_or('?')
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, TimeZone};

    fn moment(hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 2, hour, minute, 7)
            .single()
            .expect("a valid local time")
    }

    #[test]
    fn the_card_width_is_clamped_to_the_architecture_bounds() {
        assert_eq!(Layout::new(800.0, 600.0).card.width, 300.0);
        assert!((Layout::new(1920.0, 1080.0).card.width - 345.6).abs() < 0.01);
        assert_eq!(Layout::new(4000.0, 2000.0).card.width, 460.0);
        let layout = Layout::new(1920.0, 1080.0);
        assert!((layout.card.height - 0.72 * 345.6).abs() < 0.01);
    }

    #[test]
    fn the_card_sits_bottom_right_with_a_three_percent_margin() {
        let layout = Layout::new(1920.0, 1080.0);
        let margin = 0.03 * 1080.0;
        assert!((layout.card.right() - (1920.0 - margin)).abs() < 0.01);
        // Bottom-left origin: the bottom margin is the card's y, clamped so the
        // card never leaves the output on a very short screen.
        assert!((layout.card.y - margin).abs() < 0.01);
    }

    #[test]
    fn inner_sizes_scale_with_the_card_width() {
        let small = Layout::new(1920.0, 1080.0);
        let large = Layout::new(3000.0, 1600.0);
        assert!(large.clock_size > small.clock_size);
        assert!(large.padding > small.padding);
        assert!(large.avatar_size > small.avatar_size);
        // Every inner size stays inside the card.
        assert!(small.clock_size < small.card.height);
        assert!(2.0 * small.avatar_size < small.card.width);
    }

    #[test]
    fn the_glass_bounds_cover_the_card_and_its_shadow_only() {
        let layout = Layout::new(1920.0, 1080.0);
        let bounds = layout.glass_bounds();
        assert!(bounds.x <= layout.card.x);
        assert!(bounds.y <= layout.card.y);
        assert!(bounds.right() >= layout.card.right());
        assert!(bounds.top() >= layout.card.top());
        // It never leaves the output.
        assert!(bounds.right() <= layout.output_width + 0.01);
        assert!(bounds.top() <= layout.output_height + 0.01);
    }

    #[test]
    fn clock_contrast_is_wcag_aa_against_the_brightest_frame() {
        let ratio = contrast_ratio(TEXT_PRIMARY.rgb(), worst_case_card_background());
        assert!(ratio >= 4.5, "clock contrast is only {ratio:.2}:1");
    }

    #[test]
    fn muted_text_still_reaches_large_text_contrast() {
        let ratio = contrast_ratio(TEXT_MUTED.rgb(), worst_case_card_background());
        assert!(ratio >= 3.0, "muted contrast is only {ratio:.2}:1");
    }

    #[test]
    fn an_invalid_format_falls_back_instead_of_panicking() {
        assert_eq!(format_clock(moment(9, 5), "%Q"), "09:05");
        assert_eq!(format_clock(moment(9, 5), ""), "09:05");
        assert_eq!(format_date(moment(9, 5), "%Q"), "Wednesday, 2 December");
        // A valid custom format is honoured.
        assert_eq!(format_clock(moment(21, 7), "%I:%M %p"), "09:07 PM");
    }

    #[test]
    fn the_clock_text_changes_once_a_minute() {
        let a = format_clock(moment(9, 5), DEFAULT_TIME_FORMAT);
        let b = format_clock(moment(9, 5), DEFAULT_TIME_FORMAT);
        let c = format_clock(moment(9, 6), DEFAULT_TIME_FORMAT);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn the_date_text_changes_once_a_day() {
        let a = format_date(moment(0, 0), DEFAULT_DATE_FORMAT);
        let b = format_date(moment(23, 59), DEFAULT_DATE_FORMAT);
        assert_eq!(a, b);
    }

    #[test]
    fn the_shown_name_prefers_config_then_the_environment() {
        assert_eq!(display_name(Some("Ada"), Some("root")), "Ada");
        assert_eq!(display_name(Some("  "), Some("ada")), "ada");
        assert_eq!(display_name(None, Some("ada")), "ada");
        assert_eq!(display_name(None, None), "there");
    }

    #[test]
    fn the_avatar_initial_is_upper_case_and_never_empty() {
        assert_eq!(initial("ada"), 'A');
        assert_eq!(initial("élodie"), 'É');
        assert_eq!(initial(""), '?');
    }
}
