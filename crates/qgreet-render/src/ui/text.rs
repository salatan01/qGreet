//! `cosmic-text` shaping and R8 rasterisation (`docs/ARCHITECTURE.md` section 5).
//!
//! A text run is shaped and its glyphs are composited into one R8 bitmap with a
//! stable line box, so the renderer needs one textured quad per run. The bundled
//! Inter Variable face is added to the font database unconditionally: if the
//! system has no usable sans font (a bare login session), text still renders.

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent as Content,
    Weight,
};

/// The bundled fallback: Inter Variable (SIL OFL, `assets/Inter-LICENSE`).
const FALLBACK_FONT: &[u8] = include_bytes!("../../assets/InterVariable.ttf");
const FALLBACK_FAMILY: &str = "Inter";
/// Line height relative to the font size; part of the stable line box.
const LINE_HEIGHT: f32 = 1.15;

/// One shaped run rasterised to 8-bit coverage, top row first.
#[derive(Clone, PartialEq)]
pub struct Raster {
    pub width: u32,
    pub height: u32,
    /// `width * height` alpha bytes, row-major from the top.
    pub data: Vec<u8>,
    /// Baseline offset from the top of the bitmap, in pixels.
    pub baseline: f32,
}

impl std::fmt::Debug for Raster {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Raster")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.data.len())
            .field("baseline", &self.baseline)
            .finish()
    }
}

/// Shapes text with cosmic-text. Owns the font system and the glyph cache.
pub struct TextShaper {
    font_system: FontSystem,
    cache: SwashCache,
}

impl std::fmt::Debug for TextShaper {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TextShaper")
            .field("locale", &self.font_system.locale())
            .finish_non_exhaustive()
    }
}

impl TextShaper {
    /// System fonts via fontconfig, plus the bundled fallback.
    pub fn new() -> Self {
        let mut font_system = FontSystem::new();
        Self::add_fallback(&mut font_system);
        Self {
            font_system,
            cache: SwashCache::new(),
        }
    }

    /// Only the bundled face. Used by tests so shaping does not depend on what
    /// the host happens to have installed.
    #[cfg(test)]
    pub fn bundled_only() -> Self {
        let mut db = fontdb::Database::new();
        db.load_font_data(FALLBACK_FONT.to_vec());
        db.set_sans_serif_family(FALLBACK_FAMILY);
        let font_system = FontSystem::new_with_locale_and_db("en".to_owned(), db);
        Self {
            font_system,
            cache: SwashCache::new(),
        }
    }

    fn add_fallback(font_system: &mut FontSystem) {
        font_system.db_mut().load_font_data(FALLBACK_FONT.to_vec());
        font_system.db_mut().set_sans_serif_family(FALLBACK_FAMILY);
    }

    /// Shape `text` and return its advance width without rasterising it. Used to
    /// ellipsize a title to the available width; `None` for empty/nonsensical
    /// input.
    pub fn measure(&mut self, text: &str, size: f32, weight: Weight) -> Option<f32> {
        if text.trim().is_empty() || !size.is_finite() || size <= 0.0 {
            return None;
        }
        let metrics = Metrics::new(size, size * LINE_HEIGHT);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(None, None);
        let attrs = Attrs::new().family(Family::SansSerif).weight(weight);
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        let width = buffer
            .layout_runs()
            .filter(|run| !run.glyphs.is_empty())
            .map(|run| run.line_w)
            .fold(0.0_f32, f32::max);
        if width.is_finite() { Some(width) } else { None }
    }

    /// Shape `text` and composite its glyphs into one R8 bitmap. `None` for
    /// empty/whitespace text or a nonsensical size; the caller simply draws
    /// nothing.
    pub fn rasterize(&mut self, text: &str, size: f32, weight: Weight) -> Option<Raster> {
        if text.trim().is_empty() || !size.is_finite() || size <= 0.0 {
            return None;
        }
        let metrics = Metrics::new(size, size * LINE_HEIGHT);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        // `None` width: no wrapping. The card has room for the whole run.
        buffer.set_size(None, None);
        let attrs = Attrs::new().family(Family::SansSerif).weight(weight);
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let TextShaper { font_system, cache } = self;

        // First pass: ink extents and the stable line box.
        let mut left = f32::INFINITY;
        let mut right = f32::NEG_INFINITY;
        let mut top = f32::INFINITY;
        let mut bottom = f32::NEG_INFINITY;
        let mut baseline: f32 = 0.0;
        for run in buffer.layout_runs() {
            if run.glyphs.is_empty() {
                continue;
            }
            top = top.min(run.line_top);
            bottom = bottom.max(run.line_top + run.line_height);
            right = right.max(run.line_w);
            baseline = baseline.max(run.line_y);
            for glyph in run.glyphs {
                let physical = glyph.physical((0.0, run.line_y), 1.0);
                let Some(image) = cache.get_image(font_system, physical.cache_key) else {
                    continue;
                };
                let width = image.placement.width as f32;
                let height = image.placement.height as f32;
                if width <= 0.0 || height <= 0.0 {
                    continue;
                }
                let x = physical.x as f32 + image.placement.left as f32;
                left = left.min(x);
                right = right.max(x + width);
            }
        }
        if !left.is_finite() || !top.is_finite() {
            return None;
        }
        // A negative left edge (overhang) would need a shifted bitmap; keep the
        // origin at x=0 so centring uses the advance width consistently.
        left = left.min(0.0);
        right = right.max(left + 1.0);
        bottom = bottom.max(top + 1.0);
        let width = (right - left).ceil().max(1.0) as u32;
        let height = (bottom - top).ceil().max(1.0) as u32;
        let mut data = vec![0u8; width as usize * height as usize];

        // Second pass: composite the glyph masks with max() so overlapping
        // glyphs (kerning, accents) do not double-brighten.
        for run in buffer.layout_runs() {
            for glyph in run.glyphs {
                let physical = glyph.physical((0.0, run.line_y), 1.0);
                let Some(image) = cache.get_image(font_system, physical.cache_key) else {
                    continue;
                };
                let image_width = image.placement.width as i32;
                let image_height = image.placement.height as i32;
                if image_width <= 0 || image_height <= 0 {
                    continue;
                }
                let origin_x = physical.x + image.placement.left - left as i32;
                let origin_y = physical.y - image.placement.top - top as i32;
                composite(
                    &mut data,
                    width,
                    height,
                    origin_x,
                    origin_y,
                    image_width,
                    image_height,
                    &image.data,
                    image.content,
                );
            }
        }

        Some(Raster {
            width,
            height,
            data,
            baseline: (baseline - top).max(0.0),
        })
    }
}

/// Blend one glyph image into the run bitmap at `(origin_x, origin_y)`.
#[allow(clippy::too_many_arguments)]
fn composite(
    target: &mut [u8],
    target_width: u32,
    target_height: u32,
    origin_x: i32,
    origin_y: i32,
    width: i32,
    height: i32,
    source: &[u8],
    content: Content,
) {
    let stride = match content {
        Content::Mask => 1,
        Content::Color | Content::SubpixelMask => 4,
    };
    for row in 0..height {
        let y = origin_y + row;
        if y < 0 || y >= target_height as i32 {
            continue;
        }
        for column in 0..width {
            let x = origin_x + column;
            if x < 0 || x >= target_width as i32 {
                continue;
            }
            let source_index = (row as usize * width as usize + column as usize) * stride;
            let alpha = match source.get(source_index) {
                Some(&value) if stride == 1 => value,
                Some(_) => match source.get(source_index + 3) {
                    Some(&alpha) => alpha,
                    None => continue,
                },
                None => continue,
            };
            let Some(pixel) = target.get_mut(y as usize * target_width as usize + x as usize)
            else {
                continue;
            };
            *pixel = (*pixel).max(alpha);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shaper() -> TextShaper {
        TextShaper::bundled_only()
    }

    #[test]
    fn the_bundled_face_renders_without_system_fonts() {
        let mut shaper = shaper();
        let raster = shaper
            .rasterize("Qgreet", 48.0, Weight::NORMAL)
            .expect("text should shape");
        assert!(raster.width > 0 && raster.height > 0);
        assert_eq!(
            raster.data.len(),
            raster.width as usize * raster.height as usize
        );
        assert!(
            raster.data.iter().any(|&alpha| alpha > 128),
            "the glyphs should have solid coverage"
        );
    }

    #[test]
    fn empty_or_whitespace_text_draws_nothing() {
        let mut shaper = shaper();
        assert!(shaper.rasterize("", 48.0, Weight::NORMAL).is_none());
        assert!(shaper.rasterize("   ", 48.0, Weight::NORMAL).is_none());
        assert!(shaper.rasterize("x", 0.0, Weight::NORMAL).is_none());
    }

    #[test]
    fn a_bigger_size_makes_a_bigger_bitmap() {
        let mut shaper = shaper();
        let small = shaper
            .rasterize("12:34", 32.0, Weight::LIGHT)
            .expect("small");
        let large = shaper
            .rasterize("12:34", 96.0, Weight::LIGHT)
            .expect("large");
        assert!(large.width > small.width);
        assert!(large.height > small.height);
    }

    #[test]
    fn longer_text_is_wider() {
        let mut shaper = shaper();
        let short = shaper
            .rasterize("Ada", 40.0, Weight::NORMAL)
            .expect("short");
        let long = shaper
            .rasterize("Ada Lovelace", 40.0, Weight::NORMAL)
            .expect("long");
        assert!(long.width > short.width);
    }

    #[test]
    fn accented_latin_comes_from_the_fallback() {
        let mut shaper = shaper();
        let raster = shaper
            .rasterize("élodie", 40.0, Weight::NORMAL)
            .expect("accented text");
        let max = raster.data.iter().copied().max().unwrap_or(0);
        assert!(max > 64, "max alpha {max} in {:?}", raster);
    }

    #[test]
    fn the_line_box_does_not_jump_between_digits() {
        let mut shaper = shaper();
        let a = shaper.rasterize("11:11", 64.0, Weight::LIGHT).expect("a");
        let b = shaper.rasterize("08:08", 64.0, Weight::LIGHT).expect("b");
        assert_eq!(a.height, b.height);
        assert!((a.baseline - b.baseline).abs() < 0.01);
    }

    #[test]
    fn weights_change_the_raster() {
        let mut shaper = shaper();
        let thin = shaper
            .rasterize("Qgreet", 64.0, Weight::THIN)
            .expect("thin");
        let bold = shaper
            .rasterize("Qgreet", 64.0, Weight::BOLD)
            .expect("bold");
        let coverage = |raster: &Raster| raster.data.iter().map(|&a| a as u64).sum::<u64>();
        assert!(
            coverage(&bold) > coverage(&thin),
            "bold should put down more ink than thin"
        );
    }
}
