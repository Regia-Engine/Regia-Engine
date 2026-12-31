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
//!   [`TOOLTIP_WARM_SECS`] of the last one shows at once.
//! - **Menus and popups fade out** the same way (ADR-12877): egui drops a closed area's shapes, so
//!   [`fade_overlays`] keeps a copy of each open menu's and popup's (`Foreground` layer) shapes
//!   from its last pass and, when it closes from the pointer, repaints that copy on its own
//!   paint-only layer ([`closing_layer`]: never hit-tested) from the opacity it last drew at (full,
//!   or less when it closed during its fade-in) down to 0 at the rate of [`OVERLAY_FADE_SECS`] for a
//!   full fade. One closed from the keyboard, by an agent or a program, or under reduced
//!   motion disappears at once; so do windows (large shape lists) and tooltips (a neighbour shows at
//!   once). A reopened menu drops its fading copy. [`overlay_status`] reports what is open and
//!   closing, with the region each one covers ([`BackdropRegion`]).
//! - **Backdrop blur** (ADR-12879, `appearance.overlay_blur`, off by default): overlays show the
//!   editor behind them blurred through a translucent fill; [`fade_overlays`] marks them and the
//!   editor's renderer draws the blur ([`crate::overlay_backdrop`]). Off under reduced motion.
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
//! `appearance.reduced_motion`, `appearance.density`, `appearance.tooltip_delay` and
//! `appearance.overlay_blur` (agent:
//! `editor.prefs_set`; guide `book/agents/editor-motion.md`).

use std::collections::HashMap;
use std::hash::Hash;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
use regia_style::metrics::ThemeMetrics;

use crate::editor_prefs::EditorPreferences;

/// The preference that stops every loop and fade.
pub const REDUCED_MOTION_PREF: &str = "appearance.reduced_motion";
/// The preference naming the control density ([`Density`]).
pub const DENSITY_PREF: &str = "appearance.density";
/// The values of [`DENSITY_PREF`].
pub const DENSITY_CHOICES: &[&str] = &["compact", "comfortable"];
/// The preference naming how long the pointer rests on a control before its tooltip shows
/// ([`TooltipDelay`]).
pub const TOOLTIP_DELAY_PREF: &str = "appearance.tooltip_delay";
/// The values of [`TOOLTIP_DELAY_PREF`].
pub const TOOLTIP_DELAY_CHOICES: &[&str] = &["short", "normal", "long", "off"];

/// How long an overlay fades in, seconds (the kit's `motion.fade`, linear).
pub const OVERLAY_FADE_SECS: f64 = 0.1;
/// How soon after a pointer press or release an overlay that appears counts as opened by the
/// pointer, seconds. Later (or with no pointer input at all) it was opened by a program or an
/// agent, and appears without a fade.
pub const POINTER_OPEN_SECS: f64 = 0.5;
/// How long pending work waits before its spinner or "Working…" text shows, seconds (the kit's
/// `interaction.loadingDelay`).
pub const LOADING_DELAY_SECS: f64 = 0.3;
/// The first tooltip's delay at the default [`TooltipDelay::Normal`], seconds (the kit's
/// `interaction.tooltipDelay`).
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
pub const PROGRESS_HEIGHT: f32 = ThemeMetrics::brand_default().progress_height;
/// The smallest text size at text scale 1, points (BRAND-GUIDE 8.5 "minimum anywhere").
pub const MIN_TEXT_POINTS: f32 = ThemeMetrics::brand_default().min_text_points;
/// The smallest control height, points: the editor's floor for every click target (WCAG 2.2
/// target size minimum).
pub const MIN_TARGET_POINTS: f32 = 24.0;
/// The most shapes a closing overlay may have and still fade out; a larger one (a big popup)
/// disappears at once, so the per-pass copy stays small.
pub const MAX_FADE_OUT_SHAPES: usize = 4096;
/// The blur radius (Gaussian sigma) behind an overlay, points, reported with each
/// [`BackdropRegion`] and drawn when the backdrop blur is on.
pub const BACKDROP_BLUR_POINTS: f32 = ThemeMetrics::brand_default().backdrop_blur_points;
/// Below this opacity a fading-out copy is invisible (under half of one 8-bit alpha step) and is
/// dropped.
const INVISIBLE_OPACITY: f32 = 0.5 / 255.0;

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

/// How long the pointer rests on a control before its tooltip shows (the preference
/// [`TOOLTIP_DELAY_PREF`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TooltipDelay {
    /// 0.25 s.
    Short,
    /// [`TOOLTIP_DELAY_SECS`] (0.5 s), the default.
    #[default]
    Normal,
    /// 1.5 s.
    Long,
    /// No hover tooltips. Tooltips a program or an agent opens still show.
    Off,
}

impl TooltipDelay {
    /// The preference value: `short`, `normal`, `long` or `off`.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Short => "short",
            Self::Normal => "normal",
            Self::Long => "long",
            Self::Off => "off",
        }
    }

    /// The delay a preference value names.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "short" => Some(Self::Short),
            "normal" => Some(Self::Normal),
            "long" => Some(Self::Long),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// egui's `tooltip_delay`, seconds. `Off` is infinite: egui waits that long after the last
    /// pointer movement, so a hover never reaches it (and an infinite repaint request is ignored).
    #[must_use]
    pub fn secs(self) -> f32 {
        match self {
            Self::Short => 0.25,
            Self::Normal => TOOLTIP_DELAY_SECS,
            Self::Long => 1.5,
            Self::Off => f32::INFINITY,
        }
    }

    /// egui's `tooltip_grace_time`, seconds: [`TOOLTIP_WARM_SECS`], or 0 when tooltips are off
    /// (the grace period would otherwise skip the delay right after a tooltip a program opened).
    #[must_use]
    pub fn grace_secs(self) -> f32 {
        match self {
            Self::Off => 0.0,
            _ => TOOLTIP_WARM_SECS as f32,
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
    /// How long the pointer rests before a tooltip shows.
    pub tooltip_delay: TooltipDelay,
    /// `appearance.overlay_blur`: overlays blur what is behind them (not under reduced motion;
    /// [`crate::overlay_backdrop`]).
    pub overlay_blur: bool,
}

impl Default for MotionSettings {
    fn default() -> Self {
        Self {
            reduced_motion: false,
            density: Density::Compact,
            text_scale: 1.0,
            tooltip_delay: TooltipDelay::Normal,
            overlay_blur: false,
        }
    }
}

impl MotionSettings {
    /// The settings `prefs` hold, on an OS that reports nothing.
    #[must_use]
    pub fn from_prefs(prefs: &EditorPreferences) -> Self {
        Self::resolve(prefs, &regia_platform::OsAccessibilitySettings::default())
    }

    /// The settings in force: `prefs`, with the OS reduced motion and text size in place of the
    /// unset ones ([`crate::os_accessibility`]).
    #[must_use]
    pub fn resolve(prefs: &EditorPreferences, os: &regia_platform::OsAccessibilitySettings) -> Self {
        let scale = crate::os_accessibility::text_scale(prefs, os) as f32;
        Self {
            reduced_motion: crate::os_accessibility::reduced_motion(prefs, os),
            density: Density::from_key(&prefs.text(DENSITY_PREF)).unwrap_or_default(),
            text_scale: if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            },
            tooltip_delay: TooltipDelay::from_key(&prefs.text(TOOLTIP_DELAY_PREF)).unwrap_or_default(),
            overlay_blur: prefs.bool(crate::overlay_backdrop::OVERLAY_BLUR_PREF),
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

/// Whether `style` already follows `settings` and the active theme's metric tokens.
fn style_follows(style: &egui::Style, settings: &MotionSettings, metrics: &ThemeMetrics) -> bool {
    let min_text = metrics.min_text_points * settings.text_scale.clamp(0.5, 4.0);
    let target = match settings.density {
        Density::Compact => metrics.target_compact,
        Density::Comfortable => metrics.target_comfortable,
    };
    style.animation_time == 0.0
        && style.spacing.interact_size.y == target
        && style.interaction.tooltip_delay == settings.tooltip_delay.secs()
        && style.interaction.tooltip_grace_time == settings.tooltip_delay.grace_secs()
        && style
            .text_styles
            .values()
            .all(|font| font.size >= min_text - 1e-3)
}

/// Gives every egui style of `ctx` the motion and density rules: no state-change animation
/// (`animation_time` 0), controls sized by the theme's density target tokens, every text style at
/// least the theme's minimum text token times text scale, the preferred tooltip delay with the
/// kit's warm-up, and no scroll animation under reduced motion. Stores `settings` for [`settings`].
pub fn apply_style(ctx: &egui::Context, settings: MotionSettings) {
    let metrics = crate::theme::ui_tokens(ctx).metrics;
    let min_text = metrics.min_text_points * settings.text_scale.clamp(0.5, 4.0);
    let target = match settings.density {
        Density::Compact => metrics.target_compact,
        Density::Comfortable => metrics.target_comfortable,
    };
    ctx.all_styles_mut(|style| {
        style.animation_time = 0.0;
        style.spacing.interact_size.y = target;
        for font in style.text_styles.values_mut() {
            if font.size < min_text {
                font.size = min_text;
            }
        }
        style.interaction.tooltip_delay = settings.tooltip_delay.secs();
        style.interaction.tooltip_grace_time = settings.tooltip_delay.grace_secs();
        style.scroll_animation = if settings.reduced_motion {
            egui::style::ScrollAnimation::none()
        } else {
            egui::style::ScrollAnimation::default()
        };
    });
    ctx.data_mut(|d| d.insert_temp(settings_key(), settings));
}

/// Applies the world's preferences and OS settings to `ctx` when they changed or the style drifted from them (a
/// text-scale change, a theme switch), and mirrors them in the [`MotionSettings`] resource.
pub fn sync(ctx: &egui::Context, world: &mut World) {
    let os = crate::os_accessibility::current(world);
    let wanted = match world.get_resource::<EditorPreferences>() {
        Some(prefs) => MotionSettings::resolve(prefs, &os),
        None => MotionSettings::resolve(&EditorPreferences::default(), &os),
    };
    let metrics = crate::theme::tokens(world).metrics;
    let stored: Option<MotionSettings> = ctx.data(|d| d.get_temp(settings_key()));
    if stored != Some(wanted) || !style_follows(&ctx.global_style(), &wanted, &metrics) {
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

/// The fade state of the overlays: when each open one appeared and whether it fades in, and when
/// each fading-out menu or popup closed.
#[derive(Clone, Debug, Default)]
pub struct OverlayFades {
    open: HashMap<egui::LayerId, Opening>,
    closing: HashMap<egui::LayerId, f64>,
    modality: Modality,
    last_pointer_click: Option<f64>,
    last_tooltip_closed: Option<f64>,
    /// The time of the previous [`Self::step`]: the pass a closing overlay last drew in.
    last_step: Option<f64>,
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

/// The opacity of a closing menu or popup `age` seconds after it closed: linear from 1 to 0 over
/// [`OVERLAY_FADE_SECS`] (the fade-in reversed).
#[must_use]
pub fn fade_out_opacity(age: f64) -> f32 {
    if age.is_nan() {
        return 0.0;
    }
    1.0 - fade_opacity(age)
}

/// Whether `layer` is an overlay: a window, popup, menu or tooltip.
#[must_use]
pub fn is_overlay(layer: egui::LayerId) -> bool {
    matches!(
        layer.order,
        egui::Order::Middle | egui::Order::Foreground | egui::Order::Tooltip
    )
}

/// Whether `layer` fades out when it closes from the pointer: menus and popups (egui's
/// `Foreground` layers). Windows close at once (their shape lists can be large, and a copy is
/// kept every pass to fade one out) and so do tooltips (the next one shows at once).
#[must_use]
pub fn fades_out(layer: egui::LayerId) -> bool {
    layer.order == egui::Order::Foreground
}

/// The paint-only layer a closing `layer`'s last shapes fade out on. egui draws it after the
/// open layers of the same order and never hit-tests it (it is no area), so the fading copy
/// takes no clicks or hovers.
#[must_use]
pub fn closing_layer(layer: egui::LayerId) -> egui::LayerId {
    egui::LayerId::new(layer.order, layer.id.with("regia_editor::brand_motion::closing"))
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

    /// Every open overlay with its opacity at `now` (1 when it does not fade), ordered by layer.
    #[must_use]
    pub fn open_opacities(&self, now: f64) -> Vec<(egui::LayerId, f32)> {
        let mut out: Vec<(egui::LayerId, f32)> = self
            .open
            .iter()
            .map(|(layer, o)| (*layer, if o.fades { fade_opacity(now - o.at) } else { 1.0 }))
            .collect();
        out.sort_by_key(|(layer, _)| (layer.order, layer.id.value()));
        out
    }

    /// Every closed menu or popup still fading out at `now`, with its opacity, ordered by layer.
    #[must_use]
    pub fn closing_opacities(&self, now: f64) -> Vec<(egui::LayerId, f32)> {
        let mut out: Vec<(egui::LayerId, f32)> = self
            .closing
            .iter()
            .map(|(layer, at)| (*layer, fade_out_opacity(now - at)))
            .filter(|(_, opacity)| *opacity >= INVISIBLE_OPACITY)
            .collect();
        out.sort_by_key(|(layer, _)| (layer.order, layer.id.value()));
        out
    }

    /// Stops `layer`'s fade-out (its shapes are not known, so nothing could draw it).
    pub fn cancel_closing(&mut self, layer: egui::LayerId) {
        self.closing.remove(&layer);
    }

    /// One pass at time `now` (seconds, the input clock): reads the pass's input `events`, forgets
    /// the overlays that no longer draw (a menu or popup closed by the pointer starts fading out,
    /// see [`Self::closing_opacities`]), records the ones in `drawn` that just appeared, and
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
        let pointer = self.modality == Modality::Pointer;
        let clicked = self
            .last_pointer_click
            .is_some_and(|at| now - at <= POINTER_OPEN_SECS);
        // A fade-out ends when it is invisible, when its overlay draws again (it reopened and
        // follows the fade-in rule), or when reduced motion is switched on.
        self.closing.retain(|layer, at| {
            !reduced_motion && !drawn.contains(layer) && fade_out_opacity(now - *at) >= INVISIBLE_OPACITY
        });
        let mut closed: Vec<egui::LayerId> = self
            .open
            .keys()
            .filter(|layer| !drawn.contains(layer))
            .copied()
            .collect();
        closed.sort_by_key(|layer| (layer.order, layer.id.value()));
        let previous = self.last_step.unwrap_or(now);
        self.last_step = Some(now);
        for layer in closed {
            let opening = self.open.remove(&layer);
            let opened = opening.map_or(now, |o| o.at);
            // The opacity it last drew at: below 1 when it closed during its own fade-in.
            let shown = match opening {
                Some(o) if o.fades => fade_opacity(previous - o.at),
                _ => 1.0,
            };
            if layer.order == egui::Order::Tooltip {
                self.last_tooltip_closed = Some(now);
            }
            // Closed by a press or release made while it was open (clicking an item or outside
            // the menu), not by a key, an agent or a program: the menu fades out. The click that
            // opened it does not count.
            let closed_by_click = self
                .last_pointer_click
                .is_some_and(|at| at > opened && now - at <= POINTER_OPEN_SECS);
            if fades_out(layer) && !first && !reduced_motion && pointer && closed_by_click {
                // The fade-out starts at the opacity last shown: its clock is set back by the time
                // the full fade-out takes to get from 1 down to `shown`.
                let start = now - f64::from(1.0 - shown) * OVERLAY_FADE_SECS;
                self.closing.insert(layer, start);
            }
        }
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

fn paint_key() -> egui::Id {
    egui::Id::new("regia_editor::brand_motion::fade_out_paint")
}

/// A menu's or popup's shapes from one pass, in global coordinates.
#[derive(Clone, Debug, Default)]
struct LayerCopy {
    shapes: Vec<egui::epaint::ClippedShape>,
    rect: Option<egui::Rect>,
}

/// The shapes [`fade_overlays`] repaints for closing menus: the last pass's copy of each open one
/// and the frozen copy of each closing one.
#[derive(Clone, Debug, Default)]
struct FadeOutPaint {
    last: HashMap<egui::LayerId, LayerCopy>,
    closing: HashMap<egui::LayerId, LayerCopy>,
}

/// The area rectangle of `layer` in global coordinates, if egui knows the area.
fn global_rect(ctx: &egui::Context, layer: egui::LayerId) -> Option<egui::Rect> {
    let rect = ctx.memory(|m| m.area_rect(layer.id))?;
    Some(match ctx.layer_transform_to_global(layer) {
        Some(transform) => transform.mul_rect(rect),
        None => rect,
    })
}

/// Copies `layer`'s shapes painted so far this pass into `copy`, in global coordinates (a fading
/// copy is painted on its own layer, which has no transform). Paint callbacks are left out: they
/// draw outside egui's shapes and cannot be faded. Returns false (and leaves `copy` empty) when the
/// layer has more than [`MAX_FADE_OUT_SHAPES`] shapes.
fn copy_layer(ctx: &egui::Context, layer: egui::LayerId, copy: &mut LayerCopy) -> bool {
    copy.shapes.clear();
    copy.rect = global_rect(ctx, layer);
    let transform = ctx.layer_transform_to_global(layer);
    ctx.graphics(|g| {
        let Some(list) = g.get(layer) else {
            return false;
        };
        if list.next_idx().0 > MAX_FADE_OUT_SHAPES {
            return false;
        }
        copy.shapes.extend(
            list.all_entries()
                .filter(|clipped| !matches!(clipped.shape, egui::Shape::Callback(_)))
                .cloned(),
        );
        if let Some(transform) = transform {
            for clipped in &mut copy.shapes {
                clipped.transform(transform);
            }
        }
        true
    })
}

/// Fades in the overlays that just opened from the pointer and fades out the menus and popups that
/// just closed from it (see the module docs). Call once per pass after everything else drew;
/// overlays painted later in the pass are not faded. The cost is one copy of each open menu's
/// shapes per pass (at most [`MAX_FADE_OUT_SHAPES`] each) and the repaint of each closing one.
pub fn fade_overlays(ctx: &egui::Context) {
    let _span = tracing::trace_span!("brand_motion::fade_overlays").entered();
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

    let mut paint: FadeOutPaint = ctx.data_mut(|d| std::mem::take(d.get_temp_mut_or_default(paint_key())));
    // The overlays that just started fading out take their last copy; one with no copy (it never
    // drew a full pass, or it was too large) closes at once.
    let closing = fades.closing_opacities(now);
    paint
        .closing
        .retain(|layer, _| closing.iter().any(|(l, _)| l == layer));
    for (layer, _) in &closing {
        if !paint.closing.contains_key(layer) {
            match paint.last.remove(layer) {
                Some(copy) if !copy.shapes.is_empty() => {
                    paint.closing.insert(*layer, copy);
                }
                _ => fades.cancel_closing(*layer),
            }
        }
    }
    paint.last.retain(|layer, _| drawn.contains(layer));
    // The backdrop blur: translucent fills now, so the closing copies taken below keep them, and
    // markers once the opacities are known. Only the main window's pass draws it.
    let blur = settings.overlay_blur
        && !settings.reduced_motion
        && crate::overlay_backdrop::supported(ctx)
        && ctx.viewport_id() == egui::ViewportId::ROOT;
    let mut blurred: Vec<egui::LayerId> = Vec::new();
    let mut blur_radii = (egui::CornerRadius::ZERO, egui::CornerRadius::ZERO);
    if blur {
        let (window_fill, window_radius, menu_radius) = {
            let style = ctx.global_style();
            (
                style.visuals.window_fill,
                style.visuals.window_corner_radius,
                style.visuals.menu_corner_radius,
            )
        };
        blur_radii = (window_radius, menu_radius);
        let token_metrics = crate::theme::ui_tokens(ctx).metrics;
        let [r, g, b, _] = window_fill.to_srgba_unmultiplied();
        let frosted = egui::Color32::from_rgba_unmultiplied(r, g, b, token_metrics.frosted_alpha);
        // An overlay without a known area (no rect to blur) keeps its opaque fill.
        blurred.extend(
            drawn
                .iter()
                .copied()
                .filter(|layer| ctx.memory(|m| m.area_rect(layer.id)).is_some())
                .take(crate::overlay_backdrop::MAX_BACKDROPS),
        );
        ctx.graphics_mut(|g| {
            for layer in &blurred {
                if let Some(list) = g.get_mut(*layer) {
                    crate::overlay_backdrop::frost_layer(list, window_fill, frosted);
                }
            }
        });
    }
    if !settings.reduced_motion {
        for layer in drawn.iter().filter(|l| fades_out(**l)) {
            let copy = paint.last.entry(*layer).or_default();
            if !copy_layer(ctx, *layer, copy) {
                paint.last.remove(layer);
            }
        }
    } else {
        paint.last.clear();
    }

    let mut animating = false;
    for (layer, opacity) in &opacities {
        if *opacity < 1.0 {
            animating = true;
            ctx.graphics_mut(|g| {
                if let Some(list) = g.get_mut(*layer) {
                    multiply_list(list, *opacity);
                }
            });
        }
    }
    let blur_points = crate::theme::ui_tokens(ctx).metrics.backdrop_blur_points;
    let marker = |layer: egui::LayerId, opacity: f32| {
        // Pane toolbars share the windows' order but draw the menu frame.
        let radius =
            if layer.order == egui::Order::Middle && !crate::viewport_overlays::is_pane_layer(ctx, layer) {
                blur_radii.0
            } else {
                blur_radii.1
            };
        crate::overlay_backdrop::BackdropMarker {
            opacity,
            blur_points,
            corner_radius: [radius.nw, radius.ne, radius.se, radius.sw].map(f32::from),
        }
    };
    for (layer, opacity) in opacities.iter().filter(|(l, _)| blurred.contains(l)) {
        // The area rect in the layer's own coordinates: the layer's transform moves it with the
        // shapes when egui flattens the layers.
        let Some(rect) = ctx.memory(|m| m.area_rect(layer.id)) else {
            continue;
        };
        let shape = crate::overlay_backdrop::marker_shape(rect, marker(*layer, *opacity));
        ctx.graphics_mut(|g| {
            if let Some(list) = g.get_mut(*layer) {
                crate::overlay_backdrop::insert_front(list, rect, shape);
            }
        });
    }
    let mut closing_blurs = crate::overlay_backdrop::MAX_BACKDROPS.saturating_sub(blurred.len());
    for (layer, opacity) in fades.closing_opacities(now) {
        let Some(copy) = paint.closing.get(&layer) else {
            continue;
        };
        animating = true;
        let backdrop = match copy.rect {
            Some(rect) if blur && closing_blurs > 0 => {
                closing_blurs -= 1;
                Some((
                    rect,
                    crate::overlay_backdrop::marker_shape(rect, marker(layer, opacity)),
                ))
            }
            _ => None,
        };
        ctx.graphics_mut(|g| {
            let list = g.entry(closing_layer(layer));
            if let Some((rect, shape)) = backdrop {
                list.add(rect, shape);
            }
            let start = list.next_idx().0;
            for clipped in &copy.shapes {
                list.add(clipped.clip_rect, clipped.shape.clone());
            }
            for index in start..list.next_idx().0 {
                list.mutate_shape(egui::layers::ShapeIdx(index), |clipped| {
                    egui::epaint::shape_transform::adjust_colors(&mut clipped.shape, move |color| {
                        if *color != egui::Color32::PLACEHOLDER {
                            *color = color.gamma_multiply(opacity);
                        }
                    });
                });
            }
        });
    }
    let rects: HashMap<egui::LayerId, egui::Rect> = drawn
        .iter()
        .filter_map(|layer| global_rect(ctx, *layer).map(|rect| (*layer, rect)))
        .chain(
            paint
                .closing
                .iter()
                .filter_map(|(layer, copy)| copy.rect.map(|rect| (*layer, rect))),
        )
        .collect();
    let mut status =
        OverlayMotionStatus::from_fades(&fades, now, settings.reduced_motion, blur_points, &rects);
    status.backdrop_blur = blur;
    status.backdrops_drawn = crate::overlay_backdrop::drawn(ctx);
    ctx.data_mut(|d| {
        // Written in place: `insert_temp` boxes a new value every pass, an allocation per idle frame.
        *d.get_temp_mut_or_default::<OverlayFades>(fades_key()) = fades;
        *d.get_temp_mut_or_default::<FadeOutPaint>(paint_key()) = paint;
        *d.get_temp_mut_or_default::<OverlayMotionStatus>(status_key()) = status;
    });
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

fn status_key() -> egui::Id {
    egui::Id::new("regia_editor::brand_motion::status")
}

/// One open or closing overlay in [`OverlayMotionStatus`].
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayState {
    /// The layer's id (egui's `Id` value), stable while the overlay exists.
    pub layer: u64,
    /// `window`, `popup` (menus and popups) or `tooltip`.
    pub kind: &'static str,
    /// The opacity this pass: below 1 while fading in or out.
    pub opacity: f32,
    /// Whether it is fading in (open) or out (closing) this pass.
    pub fading: bool,
}

/// The screen region an overlay covers, where the backdrop blur applies when it is on, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BackdropRegion {
    /// The overlay's layer id (as in [`OverlayState::layer`]).
    pub layer: u64,
    /// Left, top, right and bottom, points, in global coordinates.
    pub rect: [f32; 4],
    /// The overlay's opacity this pass (its blur fades with it).
    pub opacity: f32,
    /// The blur radius, points: the theme's `backdrop_blur_points`, 0 under reduced motion.
    pub blur_points: f32,
}

/// What [`fade_overlays`] did on the last pass: the overlays open and fading out, and the regions
/// a backdrop blur would cover. A world resource the editor publishes ([`publish_status`]); agent:
/// `editor.overlay_motion`.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct OverlayMotionStatus {
    /// Reduced motion was on.
    pub reduced_motion: bool,
    /// How the person last drove the editor.
    pub modality: Modality,
    /// The open overlays, ordered by layer.
    pub open: Vec<OverlayState>,
    /// The closed menus and popups still fading out, ordered by layer.
    pub closing: Vec<OverlayState>,
    /// The regions of the open and closing overlays whose area is known, ordered as `open` then
    /// `closing`.
    pub backdrops: Vec<BackdropRegion>,
    /// The input time of the pass, seconds.
    pub time: f64,
    /// The backdrop blur was on for the pass: `appearance.overlay_blur` set, reduced motion off,
    /// and a renderer that can draw it ([`crate::overlay_backdrop`]).
    pub backdrop_blur: bool,
    /// How many overlays the last present blurred.
    pub backdrops_drawn: usize,
}

/// The wire name of an overlay layer's order.
fn overlay_kind(layer: egui::LayerId) -> &'static str {
    match layer.order {
        egui::Order::Middle => "window",
        egui::Order::Tooltip => "tooltip",
        _ => "popup",
    }
}

impl OverlayMotionStatus {
    fn from_fades(
        fades: &OverlayFades,
        now: f64,
        reduced_motion: bool,
        theme_blur_points: f32,
        rects: &HashMap<egui::LayerId, egui::Rect>,
    ) -> Self {
        let state = |(layer, opacity): (egui::LayerId, f32), fading: bool| OverlayState {
            layer: layer.id.value(),
            kind: overlay_kind(layer),
            opacity,
            fading,
        };
        let open_list = fades.open_opacities(now);
        let closing_list = fades.closing_opacities(now);
        let blur_points = if reduced_motion { 0.0 } else { theme_blur_points };
        let backdrops = open_list
            .iter()
            .chain(closing_list.iter())
            .filter_map(|(layer, opacity)| {
                rects.get(layer).map(|r| BackdropRegion {
                    layer: layer.id.value(),
                    rect: [r.min.x, r.min.y, r.max.x, r.max.y],
                    opacity: *opacity,
                    blur_points,
                })
            })
            .collect();
        Self {
            reduced_motion,
            modality: fades.modality(),
            open: open_list.iter().map(|o| state(*o, o.1 < 1.0)).collect(),
            closing: closing_list.iter().map(|c| state(*c, true)).collect(),
            backdrops,
            time: now,
            backdrop_blur: false,
            backdrops_drawn: 0,
        }
    }

    /// The status as the agent reports it (`editor.overlay_motion`).
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let state = |s: &OverlayState| serde_json::json!({ "layer": s.layer, "kind": s.kind, "opacity": s.opacity, "fading": s.fading });
        serde_json::json!({
            "reduced_motion": self.reduced_motion,
            "modality": self.modality.key(),
            "fade_ms": millis(OVERLAY_FADE_SECS),
            "open": self.open.iter().map(state).collect::<Vec<_>>(),
            "closing": self.closing.iter().map(state).collect::<Vec<_>>(),
            "backdrops": self.backdrops.iter().map(|b| serde_json::json!({
                "layer": b.layer,
                "rect": b.rect,
                "opacity": b.opacity,
                "blur_points": b.blur_points,
            })).collect::<Vec<_>>(),
            "backdrop_blur": self.backdrop_blur,
            "backdrop_blur_drawn": self.backdrops_drawn > 0,
            "backdrops_drawn": self.backdrops_drawn,
            "time": self.time,
        })
    }
}

/// What [`fade_overlays`] did on `ctx`'s last pass (empty before the first).
#[must_use]
pub fn overlay_status(ctx: &egui::Context) -> OverlayMotionStatus {
    ctx.data(|d| d.get_temp(status_key())).unwrap_or_default()
}

/// Mirrors [`overlay_status`] in the world's [`OverlayMotionStatus`] resource (call after
/// [`fade_overlays`]); the status carries the pass time, so it is rewritten every pass.
pub fn publish_status(ctx: &egui::Context, world: &mut World) {
    let status = overlay_status(ctx);
    if world.get_resource::<OverlayMotionStatus>() != Some(&status) {
        world.insert_resource(status);
    }
}

/// `editor.overlay_motion`: the last pass's overlay fades and backdrop regions.
fn overlay_motion(world: &mut World, _params: &serde_json::Value) -> Result<serde_json::Value, RpcError> {
    let status = world
        .get_resource::<OverlayMotionStatus>()
        .cloned()
        .unwrap_or_else(|| OverlayMotionStatus {
            reduced_motion: world
                .get_resource::<MotionSettings>()
                .is_some_and(|s| s.reduced_motion),
            ..OverlayMotionStatus::default()
        });
    Ok(status.to_json())
}

/// The motion layer's agent methods (registered in [`crate::agent_ext::all_methods`]).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.overlay_motion",
            tool: "overlay_motion",
            description: "The editor's overlay fades on the last UI pass (ADR-12877): the reduced-motion \
                setting, the input modality (pointer or keyboard), the fade length, each open overlay \
                (window, popup or tooltip) with its opacity and whether it is fading in, each closed menu \
                or popup still fading out, and the screen region of each one with its blur radius. \
                backdrop_blur is whether the backdrop blur was on for the pass (ADR-12879: the \
                appearance.overlay_blur preference, off under reduced motion and without a renderer \
                that can draw it); backdrop_blur_drawn and backdrops_drawn say whether and how many \
                overlays the last present blurred. Menus and popups closed with the pointer fade out \
                over fade_ms; keyboard, agent and program closes and reduced motion are instant. \
                Read-only; no refusals.",
            params: &[],
            result: "{ reduced_motion, modality, fade_ms, open: [{ layer, kind, opacity, fading }], \
                closing: [{ layer, kind, opacity, fading }], backdrops: [{ layer, rect, opacity, \
                blur_points }], backdrop_blur, backdrop_blur_drawn, backdrops_drawn, time }",
            mutating: false,
            permission: Permission::Read,
        },
        overlay_motion as crate::viewport_agent::Handler,
    )]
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
