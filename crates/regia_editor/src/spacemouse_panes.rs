// SPDX-License-Identifier: MPL-2.0
//! The SpaceMouse in the editor's 2D panes and its fly camera (`docs/specs/29-spacemouse.md`
//! § 2.3, ADR-7235). The 3D viewports already navigate in Orbit mode through
//! [`crate::viewport::spacemouse_step`]; this module adds the other modes the editor has panes for:
//!
//! - **View2D** for the curve editors (the animation clip curves and the sequence curve panel):
//!   the cap pans the canvas by a share of the visible extent per axis and zooms both axes.
//! - **Timeline** for the clip timeline: twisting the cap scrubs the playhead by a share of the
//!   visible span, push and pull zoom the time axis about the playhead.
//! - **Fly** for the perspective viewports while the fly chord (right mouse button) is held, or
//!   always when [`SpaceMouseFly::on`] is set: the camera moves with the cap at the fly speed and
//!   turns about the eye.
//!
//! Every pane calls the one shared [`nav::step`] (§ 2.4) with the user's overrides and the
//! plugin's toggles, as the 3D viewport does. The device's `view.fit_selection` and `view.home`
//! buttons (§ 2.5) fit the hovered 2D pane to its content (the clip, or the curve). A pane navigates only while the pointer is over it
//! and egui does not want keyboard input (a text field or a modal with keyboard focus). The panels
//! that own the panes publish this frame's device state into the egui context
//! ([`PaneNav::publish`]) so that widgets without world access can read it.
//!
//! Agent surface: `editor.spacemouse_panes` (`book/agents/spacemouse.md`). Drive it end to end
//! with `input.spacemouse_inject`.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec3;
use regia_ecs::ecs::message::{MessageCursor, Messages};
use regia_ecs::prelude::*;
use regia_input::SpaceMouseConfig;
use serde_json::{Value, json};

use crate::anim::view2d::View2d;
// Through the editor's seam, not `regia_input::spacemouse`: that module does not exist on Android,
// and the Android workspace check compiles this crate (ADR-10356, ADR-10910).
use crate::spacemouse::{
    NavContext, NavDelta, SpaceMouseAction, SpaceMouseNav, SpaceMouseState, actions, nav,
};
use crate::viewport::EditorCamera;
use crate::viewport_agent::Handler;

/// The egui temp-data key the panels publish [`PaneNav`] under.
const PANE_NAV_KEY: &str = "regia_editor.spacemouse_pane_nav";

/// Minimum zoom scale enforced on node-graph canvases (matching `egui_snarl`'s default).
pub const GRAPH_MIN_SCALE: f32 = 0.2;

/// Maximum zoom scale enforced on node-graph canvases (matching `egui_snarl`'s default).
pub const GRAPH_MAX_SCALE: f32 = 2.0;

/// The egui temp-data key storing a graph canvas's last screen rectangle.
const GRAPH_RECT_KEY: &str = "regia_editor.spacemouse_graph_rect";

/// The egui temp-data key tracking the last frame each canvas consumed SpaceMouse motion.
const CANVAS_FRAME_KEY: &str = "regia_editor.spacemouse_canvas_frame";

/// The egui temp-data key listing finite 2D canvas rects drawn in the current or previous frame,
/// so the 3D viewport does not also orbit/fly when the pointer rests over a 2D graph or designer
/// canvas.
const CANVAS_RECTS_KEY: &str = "regia_editor.spacemouse_canvas_rects";

/// Whether the pointer currently rests over a 2D SpaceMouse canvas drawn in the current or
/// previous egui frame.
pub(crate) fn pointer_over_canvas(ctx: &egui::Context) -> bool {
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return false;
    };
    let min_frame = ctx.cumulative_frame_nr().saturating_sub(1);
    let key = egui::Id::new(CANVAS_RECTS_KEY);
    ctx.data(|d| {
        d.get_temp::<Vec<(u64, egui::Rect)>>(key)
            .is_some_and(|rects| rects.iter().any(|&(f, r)| f >= min_frame && r.contains(pos)))
    })
}

/// SpaceMouse fly mode for the perspective viewports (`editor.spacemouse_panes { fly }` and the
/// viewport toolbar). Off by default: the cap orbits, and flies only while the fly chord is held.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpaceMouseFly {
    /// The cap always flies the perspective camera.
    pub on: bool,
}

/// This frame's SpaceMouse input for a pane: the merged device state, the user's overrides and
/// the runtime toggles.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PaneNav {
    /// The device state (injected or read).
    pub state: SpaceMouseState,
    /// The user's sensitivity and invert overrides.
    pub config: SpaceMouseConfig,
    /// Horizon lock and dominant axis.
    pub toggles: SpaceMouseNav,
    /// A `view.fit_selection` or `view.home` button fired this frame (§ 2.5): the hovered 2D
    /// pane fits its content.
    pub fit: bool,
}

/// The SpaceMouse button actions the 2D panes read, collected once per egui frame (egui may run
/// a panel twice in one frame; both passes see the same buttons).
#[derive(Resource, Default)]
struct PaneActions {
    cursor: MessageCursor<SpaceMouseAction>,
    frame: Option<u64>,
    fit: bool,
}

/// Whether a `view.fit_selection` or `view.home` action fired since the last egui frame `frame`.
fn pane_fit(world: &mut World, frame: u64) -> bool {
    let mut pending = world.remove_resource::<PaneActions>().unwrap_or_default();
    if pending.frame != Some(frame) {
        pending.frame = Some(frame);
        pending.fit = false;
        if let Some(messages) = world.get_resource::<Messages<SpaceMouseAction>>() {
            for message in pending.cursor.read(messages) {
                if message.action == actions::FIT_SELECTION || message.action == actions::HOME {
                    pending.fit = true;
                }
            }
        }
    }
    let fit = pending.fit;
    world.insert_resource(pending);
    fit
}

/// The editor's pitch limit, shared with mouse orbit (spec 29 § 5b).
const PITCH_LIMIT: f32 = 1.45;

impl PaneNav {
    /// The input in `world`, or `None` without the SpaceMouse plugin or when disabled.
    #[must_use]
    pub fn read(world: &World) -> Option<Self> {
        let state = *world.get_resource::<SpaceMouseState>()?;
        let config = world
            .get_resource::<regia_input::InputConfig>()
            .map(|c| c.spacemouse)
            .unwrap_or_default();
        if !config.enabled {
            return None;
        }
        Some(Self {
            state,
            config,
            toggles: world.get_resource::<SpaceMouseNav>().copied().unwrap_or_default(),
            fit: false,
        })
    }

    /// True while any axis is off centre or a fit button fired.
    #[must_use]
    pub fn deflected(&self) -> bool {
        self.fit || self.state.axes().iter().any(|v| *v != 0.0)
    }

    /// The shared [`nav::step`] for `ctx` with the overrides and toggles applied.
    #[must_use]
    pub fn step(&self, ctx: NavContext, dt: f32) -> NavDelta {
        nav::step(
            &self.state,
            dt,
            ctx.with_config(&self.config).with_toggles(&self.toggles),
        )
    }

    /// Publishes the input of `world` for this frame's widgets (removes it without a plugin).
    pub fn publish(ctx: &egui::Context, world: &mut World) {
        let id = egui::Id::new(PANE_NAV_KEY);
        let fit = pane_fit(world, ctx.cumulative_frame_nr());
        match Self::read(world) {
            Some(nav) => ctx.data_mut(|d| {
                d.insert_temp(id, Self { fit, ..nav });
            }),
            None => ctx.data_mut(|d| {
                d.remove::<Self>(id);
            }),
        }
    }

    /// The input a panel published this frame.
    #[must_use]
    pub fn published(ctx: &egui::Context) -> Option<Self> {
        ctx.data(|d| d.get_temp::<Self>(egui::Id::new(PANE_NAV_KEY)))
    }
}

/// The published input when `response`'s pane may navigate: the pointer is over it, egui wants
/// no keyboard input, and the cap is deflected.
fn pane_input(ui: &egui::Ui, response: &egui::Response) -> Option<(PaneNav, f32)> {
    if !response.contains_pointer() || ui.ctx().egui_wants_keyboard_input() {
        return None;
    }
    let nav = PaneNav::published(ui.ctx()).filter(PaneNav::deflected)?;
    Some((nav, ui.input(|i| i.stable_dt)))
}

/// Visible value-space width and height of `view`.
fn visible(view: &View2d) -> (f32, f32) {
    (
        view.rect.width() / view.scale.x.max(1e-6),
        view.rect.height() / view.scale.y.max(1e-6),
    )
}

/// The View2D delta for `view`: [`nav::step`] with a visible extent of 1, so `pan` is the share
/// of the visible extent to move (each axis has its own units).
#[must_use]
pub fn view2d_delta(nav: &PaneNav, dt: f32) -> NavDelta {
    nav.step(NavContext::view2d(1.0), dt)
}

/// Applies a View2D delta (from [`view2d_delta`]) to a 2D canvas: pan `Δ = pan · visible extent`
/// per axis, zoom `extent ← extent · zoom` on both axes about the centre (push away = zoom in).
pub fn apply_view2d(view: &mut View2d, delta: &NavDelta) {
    let (width, height) = visible(view);
    view.position.x += delta.pan.x * width;
    view.position.y += delta.pan.y * height;
    if delta.zoom.is_finite() && delta.zoom > 0.0 && delta.zoom != 1.0 {
        view.scale = egui::vec2(
            (view.scale.x / delta.zoom).clamp(0.01, 100_000.0),
            (view.scale.y / delta.zoom).clamp(0.01, 100_000.0),
        );
    }
}

/// What a pane did with this frame's SpaceMouse input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneStep {
    /// The navigation delta it applied.
    pub delta: NavDelta,
    /// A fit button fired over the pane: the caller fits the view to its content.
    pub fit: bool,
}

/// One View2D frame for a canvas widget. Returns what the pane did when it navigated; on
/// [`PaneStep::fit`] the caller fits the view to its content (it knows the bounds).
pub fn view2d_in_widget(ui: &egui::Ui, response: &egui::Response, view: &mut View2d) -> Option<PaneStep> {
    let (nav, dt) = pane_input(ui, response)?;
    let delta = view2d_delta(&nav, dt);
    apply_view2d(view, &delta);
    ui.ctx().request_repaint();
    Some(PaneStep { delta, fit: nav.fit })
}

/// The Timeline delta for a time axis showing `visible_span` seconds.
#[must_use]
pub fn timeline_delta(nav: &PaneNav, visible_span: f32, dt: f32) -> NavDelta {
    nav.step(NavContext::timeline(visible_span), dt)
}

/// Applies a Timeline delta to a time axis drawn by `view` (time on x): the playhead moves by
/// `scrub` seconds, clamped to `0..=duration`; zoom scales the visible span about the playhead.
/// Returns the new playhead.
pub fn apply_timeline_view(view: &mut View2d, playhead: f32, duration: f32, delta: &NavDelta) -> f32 {
    let duration = if duration.is_finite() {
        duration.max(0.0)
    } else {
        0.0
    };
    let base = if playhead.is_finite() { playhead } else { 0.0 };
    let playhead = if delta.scrub.is_finite() {
        (base + delta.scrub).clamp(0.0, duration)
    } else {
        base.clamp(0.0, duration)
    };
    if delta.zoom.is_finite() && delta.zoom > 0.0 && delta.zoom != 1.0 {
        let anchor = view.to_screen(egui::vec2(playhead, view.position.y));
        view.zoom_about(anchor, egui::vec2(1.0 / delta.zoom, 1.0));
    }
    playhead
}

/// One Timeline frame for a time-axis widget. Returns the new playhead when the pane navigated;
/// a fit button fits the whole `0..=duration` into the view.
pub fn timeline_in_widget(
    ui: &egui::Ui,
    response: &egui::Response,
    view: &mut View2d,
    playhead: f32,
    duration: f32,
) -> Option<f32> {
    let (nav, dt) = pane_input(ui, response)?;
    let delta = timeline_delta(&nav, visible(view).0, dt);
    let playhead = apply_timeline_view(view, playhead, duration, &delta);
    if nav.fit {
        let (y, scale_y) = (view.position.y, view.scale.y);
        view.zoom_to_fit([0.0, -1.0, duration.max(0.1), 1.0], 0.04);
        view.position.y = y;
        view.scale.y = scale_y;
    }
    ui.ctx().request_repaint();
    Some(playhead)
}

/// The Fly delta for the editor camera using an explicit fly speed `speed` (for example
/// `ViewportNav::fly_speed`, which includes distance scaling).
#[must_use]
pub fn fly_delta_with_speed(nav: &PaneNav, camera: &EditorCamera, speed: f32, dt: f32) -> NavDelta {
    nav.step(NavContext::fly(speed).with_pitch(camera.pitch), dt)
}

/// The Fly delta for the editor camera: [`nav::step`] in fly mode with the camera's fly speed as
/// the scene scale (so full deflection moves at [`EditorCamera::speed`]) and its pitch.
#[must_use]
pub fn fly_delta(nav: &PaneNav, camera: &EditorCamera, dt: f32) -> NavDelta {
    fly_delta_with_speed(nav, camera, camera.speed, dt)
}

/// Applies a Fly delta to the editor camera: the eye moves by `translate` (view space: x right,
/// y up, z toward the viewer), then the view turns about the eye by `orbit` (yaw, pitch in the
/// camera terms of § 2.4, pitch kept within the editor's ±1.45 rad). The orbit distance is kept,
/// so the target moves with the eye. The editor camera has no roll.
pub fn apply_fly(camera: &mut EditorCamera, delta: &NavDelta) {
    let forward = camera.forward();
    let right = camera.right();
    let up = right.cross(forward).normalize_or_zero();
    let t = delta.translate;
    let eye = camera.eye() + right * t.x + up * t.y - forward * t.z;
    if delta.orbit.x.is_finite() {
        camera.yaw += delta.orbit.x;
    }
    if delta.orbit.y.is_finite() {
        camera.pitch = (camera.pitch + delta.orbit.y).clamp(-PITCH_LIMIT, PITCH_LIMIT);
    }
    let (sin_yaw, cos_yaw) = camera.yaw.sin_cos();
    let (sin_pitch, cos_pitch) = camera.pitch.sin_cos();
    let offset = Vec3::new(cos_pitch * sin_yaw, sin_pitch, cos_pitch * cos_yaw);
    camera.target = eye - offset * camera.distance;
}

/// One Fly frame for the editor camera at effective speed `speed`. Returns the delta it applied.
pub fn fly_step_with_speed(nav: &PaneNav, camera: &mut EditorCamera, speed: f32, dt: f32) -> NavDelta {
    let delta = fly_delta_with_speed(nav, camera, speed, dt);
    apply_fly(camera, &delta);
    delta
}

/// One Fly frame for the editor camera. Returns the delta it applied.
pub fn fly_step(nav: &PaneNav, camera: &mut EditorCamera, dt: f32) -> NavDelta {
    fly_step_with_speed(nav, camera, camera.speed, dt)
}

/// Shared View2D SpaceMouse motion for 2D editor canvases (UI designer and node graphs):
/// center-anchored zoom and screen-space pan derived from [`nav::step`] in `NavMode::View2D`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasMotion {
    /// Screen-space content translation in egui points (`+x` right, `+y` down).
    pub pan: egui::Vec2,
    /// Extent multiplier from [`nav::step`] (`< 1` zooms in, `> 1` zooms out).
    pub zoom: f32,
    /// Screen-space anchor (canvas center) preserved by zoom before panning.
    pub anchor: egui::Pos2,
}

impl CanvasMotion {
    /// No-op motion.
    pub const IDENTITY: Self = Self {
        pan: egui::Vec2::ZERO,
        zoom: 1.0,
        anchor: egui::Pos2::ZERO,
    };

    /// Whether this motion changes pan or zoom.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.pan != egui::Vec2::ZERO || (self.zoom.is_finite() && self.zoom > 0.0 && self.zoom != 1.0)
    }

    /// Computes canvas motion from `PaneNav` over `rect` for step `dt`.
    /// Returns [`Self::IDENTITY`] when disabled, while the Object tool is active, or when `rect`
    /// has non-finite bounds.
    #[must_use]
    pub fn from_pane_nav(nav: &PaneNav, rect: egui::Rect, dt: f32) -> Self {
        if !nav.config.enabled
            || nav.toggles.object_tool
            || !rect.is_finite()
            || rect.width() <= 0.0
            || rect.height() <= 0.0
        {
            return Self::IDENTITY;
        }
        let extent = rect.height().max(1.0);
        let delta = nav.step(NavContext::view2d(extent), dt);
        Self {
            pan: egui::vec2(-delta.pan.x, delta.pan.y),
            zoom: delta.zoom,
            anchor: rect.center(),
        }
    }

    /// Computes canvas motion directly from `world` over `rect` for step `dt`.
    /// Returns [`Self::IDENTITY`] without a SpaceMouse state, when disabled, or while the Object
    /// tool is active.
    #[must_use]
    pub fn from_world(world: &World, rect: egui::Rect, dt: f32) -> Self {
        let Some(nav) = PaneNav::read(world) else {
            return Self::IDENTITY;
        };
        Self::from_pane_nav(&nav, rect, dt)
    }

    /// Reads published SpaceMouse motion for a 2D canvas (`ui_designer` or a node graph) when
    /// hovered and eligible to navigate. Enforces: enabled UI, non-sizing pass, no text focus, no
    /// open popup, no covering modal/layer, object tool off, and at most one application per egui
    /// frame (preventing double-application across repeated passes).
    #[must_use]
    pub fn from_published(
        ui: &egui::Ui,
        canvas_id: egui::Id,
        rect: egui::Rect,
        allow_transformed_sublayer: bool,
    ) -> Option<Self> {
        if ui.is_sizing_pass() || !ui.is_enabled() {
            return None;
        }
        let ctx = ui.ctx();
        let frame = ctx.cumulative_frame_nr();
        if rect.is_finite() && rect.width() > 0.0 && rect.height() > 0.0 {
            let min_frame = frame.saturating_sub(1);
            let rects_key = egui::Id::new(CANVAS_RECTS_KEY);
            ctx.data_mut(|d| {
                let mut rects = d
                    .get_temp::<Vec<(u64, egui::Rect)>>(rects_key)
                    .unwrap_or_default();
                rects.retain(|&(f, _)| f >= min_frame);
                rects.push((frame, rect));
                d.insert_temp(rects_key, rects);
            });
        }
        if ctx.egui_wants_keyboard_input() || ctx.any_popup_open() {
            return None;
        }
        if !canvas_hovered(ui, rect, allow_transformed_sublayer) {
            return None;
        }
        let nav = PaneNav::published(ctx)?;
        if !nav.config.enabled || nav.toggles.object_tool || !nav.deflected() {
            return None;
        }
        let dt = ui.input(|i| i.stable_dt);
        let motion = Self::from_pane_nav(&nav, rect, dt);
        if !motion.is_active() {
            return None;
        }
        let frame_key = egui::Id::new((CANVAS_FRAME_KEY, canvas_id));
        let already = ctx.data(|d| d.get_temp::<u64>(frame_key));
        if already == Some(frame) {
            return None;
        }
        ctx.data_mut(|d| d.insert_temp(frame_key, frame));
        ctx.request_repaint();
        Some(motion)
    }

    /// Reads published SpaceMouse motion for a node-graph canvas identified by `canvas_id`, using
    /// the screen rectangle `ui` is about to allocate for the canvas (`ui.available_rect_before_wrap()`
    /// clipped to the visible viewport) and recognizing the widget's transformed sublayer when
    /// checking hover.
    #[must_use]
    pub fn for_graph_canvas(ui: &egui::Ui, canvas_id: egui::Id) -> Option<Self> {
        let rect = ui
            .available_rect_before_wrap()
            .intersect(ui.clip_rect())
            .intersect(ui.ctx().content_rect());
        if rect.is_finite() && rect.width() > 0.0 && rect.height() > 0.0 {
            ui.ctx()
                .data_mut(|d| d.insert_temp(egui::Id::new((GRAPH_RECT_KEY, canvas_id)), rect));
        }
        Self::from_published(ui, canvas_id, rect, true)
    }

    /// Applies center-anchored zoom (clamped to [`GRAPH_MIN_SCALE`]..=[`GRAPH_MAX_SCALE`]) and
    /// pan to a node-graph `TSTransform`.
    pub fn apply_transform(&self, transform: &mut egui::emath::TSTransform) {
        self.apply_transform_clamped(transform, GRAPH_MIN_SCALE, GRAPH_MAX_SCALE);
    }

    /// Applies center-anchored zoom clamped to `min_scale..=max_scale` and pan to `transform`.
    pub fn apply_transform_clamped(
        &self,
        transform: &mut egui::emath::TSTransform,
        min_scale: f32,
        max_scale: f32,
    ) {
        if !self.is_active()
            || !self.pan.is_finite()
            || !self.anchor.is_finite()
            || !transform.scaling.is_finite()
            || transform.scaling <= 0.0
            || !transform.translation.is_finite()
        {
            return;
        }
        if self.zoom.is_finite() && self.zoom > 0.0 && self.zoom != 1.0 {
            let new_scaling = (transform.scaling / self.zoom).clamp(min_scale, max_scale);
            let ratio = new_scaling / transform.scaling;
            let anchor = self.anchor.to_vec2();
            transform.translation = anchor - (anchor - transform.translation) * ratio;
            transform.scaling = new_scaling;
        }
        transform.translation += self.pan;
    }

    /// Applies center-anchored zoom and pan to the UI designer's [`crate::ui_designer_canvas::CanvasView`].
    pub fn apply_designer_view(
        &self,
        view: &mut crate::ui_designer_canvas::CanvasView,
        avail: [f32; 2],
        frame: [f32; 2],
    ) {
        if !self.is_active() {
            return;
        }
        if self.zoom.is_finite() && self.zoom > 0.0 && self.zoom != 1.0 {
            view.zoom_about(avail, frame, [avail[0] * 0.5, avail[1] * 0.5], 1.0 / self.zoom);
        }
        if self.pan != egui::Vec2::ZERO {
            if view.zoom.is_none() {
                view.zoom = Some(view.scale(avail, frame));
            }
            view.pan[0] += self.pan.x;
            view.pan[1] += self.pan.y;
        }
    }
}

/// Records the rendered screen rectangle of a graph canvas so callers and tests can query its
/// last screen bounds.
pub fn record_graph_canvas(ctx: &egui::Context, canvas_id: egui::Id, rect: egui::Rect) {
    let rect = rect.intersect(ctx.content_rect());
    if rect.is_finite() && rect.width() > 0.0 && rect.height() > 0.0 {
        ctx.data_mut(|d| d.insert_temp(egui::Id::new((GRAPH_RECT_KEY, canvas_id)), rect));
    }
}

/// Whether the pointer hovers `rect` on `ui`'s layer (or, for node graphs, on a transformed
/// sublayer at the same order) without being obscured by a higher layer, popup, or sibling window.
fn canvas_hovered(ui: &egui::Ui, rect: egui::Rect, allow_transformed_sublayer: bool) -> bool {
    let ctx = ui.ctx();
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return false;
    };
    if !rect.contains(pos) {
        return false;
    }
    let parent = ui.layer_id();
    match ctx.layer_id_at(pos) {
        None => true,
        Some(layer) if layer == parent => true,
        Some(layer)
            if allow_transformed_sublayer
                && layer.order == parent.order
                && ctx.layer_transform_to_global(layer).is_some() =>
        {
            true
        }
        Some(_) => false,
    }
}

/// The navigation mode of each editor pane that reads the SpaceMouse.
fn pane_modes(fly: bool) -> Value {
    json!([
        { "pane": "viewport_perspective", "mode": if fly { "fly" } else { "orbit" }, "fly_chord": "fly" },
        { "pane": "viewport_ortho", "mode": "view2d" },
        { "pane": "ui_designer", "mode": "view2d" },
        { "pane": "material_graph", "mode": "view2d" },
        { "pane": "procedural_graph", "mode": "view2d" },
        { "pane": "logic_graph", "mode": "view2d" },
        { "pane": "animation_graph", "mode": "view2d" },
        { "pane": "anim_clip_timeline", "mode": "timeline" },
        { "pane": "anim_clip_curves", "mode": "view2d" },
        { "pane": "sequence_curves", "mode": "view2d" },
    ])
}

fn panes_json(world: &World) -> Value {
    let fly = world.get_resource::<SpaceMouseFly>().is_some_and(|f| f.on);
    let nav = PaneNav::read(world);
    json!({
        "fly": fly,
        "plugin": nav.is_some(),
        "deflected": nav.is_some_and(|n| n.deflected()),
        "panes": pane_modes(fly),
    })
}

/// `editor.spacemouse_panes { fly? }`.
fn panes(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    match params.get("fly") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let on = value.as_bool().ok_or_else(|| {
                crate::data_panels::PanelError::new("spacemouse_bad_fly", "`fly` must be a boolean")
                    .rpc("see book/agents/spacemouse.md")
            })?;
            world.insert_resource(SpaceMouseFly { on });
        }
    }
    Ok(panes_json(world))
}

const PARAMS: &[ParamSchema] = &[ParamSchema {
    name: "fly",
    kind: "boolean",
    required: false,
    description: "Fly the perspective viewports with the cap (true) or orbit, flying only while the fly chord is held (false).",
}];

/// The SpaceMouse panes' agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.spacemouse_panes",
            tool: "spacemouse_panes",
            description: "The editor panes that read the SpaceMouse and the navigation mode of each (orbit, fly, \
                view2d, timeline), whether the plugin is present and the cap deflected; `fly` switches the \
                perspective viewports to fly mode.",
            params: PARAMS,
            result: "{ fly, plugin, deflected, panes: [{ pane, mode, fly_chord? }] }",
            mutating: true,
            permission: Permission::EditScene,
        },
        panes as Handler,
    )]
}

#[cfg(not(target_os = "android"))]
#[cfg(test)]
mod tests {
    use super::*;

    fn nav(axes: [f32; 6]) -> PaneNav {
        PaneNav {
            state: SpaceMouseState {
                translation: [axes[0], axes[1], axes[2]],
                rotation: [axes[3], axes[4], axes[5]],
                buttons: 0,
            },
            ..PaneNav::default()
        }
    }

    fn canvas() -> View2d {
        View2d {
            position: egui::vec2(2.0, 0.5),
            scale: egui::vec2(100.0, 50.0),
            rect: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 200.0)),
        }
    }

    const DT: f32 = 1.0 / 60.0;

    /// § 2.3 View2D: pan `(v.x, v.y) · visible_extent · dt`, per axis in that axis' units.
    #[test]
    fn view2d_pans_by_a_share_of_the_visible_extent() {
        let input = nav([1.0, -1.0, 0.0, 0.0, 0.0, 0.0]);
        let mut view = canvas();
        let delta = view2d_delta(&input, DT);
        let expected = nav::step(&input.state, DT, NavContext::view2d(1.0));
        assert_eq!(delta, expected, "the shared nav::step, nothing of its own");
        apply_view2d(&mut view, &delta);
        // 4 s visible across, 4 units up: full deflection moves one extent per second.
        assert!(
            (view.position.x - (2.0 + 4.0 * DT)).abs() < 1e-5,
            "{:?}",
            view.position
        );
        assert!(
            (view.position.y - (0.5 - 4.0 * DT)).abs() < 1e-5,
            "{:?}",
            view.position
        );
        assert_eq!(view.scale, canvas().scale, "no zoom without z");
    }

    /// § 2.3 View2D zoom: `extent ← extent · exp(v.z · 1.5 · dt)`; pushing away (−z) zooms in.
    #[test]
    fn view2d_push_away_zooms_in_on_both_axes() {
        let input = nav([0.0, 0.0, -1.0, 0.0, 0.0, 0.0]);
        let mut view = canvas();
        let delta = view2d_delta(&input, DT);
        assert!(delta.zoom < 1.0);
        apply_view2d(&mut view, &delta);
        let (w, h) = visible(&view);
        assert!((w - 4.0 * delta.zoom).abs() < 1e-4, "{w}");
        assert!((h - 4.0 * delta.zoom).abs() < 1e-4, "{h}");
        assert_eq!(view.position, canvas().position, "zoom keeps the centre");
    }

    /// § 2.3 Timeline: the twist scrubs `v.ry · visible_span · dt`; Z zooms about the playhead.
    #[test]
    fn timeline_twist_scrubs_and_push_zooms_about_the_playhead() {
        let mut view = canvas();
        let span = visible(&view).0;
        let twist = nav([0.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let delta = timeline_delta(&twist, span, DT);
        assert_eq!(delta, nav::step(&twist.state, DT, NavContext::timeline(span)));
        let playhead = apply_timeline_view(&mut view, 1.0, 10.0, &delta);
        assert!((playhead - (1.0 + span * DT)).abs() < 1e-5, "{playhead}");
        assert_eq!(view.scale, canvas().scale);
        // Clamped to the clip.
        assert_eq!(apply_timeline_view(&mut view, 9.999, 10.0, &delta), 10.0);
        assert_eq!(
            apply_timeline_view(
                &mut view,
                0.0,
                10.0,
                &timeline_delta(&nav([0.0, 0.0, 0.0, 0.0, -1.0, 0.0]), span, DT)
            ),
            0.0
        );
        // Push away: the span shrinks and the playhead keeps its screen place.
        let push = timeline_delta(&nav([0.0, 0.0, -1.0, 0.0, 0.0, 0.0]), span, DT);
        let mut view = canvas();
        let before = view.to_screen(egui::vec2(3.0, view.position.y)).x;
        let at = apply_timeline_view(&mut view, 3.0, 10.0, &push);
        assert_eq!(at, 3.0);
        assert!((visible(&view).0 - span * push.zoom).abs() < 1e-3);
        assert!((view.to_screen(egui::vec2(3.0, view.position.y)).x - before).abs() < 1e-3);
        assert_eq!(view.scale.y, canvas().scale.y, "the value axis is untouched");
    }

    /// § 2.3 Fly: translate `v.xyz · speed · dt` in view space, turn about the eye.
    #[test]
    fn fly_moves_the_eye_with_the_cap_and_turns_about_it() {
        let mut camera = EditorCamera::default();
        let start = camera.clone();
        // Push forward (−z) at full deflection: the eye moves along the view at the fly speed.
        let forward = nav([0.0, 0.0, -1.0, 0.0, 0.0, 0.0]);
        let delta = fly_step(&forward, &mut camera, DT);
        assert_eq!(
            delta,
            nav::step(
                &forward.state,
                DT,
                NavContext::fly(start.speed).with_pitch(start.pitch)
            )
        );
        let moved = camera.eye() - start.eye();
        let expected = start.forward() * start.speed * DT;
        assert!((moved - expected).length() < 1e-4, "{moved:?} vs {expected:?}");
        assert_eq!(camera.yaw, start.yaw);
        assert!((camera.distance - start.distance).abs() < f32::EPSILON);
        // Twist: the view turns, the eye stays.
        let eye = camera.eye();
        let yaw = camera.yaw;
        let turn = fly_step(&nav([0.0, 0.0, 0.0, 0.0, 1.0, 0.0]), &mut camera, DT);
        assert!(turn.orbit.x > 0.0);
        assert!((camera.yaw - (yaw + turn.orbit.x)).abs() < 1e-6);
        assert!((camera.eye() - eye).length() < 1e-4, "the eye is the pivot");
        // Pitch stays inside the editor's limit.
        for _ in 0..600 {
            fly_step(&nav([0.0, 0.0, 0.0, 1.0, 0.0, 0.0]), &mut camera, 0.1);
        }
        assert!(camera.pitch <= PITCH_LIMIT + 1e-6);
    }

    #[test]
    fn a_centred_cap_moves_nothing() {
        let input = nav([0.0; 6]);
        assert!(!input.deflected());
        let mut camera = EditorCamera::default();
        let start = camera.clone();
        fly_step(&input, &mut camera, DT);
        assert!((camera.target - start.target).length() < 1e-5);
        let mut view = canvas();
        apply_view2d(&mut view, &view2d_delta(&input, DT));
        assert_eq!(view, canvas());
    }

    /// § 2.5 in the 2D panes: a `view.fit_selection` or `view.home` press is read once per egui
    /// frame (both passes of a frame see it) and not again on the next frame.
    #[test]
    fn fit_buttons_are_read_once_per_frame() {
        let mut world = World::new();
        world.init_resource::<Messages<SpaceMouseAction>>();
        assert!(!pane_fit(&mut world, 1), "no messages");
        world
            .resource_mut::<Messages<SpaceMouseAction>>()
            .write(SpaceMouseAction {
                action: actions::HOME.to_owned(),
                button: 2,
            });
        assert!(pane_fit(&mut world, 2));
        assert!(
            pane_fit(&mut world, 2),
            "the second pass of the same frame sees it too"
        );
        assert!(!pane_fit(&mut world, 3), "consumed");
        world
            .resource_mut::<Messages<SpaceMouseAction>>()
            .write(SpaceMouseAction {
                action: "spacemouse.button.7".to_owned(),
                button: 7,
            });
        assert!(!pane_fit(&mut world, 4), "other actions do not fit");
    }

    /// One egui frame with the pointer at `pointer`: a 400 x 200 time-axis widget at the
    /// root UI's top-left reads the published cap. Returns the playhead it reports.
    fn timeline_frame(ctx: &egui::Context, pointer: egui::Pos2, view: &mut View2d) -> Option<f32> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events: vec![egui::Event::PointerMoved(pointer)],
            ..egui::RawInput::default()
        };
        let mut out = None;
        let mut output = ctx.run_ui(input, |ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(400.0, 200.0), egui::Sense::click_and_drag());
            view.rect = rect;
            out = timeline_in_widget(ui, &response, view, 1.0, 10.0);
        });
        output.textures_delta.clear();
        out
    }

    /// § 2.3: a pane navigates only while the pointer is over it.
    #[test]
    fn a_pane_reads_the_cap_only_under_the_pointer() {
        let ctx = egui::Context::default();
        let twist = nav([0.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        ctx.data_mut(|d| d.insert_temp(egui::Id::new(PANE_NAV_KEY), twist));
        let mut view = canvas();
        let mut away = None;
        for _ in 0..3 {
            away = timeline_frame(&ctx, egui::pos2(700.0, 500.0), &mut view);
        }
        assert_eq!(away, None, "the pointer is outside the pane");
        let mut over = None;
        for _ in 0..3 {
            over = timeline_frame(&ctx, egui::pos2(100.0, 50.0), &mut view);
        }
        let playhead = over.expect("the hovered pane scrubs");
        assert!(playhead > 1.0, "{playhead}");
    }

    #[test]
    fn the_method_lists_the_panes_and_switches_fly() {
        let mut world = World::new();
        let state = panes(&mut world, &json!({})).expect("get");
        assert_eq!(state["fly"], false);
        assert_eq!(state["plugin"], false);
        assert_eq!(state["panes"][0]["mode"], "orbit");
        let state = panes(&mut world, &json!({ "fly": true })).expect("set");
        assert_eq!(state["fly"], true);
        assert_eq!(state["panes"][0]["mode"], "fly");
        let err = panes(&mut world, &json!({ "fly": 3 })).expect_err("bad");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("spacemouse_bad_fly")
        );
    }

    #[test]
    fn spacemouse_recorded_reports_pan_and_zoom_graph_canvases() {
        use regia_input::spacemouse::report::DeviceDecoder;
        // Split report shape: right, push away, lift. Rotation has no effect in View2D.
        let mut decoder = DeviceDecoder::new(None, 0xC635);
        decoder.feed(&[1, 0x5e, 1, 0xa2, 0xfe, 0xa2, 0xfe]);
        decoder.feed(&[2, 0x5e, 1, 0x5e, 1, 0x5e, 1]);
        let mut world = World::new();
        world.insert_resource(decoder.state());
        for name in ["material", "procedural", "logic", "animation"] {
            let rect = egui::Rect::from_min_size(egui::pos2(30.0, 50.0), egui::vec2(800.0, 600.0));
            let mut transform = egui::emath::TSTransform::IDENTITY;
            let before_center = transform.inverse() * rect.center();
            let motion = CanvasMotion::from_world(&world, rect, 0.1);
            motion.apply_transform(&mut transform);
            assert!(transform.scaling > 1.0, "{name}: push away zooms in");
            let expected = rect.center() + egui::vec2(-60.0, 60.0);
            assert!(
                (transform * before_center - expected).length() < 0.001,
                "{name}: right and lift pan the view; center-anchored zoom does not drift"
            );
        }
        // Graph zoom keeps the widget's 0.2..=2.0 bounds.
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let mut zoomed = egui::emath::TSTransform::IDENTITY;
        let motion = CanvasMotion::from_world(&world, rect, 0.1);
        for _ in 0..100 {
            motion.apply_transform(&mut zoomed);
        }
        assert!((zoomed.scaling - GRAPH_MAX_SCALE).abs() < 1e-5);
        let mut out_decoder = DeviceDecoder::new(None, 0xC635);
        out_decoder.feed(&[1, 0, 0, 0x5e, 1, 0, 0]);
        world.insert_resource(out_decoder.state());
        let zoom_out = CanvasMotion::from_world(&world, rect, 0.1);
        for _ in 0..200 {
            zoom_out.apply_transform(&mut zoomed);
        }
        assert!((zoomed.scaling - GRAPH_MIN_SCALE).abs() < 1e-5);
    }

    #[test]
    fn spacemouse_disabled_and_object_tool_leave_canvases_alone() {
        use regia_input::spacemouse::report::DeviceDecoder;
        let mut decoder = DeviceDecoder::new(None, 0xC635);
        decoder.feed(&[1, 0x5e, 1, 0xa2, 0xfe, 0xa2, 0xfe]);
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));

        // SpaceMouse disabled in InputConfig.
        let mut world = World::new();
        world.insert_resource(decoder.state());
        let mut cfg = regia_input::InputConfig::default();
        cfg.spacemouse.enabled = false;
        world.insert_resource(cfg);
        assert_eq!(
            CanvasMotion::from_world(&world, rect, 0.1),
            CanvasMotion::IDENTITY
        );

        // Object tool on.
        let mut world = World::new();
        world.insert_resource(decoder.state());
        world.insert_resource(SpaceMouseNav {
            object_tool: true,
            ..SpaceMouseNav::default()
        });
        assert_eq!(
            CanvasMotion::from_world(&world, rect, 0.1),
            CanvasMotion::IDENTITY
        );

        // Disabled egui widget scope.
        let mut world = World::new();
        world.insert_resource(decoder.state());
        let ctx = egui::Context::default();
        let mut seen = None;
        let input = egui::RawInput {
            screen_rect: Some(rect),
            events: vec![egui::Event::PointerMoved(rect.center())],
            predicted_dt: 0.1,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            PaneNav::publish(ui.ctx(), &mut world);
            ui.add_enabled_ui(false, |ui| {
                seen = CanvasMotion::from_published(ui, egui::Id::new("disabled-canvas"), rect, true);
            });
        });
        out.textures_delta.clear();
        assert_eq!(seen, None, "disabled controls leave canvases alone");
    }

    #[test]
    fn spacemouse_canvas_focus_and_repeated_passes_are_gated() {
        use regia_input::spacemouse::report::DeviceDecoder;
        let mut decoder = DeviceDecoder::new(None, 0xC635);
        decoder.feed(&[1, 0x5e, 1, 0xa2, 0xfe, 0xa2, 0xfe]);
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let mut world = World::new();
        world.insert_resource(decoder.state());
        let ctx = egui::Context::default();
        let canvas_id = egui::Id::new("gated-canvas");

        // Repeated calls in the same frame consume motion at most once.
        let input = egui::RawInput {
            screen_rect: Some(rect),
            events: vec![egui::Event::PointerMoved(rect.center())],
            predicted_dt: 0.1,
            ..Default::default()
        };
        let (mut first, mut second) = (None, None);
        let mut out = ctx.run_ui(input.clone(), |ui| {
            PaneNav::publish(ui.ctx(), &mut world);
            first = CanvasMotion::from_published(ui, canvas_id, rect, true);
            second = CanvasMotion::from_published(ui, canvas_id, rect, true);
        });
        out.textures_delta.clear();
        assert!(first.is_some(), "first pass in a frame navigates");
        assert_eq!(
            second, None,
            "repeated pass in the same frame does not double-apply"
        );

        // Text edit focus blocks canvas navigation.
        let mut text = String::from("hello");
        let mut during_text = None;
        let mut out = ctx.run_ui(input.clone(), |ui| {
            PaneNav::publish(ui.ctx(), &mut world);
            let resp = ui.add(crate::controls::floor_text_line(ui, &mut text));
            resp.request_focus();
        });
        out.textures_delta.clear();
        let mut out = ctx.run_ui(input.clone(), |ui| {
            PaneNav::publish(ui.ctx(), &mut world);
            let _ = ui.add(crate::controls::floor_text_line(ui, &mut text));
            during_text = CanvasMotion::from_published(ui, canvas_id, rect, true);
        });
        out.textures_delta.clear();
        assert_eq!(during_text, None, "text focus blocks canvas navigation");

        // Foreground modal covering the pointer blocks canvas navigation.
        let ctx2 = egui::Context::default();
        let draw_with_modal = |world: &mut World| -> Option<CanvasMotion> {
            let mut got = None;
            let mut out = ctx2.run_ui(input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    PaneNav::publish(ui.ctx(), world);
                    got = CanvasMotion::from_published(ui, canvas_id, rect, true);
                });
                egui::Modal::new(egui::Id::new("blocking-modal")).show(ui.ctx(), |ui| {
                    ui.label("Modal");
                });
            });
            out.textures_delta.clear();
            got
        };
        let _ = draw_with_modal(&mut world);
        let under_modal = draw_with_modal(&mut world);
        assert_eq!(under_modal, None, "modal layer blocks canvas navigation");
    }

    #[test]
    fn spacemouse_agent_injection_reaches_2d_and_fly_adapters() {
        use regia_agent::{LocalReply, call_local};
        use regia_app::prelude::App;
        use regia_input::spacemouse::{FakeSpaceMouse, SpaceMousePlugin};

        let mut app = App::new();
        app.add_plugins(SpaceMousePlugin::with_backend(
            FakeSpaceMouse::default().backend(),
        ));
        let reply = call_local(
            app.world_mut(),
            "input.spacemouse_inject",
            json!({
                "translation": [1.0, 0.5, -1.0],
                "rotation": [0.0, 0.5, 0.0],
                "frames": 2
            }),
            None,
        );
        match reply {
            LocalReply::Done(Ok(_)) => {}
            other => panic!("inject failed: {other:?}"),
        }
        app.update();

        // Orthographic 2D viewport receives the injected state in View2D mode.
        let mut ortho_cam = EditorCamera {
            fov_deg: 90.0,
            distance: 10.0,
            ..Default::default()
        };
        let ortho_delta =
            crate::viewport::spacemouse_step(app.world(), &mut ortho_cam, crate::views::ViewKind::Front, 0.1);
        assert!(ortho_delta.pan.x > 0.0 && ortho_delta.pan.y > 0.0);
        assert!(ortho_delta.zoom < 1.0);

        // Fly adapter receives the injected state.
        let mut fly_cam = EditorCamera::default();
        let start_eye = fly_cam.eye();
        let pane_nav = PaneNav::read(app.world()).expect("pane nav");
        fly_step(&pane_nav, &mut fly_cam, 0.1);
        assert!((fly_cam.eye() - start_eye).length() > 0.1);

        // Shared 2D canvas adapter receives the injected state.
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let motion = CanvasMotion::from_world(app.world(), rect, 0.1);
        assert!(motion.is_active());
        assert!(motion.pan.x < 0.0 && motion.pan.y > 0.0 && motion.zoom < 1.0);
    }

    /// Collects the first painted text shape's position and font size from `shapes` (excluding
    /// toolbar/header widgets above `min_y` and outside `min_x`).
    fn canvas_text_samples(
        shapes: &[egui::epaint::ClippedShape],
        rect: egui::Rect,
    ) -> Vec<(egui::Pos2, f32, String)> {
        let mut out = Vec::new();
        fn visit(shape: &egui::Shape, rect: egui::Rect, out: &mut Vec<(egui::Pos2, f32, String)>) {
            match shape {
                egui::Shape::Text(t) => {
                    if rect.contains(t.pos) {
                        let size = t
                            .galley
                            .job
                            .sections
                            .first()
                            .map_or(0.0, |s| s.format.font_id.size);
                        out.push((t.pos, size, t.galley.text().to_owned()));
                    }
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, rect, out);
                    }
                }
                _ => {}
            }
        }
        for cs in shapes {
            visit(&cs.shape, rect, &mut out);
        }
        out
    }

    #[test]
    fn spacemouse_hid_drives_each_real_node_graph_without_document_edits() {
        use regia_input::spacemouse::report::DeviceDecoder;

        let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut zoom_out = DeviceDecoder::new(None, 0xC635);
        zoom_out.feed(&[1, 0, 0, 0x5e, 1, 0, 0]);
        let mut pan_and_zoom_in = DeviceDecoder::new(None, 0xC635);
        pan_and_zoom_in.feed(&[1, 0x5e, 1, 0xa2, 0xfe, 0xa2, 0xfe]);

        let run_panel = |name: &str,
                         canvas_id: egui::Id,
                         world: &mut World,
                         draw: &mut dyn FnMut(&mut egui::Ui, &mut World)| {
            let ctx = egui::Context::default();
            let mut frame =
                |world: &mut World, pointer: Option<egui::Pos2>| -> Vec<egui::epaint::ClippedShape> {
                    let events = pointer.into_iter().map(egui::Event::PointerMoved).collect();
                    let raw = egui::RawInput {
                        screen_rect: Some(window),
                        events,
                        predicted_dt: 0.1,
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(raw, |ui| draw(ui, world));
                    out.textures_delta.clear();
                    out.shapes
                };
            // Warm up two frames so egui-snarl fits and records its canvas rectangle.
            world.remove_resource::<SpaceMouseState>();
            let _ = frame(world, None);
            let _ = frame(world, None);
            let rect = ctx
                .data(|d| d.get_temp::<egui::Rect>(egui::Id::new((GRAPH_RECT_KEY, canvas_id))))
                .unwrap_or_else(|| panic!("{name}: canvas rect must be recorded"));
            let center = rect.center();

            // Zoom out first from initial maximum fit so zoom-in has room below GRAPH_MAX_SCALE.
            world.insert_resource(zoom_out.state());
            let _ = frame(world, Some(center));
            let _ = frame(world, Some(center));
            let before_shapes = frame(world, Some(center));
            let before_text = canvas_text_samples(&before_shapes, rect);
            assert!(
                !before_text.is_empty(),
                "{name}: expected rendered node text inside canvas rect {rect:?}"
            );

            // Pan right/up and zoom in using recorded HID bytes.
            world.insert_resource(pan_and_zoom_in.state());
            let _ = frame(world, Some(center));
            let after_shapes = frame(world, Some(center));
            let after_text = canvas_text_samples(&after_shapes, rect);
            assert!(
                !after_text.is_empty(),
                "{name}: node text still rendered after HID move"
            );
            let moved = before_text.iter().any(|(bp, bs, bt)| {
                after_text
                    .iter()
                    .any(|(ap, asz, at)| at == bt && ((*ap - *bp).length() > 1.0 || *asz > *bs + 0.01))
            });
            let layer_at_center = ctx.layer_id_at(center);
            assert!(
                moved,
                "{name}: HID report must move or enlarge rendered canvas text (rect={rect:?}, center={center:?}, layer_at_center={layer_at_center:?})\nbefore: {before_text:?}\nafter: {after_text:?}"
            );
        };

        // 1. Material graph
        {
            let mut world = World::new();
            world.insert_resource(crate::command::UndoStack::new());
            world.init_resource::<crate::matgraph_editor::MatGraphEditor>();
            let nodes_before = world
                .resource::<crate::matgraph_editor::MatGraphEditor>()
                .doc
                .graph
                .nodes
                .len();
            run_panel(
                "material",
                egui::Id::new("regia_editor.matgraph_canvas"),
                &mut world,
                &mut |ui, w| crate::matgraph_editor::panel::matgraph_editor_panel(ui, w, None),
            );
            assert_eq!(
                world
                    .resource::<crate::matgraph_editor::MatGraphEditor>()
                    .doc
                    .graph
                    .nodes
                    .len(),
                nodes_before
            );
            assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        }

        // 2. Procedural graph
        {
            let mut world = World::new();
            world.insert_resource(crate::command::UndoStack::new());
            crate::procgen::install_if_missing(&mut world);
            world.resource_mut::<crate::procgen::ProcGraphDoc>().path = Some("fixture.pgraph.ron".to_owned());
            let node_ty = regia_procgen::nodes::EDITOR_AIDS[0];
            crate::procgen::doc::edit(&mut world, "seed", None, |c| {
                crate::procgen::doc::add_node(c, node_ty, (200.0, 100.0)).map(|_| ())
            })
            .expect("seed procgen node");
            world.insert_resource(crate::command::UndoStack::new());
            let nodes_before = world.resource::<crate::procgen::ProcGraphDoc>().graph.nodes.len();
            run_panel(
                "procedural",
                egui::Id::new("regia_editor.procgen_canvas"),
                &mut world,
                &mut crate::procgen::panel::procgen_graph_panel,
            );
            assert_eq!(
                world.resource::<crate::procgen::ProcGraphDoc>().graph.nodes.len(),
                nodes_before
            );
            assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        }

        // 3. Logic graph
        {
            let mut world = World::new();
            world.insert_resource(crate::command::UndoStack::new());
            let mut ed = crate::logic_graph_editor::LogicEditor::default();
            ed.new_graph(None);
            world.insert_resource(ed);
            crate::logic_graph_editor::edit(
                &mut world,
                "seed",
                None,
                &[regia_ai::logic_edit::LogicOp::AddEvent {
                    rule: "go".into(),
                    event: regia_ai::logic::LogicEvent::Start,
                    priority: 0,
                    cooldown_ticks: 0,
                    id: None,
                    at: Some([0.0, 0.0]),
                }],
            )
            .expect("seed logic node");
            world.insert_resource(crate::command::UndoStack::new());
            let nodes_before = world
                .resource::<crate::logic_graph_editor::LogicEditor>()
                .doc
                .nodes
                .len();
            run_panel(
                "logic",
                egui::Id::new("regia_editor.logic_canvas"),
                &mut world,
                &mut crate::logic_graph_editor::panel::logic_graph_panel,
            );
            assert_eq!(
                world
                    .resource::<crate::logic_graph_editor::LogicEditor>()
                    .doc
                    .nodes
                    .len(),
                nodes_before
            );
            assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        }

        // 4. Animation graph
        {
            let mut world = World::new();
            world.insert_resource(crate::command::UndoStack::new());
            world.init_resource::<crate::anim::AnimEditor>();
            let nodes_before = world.resource::<crate::anim::AnimEditor>().docs.graph.nodes.len();
            run_panel(
                "animation",
                egui::Id::new("regia_editor.anim_graph_canvas"),
                &mut world,
                &mut |ui, w| crate::anim::graph_panel::anim_graph_panel(ui, w, None),
            );
            assert_eq!(
                world.resource::<crate::anim::AnimEditor>().docs.graph.nodes.len(),
                nodes_before
            );
            assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        }
    }
}
