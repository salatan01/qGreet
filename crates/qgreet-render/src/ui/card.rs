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
    TITLE_COLOR, TITLE_SHADOW_COLOR, TITLE_SHADOW_OFFSETS, TOP_HIGHLIGHT,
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
    Title,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CacheKey {
    role: Role,
    size_tenths: u32,
    weight: u16,
    /// Distinguishes title runs by cleaned text and available width. Other
    /// roles keep zero: their text replacement is transactional in one slot.
    variant: u64,
}

/// One run the card needs: enough for the off-thread shaper to reproduce the
/// exact `CacheKey` without the card. `size` is device pixels at the active
/// physical scale, so the shaped raster matches what the visible scene expects.
#[derive(Debug, Clone)]
pub(crate) struct RunDesc {
    pub(crate) key: CacheKey,
    pub(crate) text: String,
    pub(crate) size: f32,
    pub(crate) weight: Weight,
}

impl CacheKey {
    fn new(role: Role, size: f32, weight: Weight) -> Self {
        Self {
            role,
            size_tenths: (size * 10.0).round().max(1.0) as u32,
            weight: weight.0,
            variant: 0,
        }
    }

    fn title(text: &str, size: f32, weight: Weight, max_width: f32) -> Self {
        Self {
            role: Role::Title,
            size_tenths: (size * 10.0).round().max(1.0) as u32,
            weight: weight.0,
            variant: Self::title_variant(text, max_width),
        }
    }

    fn title_variant(text: &str, max_width: f32) -> u64 {
        // FNV-1a: deterministic between runs and cheap for a short filename.
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        let width = if max_width.is_finite() {
            (max_width.max(0.0) * 10.0).round()
        } else {
            0.0
        };
        hash ^= width as u64;
        hash.wrapping_mul(0x100_0000_01b3)
    }
}

/// The title shown now and the next one that was prewarmed for a video change.
#[derive(Debug, Default)]
struct TitleState {
    current: Option<String>,
    pending: Option<String>,
    /// A new value (including "no title") is waiting for the swap. Without
    /// this, `pending: None` could not be told apart from "nothing pending".
    pending_change: bool,
    /// Every output cache key the pending title was prepared for, and the ones
    /// whose upload succeeded. The swap waits for all of them, so a multi-output
    /// setup cannot promote a title that is still missing on one pane.
    pending_targets: Vec<CacheKey>,
    pending_ready_keys: Vec<CacheKey>,
    /// Cache variants to keep after a swap; one per output width/scale.
    current_variants: Vec<u64>,
    pending_variants: Vec<u64>,
    /// The ellipsized presentation already measured for a title cache key. A
    /// steady frame must not reshape the title just to measure it again.
    forms: HashMap<CacheKey, String>,
}

/// One shaped run: the text it came from, its coverage, and its texture once
/// uploaded. A pending replacement does not displace the active run until its
/// texture upload succeeds.
struct CachedRun {
    text: String,
    raster: crate::ui::text::Raster,
    texture: Option<glow::Texture>,
    pending: Option<(String, crate::ui::text::Raster)>,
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

/// The two texture operations `Card` needs. Production uses [`Gl`]; tests use
/// a fake so prewarming can be checked without an EGL context.
pub(crate) trait TextBackend {
    fn upload_alpha(
        &mut self,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<glow::Texture, crate::gl::GlError>;

    fn delete_texture(&mut self, texture: glow::Texture);
}

impl TextBackend for Gl {
    fn upload_alpha(
        &mut self,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<glow::Texture, crate::gl::GlError> {
        Gl::upload_alpha(self, width, height, data)
    }

    fn delete_texture(&mut self, texture: glow::Texture) {
        Gl::delete_texture(self, texture);
    }
}

/// A backend for `collect_runs`: in collect mode every `run` returns early, so
/// neither method is ever called. It exists only to satisfy `scene_with` while
/// the real backend (a `Gl`, unavailable off the render thread) is absent.
struct NullBackend;

impl TextBackend for NullBackend {
    fn upload_alpha(
        &mut self,
        _width: u32,
        _height: u32,
        _data: &[u8],
    ) -> Result<glow::Texture, crate::gl::GlError> {
        Err(crate::gl::GlError::Gl(
            "collect backend never uploads".to_owned(),
        ))
    }

    fn delete_texture(&mut self, _texture: glow::Texture) {}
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
    /// `showTitle`: draw the separate video-title layer.
    show_title: bool,
    title: TitleState,
    /// How many runs the shaper produced; the clock test watches this.
    rasterisations: usize,
    /// Set when the clock run was re-shaped, read once by the frame stats so a
    /// redraw can be attributed to the minute change.
    clock_rasterised: bool,
    /// How many text textures were uploaded since startup (cumulative); the
    /// frame stats use it to prove a steady frame uploads nothing.
    uploads: u64,
    /// Collect mode (startup prewarm): `scene_with` records the runs it would
    /// shape into `needed` and shapes nothing. See `collect_runs`.
    collect: bool,
    /// The runs the collected scene needed, in first-seen order.
    needed: Vec<RunDesc>,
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
            show_title: true,
            title: TitleState::default(),
            rasterisations: 0,
            clock_rasterised: false,
            uploads: 0,
            collect: false,
            needed: Vec::new(),
        }
    }

    pub(crate) fn set_config(&mut self, ui: &qgreet_proto::UiConfig) {
        let env_user = std::env::var("USER").ok();
        self.name = theme::display_name(ui.user_name.as_deref(), env_user.as_deref());
        self.initial = theme::initial(&self.name);
        self.time_format.clone_from(&ui.time_format);
        self.date_format.clone_from(&ui.date_format);
        self.blur = ui.blur;
        self.show_title = ui.show_title;
    }

    pub(crate) fn show_title(&self) -> bool {
        self.show_title
    }

    /// Standalone dev/evidence switch (`--no-title`); the supervisor owns the
    /// real value through `showTitle`.
    pub(crate) fn set_show_title(&mut self, show: bool) {
        self.show_title = show;
    }

    /// Number of runs shaped so far. Only the tests read it.
    #[cfg(test)]
    pub(crate) fn rasterisations(&self) -> usize {
        self.rasterisations
    }

    #[cfg(test)]
    fn has_uploaded_runs(&self) -> bool {
        self.cache.values().all(|run| run.texture.is_some())
    }

    /// True once after the clock run was re-shaped (a new minute), then cleared.
    pub(crate) fn take_clock_rasterised(&mut self) -> bool {
        std::mem::take(&mut self.clock_rasterised)
    }

    /// Cumulative count of text textures uploaded since startup.
    pub(crate) fn uploads(&self) -> u64 {
        self.uploads
    }

    /// Set the title for the video that is about to play. The old title stays
    /// active until [`Self::swap_title`] at the dip midpoint.
    pub(crate) fn request_title(&mut self, path: Option<&str>) {
        let next = path
            .map(crate::ui::title::clean_title)
            .filter(|title| !title.is_empty());
        if next == self.title.current {
            self.title.pending = None;
            self.title.pending_change = false;
            self.title.pending_targets.clear();
            self.title.pending_ready_keys.clear();
            self.title.pending_variants.clear();
            self.prune_title_cache();
            return;
        }
        if next == self.title.pending && self.title.pending_change {
            return;
        }
        self.title.pending = next;
        self.title.pending_change = true;
        self.title.pending_targets.clear();
        self.title.pending_ready_keys.clear();
        self.title.pending_variants.clear();
        self.prune_title_cache();
    }

    /// Shape and upload the current and pending titles for one output before a
    /// fade starts. A failed upload leaves the key out of the ready set, so the
    /// old title stays visible and the next draw retries.
    pub(crate) fn prepare_title(
        &mut self,
        backend: &mut (impl TextBackend + ?Sized),
        size_px: (u32, u32),
        scale: f32,
    ) {
        if !self.show_title {
            return;
        }
        let scale = clean_scale(scale);
        let layout = Layout::new(size_px.0 as f32 / scale, size_px.1 as f32 / scale);
        if let Some(current) = self.title.current.clone() {
            let _ = self.title_run_for_layout(backend, &current, &layout, scale);
        }
        if let Some(pending) = self.title.pending.clone() {
            let key = CacheKey::title(
                &pending,
                layout.title_size * scale,
                Weight::NORMAL,
                layout.title_max_width,
            );
            push_unique_key(&mut self.title.pending_targets, key);
            if self
                .title_run_for_layout(backend, &pending, &layout, scale)
                .is_some()
            {
                push_unique_key(&mut self.title.pending_ready_keys, key);
            }
        }
    }

    /// Promote the prewarmed pending title after the dip has faded the old one
    /// out. Returns false while any output's replacement is not uploaded, so the
    /// caller can retry without showing a missing title.
    pub(crate) fn swap_title(&mut self) -> bool {
        if !self.title.pending_change {
            return true;
        }
        if self.title.pending.is_some() {
            let all_ready = !self.title.pending_targets.is_empty()
                && self
                    .title
                    .pending_targets
                    .iter()
                    .all(|key| self.title.pending_ready_keys.contains(key));
            if !all_ready {
                return false;
            }
        }
        self.title.current = self.title.pending.take();
        self.title.pending_change = false;
        self.title.pending_targets.clear();
        self.title.pending_ready_keys.clear();
        self.title.current_variants = std::mem::take(&mut self.title.pending_variants);
        self.prune_title_cache();
        true
    }

    /// Add the current title, its shadow copies and nothing else. The title is
    /// already in physical pixels and is not part of the card transform.
    pub(crate) fn add_title(
        &mut self,
        scene: &mut Scene,
        backend: &mut (impl TextBackend + ?Sized),
        size_px: (u32, u32),
        scale: f32,
        opacity: f32,
    ) {
        if !self.show_title || opacity <= 0.0 {
            return;
        }
        let Some(cleaned) = self.title.current.clone() else {
            return;
        };
        let scale = clean_scale(scale);
        let layout = Layout::new(size_px.0 as f32 / scale, size_px.1 as f32 / scale);
        let Some(run) = self.title_run_for_layout(backend, &cleaned, &layout, scale) else {
            return;
        };
        let alpha = opacity.clamp(0.0, 1.0);
        let x = layout.margin * scale;
        let y = layout.margin * scale;
        let mut shadow = TITLE_SHADOW_COLOR;
        shadow.a *= alpha;
        for (dx, dy) in TITLE_SHADOW_OFFSETS {
            scene.titles.push(TextDraw {
                quad: Quad::rect(x + dx * scale, y + dy * scale, run.width, run.height),
                texture: run.texture,
                color: shadow,
            });
        }
        let mut color = TITLE_COLOR;
        color.a *= alpha;
        scene.titles.push(TextDraw {
            quad: Quad::rect(x, y, run.width, run.height),
            texture: run.texture,
            color,
        });
    }

    fn title_run_for_layout(
        &mut self,
        backend: &mut (impl TextBackend + ?Sized),
        cleaned: &str,
        layout: &Layout,
        scale: f32,
    ) -> Option<RunDraw> {
        let max_width = layout.title_max_width;
        let size = layout.title_size * scale;
        let weight = Weight::NORMAL;
        let key = CacheKey::title(cleaned, size, weight, max_width);
        let variant = key.variant;
        if self.title.current.as_deref() == Some(cleaned) {
            push_unique(&mut self.title.current_variants, variant);
        }
        if self.title.pending.as_deref() == Some(cleaned) {
            push_unique(&mut self.title.pending_variants, variant);
        }
        let displayed = match self.title.forms.get(&key) {
            Some(displayed) => displayed.clone(),
            None => {
                let displayed = self.ellipsized_title(cleaned, layout);
                self.title.forms.insert(key, displayed.clone());
                displayed
            }
        };
        self.run_title(backend, cleaned, &displayed, size, weight, max_width)
    }

    fn ellipsized_title(&mut self, cleaned: &str, layout: &Layout) -> String {
        let size = layout.title_size;
        let max_width = layout.title_max_width;
        let shaper = &mut self.shaper;
        crate::ui::title::ellipsize_title(cleaned, max_width, |candidate| {
            shaper
                .measure(candidate, size, Weight::NORMAL)
                .unwrap_or(0.0)
        })
    }

    fn prune_title_cache(&mut self) {
        let keep = self
            .title
            .current_variants
            .iter()
            .chain(self.title.pending_variants.iter())
            .copied()
            .collect::<Vec<_>>();
        self.title
            .forms
            .retain(|key, _| keep.contains(&key.variant));
        let mut retired = Vec::new();
        self.cache.retain(|key, run| {
            if key.role != Role::Title || keep.contains(&key.variant) {
                return true;
            }
            if let Some(texture) = run.texture.take() {
                retired.push(texture);
            }
            false
        });
        self.pending_delete.extend(retired);
    }

    /// Rasterize and upload the configured card runs before the entrance begins.
    /// The resulting scene is discarded; its shared textures remain cached for
    /// the first visible frame. Errors remain fail-open and are retried by draw.
    pub(crate) fn prepare(
        &mut self,
        gl: &mut Gl,
        size_px: (u32, u32),
        scale: f32,
        now: DateTime<Local>,
        bob_time: f64,
    ) {
        self.prepare_with(gl, size_px, scale, now, bob_time);
    }

    fn prepare_with(
        &mut self,
        backend: &mut (impl TextBackend + ?Sized),
        size_px: (u32, u32),
        scale: f32,
        now: DateTime<Local>,
        bob_time: f64,
    ) {
        let _prepared = self.scene_with(
            backend,
            size_px,
            scale,
            crate::ui::animation::Visual::HIDDEN,
            now,
            bob_time,
        );
    }

    /// List the runs the card would shape for `size_px`/`scale`, without
    /// shaping them. The render thread sends this to the off-thread shaper
    /// (`ui::prewarm`), so the one-time shaping cost (measured ~55 ms for the
    /// first run) and the per-run cost never stall a presented frame.
    pub(crate) fn collect_runs(
        &mut self,
        size_px: (u32, u32),
        scale: f32,
        now: DateTime<Local>,
        bob_time: f64,
    ) -> Vec<RunDesc> {
        self.collect = true;
        self.needed.clear();
        let mut backend = NullBackend;
        let _prepared = self.scene_with(
            &mut backend,
            size_px,
            scale,
            crate::ui::animation::Visual::HIDDEN,
            now,
            bob_time,
        );
        self.collect = false;
        std::mem::take(&mut self.needed)
    }

    /// Cache runs shaped off the render thread. Each raster is stored beside the
    /// text it was shaped from, so the next `scene` build finds it (text matches)
    /// and only uploads it — never shapes. A run that a live scene already
    /// produced wins; this only fills gaps.
    pub(crate) fn accept_shaped(
        &mut self,
        shaped: Vec<(CacheKey, String, crate::ui::text::Raster)>,
    ) {
        for (key, text, raster) in shaped {
            match self.cache.entry(key) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let run = entry.get_mut();
                    if run.texture.is_none() && run.text == text && run.pending.is_none() {
                        run.raster = raster;
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(CachedRun {
                        text,
                        raster,
                        texture: None,
                        pending: None,
                    });
                }
            }
        }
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
        self.scene_with(gl, size_px, scale, visual, now, bob_time)
    }

    fn scene_with(
        &mut self,
        backend: &mut (impl TextBackend + ?Sized),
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
        self.add_text(&mut scene, backend, &layout, scale, now, bob_time);
        scene.apply_visual(visual, layout.card, scale);
        for texture in self.pending_delete.drain(..) {
            backend.delete_texture(texture);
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
        backend: &mut (impl TextBackend + ?Sized),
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
        let welcome = self.run(
            backend,
            Role::Welcome,
            "WELCOME",
            welcome_size,
            Weight::MEDIUM,
        );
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
        let clock_run = self.run(backend, Role::Clock, &clock, clock_size, Weight::LIGHT);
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
        if let Some(run) = self.run(backend, Role::Date, &date, date_size, Weight::NORMAL) {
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
        let hint_run = self.run(backend, Role::Hint, "Swipe up", hint_size, Weight::NORMAL);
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
        if let Some(run) = self.run(
            backend,
            Role::Avatar,
            &initial,
            initial_size,
            Weight::MEDIUM,
        ) {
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
        if let Some(run) = self.run(backend, Role::Name, &name, name_size, Weight::NORMAL) {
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
        backend: &mut (impl TextBackend + ?Sized),
        role: Role,
        text: &str,
        size: f32,
        weight: Weight,
    ) -> Option<RunDraw> {
        self.run_with(role, text, size, weight, |width, height, data| {
            match backend.upload_alpha(width, height, data) {
                Ok(texture) => Some(texture),
                Err(error) => {
                    tracing::warn!(%error, ?role, "cannot upload a text run; keeping the previous texture");
                    None
                }
            }
        })
    }

    fn run_title(
        &mut self,
        backend: &mut (impl TextBackend + ?Sized),
        cleaned: &str,
        displayed: &str,
        size: f32,
        weight: Weight,
        max_width: f32,
    ) -> Option<RunDraw> {
        let key = CacheKey::title(cleaned, size, weight, max_width);
        self.run_key(
            key,
            Role::Title,
            displayed,
            size,
            weight,
            |width, height, data| match backend.upload_alpha(width, height, data) {
                Ok(texture) => Some(texture),
                Err(error) => {
                    tracing::warn!(%error, "cannot upload the title; keeping the previous title");
                    None
                }
            },
        )
    }

    fn run_with<F>(
        &mut self,
        role: Role,
        text: &str,
        size: f32,
        weight: Weight,
        upload: F,
    ) -> Option<RunDraw>
    where
        F: FnMut(u32, u32, &[u8]) -> Option<glow::Texture>,
    {
        let key = CacheKey::new(role, size, weight);
        self.run_key(key, role, text, size, weight, upload)
    }

    fn run_key<F>(
        &mut self,
        key: CacheKey,
        role: Role,
        text: &str,
        size: f32,
        weight: Weight,
        mut upload: F,
    ) -> Option<RunDraw>
    where
        F: FnMut(u32, u32, &[u8]) -> Option<glow::Texture>,
    {
        let key = self.ensure_with_key(key, role, text, size, weight)?;
        let pending = self.cache.get_mut(&key)?.pending.take();
        let mut attempted = false;
        if let Some((next_text, next_raster)) = pending {
            attempted = true;
            match upload(next_raster.width, next_raster.height, &next_raster.data) {
                Some(texture) => {
                    let run = self.cache.get_mut(&key)?;
                    let old = run.texture.replace(texture);
                    run.text = next_text;
                    run.raster = next_raster;
                    self.uploads = self.uploads.saturating_add(1);
                    if let Some(old) = old {
                        self.pending_delete.push(old);
                    }
                }
                None => {
                    self.cache.get_mut(&key)?.pending = Some((next_text, next_raster));
                }
            }
        }
        if !attempted {
            let run = self.cache.get_mut(&key)?;
            if run.texture.is_none() {
                run.texture = Some(upload(
                    run.raster.width,
                    run.raster.height,
                    &run.raster.data,
                )?);
                self.uploads = self.uploads.saturating_add(1);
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
    #[cfg(test)]
    fn ensure(&mut self, role: Role, text: &str, size: f32, weight: Weight) -> Option<CacheKey> {
        let key = CacheKey::new(role, size, weight);
        self.ensure_with_key(key, role, text, size, weight)
    }

    /// Shape and cache `text` for `role` when it changed. GL-free so the cache
    /// behaviour is unit-testable; any replaced texture is queued for deletion.
    fn ensure_with_key(
        &mut self,
        key: CacheKey,
        role: Role,
        text: &str,
        size: f32,
        weight: Weight,
    ) -> Option<CacheKey> {
        if text.trim().is_empty() || !size.is_finite() || size <= 0.0 {
            return None;
        }
        if self.collect {
            // Startup prewarm collection: record the run the scene would need
            // and shape nothing. `collect_runs` returns the list for the
            // off-thread shaper (see `ui::prewarm`), so the render thread never
            // pays the one-time shaping cost (measured ~55 ms for the first run).
            self.needed.push(RunDesc {
                key,
                text: text.to_owned(),
                size,
                weight,
            });
            return None;
        }
        if role == Role::Title {
            // A title key already identifies the exact cleaned text and width;
            // the cached run is the ellipsized presentation of it. Keep it in
            // one slot so a video change can be prewarmed before it is shown.
            // The variant is a 64-bit hash: verify the stored text so a
            // collision can never show the wrong filename's texture.
            if self.cache.get(&key).is_some_and(|run| run.text != text)
                && let Some(mut stale) = self.cache.remove(&key)
                && let Some(texture) = stale.texture.take()
            {
                self.pending_delete.push(texture);
            }
            if !self.cache.contains_key(&key) {
                let raster = self.shaper.rasterize(text, size, weight)?;
                self.rasterisations += 1;
                tracing::debug!(?role, size, "rasterised a text run");
                self.cache.insert(
                    key,
                    CachedRun {
                        text: text.to_owned(),
                        raster,
                        texture: None,
                        pending: None,
                    },
                );
            }
            return Some(key);
        }
        if let Some(run) = self.cache.get_mut(&key) {
            if run.text == text {
                // A newer requested value was superseded before it uploaded.
                run.pending = None;
                return Some(key);
            }
            if run
                .pending
                .as_ref()
                .is_some_and(|(pending, _)| pending == text)
            {
                return Some(key);
            }
        }
        let raster = self.shaper.rasterize(text, size, weight)?;
        self.rasterisations += 1;
        tracing::debug!(?role, size, "rasterised a text run");
        if let Some(run) = self.cache.get_mut(&key) {
            run.pending = Some((text.to_owned(), raster));
        } else {
            self.cache.insert(
                key,
                CachedRun {
                    text: text.to_owned(),
                    raster,
                    texture: None,
                    pending: None,
                },
            );
        }
        if role == Role::Clock {
            self.clock_rasterised = true;
        }
        Some(key)
    }
}

fn clean_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn push_unique(values: &mut Vec<u64>, value: u64) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn push_unique_key(values: &mut Vec<CacheKey>, value: CacheKey) {
    if !values.contains(&value) {
        values.push(value);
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

    #[derive(Default)]
    struct FakeTextures {
        next: u32,
        uploads: usize,
        deleted: Vec<glow::Texture>,
        fail: bool,
    }

    impl TextBackend for FakeTextures {
        fn upload_alpha(
            &mut self,
            _width: u32,
            _height: u32,
            _data: &[u8],
        ) -> Result<glow::Texture, crate::gl::GlError> {
            if self.fail {
                return Err(crate::gl::GlError::Gl("injected upload failure".into()));
            }
            self.next += 1;
            self.uploads += 1;
            Ok(texture(self.next))
        }

        fn delete_texture(&mut self, texture: glow::Texture) {
            self.deleted.push(texture);
        }
    }

    #[test]
    fn prewarm_prepares_the_six_configured_runs_at_the_output_scale() {
        let mut card = Card::new();
        let mut backend = FakeTextures::default();
        let size = (1600, 900);
        let scale = 1.25;
        card.prepare_with(&mut backend, size, scale, moment(9, 5), 0.0);

        assert_eq!(backend.uploads, 6);
        assert_eq!(card.cache.len(), 6);
        assert!(card.has_uploaded_runs());
        let layout = Layout::new(size.0 as f32 / scale, size.1 as f32 / scale);
        for (role, font_size, weight) in [
            (Role::Welcome, layout.welcome_size * scale, Weight::MEDIUM),
            (Role::Clock, layout.clock_size * scale, Weight::LIGHT),
            (Role::Date, layout.date_size * scale, Weight::NORMAL),
            (
                Role::Avatar,
                layout.avatar_size * 0.46 * scale,
                Weight::MEDIUM,
            ),
            (Role::Name, layout.username_size * scale, Weight::NORMAL),
            (Role::Hint, layout.hint_size * scale, Weight::NORMAL),
        ] {
            let key = CacheKey::new(role, font_size, weight);
            assert!(card.cache.contains_key(&key), "{role:?} was prewarmed");
            assert!(card.cache[&key].texture.is_some(), "{role:?} uploaded");
        }
        assert_eq!(card.rasterisations(), 6);
    }

    #[test]
    fn an_off_thread_prewarm_fills_the_cache_without_render_thread_shaping() {
        let mut card = Card::new();
        let size = (1600, 900);
        let scale = 1.0;

        // Collection lists the runs and shapes nothing.
        let runs = card.collect_runs(size, scale, moment(9, 5), 0.0);
        assert_eq!(runs.len(), 6, "the card scene needs six runs");
        assert_eq!(card.rasterisations(), 0, "collection never shapes");

        // The worker owns a second shaper; shape every run off the render
        // thread and inject the rasters.
        let mut worker = TextShaper::new();
        let shaped: Vec<_> = runs
            .iter()
            .filter_map(|run| {
                worker
                    .rasterize(&run.text, run.size, run.weight)
                    .map(|raster| (run.key, run.text.clone(), raster))
            })
            .collect();
        assert_eq!(shaped.len(), 6, "every collected run shaped off-thread");
        card.accept_shaped(shaped);

        // The next scene build finds every run (text matches) and only uploads:
        // no shaping on the render thread.
        let mut backend = FakeTextures::default();
        card.prepare_with(&mut backend, size, scale, moment(9, 5), 0.0);
        assert_eq!(backend.uploads, 6, "all six runs uploaded");
        assert_eq!(card.rasterisations(), 0, "no render-thread shaping");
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
    fn a_clock_shape_does_not_retire_its_current_texture_before_upload() {
        let mut card = Card::new();
        let key = CacheKey::new(Role::Clock, 48.0, Weight::LIGHT);
        assert!(
            card.ensure(Role::Clock, "09:05", 48.0, Weight::LIGHT)
                .is_some()
        );
        let Some(run) = card.cache.get_mut(&key) else {
            panic!("initial clock run is cached");
        };
        run.texture = Some(texture(1));

        assert!(
            card.ensure(Role::Clock, "09:06", 48.0, Weight::LIGHT)
                .is_some()
        );

        let Some(run) = card.cache.get(&key) else {
            panic!("clock run remains cached");
        };
        assert_eq!(run.text, "09:05");
        assert_eq!(run.texture, Some(texture(1)));
        assert!(card.pending_delete.is_empty());
    }

    fn texture(id: u32) -> glow::Texture {
        glow::NativeTexture(std::num::NonZeroU32::new(id).expect("a nonzero texture id"))
    }

    #[test]
    fn a_failed_upload_keeps_the_previous_text_and_texture_drawable() {
        let mut card = Card::new();
        let first = card
            .run_with(Role::Clock, "09:05", 48.0, Weight::LIGHT, |_, _, _| {
                Some(texture(1))
            })
            .expect("the first run draws");
        assert_eq!(first.texture, texture(1));

        let failed = card
            .run_with(Role::Clock, "09:06", 48.0, Weight::LIGHT, |_, _, _| None)
            .expect("the old run stays drawable");
        assert_eq!(failed.texture, texture(1));
        let key = CacheKey::new(Role::Clock, 48.0, Weight::LIGHT);
        assert_eq!(card.cache[&key].text, "09:05");
        assert!(card.pending_delete.is_empty());

        let replaced = card
            .run_with(Role::Clock, "09:06", 48.0, Weight::LIGHT, |_, _, _| {
                Some(texture(2))
            })
            .expect("the new run draws");
        assert_eq!(replaced.texture, texture(2));
        assert_eq!(card.cache[&key].text, "09:06");
        assert_eq!(card.pending_delete, vec![texture(1)]);
    }

    #[test]
    fn requesting_the_active_clock_cancels_a_superseded_pending_replacement() {
        let mut card = Card::new();
        let original = card
            .run_with(Role::Clock, "09:05", 48.0, Weight::LIGHT, |_, _, _| {
                Some(texture(1))
            })
            .expect("the initial clock draws");

        let still_visible = card
            .run_with(Role::Clock, "09:06", 48.0, Weight::LIGHT, |_, _, _| None)
            .expect("the old clock stays visible after upload failure");
        assert_eq!(still_visible.texture, original.texture);

        let active_again = card
            .run_with(Role::Clock, "09:05", 48.0, Weight::LIGHT, |_, _, _| {
                panic!("a cancelled replacement must not upload")
            })
            .expect("the active clock remains drawable");
        assert_eq!(active_again.texture, original.texture);
        let key = CacheKey::new(Role::Clock, 48.0, Weight::LIGHT);
        assert_eq!(card.cache[&key].text, "09:05");
        assert!(card.cache[&key].pending.is_none());
        assert!(card.pending_delete.is_empty());
    }

    #[test]
    fn every_second_and_minute_rollover_replace_transactionally() {
        let mut card = Card::new();
        let start = moment(9, 5);
        let mut next_texture = 1;
        let mut previous = String::new();
        for offset in [0_i64, 1, 58, 59, 60] {
            let now = start + chrono::Duration::seconds(offset);
            let text = theme::format_clock(now, "%H:%M:%S");
            assert_ne!(text, previous);
            let drawn = card
                .run_with(Role::Clock, &text, 48.0, Weight::LIGHT, |_, _, _| {
                    let id = next_texture;
                    next_texture += 1;
                    Some(texture(id))
                })
                .expect("each new time uploads");
            assert_eq!(drawn.texture, texture(next_texture - 1));
            previous = text;
        }
        assert_eq!(card.pending_delete.len(), 4);
    }

    #[test]
    fn a_new_title_is_prewarmed_without_retiring_the_visible_one() {
        let mut card = Card::new();
        let mut backend = FakeTextures::default();
        let size = (1280, 720);

        card.request_title(Some("/v/First_clip.mp4"));
        card.prepare_title(&mut backend, size, 1.0);
        assert!(card.swap_title(), "the initial title becomes current");
        let mut scene = Scene::default();
        card.add_title(&mut scene, &mut backend, size, 1.0, 1.0);
        let first_title = scene.titles.last().expect("title drawn").texture;

        card.request_title(Some("/v/Second_clip.mp4"));
        backend.fail = true;
        card.prepare_title(&mut backend, size, 1.0);
        assert!(!card.swap_title(), "a failed replacement never swaps");
        let mut scene = Scene::default();
        card.add_title(&mut scene, &mut backend, size, 1.0, 1.0);
        assert_eq!(
            scene.titles.last().expect("old title still drawn").texture,
            first_title
        );

        backend.fail = false;
        card.prepare_title(&mut backend, size, 1.0);
        assert!(card.swap_title(), "the uploaded replacement swaps");
        assert_eq!(card.pending_delete, vec![first_title]);
        let mut scene = Scene::default();
        card.add_title(&mut scene, &mut backend, size, 1.0, 1.0);
        assert_ne!(
            scene.titles.last().expect("new title drawn").texture,
            first_title
        );
    }

    #[test]
    fn the_title_never_touches_card_scene_elements() {
        let mut card = Card::new();
        let mut backend = FakeTextures::default();
        card.request_title(Some("/v/A_quiet_morning.mp4"));
        card.prepare_title(&mut backend, (1280, 720), 1.0);
        assert!(card.swap_title());

        let mut scene = Scene::default();
        card.add_title(&mut scene, &mut backend, (1280, 720), 1.0, 1.0);
        assert!(scene.shadow.is_none());
        assert!(scene.glass.is_none());
        assert!(scene.shapes.is_empty());
        assert!(scene.texts.is_empty());
        assert!(!scene.titles.is_empty());
    }

    #[test]
    fn a_title_waits_for_every_output_before_swapping() {
        let mut card = Card::new();
        let mut backend = FakeTextures::default();
        card.request_title(Some("/v/Clip.mp4"));

        card.prepare_title(&mut backend, (1280, 720), 1.0);
        backend.fail = true;
        card.prepare_title(&mut backend, (1600, 900), 1.25);
        assert!(!card.swap_title(), "one output still has no title texture");

        backend.fail = false;
        card.prepare_title(&mut backend, (1600, 900), 1.25);
        assert!(card.swap_title());
    }

    #[test]
    fn an_untitled_video_clears_the_previous_title_at_the_swap() {
        let mut card = Card::new();
        let mut backend = FakeTextures::default();
        card.request_title(Some("/v/First_clip.mp4"));
        card.prepare_title(&mut backend, (1280, 720), 1.0);
        assert!(card.swap_title());
        let mut scene = Scene::default();
        card.add_title(&mut scene, &mut backend, (1280, 720), 1.0, 1.0);
        assert!(!scene.titles.is_empty());

        card.request_title(Some("/v/.hidden.mp4"));
        assert!(card.swap_title(), "no replacement needs no upload");
        let mut scene = Scene::default();
        card.add_title(&mut scene, &mut backend, (1280, 720), 1.0, 1.0);
        assert!(scene.titles.is_empty());
    }

    #[test]
    fn hide_title_draws_nothing() {
        let mut card = Card::new();
        let mut backend = FakeTextures::default();
        card.request_title(Some("/v/Clip.mp4"));
        card.prepare_title(&mut backend, (1280, 720), 1.0);
        assert!(card.swap_title());
        card.set_show_title(false);

        let mut scene = Scene::default();
        card.add_title(&mut scene, &mut backend, (1280, 720), 1.0, 1.0);
        assert!(scene.titles.is_empty());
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
