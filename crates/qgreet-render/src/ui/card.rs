//! The card contents and their placement (`docs/ARCHITECTURE.md` section 5).
//!
//! `Card` owns the text shaper and a small cache of rasterised runs. A run is
//! re-rasterised only when its *text* changes (the clock once a minute), so a
//! steady frame does no shaping and no texture upload. Geometry is computed in
//! logical pixels by [`Layout`] and scaled by the output's scale factor here.

use std::collections::HashMap;

use chrono::{DateTime, Local};
use cosmic_text::Weight;

use crate::gl::{Gl, GlassDraw, Quad, Scene, ShapeDraw, TextDraw};
use crate::ui::text::TextShaper;
use crate::ui::theme::{
    self, AVATAR_FILL, AVATAR_RING, BORDER, Layout, SHADOW_COLOR, TEXT_MUTED, TEXT_PRIMARY,
    TOP_HIGHLIGHT,
};

/// The fixed runs on the card. The role plus the device font size and weight
/// identify one texture, so two outputs at different scales keep both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Role {
    Welcome,
    Clock,
    Date,
    Avatar,
    Name,
    Hint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    role: Role,
    size_tenths: u32,
    weight: u16,
}

impl CacheKey {
    fn new(role: Role, size: f32, weight: Weight) -> Self {
        Self {
            role,
            size_tenths: (size * 10.0).round().max(1.0) as u32,
            weight: weight.0,
        }
    }
}

/// One shaped run: the text it came from, its coverage, and its texture once
/// uploaded.
struct CachedRun {
    text: String,
    raster: crate::ui::text::Raster,
    texture: Option<glow::Texture>,
}

impl std::fmt::Debug for CachedRun {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CachedRun")
            .field("text", &self.text)
            .field("texture", &self.texture.is_some())
            .finish_non_exhaustive()
    }
}

/// A texture ready to be drawn, with its device-pixel size.
struct RunDraw {
    texture: glow::Texture,
    width: f32,
    height: f32,
}

/// The card's state: who it greets, how it formats time, and the run cache.
pub(crate) struct Card {
    shaper: TextShaper,
    cache: HashMap<CacheKey, CachedRun>,
    /// Textures the next scene build must delete (the run they belong to was
    /// replaced). Deletion needs the share context current, which tests skip.
    pending_delete: Vec<glow::Texture>,
    name: String,
    initial: char,
    time_format: String,
    date_format: String,
    /// `false` keeps the tint-only card; the blur pass reads this too (T5).
    pub(crate) blur: bool,
    /// How many runs the shaper produced; the clock test watches this.
    rasterisations: usize,
    /// Set when the clock run was re-shaped, read once by the frame stats so a
    /// redraw can be attributed to the minute change.
    clock_rasterised: bool,
    /// How many text textures were uploaded since startup (cumulative); the
    /// frame stats use it to prove a steady frame uploads nothing.
    uploads: u64,
}

impl std::fmt::Debug for Card {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Card")
            .field("name", &self.name)
            .field("runs", &self.cache.len())
            .field("rasterisations", &self.rasterisations)
            .finish_non_exhaustive()
    }
}

/// The greet config subset the card draws, with the same defaults as the
/// supervisor so a missing `Config` still renders properly.
impl Card {
    pub(crate) fn new() -> Self {
        let env_user = std::env::var("USER").ok();
        let name = theme::display_name(None, env_user.as_deref());
        Self {
            shaper: TextShaper::new(),
            cache: HashMap::new(),
            pending_delete: Vec::new(),
            initial: theme::initial(&name),
            name,
            time_format: theme::DEFAULT_TIME_FORMAT.to_owned(),
            date_format: theme::DEFAULT_DATE_FORMAT.to_owned(),
            blur: true,
            rasterisations: 0,
            clock_rasterised: false,
            uploads: 0,
        }
    }

    pub(crate) fn set_config(&mut self, ui: &qgreet_proto::UiConfig) {
        let env_user = std::env::var("USER").ok();
        self.name = theme::display_name(ui.user_name.as_deref(), env_user.as_deref());
        self.initial = theme::initial(&self.name);
        self.time_format.clone_from(&ui.time_format);
        self.date_format.clone_from(&ui.date_format);
        self.blur = ui.blur;
    }

    /// Number of runs shaped so far. Only the tests read it.
    #[cfg(test)]
    pub(crate) fn rasterisations(&self) -> usize {
        self.rasterisations
    }

    /// True once after the clock run was re-shaped (a new minute), then cleared.
    pub(crate) fn take_clock_rasterised(&mut self) -> bool {
        std::mem::take(&mut self.clock_rasterised)
    }

    /// Cumulative count of text textures uploaded since startup.
    pub(crate) fn uploads(&self) -> u64 {
        self.uploads
    }

    /// Build the whole card for one output, in device pixels.
    ///
    /// `size_px` is the surface buffer size and `scale` the output scale
    /// factor. A texture upload failure is logged and that run is skipped: the
    /// card must never take the greeter down.
    pub(crate) fn scene(
        &mut self,
        gl: &mut Gl,
        size_px: (u32, u32),
        scale: f32,
        visual: crate::ui::animation::Visual,
        now: DateTime<Local>,
        bob_time: f64,
    ) -> Scene {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let layout = Layout::new(size_px.0 as f32 / scale, size_px.1 as f32 / scale);
        let mut scene = Scene::default();
        self.add_glass(&mut scene, &layout, scale);
        self.add_text(&mut scene, gl, &layout, scale, now, bob_time);
        scene.apply_visual(visual, layout.card, scale);
        for texture in self.pending_delete.drain(..) {
            gl.delete_texture(texture);
        }
        scene
    }

    /// Shadow, tint, veil, border and the top highlight, bottom to top.
    fn add_glass(&self, scene: &mut Scene, layout: &Layout, scale: f32) {
        let card = layout.card;
        let (x, y) = (card.x * scale, card.y * scale);
        let (width, height) = (card.width * scale, card.height * scale);
        let radius = layout.radius * scale;
        let shadow = layout.shadow * scale;

        let mut shadow_draw = ShapeDraw::fill(
            Quad::shadow(x, y, width, height, shadow),
            SHADOW_COLOR,
            radius,
        );
        shadow_draw.softness = shadow;
        scene.shadow = Some(shadow_draw);

        let quad = Quad::rect(x, y, width, height);
        if self.blur {
            scene.glass = Some(GlassDraw {
                quad,
                radius,
                tint: theme::TINT,
                border: scale.max(1.0),
                border_color: BORDER,
                veil_alpha: theme::VEIL_ALPHA,
                veil_height: theme::VEIL_HEIGHT * height,
            });
        } else {
            let mut glass = ShapeDraw::fill(quad, theme::TINT, radius);
            glass.border = scale.max(1.0);
            glass.border_color = BORDER;
            glass.veil_alpha = theme::VEIL_ALPHA;
            glass.veil_height = theme::VEIL_HEIGHT * height;
            scene.shapes.push(glass);
        }

        // A short bright line inside the top edge reads as glass thickness.
        let highlight_width = width * 0.5;
        let highlight = ShapeDraw::fill(
            Quad::rect(
                x + (width - highlight_width) * 0.5,
                y + height - layout.padding * scale * 0.55,
                highlight_width,
                (layout.padding * scale * 0.16).max(1.0),
            ),
            TOP_HIGHLIGHT,
            (layout.padding * scale * 0.08).max(1.0),
        );
        scene.shapes.push(highlight);
    }

    #[allow(clippy::too_many_arguments)]
    fn add_text(
        &mut self,
        scene: &mut Scene,
        gl: &mut Gl,
        layout: &Layout,
        scale: f32,
        now: DateTime<Local>,
        bob_time: f64,
    ) {
        let card = layout.card;
        let pad = layout.padding * scale;
        let left = card.x * scale + pad;
        let top = card.top() * scale - pad;
        let width = card.width * scale;
        let center_x = card.x * scale + width * 0.5;

        let clock = theme::format_clock(now, &self.time_format);
        let date = theme::format_date(now, &self.date_format);
        let name = self.name.clone();
        let initial = self.initial.to_string();

        // Top block: welcome, clock, date.
        let welcome_size = layout.welcome_size * scale;
        let welcome = self.run(gl, Role::Welcome, "WELCOME", welcome_size, Weight::MEDIUM);
        let welcome_height = welcome.as_ref().map_or(0.0, |run| run.height);
        if let Some(run) = welcome {
            scene.texts.push(TextDraw {
                quad: Quad::rect(left, top - run.height, run.width, run.height),
                texture: run.texture,
                color: TEXT_MUTED,
            });
        }

        let clock_size = layout.clock_size * scale;
        let clock_top = top - welcome_height - pad * 0.20;
        let clock_run = self.run(gl, Role::Clock, &clock, clock_size, Weight::LIGHT);
        let clock_height = clock_run.as_ref().map_or(0.0, |run| run.height);
        if let Some(run) = clock_run {
            scene.texts.push(TextDraw {
                quad: Quad::rect(left, clock_top - run.height, run.width, run.height),
                texture: run.texture,
                color: TEXT_PRIMARY,
            });
        }

        let date_size = layout.date_size * scale;
        let date_top = clock_top - clock_height - pad * 0.30;
        let mut date_bottom = date_top;
        if let Some(run) = self.run(gl, Role::Date, &date, date_size, Weight::NORMAL) {
            date_bottom = date_top - run.height;
            scene.texts.push(TextDraw {
                quad: Quad::rect(left, date_bottom, run.width, run.height),
                texture: run.texture,
                color: TEXT_MUTED,
            });
        }

        // Bottom block: hint, chevron, avatar + name.
        let hint_size = layout.hint_size * scale;
        let hint_top = card.y * scale + pad * 0.32;
        let hint_run = self.run(gl, Role::Hint, "Swipe up", hint_size, Weight::NORMAL);
        let hint_height = hint_run.as_ref().map_or(0.0, |run| run.height);
        if let Some(run) = hint_run {
            scene.texts.push(TextDraw {
                quad: Quad::rect(center_x - run.width * 0.5, hint_top, run.width, run.height),
                texture: run.texture,
                color: TEXT_MUTED,
            });
        }

        let chevron_size = layout.chevron_size * scale;
        let chevron_bottom = hint_top + hint_height + pad * 0.18;
        // The chevron drifts up and down; the rest of the card stays put.
        let phase = (bob_time.fract().abs() as f32).clamp(0.0, 1.0);
        let bob = (phase * std::f32::consts::TAU * theme::CHEVRON_BOB_HZ).sin()
            * theme::CHEVRON_BOB
            * scale;
        self.add_chevron(scene, center_x, chevron_bottom + bob, chevron_size);

        let avatar = layout.avatar_size * scale;
        let avatar_x = left;
        // Anchor the avatar row under the date and above the chevron, so a
        // taller top block can never make the name collide with the date.
        let above_chevron = chevron_bottom + chevron_size + pad * 0.28;
        let avatar_y = (date_bottom - pad * 0.45 - avatar).max(above_chevron);
        scene.shapes.push(ShapeDraw {
            quad: Quad::rect(avatar_x, avatar_y, avatar, avatar),
            color: AVATAR_FILL,
            radius: avatar * 0.5,
            border: (1.5 * scale).max(1.0),
            border_color: AVATAR_RING,
            softness: 0.0,
            veil_alpha: 0.0,
            veil_height: 0.0,
        });

        let initial_size = avatar * 0.46;
        if let Some(run) = self.run(gl, Role::Avatar, &initial, initial_size, Weight::MEDIUM) {
            scene.texts.push(TextDraw {
                quad: Quad::rect(
                    avatar_x + (avatar - run.width) * 0.5,
                    avatar_y + (avatar - run.height) * 0.5,
                    run.width,
                    run.height,
                ),
                texture: run.texture,
                color: TEXT_PRIMARY,
            });
        }

        let name_size = layout.username_size * scale;
        let name_x = avatar_x + avatar + pad * 0.6;
        if let Some(run) = self.run(gl, Role::Name, &name, name_size, Weight::NORMAL) {
            // Never let a long name run off the card.
            let max_width = (card.right() * scale - pad - name_x).max(1.0);
            let drawn = run.width.min(max_width);
            scene.texts.push(TextDraw {
                quad: Quad::rect(
                    name_x,
                    avatar_y + (avatar - run.height) * 0.5,
                    drawn,
                    run.height,
                ),
                texture: run.texture,
                color: TEXT_PRIMARY,
            });
        }
    }

    /// Two short rounded bars forming an upward chevron, bobbing is T6.
    fn add_chevron(&self, scene: &mut Scene, center_x: f32, bottom: f32, size: f32) {
        let length = size * 1.5;
        let thickness = (size * 0.24).max(1.0);
        let center_y = bottom + size * 0.5;
        let offset = length * 0.26;
        for direction in [-1.0_f32, 1.0] {
            let mut quad = Quad::rect(
                center_x + direction * offset - length * 0.5,
                center_y - thickness * 0.5,
                length,
                thickness,
            );
            // +y is up: the left bar rises to the right (positive angle) and
            // the right bar rises to the left (negative angle).
            quad.rotation = -direction * 0.62;
            scene
                .shapes
                .push(ShapeDraw::fill(quad, TEXT_MUTED, thickness * 0.5));
        }
    }

    /// Shape `text` for `role` if it is new (or the text changed), then upload it
    /// if needed. Reuses the cached texture otherwise, so a steady frame does no
    /// shaping and no upload.
    fn run(
        &mut self,
        gl: &mut Gl,
        role: Role,
        text: &str,
        size: f32,
        weight: Weight,
    ) -> Option<RunDraw> {
        let key = self.ensure(role, text, size, weight)?;
        let run = self.cache.get_mut(&key)?;
        if run.texture.is_none() {
            match gl.upload_alpha(run.raster.width, run.raster.height, &run.raster.data) {
                Ok(texture) => {
                    run.texture = Some(texture);
                    self.uploads = self.uploads.saturating_add(1);
                }
                Err(error) => {
                    tracing::warn!(%error, ?role, "cannot upload a text run; skipping it");
                    return None;
                }
            }
        }
        let run = self.cache.get(&key)?;
        Some(RunDraw {
            texture: run.texture?,
            width: run.raster.width as f32,
            height: run.raster.height as f32,
        })
    }

    /// Shape and cache `text` for `role` when it changed. GL-free so the cache
    /// behaviour is unit-testable; any replaced texture is queued for deletion.
    fn ensure(&mut self, role: Role, text: &str, size: f32, weight: Weight) -> Option<CacheKey> {
        if text.trim().is_empty() || !size.is_finite() || size <= 0.0 {
            return None;
        }
        let key = CacheKey::new(role, size, weight);
        if self.cache.get(&key).is_some_and(|run| run.text == text) {
            return Some(key);
        }
        let raster = self.shaper.rasterize(text, size, weight)?;
        self.rasterisations += 1;
        tracing::debug!(?role, size, "rasterised a text run");
        if let Some(old) = self.cache.remove(&key)
            && let Some(texture) = old.texture
        {
            self.pending_delete.push(texture);
        }
        self.cache.insert(
            key,
            CachedRun {
                text: text.to_owned(),
                raster,
                texture: None,
            },
        );
        if role == Role::Clock {
            self.clock_rasterised = true;
        }
        Some(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, TimeZone};

    fn moment(hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 2, hour, minute, 1)
            .single()
            .expect("a valid local time")
    }

    #[test]
    fn the_clock_is_shaped_once_per_minute() {
        let mut card = Card::new();
        let start = card.rasterisations();
        let clock = theme::format_clock(moment(9, 5), theme::DEFAULT_TIME_FORMAT);
        assert!(
            card.ensure(Role::Clock, &clock, 48.0, Weight::LIGHT)
                .is_some()
        );
        assert_eq!(card.rasterisations(), start + 1);

        // The same minute is served from the cache, no shaping.
        assert!(
            card.ensure(Role::Clock, &clock, 48.0, Weight::LIGHT)
                .is_some()
        );
        assert_eq!(card.rasterisations(), start + 1);

        // A new minute reshapes exactly once.
        let next = theme::format_clock(moment(9, 6), theme::DEFAULT_TIME_FORMAT);
        assert!(
            card.ensure(Role::Clock, &next, 48.0, Weight::LIGHT)
                .is_some()
        );
        assert_eq!(card.rasterisations(), start + 2);
    }

    #[test]
    fn the_clock_flag_reports_a_minute_change_once() {
        let mut card = Card::new();
        assert!(!card.take_clock_rasterised());
        card.ensure(Role::Clock, "09:05", 48.0, Weight::LIGHT);
        assert!(card.take_clock_rasterised());
        assert!(!card.take_clock_rasterised());
        // The other roles never set it.
        card.ensure(Role::Date, "Monday", 12.0, Weight::NORMAL);
        assert!(!card.take_clock_rasterised());
    }

    #[test]
    fn two_outputs_keep_their_own_scaled_runs() {
        let mut card = Card::new();
        let start = card.rasterisations();
        card.ensure(Role::Clock, "09:05", 36.0, Weight::LIGHT);
        card.ensure(Role::Clock, "09:05", 72.0, Weight::LIGHT);
        assert_eq!(card.rasterisations(), start + 2);
    }

    #[test]
    fn empty_text_never_shapes() {
        let mut card = Card::new();
        let start = card.rasterisations();
        assert!(
            card.ensure(Role::Name, "   ", 40.0, Weight::NORMAL)
                .is_none()
        );
        assert_eq!(card.rasterisations(), start);
    }
}
