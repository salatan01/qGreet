//! The optional video title (`docs/ARCHITECTURE.md` section 5).
//!
//! The title is a separate scene layer: it is not moved or scaled by the card
//! transform, but it follows the card's opacity and fades through the video dip.
//! Everything here is pure so the filename rules and timing are testable without
//! a compositor.

use crate::ui::animation::Visual;
use crate::ui::theme;

/// Turn a video path into the text shown in the corner.
///
/// The basename only, with its last extension removed, `_` replaced by a space
/// and runs of whitespace collapsed. Hidden files, a trailing separator and
/// names that reduce to nothing return an empty string (no title).
pub(crate) fn clean_title(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        return String::new();
    }
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if name.is_empty() || name.starts_with('.') {
        return String::new();
    }
    let stem = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => stem,
        _ => name,
    };
    let spaced = stem.replace('_', " ");
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Shorten `text` to fit `max_width`, ending with a single ellipsis.
///
/// `measure` returns the rendered width of a candidate. The prefix is always cut
/// at a UTF-8 boundary; common combining marks and ZWJ sequences are kept with
/// their base where the shaping path makes that observable.
pub(crate) fn ellipsize_title(
    text: &str,
    max_width: f32,
    mut measure: impl FnMut(&str) -> f32,
) -> String {
    let text = text.trim();
    if text.is_empty() || !max_width.is_finite() || max_width <= 0.0 {
        return String::new();
    }
    if measure(text) <= max_width {
        return text.to_owned();
    }
    let ellipsis = '\u{2026}';
    let just_ellipsis = ellipsis.to_string();
    if measure(&just_ellipsis) > max_width {
        return String::new();
    }
    let mut end = text.len();
    while end > 0 {
        end = grapheme_boundary_before(text, end);
        let prefix = text[..end].trim_end();
        let candidate = format!("{prefix}{ellipsis}");
        if measure(&candidate) <= max_width {
            return candidate;
        }
    }
    just_ellipsis
}

/// Opacity of the title for this frame.
///
/// `entrance_progress` is elapsed entrance time over `ENTRANCE_SECONDS` (it keeps
/// growing past 1 once the entrance ends). The title fades in over
/// [`theme::TITLE_FADE_FRACTION`] entrance-lengths after that, and fades out/in
/// on a video change (`dip_alpha` is the triangle peaking at 1; a replacement
/// feeds a title-only fade so its texture swap stays invisible). The card's
/// visual opacity carries drag and unlock.
pub(crate) fn title_opacity(
    visual: Visual,
    entrance_progress: f32,
    dip_alpha: f32,
    has_video: bool,
    show_title: bool,
) -> f32 {
    if !show_title || !has_video {
        return 0.0;
    }
    let reveal = ((entrance_progress - 1.0) / theme::TITLE_FADE_FRACTION).clamp(0.0, 1.0);
    let reveal = reveal * reveal * (3.0 - 2.0 * reveal);
    let dip = 1.0 - dip_alpha.clamp(0.0, 1.0);
    let opacity = visual.opacity.clamp(0.0, 1.0) * reveal * dip;
    if opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn grapheme_boundary_before(text: &str, end: usize) -> usize {
    // Start by cutting before the last scalar, then move the cut further back
    // while it would split a cluster: a combining mark or ZWJ stays with the
    // character before it, and a ZWJ keeps the whole joined sequence together.
    let mut end = previous_boundary(text, end);
    loop {
        if end == 0 {
            return 0;
        }
        let previous = text[..end].chars().next_back();
        let next = text[end..].chars().next();
        if next.is_some_and(is_extend) || next == Some('\u{200D}') {
            end = previous_boundary(text, end);
            continue;
        }
        if previous == Some('\u{200D}') {
            end = previous_boundary(text, end);
            if end > 0 {
                end = previous_boundary(text, end);
            }
            continue;
        }
        return end;
    }
}

fn previous_boundary(text: &str, mut end: usize) -> usize {
    end = end.saturating_sub(1);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Combining marks, variation selectors and emoji modifiers are kept with the
/// character they decorate. This is deliberately a small subset of UAX #29, not
/// a full grapheme library: it covers the cases the title font can render.
fn is_extend(character: char) -> bool {
    matches!(
        character as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x0900..=0x0903
            | 0x093A
            | 0x093C
            | 0x0941..=0x0948
            | 0x094D
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0100..=0xE01EF
    )
}

#[cfg(test)]
mod tests {
    use super::{clean_title, ellipsize_title, title_opacity};
    use crate::ui::animation::Visual;
    use crate::ui::theme;

    fn visual(opacity: f32) -> Visual {
        Visual {
            offset: 0.0,
            opacity,
            scale: 1.0,
        }
    }

    #[test]
    fn filename_becomes_a_readable_title() {
        assert_eq!(
            clean_title("/home/u/qSets/A_quiet_morning_by_the_lake.mp4"),
            "A quiet morning by the lake"
        );
        assert_eq!(clean_title("C:\\videos\\Night_Drive.mkv"), "Night Drive");
        assert_eq!(clean_title("/v/Clip"), "Clip");
        assert_eq!(clean_title("/v/archive.tar.gz"), "archive.tar");
    }

    #[test]
    fn unicode_names_keep_their_scalars_and_underscores_become_spaces() {
        assert_eq!(clean_title("/v/猫_の_散歩.mp4"), "猫 の 散歩");
        assert_eq!(clean_title("/v/Café_au_lait.webm"), "Café au lait");
        assert_eq!(clean_title("/v/emoji_🎬_night.mp4"), "emoji 🎬 night");
    }

    #[test]
    fn empty_hidden_and_punctuation_only_names_have_no_title() {
        assert_eq!(clean_title(""), "");
        assert_eq!(clean_title("/v/"), "");
        assert_eq!(clean_title("/v/.hidden.mp4"), "");
        assert_eq!(clean_title("/v/.mp4"), "");
        assert_eq!(clean_title("/v/___.mp4"), "");
        assert_eq!(clean_title("/v/   "), "");
    }

    #[test]
    fn long_titles_are_ellipsized_without_breaking_utf8() {
        let measure = |s: &str| s.chars().count() as f32 * 10.0;
        assert_eq!(ellipsize_title("Short", 100.0, measure), "Short");
        assert_eq!(
            ellipsize_title("A very long video title", 90.0, measure),
            "A very l…"
        );
        let unicode = ellipsize_title("猫の散歩と夜の街", 60.0, measure);
        assert!(unicode.ends_with('…'));
        assert!(measure(&unicode) <= 60.0);
        assert!(unicode.is_char_boundary(unicode.len()));
    }

    #[test]
    fn ellipsis_does_not_split_a_combining_sequence() {
        // e + combining acute is one visible character; cutting between them
        // would leave a bare `e`. Width here counts scalars, so the combining
        // mark still costs a unit even though it is not a separate cluster.
        let measure = |s: &str| s.chars().count() as f32 * 10.0;
        assert_eq!(ellipsize_title("e\u{301}xy", 30.0, measure), "e\u{301}…");
    }

    #[test]
    fn title_is_absent_without_video_or_config() {
        assert_eq!(title_opacity(visual(1.0), 2.0, 0.0, false, true), 0.0);
        assert_eq!(title_opacity(visual(1.0), 2.0, 0.0, true, false), 0.0);
    }

    #[test]
    fn title_fades_in_after_the_entrance_finishes() {
        assert_eq!(title_opacity(visual(1.0), 1.0, 0.0, true, true), 0.0);
        let middle = title_opacity(
            visual(1.0),
            1.0 + theme::TITLE_FADE_FRACTION * 0.5,
            0.0,
            true,
            true,
        );
        assert!(middle > 0.0 && middle < 1.0);
        assert!((title_opacity(visual(1.0), 2.0, 0.0, true, true) - 1.0).abs() < 0.001);
    }

    #[test]
    fn title_fades_out_and_in_through_the_dip() {
        assert!((title_opacity(visual(1.0), 2.0, 0.0, true, true) - 1.0).abs() < 0.001);
        assert!((title_opacity(visual(1.0), 2.0, 0.5, true, true) - 0.5).abs() < 0.001);
        assert_eq!(title_opacity(visual(1.0), 2.0, 1.0, true, true), 0.0);
    }

    #[test]
    fn title_follows_drag_and_unlock_opacity() {
        assert!((title_opacity(visual(0.4), 2.0, 0.0, true, true) - 0.4).abs() < 0.001);
        assert_eq!(title_opacity(visual(0.0), 2.0, 0.0, true, true), 0.0);
    }
}
