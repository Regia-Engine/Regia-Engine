// SPDX-License-Identifier: MPL-2.0
//! The editor's interaction and motion layer: the editor brand's *Still* rules
//! (BRAND-GUIDE section 9, the UI kit's `spec/components.md` sections *Motion*, *Progress,
//! Spinner* and *Tone API*; ADR-8705).
//!
//! - **Frequency decides motion.** Hover, press, selection, toggles, tabs and disclosure change
//!   instantly: [`apply_style`] sets egui's single `animation_time` to 0, which also stops egui's
//!   own window and popup fades (egui eases those quadratically).
//! - **Only overlays fade**, 100 ms linear ([`OVERLAY_FADE_SECS`]): windows, popups, menus and
//!   tooltips (egui's `Middle`, `Foreground` and `Tooltip` layers) are faded in by
//!   [`fade_overlays`], which multiplies the opacity of the layer's shapes for this pass. An
//!   overlay opened from the keyboard, by an agent or a program (no pointer input just before it
//!   appeared), at start-up, or under reduced motion appears at full opacity. A tooltip within
//!   [`TOOLTIP_WARM_SECS`] of the last one shows at once. Closing is instant (egui drops a closed
//!   area's shapes), which is less motion than the kit's fade-out.
//! - **Waiting is quiet.** [`working`] shows the braille spinner ([`SPINNER_FRAMES`], 80 ms a
//!   frame, stepped) only after [`LOADING_DELAY_SECS`]; before that its cell is reserved, so the
//!   row keeps its size. A pending action locks ([`locked_button`]).
//! - **Nothing pulses.** The braille spinner and the stepping progress block
//!   ([`progress_block`]) are the only loops; under reduced motion they are static (`…` and a
//!   parked block) and request no repaint.
//! - **Density** ([`Density`]): the editor is a desktop mouse tool, so it uses `compact`; every
//!   egui control is at least [`MIN_TARGET_POINTS`] tall and no text style is under
//!   [`MIN_TEXT_POINTS`] at text scale 1.
//! - **Tone:** status is a glyph and words ([`Tone`], [`tone_text`]): a functional color is never
//!   the only signal.
//!
//! The time source is egui's input clock (`InputState::time`): the host's frame time in the
//! editor window, and a fixed step per pass in headless runs, so every rule here is tested with
//! counter-driven times, never the wall clock. The settings are the preferences
//! `appearance.reduced_motion` and `appearance.density` (agent: `editor.prefs_set`; guide
//! `book/agents/editor-motion.md`).

use std::collections::HashMap;
use std::hash::Hash;

use regia_ecs::prelude::*;

use crate::editor_prefs::EditorPreferences;

/// The preference that stops every loop and fade.
pub const REDUCED_MOTION_PREF: &str = "appearance.reduced_motion";
/// The preference naming the control density ([`Density`]).
pub const DENSITY_PREF: &str = "appearance.density";
/// The values of [`DENSITY_PREF`].
pub const DENSITY_CHOICES: &[&str] = &["compact", "comfortable"];

/// How long an overlay fades in, seconds (the kit's `motion.fade`, linear).
pub const OVERLAY_FADE_SECS: f64 = 0.1;
/// How soon after a pointer press or release an overlay that appears counts as opened by the
/// pointer, seconds. Later (or with no pointer input at all) it was opened by a program or an
/// agent, and appears without a fade.
pub const POINTER_OPEN_SECS: f64 = 0.5;
/// How long pending work waits before its spinner or "Working…" text shows, seconds (the kit's
/// `interaction.loadingDelay`).
pub const LOADING_DELAY_SECS: f64 = 0.3;
/// The first tooltip's delay, seconds (the kit's `interaction.tooltipDelay`).
pub const TOOLTIP_DELAY_SECS: f32 = 0.5;
/// A tooltip within this long of the last one shows at once and does not fade, seconds (the kit's
/// `interaction.tooltipWarm`).
pub const TOOLTIP_WARM_SECS: f64 = 0.4;
/// The braille spinner's frames, in order.
pub const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
/// How long one spinner frame shows, milliseconds (stepped, no easing).
pub const SPINNER_FRAME_MS: u64 = 80;
/// The spinner under reduced motion: static.
pub const REDUCED_MOTION_SPINNER: char = '…';
/// How long the indeterminate progress block rests on each of its steps, milliseconds (the kit's
/// 1.2 s cycle in four steps).
pub const PROGRESS_STEP_MS: u64 = 300;
/// The indeterminate progress block's positions per cycle.
pub const PROGRESS_STEPS: u64 = 4;
/// The progress block's width as a fraction of the track.
pub const PROGRESS_BLOCK: f32 = 0.25;
/// The progress track's height, points (square ends).
pub const PROGRESS_HEIGHT: f32 = 4.0;
/// The smallest text size at text scale 1, points (BRAND-GUIDE 8.5 "minimum anywhere").
pub const MIN_TEXT_POINTS: f32 = 12.0;
/// The smallest control height, points: the editor's floor for every click target (WCAG 2.2
/// target size minimum).
pub const MIN_TARGET_POINTS: f32 = 24.0;

/// How tall controls are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Density {
    /// The desktop default: controls [`MIN_TARGET_POINTS`] tall.
    #[default]
    Compact,
    /// The kit's comfortable density: 44-point targets.
    Comfortable,
}

impl Density {
    /// The preference value: `compact` or `comfortable`.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Comfortable => "comfortable",
        }
    }

    /// The density a preference value names.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "compact" => Some(Self::Compact),
            "comfortable" => Some(Self::Comfortable),
            _ => None,
        }
    }

    /// The height of a control (egui's `interact_size.y`), points.
    #[must_use]
    pub fn target_points(self) -> f32 {
        match self {
            Self::Compact => MIN_TARGET_POINTS,
            Self::Comfortable => 44.0,
        }
    }
}

/// The motion and density settings in effect (from the preferences; also a world resource that
/// [`sync`] keeps current).
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct MotionSettings {
    /// No fades and static loops.
    pub reduced_motion: bool,
    /// Control density.
    pub density: Density,
    /// `appearance.text_scale`: the text floor is [`MIN_TEXT_POINTS`] times this.
    pub text_scale: f32,
}

impl Default for MotionSettings {
    fn default() -> Self {
        Self {
            reduced_motion: false,
            density: Density::Compact,
            text_scale: 1.0,
        }
    }
}

impl MotionSettings {
    /// The settings `prefs` hold.
    #[must_use]
    pub fn from_prefs(prefs: &EditorPreferences) -> Self {
        let scale = prefs.float(crate::editor_prefs::TEXT_SCALE_PREF) as f32;
        Self {
            reduced_motion: prefs.bool(REDUCED_MOTION_PREF),
            density: Density::from_key(&prefs.text(DENSITY_PREF)).unwrap_or_default(),
            text_scale: if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            },
        }
    }

    /// The smallest text size these settings allow, points.
    #[must_use]
    pub fn min_text_points(&self) -> f32 {
        MIN_TEXT_POINTS * self.text_scale.clamp(0.5, 4.0)
    }
}

fn settings_key() -> egui::Id {
    egui::Id::new("regia_editor::brand_motion::settings")
}

fn fades_key() -> egui::Id {
    egui::Id::new("regia_editor::brand_motion::fades")
}

/// The settings [`apply_style`] last gave `ctx` (the defaults before any).
#[must_use]
pub fn settings(ctx: &egui::Context) -> MotionSettings {
    ctx.data(|d| d.get_temp(settings_key())).unwrap_or_default()
}

/// Whether `style` already follows `settings`.
fn style_follows(style: &egui::Style, settings: &MotionSettings) -> bool {
    let min_text = settings.min_text_points();
    style.animation_time == 0.0
        && style.spacing.interact_size.y == settings.density.target_points()
        && style
            .text_styles
            .values()
            .all(|font| font.size >= min_text - 1e-3)
}

/// Gives every egui style of `ctx` the motion and density rules: no state-change animation
/// (`animation_time` 0), controls [`Density::target_points`] tall, every text style at least
/// [`MotionSettings::min_text_points`], the kit's tooltip delay and warm-up, and no scroll
/// animation under reduced motion. Stores `settings` for [`settings`].
pub fn apply_style(ctx: &egui::Context, settings: MotionSettings) {
    let min_text = settings.min_text_points();
    let target = settings.density.target_points();
    ctx.all_styles_mut(|style| {
        style.animation_time = 0.0;
        style.spacing.interact_size.y = target;
        for font in style.text_styles.values_mut() {
            if font.size < min_text {
                font.size = min_text;
            }
        }
        style.interaction.tooltip_delay = TOOLTIP_DELAY_SECS;
        style.interaction.tooltip_grace_time = TOOLTIP_WARM_SECS as f32;
        style.scroll_animation = if settings.reduced_motion {
            egui::style::ScrollAnimation::none()
        } else {
            egui::style::ScrollAnimation::default()
        };
    });
    ctx.data_mut(|d| d.insert_temp(settings_key(), settings));
}

/// Applies the world's preferences to `ctx` when they changed or the style drifted from them (a
/// text-scale change, a theme switch), and mirrors them in the [`MotionSettings`] resource.
pub fn sync(ctx: &egui::Context, world: &mut World) {
    let wanted = world
        .get_resource::<EditorPreferences>()
        .map(MotionSettings::from_prefs)
        .unwrap_or_default();
    let stored: Option<MotionSettings> = ctx.data(|d| d.get_temp(settings_key()));
    if stored != Some(wanted) || !style_follows(&ctx.global_style(), &wanted) {
        apply_style(ctx, wanted);
    }
    if world.get_resource::<MotionSettings>() != Some(&wanted) {
        world.insert_resource(wanted);
    }
}

/// How the person last drove the editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Modality {
    /// Mouse, pen or touch.
    #[default]
    Pointer,
    /// The keyboard.
    Keyboard,
}

impl Modality {
    /// The wire name: `pointer` or `keyboard`.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Pointer => "pointer",
            Self::Keyboard => "keyboard",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Opening {
    at: f64,
    fades: bool,
}

/// The fade state of the open overlays: when each appeared, and whether it fades.
#[derive(Clone, Debug, Default)]
pub struct OverlayFades {
    open: HashMap<egui::LayerId, Opening>,
    modality: Modality,
    last_pointer_click: Option<f64>,
    last_tooltip_closed: Option<f64>,
}

/// The opacity of an overlay `age` seconds after it appeared: linear from 0 to 1 over
/// [`OVERLAY_FADE_SECS`].
#[must_use]
pub fn fade_opacity(age: f64) -> f32 {
    if age.is_nan() {
        return 1.0;
    }
    (age / OVERLAY_FADE_SECS).clamp(0.0, 1.0) as f32
}

/// Whether `layer` is an overlay: a window, popup, menu or tooltip.
#[must_use]
pub fn is_overlay(layer: egui::LayerId) -> bool {
    matches!(
        layer.order,
        egui::Order::Middle | egui::Order::Foreground | egui::Order::Tooltip
    )
}

impl OverlayFades {
    /// The input modality after the events seen so far.
    #[must_use]
    pub fn modality(&self) -> Modality {
        self.modality
    }

    /// How many open overlays are still fading in at `now`.
    #[must_use]
    pub fn fading(&self, now: f64) -> usize {
        self.open
            .values()
            .filter(|o| o.fades && fade_opacity(now - o.at) < 1.0)
            .count()
    }

    /// One pass at time `now` (seconds, the input clock): reads the pass's input `events`, forgets
    /// the overlays that no longer draw, records the ones in `drawn` that just appeared, and
    /// returns every drawn overlay's opacity for this pass (1 when it does not fade). `first` is
    /// true for the first pass the editor runs: what is open then was not opened by anyone.
    pub fn step(
        &mut self,
        now: f64,
        events: &[egui::Event],
        reduced_motion: bool,
        drawn: &[egui::LayerId],
        first: bool,
    ) -> Vec<(egui::LayerId, f32)> {
        for event in events {
            match event {
                egui::Event::Key { pressed: true, .. } => self.modality = Modality::Keyboard,
                egui::Event::PointerButton { .. } => {
                    self.modality = Modality::Pointer;
                    self.last_pointer_click = Some(now);
                }
                egui::Event::PointerMoved(_) | egui::Event::MouseWheel { .. } => {
                    self.modality = Modality::Pointer;
                }
                egui::Event::Touch { .. } => {
                    self.modality = Modality::Pointer;
                    self.last_pointer_click = Some(now);
                }
                _ => {}
            }
        }
        let closed: Vec<egui::LayerId> = self
            .open
            .keys()
            .filter(|layer| !drawn.contains(layer))
            .copied()
            .collect();
        for layer in closed {
            self.open.remove(&layer);
            if layer.order == egui::Order::Tooltip {
                self.last_tooltip_closed = Some(now);
            }
        }
        let pointer = self.modality == Modality::Pointer;
        let clicked = self
            .last_pointer_click
            .is_some_and(|at| now - at <= POINTER_OPEN_SECS);
        let warm = self
            .last_tooltip_closed
            .is_some_and(|at| now - at <= TOOLTIP_WARM_SECS);
        let mut out = Vec::with_capacity(drawn.len());
        for layer in drawn {
            let opening = *self.open.entry(*layer).or_insert_with(|| {
                let by_pointer = if layer.order == egui::Order::Tooltip {
                    // A tooltip follows the hovering pointer; a neighbour within the warm-up shows at once.
                    pointer && !warm
                } else {
                    pointer && clicked
                };
                Opening {
                    at: now,
                    fades: !first && !reduced_motion && by_pointer,
                }
            });
            let opacity = if opening.fades && !reduced_motion {
                fade_opacity(now - opening.at)
            } else {
                1.0
            };
            out.push((*layer, opacity));
        }
        out
    }
}

/// Multiplies the opacity of every shape this pass painted on `list`.
fn multiply_list(list: &mut egui::layers::PaintList, opacity: f32) {
    for index in 0..list.next_idx().0 {
        list.mutate_shape(egui::layers::ShapeIdx(index), |clipped| {
            egui::epaint::shape_transform::adjust_colors(&mut clipped.shape, move |color| {
                if *color != egui::Color32::PLACEHOLDER {
                    *color = color.gamma_multiply(opacity);
                }
            });
        });
    }
}

/// Fades in the overlays that just opened from the pointer (see the module docs). Call once per
/// pass after everything else drew; overlays painted later in the pass are not faded.
pub fn fade_overlays(ctx: &egui::Context) {
    let settings = settings(ctx);
    let (now, events) = ctx.input(|i| (i.time, i.events.clone()));
    let layers: Vec<egui::LayerId> = ctx.memory(|m| m.layer_ids().filter(|l| is_overlay(*l)).collect());
    let drawn: Vec<egui::LayerId> = ctx.graphics(|g| {
        layers
            .into_iter()
            .filter(|layer| g.get(*layer).is_some_and(|list| !list.is_empty()))
            .collect()
    });
    let stored: Option<OverlayFades> = ctx.data(|d| d.get_temp(fades_key()));
    let first = stored.is_none();
    let mut fades = stored.unwrap_or_default();
    let opacities = fades.step(now, &events, settings.reduced_motion, &drawn, first);
    ctx.data_mut(|d| d.insert_temp(fades_key(), fades));
    let mut animating = false;
    for (layer, opacity) in opacities {
        if opacity < 1.0 {
            animating = true;
            ctx.graphics_mut(|g| {
                if let Some(list) = g.get_mut(layer) {
                    multiply_list(list, opacity);
                }
            });
        }
    }
    if animating {
        ctx.request_repaint();
    }
}

/// The fade state of `ctx`'s overlays at its input time: the modality and how many overlays are
/// still fading in.
#[must_use]
pub fn fade_status(ctx: &egui::Context) -> (Modality, usize) {
    let now = ctx.input(|i| i.time);
    let fades: OverlayFades = ctx.data(|d| d.get_temp(fades_key())).unwrap_or_default();
    (fades.modality(), fades.fading(now))
}

/// Whole milliseconds in `seconds` (0 for negative or NaN).
fn millis(seconds: f64) -> u64 {
    if seconds.is_finite() && seconds > 0.0 {
        (seconds * 1000.0).round() as u64
    } else {
        0
    }
}

/// The spinner glyph `elapsed` seconds after work started: none before [`LOADING_DELAY_SECS`],
/// then [`SPINNER_FRAMES`] stepping every [`SPINNER_FRAME_MS`], or [`REDUCED_MOTION_SPINNER`]
/// under reduced motion.
#[must_use]
pub fn spinner_glyph(elapsed: f64, reduced_motion: bool) -> Option<char> {
    let delay = millis(LOADING_DELAY_SECS);
    let ms = millis(elapsed);
    if ms < delay {
        return None;
    }
    if reduced_motion {
        return Some(REDUCED_MOTION_SPINNER);
    }
    let frame = ((ms - delay) / SPINNER_FRAME_MS) % SPINNER_FRAMES.len() as u64;
    Some(SPINNER_FRAMES[frame as usize])
}

/// The step (0 to [`PROGRESS_STEPS`] - 1) of the indeterminate progress block `elapsed` seconds in;
/// always 0 (parked) under reduced motion.
#[must_use]
pub fn progress_step(elapsed: f64, reduced_motion: bool) -> u64 {
    if reduced_motion {
        return 0;
    }
    (millis(elapsed) / PROGRESS_STEP_MS) % PROGRESS_STEPS
}

/// When the pending work drawn under `id` started: the time of the first of the consecutive
/// passes that asked (a gap of more than one pass starts it again).
fn pending_since(ctx: &egui::Context, id: egui::Id) -> f64 {
    let now = ctx.input(|i| i.time);
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| {
        let seen: Option<(f64, u64)> = d.get_temp(id);
        let start = match seen {
            Some((start, last)) if last + 2 >= pass && start <= now => start,
            _ => now,
        };
        d.insert_temp(id, (start, pass));
        start
    })
}

/// Draws the pending-work indicator for the work named by `id_salt` (call it every pass while the
/// work runs): a reserved one-glyph cell that shows the braille spinner from
/// [`LOADING_DELAY_SECS`] on, then `text` (for example "Importing…") beside it from the same
/// moment. Returns whether the indicator shows yet.
pub fn working(ui: &mut egui::Ui, id_salt: impl Hash + std::fmt::Debug, text: Option<&str>) -> bool {
    let ctx = ui.ctx().clone();
    let id = ui.make_persistent_id(("regia_editor::working", id_salt));
    let started = pending_since(&ctx, id);
    let now = ctx.input(|i| i.time);
    let elapsed = now - started;
    let reduced = settings(&ctx).reduced_motion;
    let glyph = spinner_glyph(elapsed, reduced);
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let height = font.size.max(ui.spacing().interact_size.y);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(font.size, height), egui::Sense::hover());
    match glyph {
        None => {
            let wait = (LOADING_DELAY_SECS - elapsed).max(0.0);
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
        }
        Some(glyph) => {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                glyph,
                font,
                ui.visuals().text_color(),
            );
            if let Some(text) = text {
                ui.label(text);
            }
            if !reduced {
                let into = millis(elapsed).saturating_sub(millis(LOADING_DELAY_SECS)) % SPINNER_FRAME_MS;
                let next = (SPINNER_FRAME_MS - into).max(1);
                ctx.request_repaint_after(std::time::Duration::from_millis(next));
            }
        }
    }
    glyph.is_some()
}

/// Draws the indeterminate progress block for the work named by `id_salt`: a `width`-point
/// [`PROGRESS_HEIGHT`] track in the theme's line color with a [`PROGRESS_BLOCK`] block in its
/// signal color that steps across in [`PROGRESS_STEPS`] jumps ([`progress_step`]); parked under
/// reduced motion.
pub fn progress_block(ui: &mut egui::Ui, id_salt: impl Hash + std::fmt::Debug, width: f32) -> egui::Response {
    let ctx = ui.ctx().clone();
    let id = ui.make_persistent_id(("regia_editor::progress_block", id_salt));
    let started = pending_since(&ctx, id);
    let elapsed = ctx.input(|i| i.time) - started;
    let reduced = settings(&ctx).reduced_motion;
    let step = progress_step(elapsed, reduced);
    let tokens = crate::theme::ui_tokens(&ctx);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width.max(8.0), PROGRESS_HEIGHT), egui::Sense::hover());
    let painter = ui.painter();
    match progress_track(&tokens) {
        ProgressTrack::Filled(color) => {
            painter.rect_filled(rect, 0.0, color);
        }
        ProgressTrack::Outlined(color) => {
            painter.rect_stroke(rect, 0.0, egui::Stroke::new(1.0, color), egui::StrokeKind::Inside);
        }
    }
    let block = rect.width() * PROGRESS_BLOCK;
    let travel = rect.width() - block;
    let left = rect.left() + travel * step as f32 / (PROGRESS_STEPS - 1) as f32;
    painter.rect_filled(
        egui::Rect::from_min_size(egui::pos2(left, rect.top()), egui::vec2(block, rect.height())),
        0.0,
        tokens.signal,
    );
    if !reduced {
        let into = millis(elapsed) % PROGRESS_STEP_MS;
        ctx.request_repaint_after(std::time::Duration::from_millis((PROGRESS_STEP_MS - into).max(1)));
    }
    response
}

/// How the progress track is drawn under the signal-colored block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressTrack {
    /// Filled with the theme's line color (the kit's track).
    Filled(egui::Color32),
    /// A 1-point outline in the line color on the panel, for a look whose line and signal colors
    /// are too close for the block to read on a filled track (high contrast: yellow on white).
    Outlined(egui::Color32),
}

/// The progress track for `tokens`: filled when the signal block reads at 3:1 or more against
/// the line color (WCAG 1.4.11), else outlined so the block sits on the panel.
#[must_use]
pub fn progress_track(tokens: &crate::theme::ThemeTokens) -> ProgressTrack {
    if crate::a11y_audit::contrast_ratio(tokens.signal, tokens.line) >= 3.0 {
        ProgressTrack::Filled(tokens.line)
    } else {
        ProgressTrack::Outlined(tokens.line)
    }
}

/// A button that locks while its action is pending: it ignores clicks (drawn disabled) and the
/// [`working`] indicator follows it. Returns whether it was clicked while not pending.
pub fn locked_button(
    ui: &mut egui::Ui,
    id_salt: impl Hash + std::fmt::Debug,
    pending: bool,
    button: egui::Button<'_>,
) -> bool {
    let clicked = ui.add_enabled(!pending, button).clicked();
    if pending {
        working(ui, id_salt, None);
    }
    clicked && !pending
}

/// What a status line says: the kit's tone set. Every tone draws its glyph, and the glyph is never
/// drawn without words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tone {
    /// It worked.
    Ok,
    /// A completed outcome.
    Success,
    /// Something to know.
    Info,
    /// Something new.
    Feature,
    /// Needs attention.
    Warn,
    /// Failed.
    Error,
}

impl Tone {
    /// Every tone.
    pub const ALL: [Self; 6] = [
        Self::Ok,
        Self::Success,
        Self::Info,
        Self::Feature,
        Self::Warn,
        Self::Error,
    ];

    /// The house glyph: `✓` ok and success, `→` info, `✦` feature, `⚠` warn, `✗` error.
    #[must_use]
    pub fn glyph(self) -> char {
        match self {
            Self::Ok | Self::Success => '✓',
            Self::Info => '→',
            Self::Feature => '✦',
            Self::Warn => '⚠',
            Self::Error => '✗',
        }
    }

    /// The tone's name, the words used when a caller gives none.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Success => "success",
            Self::Info => "info",
            Self::Feature => "feature",
            Self::Warn => "warning",
            Self::Error => "error",
        }
    }

    /// The tone's color in `tokens`.
    #[must_use]
    pub fn color(self, tokens: &crate::theme::ThemeTokens) -> egui::Color32 {
        match self {
            Self::Ok | Self::Success => tokens.accents.ok,
            Self::Info => tokens.accents.log_info,
            Self::Feature => tokens.text,
            Self::Warn => tokens.warn,
            Self::Error => tokens.accents.error_text,
        }
    }
}

/// The status line for `tone`: its glyph, a space and `text` (the tone's name when `text` is
/// blank), so the color is never the only signal.
#[must_use]
pub fn tone_text(tone: Tone, text: &str) -> String {
    let words = text.trim();
    let words = if words.is_empty() { tone.name() } else { words };
    format!("{} {words}", tone.glyph())
}

/// Draws [`tone_text`] in the tone's color.
pub fn tone_label(ui: &mut egui::Ui, tone: Tone, text: &str) -> egui::Response {
    let color = tone.color(&crate::theme::ui_tokens(ui.ctx()));
    ui.colored_label(color, tone_text(tone, text))
}

#[cfg(test)]
mod tests;
