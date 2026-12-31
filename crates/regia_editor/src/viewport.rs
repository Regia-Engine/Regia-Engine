// SPDX-License-Identifier: MPL-2.0
//! The Viewport panel: one or four panes (perspective + top/front/side) rendering the real
//! game frame ([`crate::render`]), editor camera (orbit/fly/pan), GPU picking and box select
//! through the entity-id buffer ([`crate::picking`]), transform gizmos, overlays
//! ([`crate::overlays`]), camera bookmarks, possess/eject in play, and a stats overlay
//! (`docs/specs/19-editor.md` §§ 2–4).
//!
//! The camera math (orbit target/distance/yaw/pitch, fly movement, view/projection matrices)
//! is pure and unit-tested; the panel wires it to egui input, [`transform_gizmo_egui`] and the
//! [`UndoStack`]. Without a GPU the panel falls back to CPU picking
//! ([`crate::viewport_ops::cpu_pick`]: a ray against each drawn mesh's BVH and the terrain,
//! ADR-7204). [`pick_entities`] is the older sphere test, kept for callers.

use crate::spacemouse::{
    GesturePhase, NavContext, NavDelta, ObjectGesture, SpaceMouseAction, SpaceMouseNav, SpaceMouseState,
    actions as spacemouse_actions, nav,
};
use regia_core::math::{Mat4, Quat, Vec2, Vec3, Vec4};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::ecs::message::MessageCursor;
use regia_ecs::prelude::*;
use regia_render::gizmos::GizmoConfigGroup;
use regia_scene::prelude::{GlobalTransform, Transform};

use crate::command::{SetTransform, TransformGesture, UndoStack};
use crate::selection::Selection;
use crate::viewport_instance::{InstancePane, LinkSync, ViewportInstance, ViewportInstances};
use crate::views::ViewportLayout;
use transform_gizmo_egui::mint;

use gizmo_drag::{DragPane, GizmoPane, LevelGizmoDrag};

/// Modal input and pointer mapping for the level transform gizmo.
pub(crate) mod gizmo_drag;

/// The live distance, angle or factor readout beside a transform drag.
pub mod drag_readout;

/// The typed coordinate and distance grammar a transform drag accepts (ADR-15263).
pub mod typed_entry;

/// The editor camera. Orbit is Alt+LMB drag, and RMB drag without Alt (half scale).
/// Scroll with no button dollies ([`Self::zoom`]); RMB+scroll changes fly speed. Fly is
/// RMB plus the fly chords (default WASD and E up / Q down). The camera is also the
/// look-through view for rendering.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct EditorCamera {
    /// Orbit/fly target point in world space.
    pub target: Vec3,
    /// Distance from the target.
    pub distance: f32,
    /// Yaw around +Y, radians.
    pub yaw: f32,
    /// Pitch above the horizon, radians.
    pub pitch: f32,
    /// Fly speed, metres per second.
    pub speed: f32,
    /// Perspective vertical field of view, degrees.
    pub fov_deg: f32,
    /// The perspective view's near clip plane, meters ([`Self::NEAR`] by default; the
    /// `camera.near_clip` preference, then per pane; ADR-7755).
    pub near: f32,
    /// The perspective view's far clip plane, meters ([`crate::views::PERSPECTIVE_FAR`] by
    /// default; the `camera.far_clip` preference, then per pane; ADR-7755).
    pub far: f32,
}

impl Default for EditorCamera {
    fn default() -> Self {
        Self {
            target: Vec3::new(0.0, 1.0, 0.0),
            distance: 8.0,
            yaw: 0.6,
            pitch: 0.45,
            speed: 6.0,
            fov_deg: 60.0,
            near: Self::NEAR,
            far: crate::views::PERSPECTIVE_FAR,
        }
    }
}

/// The clip planes a perspective pane accepts: near in `0.001..=100` m, far in `1..=100000` m,
/// and far at least ten times near (depth precision).
pub const CLIP_RANGE: ((f32, f32), (f32, f32)) = ((0.001, 100.0), (1.0, 100_000.0));

/// Checks a near/far pair against [`CLIP_RANGE`].
///
/// # Errors
///
/// A message naming the accepted range.
pub fn check_clip(near: f32, far: f32) -> Result<(), String> {
    let ((near_min, near_max), (far_min, far_max)) = CLIP_RANGE;
    if !near.is_finite() || !(near_min..=near_max).contains(&near) {
        return Err(format!("near {near} is outside {near_min}..={near_max} m"));
    }
    if !far.is_finite() || !(far_min..=far_max).contains(&far) {
        return Err(format!("far {far} is outside {far_min}..={far_max} m"));
    }
    if far < near * 10.0 {
        return Err(format!("far {far} must be at least ten times near {near}"));
    }
    Ok(())
}

impl EditorCamera {
    /// The camera's eye position.
    #[must_use]
    pub fn eye(&self) -> Vec3 {
        let (sin_yaw, cos_yaw) = self.yaw.sin_cos();
        let (sin_pitch, cos_pitch) = self.pitch.sin_cos();
        self.target + self.distance * Vec3::new(cos_pitch * sin_yaw, sin_pitch, cos_pitch * cos_yaw)
    }

    /// The world-space forward direction (eye → target).
    #[must_use]
    pub fn forward(&self) -> Vec3 {
        (self.target - self.eye()).normalize_or_zero()
    }

    /// The world-space right direction.
    #[must_use]
    pub fn right(&self) -> Vec3 {
        self.forward().cross(Vec3::Y).normalize_or_zero()
    }

    /// Right-handed view matrix (world → view).
    #[must_use]
    #[allow(deprecated)] // facade exposes only the deprecated glam spellings (docs/03 § 3)
    pub fn view(&self) -> Mat4 {
        Mat4::look_at_rh(self.eye(), self.target, Vec3::Y)
    }

    /// Near plane, metres. The viewport renderer uses the same value so the
    /// gizmo and the grid sit on the rendered picture.
    pub const NEAR: f32 = 0.1;
    /// Far plane of [`Self::projection`], metres. Picking and
    /// [`project_to_screen`] clip with this 100 m plane.
    ///
    /// The perspective viewport does not. [`crate::views::ViewCamera::of`] sets
    /// that camera's far plane to [`crate::views::PERSPECTIVE_FAR`] (4000 m), and
    /// the backdrop sky is drawn just inside that distance.
    pub const FAR: f32 = 100.0;

    /// Right-handed projection matrix (view → clip), [`Self::NEAR`]..[`Self::FAR`].
    #[must_use]
    #[allow(deprecated)] // facade exposes only the deprecated glam spellings (docs/03 § 3)
    pub fn projection(&self, aspect: f32) -> Mat4 {
        Mat4::perspective_rh(self.fov_deg.to_radians(), aspect.max(0.01), Self::NEAR, Self::FAR)
    }

    /// World → clip.
    #[must_use]
    pub fn view_projection(&self, aspect: f32) -> Mat4 {
        self.projection(aspect) * self.view()
    }

    /// Applies one orbit drag (`dx`, `dy` in egui points; positive = right/up).
    pub fn orbit(&mut self, dx: f32, dy: f32) {
        self.yaw -= dx * 0.01;
        self.pitch = (self.pitch + dy * 0.01).clamp(-1.45, 1.45);
    }

    /// Applies a pan drag: moves the target in the view plane.
    pub fn pan(&mut self, dx: f32, dy: f32) {
        let right = self.right();
        let up = right.cross(self.forward()).normalize_or_zero();
        let scale = self.distance * 0.002;
        self.target += right * (-dx * scale) + up * (dy * scale);
    }

    /// Zooms by a multiplicative factor (scroll).
    pub fn zoom(&mut self, factor: f32) {
        self.distance = (self.distance * factor).clamp(0.2, 200.0);
    }

    /// One fly step. `dt` is seconds. `forward`, `right` and `up` are unitless axes in
    /// [-1, 1]. `up` moves the target along world +Y. The viewport feeds the axes from the
    /// fly chords while RMB is held; the defaults are W/S, A/D and E/Q
    /// (`camera.fly_up` / `camera.fly_down`), not Space and Ctrl.
    /// Moves the target with the eye, keeping the orbit distance.
    pub fn fly(&mut self, dt: f32, forward: f32, right: f32, up: f32) {
        let step = self.speed * dt;
        let f = self.forward();
        let r = self.right();
        let motion = f * forward + r * right + Vec3::Y * up;
        if motion.length_squared() > 0.0 {
            self.target += motion.normalize() * step;
        }
    }

    /// Frames `positions` (selection focus, `F`): centres the target and fits the distance.
    pub fn frame(&mut self, positions: &[Vec3]) {
        if positions.is_empty() {
            return;
        }
        let center = positions.iter().sum::<Vec3>() / positions.len() as f32;
        let radius = positions
            .iter()
            .map(|p| (*p - center).length())
            .fold(0.5f32, f32::max);
        self.target = center;
        self.distance = (radius * 3.0).clamp(1.0, 200.0);
    }
}

/// The world translation of an entity (its `GlobalTransform` when propagated, else its local
/// `Transform`).
#[must_use]
pub fn world_position(world: &World, entity: Entity) -> Option<Vec3> {
    if let Some(global) = world.get::<GlobalTransform>(entity) {
        return Some(global.translation());
    }
    world.get::<Transform>(entity).map(|t| t.translation)
}

/// The picking ray through a viewport pixel: `pixel` is relative to the viewport's top-left,
/// `size` its logical size.
#[must_use]
pub fn pick_ray(camera: &EditorCamera, pixel: Vec2, size: Vec2) -> (Vec3, Vec3) {
    let aspect = size.x / size.y.max(1.0);
    let ndc_x = 2.0 * pixel.x / size.x - 1.0;
    let ndc_y = 1.0 - 2.0 * pixel.y / size.y;
    let inverse = camera.view_projection(aspect).inverse();
    let unproject = |z: f32| {
        let clip = Vec4::new(ndc_x, ndc_y, z, 1.0);
        let world = inverse * clip;
        world.truncate() / world.w
    };
    let near_point = unproject(0.0);
    let far_point = unproject(1.0);
    let direction = (far_point - near_point).normalize_or_zero();
    (camera.eye(), direction)
}

/// Sphere-picking result: the hit entity and the ray parameter. (Not the surface hit of
/// [`crate::picking::PickHit`].)
pub struct SpherePickHit {
    /// The picked entity.
    pub entity: Entity,
    /// Distance along the ray, metres.
    pub distance: f32,
}

/// Old name of [`SpherePickHit`], renamed so it no longer collides with [`crate::picking::PickHit`].
#[deprecated(note = "renamed to `SpherePickHit`; the surface hit is `regia_editor::picking::PickHit`")]
pub type PickHit = SpherePickHit;

/// A coarse sphere pick: the nearest entity whose translation sphere (proxy radius from its
/// scale, `min_radius` floor) the ray intersects. The viewport's CPU fallback is
/// [`crate::viewport_ops::cpu_pick`] (a ray against the mesh BVH, ADR-7204); this stays for callers
/// that pick entities without meshes.
#[must_use]
pub fn pick_entities(world: &World, origin: Vec3, direction: Vec3, min_radius: f32) -> Vec<SpherePickHit> {
    let mut hits: Vec<SpherePickHit> = Vec::new();
    if direction.length_squared() < 1e-8 {
        return hits;
    }
    for entity_ref in world.iter_entities() {
        let entity = entity_ref.id();
        if crate::visibility::is_hidden(world, entity) {
            continue; // editor-internal entities are never selectable
        }
        let transform = world.get::<Transform>(entity);
        let Some(position) = world_position(world, entity) else {
            continue;
        };
        let radius = transform
            .map(|t| t.scale.abs().max_element() * 0.5)
            .unwrap_or(0.0)
            .max(min_radius);
        if let Some(t) = ray_sphere(origin, direction, position, radius).filter(|t| t.is_finite()) {
            hits.push(SpherePickHit { entity, distance: t });
        }
    }
    // Total order: non-finite distances are dropped, equal distances break on the entity id so the
    // result does not depend on archetype iteration order.
    hits.sort_by(|a, b| {
        a.distance
            .total_cmp(&b.distance)
            .then_with(|| a.entity.to_bits().cmp(&b.entity.to_bits()))
    });
    hits
}

/// Ray–sphere intersection: the nearest positive ray parameter, or `None`.
/// Scratchapixel, "Ray-Sphere Intersection" (public reference); see `docs/provenance.md`.
#[must_use]
pub fn ray_sphere(origin: Vec3, direction: Vec3, center: Vec3, radius: f32) -> Option<f32> {
    let oc = origin - center;
    let b = oc.dot(direction);
    let c = oc.dot(oc) - radius * radius;
    let discriminant = b * b - c;
    if discriminant < 0.0 {
        return None;
    }
    let sqrt_d = discriminant.sqrt();
    let near = -b - sqrt_d;
    let far = -b + sqrt_d;
    if near >= 0.0 {
        Some(near)
    } else if far >= 0.0 {
        Some(far) // origin inside the sphere
    } else {
        None
    }
}

/// The `(ease key, egui frame)` pairs whose eased camera move already advanced this frame (the
/// UI pass can run twice per frame; the move advances once).
#[derive(Resource, Debug, Default)]
struct EaseFrame(Vec<((u64, usize), u64)>);

/// Viewport tools (`Q` select, `W` translate, `E` rotate, `R` scale; the combined tool has no
/// default key and runs as the bindable `gizmo.combined` command).
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GizmoMode {
    /// Translate.
    #[default]
    Translate,
    /// Rotate.
    Rotate,
    /// Scale.
    Scale,
    /// Select only: no gizmo; a click picks and a drag box-selects (ADR-7756).
    Select,
    /// Move, rotate and scale handles drawn together; the grabbed handle picks the operation
    /// (ADR-14914).
    Combined,
}

impl GizmoMode {
    /// Every tool: the keyed tools in key order (Q, W, E, R), then the combined tool.
    pub const ALL: [Self; 5] = [
        Self::Select,
        Self::Translate,
        Self::Rotate,
        Self::Scale,
        Self::Combined,
    ];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Translate => "translate",
            Self::Rotate => "rotate",
            Self::Scale => "scale",
            Self::Select => "select",
            Self::Combined => "combined",
        }
    }

    /// The transform-gizmo handle families this tool draws: one family per single tool, all three
    /// for [`GizmoMode::Combined`], and the move family for the select tool (whose gizmo is
    /// hidden; the set only matters while a pivot edit borrows it).
    ///
    /// The combined set leaves out the view-axis rotate ring: the gizmo skips the uniform-scale
    /// handle whenever that ring is enabled (both sit on the same screen circle), and uniform
    /// scale is the more common of the two. Where move and scale share an axis the gizmo splits
    /// the arrow, and the plane-scale squares give way to the plane-move squares.
    #[must_use]
    pub fn handle_modes(self) -> transform_gizmo_egui::EnumSet<transform_gizmo_egui::GizmoMode> {
        use transform_gizmo_egui::GizmoMode as Handle;
        match self {
            Self::Translate | Self::Select => Handle::all_translate(),
            Self::Rotate => Handle::all_rotate(),
            Self::Scale => Handle::all_scale(),
            Self::Combined => {
                Handle::all_translate()
                    | Handle::RotateX
                    | Handle::RotateY
                    | Handle::RotateZ
                    | Handle::all_scale()
            }
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == name)
    }

    /// The next transform tool of the cycle key (`gizmo.cycle_tool`): translate, rotate, scale,
    /// then translate again. The select and combined tools step to translate, so the cycle always
    /// ends on a single-family tool with a gizmo.
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Translate => Self::Rotate,
            Self::Rotate => Self::Scale,
            Self::Scale | Self::Select | Self::Combined => Self::Translate,
        }
    }
}

/// The tool's name in the viewport's Tools menu.
pub(crate) fn tool_label(mode: GizmoMode) -> String {
    match mode {
        GizmoMode::Select => tr!("ed-viewport-tool-select", "Select"),
        GizmoMode::Translate => tr!("ed-viewport-tool-translate", "Move"),
        GizmoMode::Rotate => tr!("ed-viewport-tool-rotate", "Rotate"),
        GizmoMode::Scale => tr!("ed-viewport-tool-scale", "Scale"),
        GizmoMode::Combined => tr!("ed-viewport-tool-combined", "Move, rotate and scale"),
    }
}

/// The transform tool picker at the top of the viewport's Tools menu: one radio per tool, the
/// same choice as `editor.set_tool` and the `gizmo.*` tool commands.
fn tool_picker(ui: &mut egui::Ui, world: &mut World) {
    ui.label(tr!("ed-viewport-transform-tool", "Transform tool"));
    let current = world.get_resource_or_insert_with(GizmoState::default).mode;
    let mut picked = current;
    for mode in GizmoMode::ALL {
        let response = ui.radio_value(&mut picked, mode, tool_label(mode));
        if mode == GizmoMode::Combined {
            response.on_hover_text(tr!(
                "ed-viewport-tool-combined-hint",
                "Move, rotate and scale handles at once; the grabbed handle picks the edit. Bind a key to the command in the keymap."
            ));
        }
    }
    if picked != current {
        world.get_resource_or_insert_with(GizmoState::default).mode = picked;
    }
}

/// The axes a gizmo moves, turns and scales along (ADR-7756; `gizmo.toggle_space`, Ctrl+`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GizmoSpace {
    /// The world axes.
    #[default]
    World,
    /// The active entity's own axes.
    Local,
    /// The active entity's parent's axes (the world axes for a root).
    Parent,
    /// The camera's axes: right, up and toward the eye.
    View,
}

impl GizmoSpace {
    /// Every space, in toggle order.
    pub const ALL: [Self; 4] = [Self::World, Self::Local, Self::Parent, Self::View];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::World => "world",
            Self::Local => "local",
            Self::Parent => "parent",
            Self::View => "view",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// The toolbar label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::World => "World",
            Self::Local => "Local",
            Self::Parent => "Parent",
            Self::View => "View",
        }
    }

    /// The next space of the toggle (View wraps to World).
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::World => Self::Local,
            Self::Local => Self::Parent,
            Self::Parent => Self::View,
            Self::View => Self::World,
        }
    }
}

/// Gizmo interaction settings (snapping, reference space, tool).
#[derive(Resource, Debug, Clone)]
pub struct GizmoState {
    /// Active tool.
    pub mode: GizmoMode,
    /// The master snap switch: off, no drag snaps, whatever the per-kind switches say (the Ctrl
    /// key inverts it live).
    pub snap: bool,
    /// Translation snap step, metres.
    pub snap_distance: f32,
    /// Rotation snap step, degrees.
    pub snap_angle_deg: f32,
    /// Scale snap step.
    pub snap_scale: f32,
    /// The reference space of the gizmo's axes (replaces the old `local` flag, ADR-7756).
    pub space: GizmoSpace,
    /// Translation drags snap to the grid step while the master switch is on.
    pub grid_snap: bool,
    /// Rotation drags snap to the angle step while the master switch is on.
    pub angle_snap: bool,
    /// Scale drags snap to the scale step while the master switch is on.
    pub scale_snap: bool,
    /// The grid step moves along powers of two: doubling and halving stay on the ladder, and
    /// turning this on rounds the current step to the nearest power of two.
    pub grid_power_of_two: bool,
}

impl GizmoState {
    /// Whether a drag in `mode` snaps: the master switch (inverted while Ctrl is held) and that
    /// tool's own switch. Select drags move like Translate drags; before a combined-tool drag
    /// names its operation, it snaps only when every family's switch is on.
    #[must_use]
    pub fn snaps(&self, mode: GizmoMode, ctrl_held: bool) -> bool {
        let kind = match mode {
            GizmoMode::Translate | GizmoMode::Select => self.grid_snap,
            GizmoMode::Rotate => self.angle_snap,
            GizmoMode::Scale => self.scale_snap,
            GizmoMode::Combined => self.grid_snap && self.angle_snap && self.scale_snap,
        };
        crate::viewport_ops::effective_snap(self.snap, ctrl_held) && kind
    }
}

impl Default for GizmoState {
    fn default() -> Self {
        Self {
            mode: GizmoMode::Translate,
            snap: false,
            snap_distance: 0.5,
            snap_angle_deg: 15.0,
            snap_scale: 0.25,
            space: GizmoSpace::World,
            grid_snap: true,
            angle_snap: true,
            scale_snap: true,
            grid_power_of_two: false,
        }
    }
}

/// Viewport display settings (show flags, realtime toggle).
#[derive(Resource, Debug, Clone)]
pub struct ViewportSettings {
    /// Show the reference grid.
    pub grid: bool,
    /// Show entity name labels at their projected positions.
    pub labels: bool,
    /// Render every frame. Off, the default since ADR-10809, renders on change: input, agent
    /// requests and play draw, the editor keeps drawing for a one-second settle so temporal
    /// effects converge, and an untouched editor idles at the 1 Hz keep-alive.
    pub realtime: bool,
    /// Show audio gizmos: emitter markers, and for the selection their range spheres, cones
    /// and reverb-zone volumes ([`crate::audio_gizmo`]).
    pub audio: bool,
    /// Frosted backing under the overlay chips (the stats block, the view label): the Gaussian
    /// sigma in points, 0 for off, the default ([`crate::viewport_blur`], ADR-2129).
    pub overlay_blur: f32,
}

impl Default for ViewportSettings {
    fn default() -> Self {
        Self {
            grid: true,
            labels: true,
            // Other editors idle unless something animates; every-frame rendering is an explicit
            // toggle (ADR-10809).
            realtime: false,
            audio: true,
            overlay_blur: 0.0,
        }
    }
}

/// The view label in the top right corner of a pane, its anchor and font.
fn view_label_galley(ui: &egui::Ui, label: String) -> std::sync::Arc<egui::Galley> {
    ui.painter().layout_no_wrap(
        label,
        egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
        egui::Color32::from_gray(200),
    )
}

/// The backing of the view label: its text rect with a small margin.
fn view_label_chip(rect: egui::Rect, galley: &egui::Galley) -> egui::Rect {
    let size = galley.size() + egui::vec2(8.0, 4.0);
    egui::Rect::from_min_size(rect.right_top() + egui::vec2(-2.0 - size.x, 2.0), size)
}

/// The stats block's text and its backing rect in the pane.
fn stats_chip(
    ui: &egui::Ui,
    rect: egui::Rect,
    stats: &ViewportStats,
) -> (std::sync::Arc<egui::Galley>, egui::Rect) {
    let galley = ui.painter().layout_no_wrap(
        stats.lines().join("\n"),
        egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
        egui::Color32::from_rgb(220, 255, 220),
    );
    let bg = egui::Rect::from_min_size(
        rect.left_top() + egui::vec2(4.0, 4.0),
        galley.size() + egui::vec2(8.0, 6.0),
    );
    (galley, bg)
}

/// Projects a world position to the viewport's pixel space (`None` behind the camera).
#[must_use]
pub fn project_to_screen(camera: &EditorCamera, position: Vec3, size: Vec2) -> Option<Vec2> {
    let aspect = size.x / size.y.max(1.0);
    let clip = camera.view_projection(aspect) * position.extend(1.0);
    if clip.w <= 0.0 {
        return None;
    }
    let ndc = clip.truncate() / clip.w;
    Some(Vec2::new(
        (ndc.x + 1.0) * 0.5 * size.x,
        (1.0 - ndc.y) * 0.5 * size.y,
    ))
}

/// Live viewport statistics (the stats overlay and `editor.viewport_stats`): frame pacing from
/// the panel's frame times, hitches, and the last pane render's [`crate::render::PaneInfo`].
#[derive(Resource, Debug, Clone, Default)]
pub struct ViewportStats {
    /// Recent frame times, seconds (newest last, up to 240).
    pub frame_times: std::collections::VecDeque<f32>,
    /// Frames counted as hitches since the stats were reset: a frame slower than twice the
    /// median of the recent ones (and slower than 1/30 s), or one whose render created GPU
    /// pipelines after warm-up (a shader compile in the frame path).
    pub hitches: u32,
    /// Frames observed.
    pub frames: u64,
    /// The last rendered pane's information.
    pub last: Option<crate::render::PaneInfo>,
    /// The path the last pane picture took to egui (`None` before the first).
    pub pane_path: Option<crate::pane_texture::PanePath>,
    /// Pane pictures shown since the stats were reset (all panes).
    pub pane_frames: u64,
    /// Egui times (seconds) of the most recent pane pictures (up to 240).
    pub pane_times: std::collections::VecDeque<f64>,
}

impl ViewportStats {
    /// Frames before pipeline creation counts as a hitch (first-use compiles are expected).
    pub const WARM_UP_FRAMES: u64 = 30;

    /// Records one frame: its duration and the pipelines the frame's renders created.
    pub fn record(&mut self, dt: f32, pipelines_created: u64) {
        if !(dt.is_finite() && dt > 0.0) {
            return;
        }
        let median = self.median();
        let slow = median.is_some_and(|m| dt > (2.0 * m).max(1.0 / 30.0));
        let compiled = self.frames >= Self::WARM_UP_FRAMES && pipelines_created > 0;
        if slow || compiled {
            self.hitches += 1;
        }
        self.frames += 1;
        self.frame_times.push_back(dt);
        while self.frame_times.len() > 240 {
            self.frame_times.pop_front();
        }
    }

    /// Records one pane picture shown at egui time `time` (seconds) through `path`.
    pub fn record_pane(&mut self, time: f64, path: crate::pane_texture::PanePath) {
        self.pane_path = Some(path);
        self.pane_frames += 1;
        self.pane_times.push_back(time);
        while self.pane_times.len() > 240 {
            self.pane_times.pop_front();
        }
    }

    /// Pane pictures per second over the recent window, all panes together (0 with fewer than
    /// two samples).
    #[must_use]
    pub fn pane_fps(&self) -> f32 {
        let (Some(first), Some(last)) = (self.pane_times.front(), self.pane_times.back()) else {
            return 0.0;
        };
        let span = last - first;
        if span > 0.0 {
            ((self.pane_times.len() - 1) as f64 / span) as f32
        } else {
            0.0
        }
    }

    /// Median recent frame time (needs ≥ 10 samples).
    #[must_use]
    pub fn median(&self) -> Option<f32> {
        if self.frame_times.len() < 10 {
            return None;
        }
        let mut sorted: Vec<f32> = self.frame_times.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        Some(sorted[sorted.len() / 2])
    }

    /// Frames per second over the recent window.
    #[must_use]
    pub fn fps(&self) -> f32 {
        let total: f32 = self.frame_times.iter().sum();
        if total > 0.0 {
            self.frame_times.len() as f32 / total
        } else {
            0.0
        }
    }

    /// The overlay's text lines.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        // The median once there are enough samples, the mean before that.
        let fps = self.fps();
        let frame_ms = self.median().unwrap_or(if fps > 0.0 { 1.0 / fps } else { 0.0 }) * 1000.0;
        let mut lines = vec![format!(
            "{fps:.1} fps ({frame_ms:.2} ms)  hitches {}",
            self.hitches
        )];
        if let Some(path) = self.pane_path {
            lines.push(format!(
                "pane {} · {:.1} pictures/s",
                path.name(),
                self.pane_fps()
            ));
        }
        if let Some(info) = &self.last {
            let g = &info.gpu;
            lines.push(format!(
                "{} · draws {} (culled {}) · meshes {} proxies {} lights {}",
                info.quality,
                info.draws.drawn,
                info.draws.culled,
                info.meshes,
                info.proxies,
                info.local_lights
            ));
            lines.push(format!(
                "GPU {:.2} ms: shadows {:.2} prepass {:.2} fwd {:.2} ssao {:.2} atmo {:.2} fog {:.2} post {:.2}",
                g.frame_ms, g.shadows_ms, g.prepass_ms, g.forward_ms, g.ssao_ms, g.atmosphere_ms, g.fog_ms, g.post_ms
            ));
            // The internal render size and the pane's screen percentage (ADR-7770).
            lines.push(format!(
                "internal {}x{} ({} %) · {}",
                info.render_size[0], info.render_size[1], info.screen_percentage, info.view_mode
            ));
            lines.push(format!(
                "CPU {:.2} ms · pipelines +{} bind groups +{} submits {}{}{}",
                info.cpu_ms,
                info.counters.pipelines,
                info.counters.bind_groups,
                info.counters.submits,
                if info.preview_sun { " · preview sun" } else { "" },
                if info.possessed { " · possessed" } else { "" },
            ));
        }
        lines
    }
}

/// Per-panel state the shell keeps: one interactive gizmo per pane and the box-select drag.
/// Keep one per [`ViewportInstance`] drawn with [`viewport_panel_with`].
pub struct ViewportPanelState {
    /// Gizmos, one per pane (each keeps its own drag state).
    pub gizmos: [transform_gizmo_egui::Gizmo; 4],
    /// Draw the toolbar (quality, layout, game view, show flags) above the panes. Default on;
    /// a lightbox or compare pane may turn it off and drive its instance's layout itself.
    pub toolbar: bool,
    /// Box select in progress: pane index and the drag start (pane-local points).
    drag: Option<(usize, egui::Pos2)>,
    /// The lasso's outline while the box-select drag is a lasso (screen points; ADR-7769).
    lasso: Vec<egui::Pos2>,
    /// Each pane drew its gizmo last frame (a hidden gizmo's focus is stale; ADR-7674).
    gizmo_shown: [bool; 4],
    /// SpaceMouse button actions already handled.
    spacemouse_actions: MessageCursor<SpaceMouseAction>,
}

impl Default for ViewportPanelState {
    fn default() -> Self {
        Self {
            gizmos: std::array::from_fn(|_| transform_gizmo_egui::Gizmo::default()),
            toolbar: true,
            drag: None,
            lasso: Vec::new(),
            gizmo_shown: [false; 4],
            spacemouse_actions: MessageCursor::default(),
        }
    }
}

/// What a click in a pane hit: the GPU id buffer (meshes, proxies) or the terrain, whichever
/// is nearer; `None` on background.
///
/// A thin wrapper over [`pick_in_view`] with the frame's view, image size and id buffer.
#[must_use]
pub fn pick_in_frame(world: &World, frame: &crate::render::PaneFrame, pixel: Vec2) -> Option<(Entity, Vec3)> {
    let size = [frame.image.width() as u32, frame.image.height() as u32];
    pick_in_view(world, &frame.view, size, frame.ids.as_ref(), pixel)
}

/// [`pick_in_frame`] for a pane left on the GPU ([`crate::render::PaneGpuFrame`], which has no
/// CPU image): its view, its target size and its id buffer. Same result as [`pick_in_frame`]
/// on a [`crate::render::PaneFrame`] of the same size, view and ids.
#[must_use]
pub fn pick_in_gpu_frame(
    world: &World,
    frame: &crate::render::PaneGpuFrame,
    pixel: Vec2,
) -> Option<(Entity, Vec3)> {
    pick_in_view(world, &frame.view, frame.size(), frame.ids.as_ref(), pixel)
}

/// What a click hit, from the pieces a pick needs (no pane type): the `view` the ids were
/// rendered with, the pane `size` in pixels (`[width, height]`), and the ids (an
/// [`crate::picking::IdBuffer`], or an [`crate::picking::IdWindow`] around the pointer; `None`
/// casts terrain only). The GPU id buffer's mesh or the terrain, whichever is nearer; `None`
/// on background or when `pixel` is outside the window.
#[must_use]
pub fn pick_in_view<I: crate::picking::IdLookup + ?Sized>(
    world: &World,
    view: &crate::views::ViewCamera,
    size: [u32; 2],
    ids: Option<&I>,
    pixel: Vec2,
) -> Option<(Entity, Vec3)> {
    let size = Vec2::new(size[0] as f32, size[1] as f32);
    let (origin, direction) = view.ray(pixel, size);
    let mesh = ids.and_then(|ids| ids.at(pixel.x.max(0.0) as u32, pixel.y.max(0.0) as u32));
    // The id buffer's distance is from the eye; the ray starts on the near plane.
    let start = (origin - view.eye).length();
    let mesh_t = mesh.map(|(_, d)| d - start);
    let terrain = crate::picking::pick_terrain(world, origin, direction, mesh_t.unwrap_or(view.far));
    match (mesh, terrain) {
        (_, Some((entity, t))) if mesh_t.is_none_or(|m| t < m) => Some((entity, origin + direction * t)),
        (Some((entity, d)), _) => Some((entity, view.eye + direction * d)),
        _ => None,
    }
}

/// A rendered live pane: read back to the CPU, or left in a GPU texture (ADR-1555).
enum PaneDrawn {
    Cpu(crate::render::PaneFrame),
    Gpu(crate::render::PaneGpuFrame),
}

impl PaneDrawn {
    fn view(&self) -> crate::views::ViewCamera {
        match self {
            Self::Cpu(frame) => frame.view,
            Self::Gpu(frame) => frame.view,
        }
    }

    fn size(&self) -> [u32; 2] {
        match self {
            Self::Cpu(frame) => [frame.image.width() as u32, frame.image.height() as u32],
            Self::Gpu(frame) => frame.size(),
        }
    }

    fn info(&self) -> &crate::render::PaneInfo {
        match self {
            Self::Cpu(frame) => &frame.info,
            Self::Gpu(frame) => &frame.info,
        }
    }

    fn ids(&self) -> Option<&crate::picking::IdBuffer> {
        match self {
            Self::Cpu(frame) => frame.ids.as_ref(),
            Self::Gpu(frame) => frame.ids.as_ref(),
        }
    }

    fn path(&self) -> crate::pane_texture::PanePath {
        match self {
            Self::Cpu(_) => crate::pane_texture::PanePath::Cpu,
            Self::Gpu(_) => crate::pane_texture::PanePath::Gpu,
        }
    }
}

/// The surface under a pixel of a rendered pane: mesh entity,
/// triangle, barycentric weights, world point and normal. The id buffer narrows the cast to the
/// entity it names (plus skinned meshes); without one every mesh is cast. Terrain is not
/// included (see [`pick_in_frame`]).
///
/// A thin wrapper over [`pick_hit_in_view`] with the frame's view, image size and id buffer.
#[must_use]
pub fn pick_hit_in_frame(
    world: &World,
    frame: &crate::render::PaneFrame,
    pixel: Vec2,
    cull: crate::picking::FaceCull,
) -> Option<crate::picking::PickHit> {
    let size = [frame.image.width() as u32, frame.image.height() as u32];
    pick_hit_in_view(world, &frame.view, size, frame.ids.as_ref(), pixel, cull)
}

/// [`pick_hit_in_frame`] for a pane left on the GPU ([`crate::render::PaneGpuFrame`]).
#[must_use]
pub fn pick_hit_in_gpu_frame(
    world: &World,
    frame: &crate::render::PaneGpuFrame,
    pixel: Vec2,
    cull: crate::picking::FaceCull,
) -> Option<crate::picking::PickHit> {
    pick_hit_in_view(world, &frame.view, frame.size(), frame.ids.as_ref(), pixel, cull)
}

/// The surface under a pixel from the pieces a pick needs (see [`pick_in_view`]): the `view`
/// the ids were rendered with, the pane `size` in pixels (`[width, height]`) and the ids (an
/// [`crate::picking::IdBuffer`] or an [`crate::picking::IdWindow`]; `None` casts every mesh).
/// Same result as [`pick_hit_in_frame`] for the same view, size and ids. Terrain is not
/// included, but it hides a mesh behind it.
#[must_use]
pub fn pick_hit_in_view<I: crate::picking::IdLookup + ?Sized>(
    world: &World,
    view: &crate::views::ViewCamera,
    size: [u32; 2],
    ids: Option<&I>,
    pixel: Vec2,
    cull: crate::picking::FaceCull,
) -> Option<crate::picking::PickHit> {
    let size = Vec2::new(size[0] as f32, size[1] as f32);
    let px = (pixel.x.max(0.0) as u32, pixel.y.max(0.0) as u32);
    // Through the pixel's centre, where the id pass sampled it.
    let (origin, direction) = view.ray(Vec2::new(px.0 as f32 + 0.5, px.1 as f32 + 0.5), size);
    crate::picking::pick_hit_along(world, ids, px, view.eye, origin, direction, cull)
}

thread_local! {
    /// Id-buffer requests the viewport panes drawn on this thread made (one per pane frame that
    /// wanted ids; the hover pre-highlight never adds one, ADR-7769). A test probe.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static PANE_ID_REQUESTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many pane frames drawn on this thread asked for an id buffer (see `PANE_ID_REQUESTS`).
#[must_use]
pub fn pane_id_requests() -> u64 {
    PANE_ID_REQUESTS.with(std::cell::Cell::get)
}

/// Frames the selection's bounds in `camera` (focus, `F`): centres the target and fits the
/// distance to the bounding sphere for the camera's field of view.
pub fn focus_camera(world: &World, camera: &mut EditorCamera, entities: &[Entity]) {
    let Some((min, max)) = crate::overlays::selection_aabb(world, entities) else {
        return;
    };
    let center = (min + max) * 0.5;
    let radius = ((max - min).length() * 0.5).max(0.25);
    camera.target = center;
    let half_fov = (camera.fov_deg.to_radians() * 0.5).max(0.05);
    camera.distance = (radius / half_fov.sin() * 1.1).clamp(0.5, 5000.0);
}

/// Visible world-space height of an orthographic viewport pane (`views::ViewCamera::of`).
fn ortho_visible_height(camera: &EditorCamera) -> f32 {
    2.0 * camera.distance * (camera.fov_deg.to_radians() * 0.5).tan()
}

/// One frame of SpaceMouse navigation for a pane (`docs/specs/29-spacemouse.md` § 2.4; the
/// reference integration every Regia Engine app copies): the shared [`nav::step`] in View2D mode
/// (scaled by visible height) for orthographic panes and in Orbit mode (scaled by distance) for
/// perspective panes, with the user's overrides and the toggles, applied with [`apply_nav_delta`].
/// Returns the delta ([`NavDelta::IDENTITY`] without a plugin, input, or when disabled).
pub fn spacemouse_step(
    world: &World,
    camera: &mut EditorCamera,
    kind: crate::views::ViewKind,
    dt: f32,
) -> NavDelta {
    let Some(state) = world.get_resource::<SpaceMouseState>() else {
        return NavDelta::IDENTITY;
    };
    let toggles = world.get_resource::<SpaceMouseNav>().copied().unwrap_or_default();
    let config = world
        .get_resource::<regia_input::InputConfig>()
        .map(|c| c.spacemouse)
        .unwrap_or_default();
    if !config.enabled {
        return NavDelta::IDENTITY;
    }
    let ctx = if kind.is_ortho() {
        NavContext::view2d(ortho_visible_height(camera))
            .with_config(&config)
            .with_toggles(&toggles)
    } else {
        NavContext::orbit(camera.distance)
            .with_pitch(camera.pitch)
            .with_config(&config)
            .with_toggles(&toggles)
    };
    let delta = nav::step(state, dt, ctx);
    apply_nav_delta(camera, kind, &delta);
    delta
}

/// Applies a [`NavDelta`] to the editor camera: pan moves the target in the view plane, fly
/// translation moves the target in view space (preserving orbit distance), zoom scales the
/// distance, orbit adds to yaw (eye azimuth, counter-clockwise from above) and pitch (eye
/// elevation). Orthographic panes pan in their plane and zoom; they do not orbit or fly. The
/// editor camera has no roll, so `roll` (horizon lock off) is not applied.
pub fn apply_nav_delta(camera: &mut EditorCamera, kind: crate::views::ViewKind, delta: &NavDelta) {
    let (right, up) = view_axes(camera, kind);
    camera.target += right * delta.pan.x + up * delta.pan.y;
    if !kind.is_ortho() && delta.translate != Vec3::ZERO {
        let forward = camera.forward();
        camera.target += right * delta.translate.x + up * delta.translate.y - forward * delta.translate.z;
    }
    if delta.zoom != 1.0 {
        camera.zoom(delta.zoom);
    }
    if !kind.is_ortho() {
        camera.yaw += delta.orbit.x;
        camera.pitch = (camera.pitch + delta.orbit.y).clamp(-1.45, 1.45);
    }
}

/// The pane's view-plane axes in world space: `(right, up)`.
fn view_axes(camera: &EditorCamera, kind: crate::views::ViewKind) -> (Vec3, Vec3) {
    // The six orthographic views (ADR-7755) share one table with the pointer pan.
    kind.screen_axes().unwrap_or_else(|| {
        let right = camera.right();
        (right, right.cross(camera.forward()).normalize_or_zero())
    })
}

/// The SpaceMouse Object tool's gesture state (`docs/specs/29-spacemouse.md` § 2.3b): switched by
/// [`SpaceMouseNav::object_tool`] (the `spacemouse.object_tool_toggle` action or the toolbar), it
/// moves the primary selection instead of the camera.
#[derive(Resource, Debug, Default)]
pub struct SpaceMouseObjectTool {
    gesture: ObjectGesture,
    /// The entity and its transform when the gesture began.
    start: Option<(Entity, Transform)>,
}

impl SpaceMouseObjectTool {
    /// True while a gesture is open (until the cap has rested for 0.3 s).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.gesture.is_active()
    }
}

/// One frame of the SpaceMouse Object tool (§ 2.3b): the shared [`nav::step`] delta (orbit
/// context at the camera's distance) moves the primary selection's `Transform` live: `pan` is a
/// translation in the pane's view plane, `orbit` a rotation about the entity's own origin (yaw
/// about world up, pitch about the view's right axis; the object follows the cap), `zoom` and
/// `roll` are unused. A gesture (first deflection until 0.3 s of rest, or the tool switched off)
/// is pushed as exactly one [`TransformGesture`] undo entry. The camera does not move. For a
/// child entity the axes are its parent's space. Returns the delta applied.
pub fn spacemouse_object_step(
    world: &mut World,
    camera: &EditorCamera,
    kind: crate::views::ViewKind,
    dt: f32,
) -> NavDelta {
    let toggles = world.get_resource::<SpaceMouseNav>().copied().unwrap_or_default();
    let state = world
        .get_resource::<SpaceMouseState>()
        .copied()
        .unwrap_or_default();
    let mut tool = world
        .remove_resource::<SpaceMouseObjectTool>()
        .unwrap_or_default();
    let phase = if toggles.object_tool {
        tool.gesture.update(&state, dt)
    } else if tool.gesture.is_active() {
        // Switched off mid-gesture: close the entry now.
        tool.gesture = ObjectGesture::default();
        GesturePhase::Ended
    } else {
        GesturePhase::Idle
    };
    if phase == GesturePhase::Began {
        tool.start = world
            .get_resource::<Selection>()
            .and_then(Selection::primary)
            .and_then(|entity| world.get::<Transform>(entity).map(|t| (entity, *t)));
    }
    let mut delta = NavDelta::IDENTITY;
    if matches!(phase, GesturePhase::Began | GesturePhase::Moving)
        && let Some((entity, _)) = tool.start
    {
        let config = world
            .get_resource::<regia_input::InputConfig>()
            .map(|c| c.spacemouse)
            .unwrap_or_default();
        let ctx = NavContext::orbit(camera.distance)
            .with_config(&config)
            .with_toggles(&toggles);
        delta = nav::step(&state, dt, ctx);
        let (right, up) = view_axes(camera, kind);
        if let Some(mut transform) = world.get_mut::<Transform>(entity) {
            transform.translation += right * delta.pan.x + up * delta.pan.y;
            let spin =
                Quat::from_axis_angle(Vec3::Y, delta.orbit.x) * Quat::from_axis_angle(right, -delta.orbit.y);
            transform.rotation = (spin * transform.rotation).normalize();
        }
    }
    if phase == GesturePhase::Ended
        && let Some((entity, old)) = tool.start.take()
        && let Some(new) = world.get::<Transform>(entity).copied()
        && new != old
    {
        let entry = TransformGesture(SetTransform {
            entity: entity.to_bits(),
            old,
            new,
        });
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(entry));
    }
    world.insert_resource(tool);
    delta
}

/// The editor's home view (`view.home`, SpaceMouse button 2): the start placement, keeping the
/// user's fly speed and field of view.
pub fn home_camera(camera: &mut EditorCamera) {
    let home = EditorCamera::default();
    camera.target = home.target;
    camera.distance = home.distance;
    camera.yaw = home.yaw;
    camera.pitch = home.pitch;
}

/// Handles this frame's SpaceMouse button actions for the active pane (§ 2.5):
/// `view.fit_selection` frames the selection (everything when nothing is selected) and
/// `view.home` resets to [`home_camera`]; `spacemouse.object_tool_toggle` (when an app binds a
/// button to it) flips the Object tool. With `apply` false (a text field has focus) the
/// actions are consumed without effect, so they never fire late. Returns how many were applied.
pub fn handle_spacemouse_actions(
    world: &mut World,
    cursor: &mut MessageCursor<SpaceMouseAction>,
    apply: bool,
) -> usize {
    let Some(messages) = world.get_resource::<Messages<SpaceMouseAction>>() else {
        return 0;
    };
    let actions: Vec<String> = cursor.read(messages).map(|a| a.action.clone()).collect();
    if !apply {
        return 0;
    }
    let mut applied = 0;
    for action in actions {
        if action == spacemouse_actions::OBJECT_TOOL_TOGGLE {
            let mut toggles = world.get_resource_or_insert_with::<SpaceMouseNav>(SpaceMouseNav::default);
            toggles.object_tool = !toggles.object_tool;
            applied += 1;
            continue;
        }
        let mut layout = world
            .get_resource_or_insert_with::<ViewportLayout>(ViewportLayout::default)
            .clone();
        let active = layout.active;
        let (_, mut camera) = layout.pane_camera(world, active);
        if !spacemouse_camera_action(world, &action, &mut camera) {
            continue;
        }
        layout.set_pane_camera(world, active, camera);
        world.insert_resource(layout);
        applied += 1;
    }
    applied
}

/// [`handle_spacemouse_actions`] for a [`ViewportInstance`] panel: `view.fit_selection` and
/// `view.home` move the instance's active pane, not the world's main viewport.
fn handle_instance_spacemouse_actions(
    world: &mut World,
    cursor: &mut MessageCursor<SpaceMouseAction>,
    apply: bool,
    view: &mut ViewportInstance,
) -> usize {
    let Some(messages) = world.get_resource::<Messages<SpaceMouseAction>>() else {
        return 0;
    };
    let actions: Vec<String> = cursor.read(messages).map(|a| a.action.clone()).collect();
    if !apply {
        return 0;
    }
    let mut applied = 0;
    for action in actions {
        if action == spacemouse_actions::OBJECT_TOOL_TOGGLE {
            let mut toggles = world.get_resource_or_insert_with::<SpaceMouseNav>(SpaceMouseNav::default);
            toggles.object_tool = !toggles.object_tool;
            applied += 1;
            continue;
        }
        let active = view.layout.active;
        let (_, mut camera) = view.pane_camera(active);
        if spacemouse_camera_action(world, &action, &mut camera) {
            view.set_pane_camera(active, camera);
            applied += 1;
        }
    }
    applied
}

/// The camera side of a SpaceMouse button action: `view.fit_selection` frames the selection
/// (everything visible when nothing is selected), `view.home` resets. False for other actions.
fn spacemouse_camera_action(world: &mut World, action: &str, camera: &mut EditorCamera) -> bool {
    match action {
        spacemouse_actions::FIT_SELECTION => {
            let mut entities = world
                .get_resource::<Selection>()
                .map(|s| s.entities().to_vec())
                .unwrap_or_default();
            if entities.is_empty() {
                let mut query = world.query_filtered::<Entity, With<Transform>>();
                entities = query.iter(world).collect();
                entities.retain(|e| !crate::visibility::is_hidden(world, *e));
            }
            focus_camera(world, camera, &entities);
            true
        }
        spacemouse_actions::HOME => {
            home_camera(camera);
            true
        }
        _ => false,
    }
}

/// The viewport panel: one pane or four (perspective + top/front/side), each rendered through
/// the runtime path ([`crate::render::render_pane`]) with its overlays, GPU picking, box
/// select and an interactive gizmo; a toolbar for the quality preset, layout and show flags.
/// Hotkeys act on the active pane: `W`/`E`/`R` gizmo mode, `F` focus (eased), `G` game view,
/// `F8` possess/eject (play), `1`…`4` the perspective/top/front/side view presets (eased),
/// `Ctrl+0…9` store and `Shift+0…9` recall a camera bookmark, `Ctrl+D` duplicate (ADR-7204).
/// A pane becomes active by a click or by keyboard focus (Tab into it; FU-9).
///
/// This is the main viewport: its camera, layout and settings are the world's
/// [`EditorCamera`], [`ViewportLayout`] and [`ViewportSettings`] resources. For more views of
/// one world, each with its own, see [`viewport_panel_with`].
#[tracing::instrument(target = "regia_editor", skip_all, name = "viewport_panel")]
pub fn viewport_panel(
    ui: &mut egui::Ui,
    world: &mut World,
    device: Option<&regia_render::RenderDevice>,
    state: &mut ViewportPanelState,
) {
    let layout = world
        .get_resource_or_insert_with::<ViewportLayout>(ViewportLayout::default)
        .clone();
    let settings = world
        .get_resource_or_insert_with::<ViewportSettings>(ViewportSettings::default)
        .clone();
    let camera = world
        .get_resource_or_insert_with::<EditorCamera>(EditorCamera::default)
        .clone();
    let mut view = ViewportInstance {
        id: 0,
        camera: camera.clone(),
        layout,
        settings,
        link: None,
    };
    let mut stats = world.remove_resource::<ViewportStats>().unwrap_or_default();
    ViewportInstances::main_drawn(world, ui.ctx().cumulative_frame_nr() + 1);
    panel_body(ui, world, device, state, &mut view, &mut stats, PanelKind::Main);
    world.insert_resource(stats);
    world.insert_resource(view.layout);
    if view.camera != camera {
        world.insert_resource(view.camera);
        crate::agent_presence::note_user_camera(world);
    }
}

/// The viewport panel over one [`ViewportInstance`]: the same
/// panes, overlays, picking, gizmos, hotkeys and toolbar as [`viewport_panel`], with the
/// instance's own camera, layout (quality preset, show flags, game view) and settings instead
/// of the world singletons, so several views of one world stay independent. The selection,
/// gizmo mode, bookmarks and undo stack stay shared by the world.
///
/// Hotkeys act in the panel the pointer was last over (the main viewport keeps them until an
/// instance panel is hovered). Keep one [`ViewportPanelState`] per instance. A linked instance
/// ([`ViewportInstance::link`])
/// syncs its camera with its group before and after its input; a pane drawn earlier in the
/// frame follows a later one on the next frame (a repaint is requested). The instance's
/// snapshot, panes and statistics are published to [`ViewportInstances`] for the agent
/// protocol, and agent edits made since the last draw are applied first.
#[tracing::instrument(target = "regia_editor", skip_all, name = "viewport_panel_with")]
pub fn viewport_panel_with(
    ui: &mut egui::Ui,
    world: &mut World,
    device: Option<&regia_render::RenderDevice>,
    state: &mut ViewportPanelState,
    view: &mut ViewportInstance,
) {
    // Registry frame numbers are the egui frame number + 1 (0 = never drawn).
    let frame_nr = ui.ctx().cumulative_frame_nr() + 1;
    let mut stats = ViewportInstances::begin_draw(world, view, frame_nr);
    view.sync_link();
    let panes = panel_body(ui, world, device, state, view, &mut stats, PanelKind::Instance);
    if view.sync_link() == Some(LinkSync::Published) {
        ui.ctx().request_repaint(); // the other members follow next frame
    }
    ViewportInstances::end_draw(world, view, frame_nr, panes, stats);
}

/// The key of pane `index`'s eased camera moves in [`crate::viewport_ops::CameraEases`]: the main
/// viewport's perspective pane moves the world's camera ([`crate::viewport_ops::MAIN_CAMERA`],
/// which the agent's `editor.view_preset` eases too); every other pane has its own key.
fn pane_ease_key(
    panel: PanelKind,
    kind: crate::views::ViewKind,
    instance: u64,
    index: usize,
) -> (u64, usize) {
    if panel == PanelKind::Main && index == 0 && kind == crate::views::ViewKind::Perspective {
        crate::viewport_ops::MAIN_CAMERA
    } else {
        (instance, index)
    }
}

/// Which viewport a panel draws: the main one (world singletons) or an instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelKind {
    Main,
    Instance,
}

/// The egui temp-data key naming the panel that has the hotkeys (ctx-wide).
fn key_focus_id() -> egui::Id {
    egui::Id::new("regia_editor::viewport-key-focus")
}

/// A panel's hotkey id (the value stored under [`key_focus_id`]).
fn keys_id(ui: &egui::Ui, panel: PanelKind, instance: u64) -> egui::Id {
    match panel {
        PanelKind::Main => ui.id().with("viewport-keys"),
        PanelKind::Instance => ui.id().with(("viewport-keys", instance)),
    }
}

/// Hotkeys (and the SpaceMouse) go to the panel the pointer was last over; the main viewport
/// keeps them until an instance panel is hovered.
fn panel_has_keys(ui: &egui::Ui, panel: PanelKind, instance: u64) -> bool {
    let focused = ui.ctx().data(|data| data.get_temp::<egui::Id>(key_focus_id()));
    let keys = keys_id(ui, panel, instance);
    match panel {
        PanelKind::Main => focused.is_none_or(|f| f == keys),
        PanelKind::Instance => focused == Some(keys),
    }
}

/// The panel over `view`; returns the panes drawn.
fn panel_body(
    ui: &mut egui::Ui,
    world: &mut World,
    device: Option<&regia_render::RenderDevice>,
    state: &mut ViewportPanelState,
    view: &mut ViewportInstance,
    stats: &mut ViewportStats,
    panel: PanelKind,
) -> Vec<InstancePane> {
    world.get_resource_or_insert_with::<Selection>(Selection::default);
    // Load project snap steps before the gizmo runs, even when its controls are folded.
    crate::viewport_ops::ensure_snap_steps(world);
    if view.layout.any_visible_pane_show(|show| show.stats) {
        let lines = stats.lines();
        let stats_id = ui.id().with("viewport-stats-lines");
        let previous = ui.ctx().data_mut(|data| {
            let previous = data.get_temp::<Vec<String>>(stats_id);
            data.insert_temp(stats_id, lines.clone());
            previous
        });
        if previous.is_some_and(|previous| previous != lines) {
            ui.ctx().request_repaint();
        }
    }
    let counters_before = regia_render::frame_path_counters();

    if state.toolbar {
        let instance = (panel == PanelKind::Instance).then_some(view.id);
        // The active pane's camera for the speed slider and the Camera menu (ADR-7755).
        let active = view.layout.active;
        let (active_kind, mut camera) = view.pane_camera(active);
        let before = camera.clone();
        let ease_key = pane_ease_key(panel, active_kind, view.id, active);
        crate::kit_paint::toolbar(ui, world);
        crate::grow_select::ui::toolbar(ui, world);
        viewport_toolbar(
            ui,
            world,
            &mut view.layout,
            instance,
            &mut camera,
            active_kind,
            ease_key,
        );
        if camera != before {
            view.set_pane_camera(active, camera);
            if active_kind.is_ortho() && crate::ortho_panes::linked(world) {
                crate::ortho_panes::link_panes(&mut view.layout, active);
            }
        }
    }
    // SpaceMouse buttons (specs/29 § 2.5) act in the panel that has the hotkeys; the others
    // consume them without effect.
    let apply = !ui.ctx().egui_wants_keyboard_input() && panel_has_keys(ui, panel, view.id);
    match panel {
        PanelKind::Main => {
            world.insert_resource(view.layout.clone());
            if handle_spacemouse_actions(world, &mut state.spacemouse_actions, apply) > 0 {
                view.layout = world.resource::<ViewportLayout>().clone();
                if let Some(camera) = world.get_resource::<EditorCamera>() {
                    view.camera = camera.clone();
                }
            }
        }
        PanelKind::Instance => {
            handle_instance_spacemouse_actions(world, &mut state.spacemouse_actions, apply, view);
        }
    }

    // The panes fill what is left of the panel, never more: a toolbar row that still overflows
    // (one widget wider than the panel) must not push the panes past the panel's right edge.
    let mut full = ui.available_rect_before_wrap();
    let clip = ui.clip_rect();
    if clip.is_positive() && full.max.x > clip.max.x && clip.max.x > full.min.x {
        full.max.x = clip.max.x;
    }
    // 1, 2, 3 or 4 panes (ADR-7755), each with its own camera and view kind.
    let panes: Vec<(usize, egui::Rect)> = view
        .layout
        .pane_rects(
            Vec2::new(full.min.x, full.min.y),
            Vec2::new(full.width(), full.height()),
        )
        .into_iter()
        .map(|(index, min, size)| {
            let rect = if view.layout.quad {
                egui::Rect::from_min_size(egui::pos2(min.x, min.y), egui::vec2(size.x, size.y))
            } else {
                full
            };
            (index, rect)
        })
        .collect();
    ui.allocate_rect(full, egui::Sense::hover());
    let mut drawn = Vec::with_capacity(panes.len());
    for (index, rect) in panes {
        drawn.push(viewport_pane(
            ui, world, device, state, view, stats, panel, index, rect,
        ));
    }

    let dt = ui.input(|i| i.unstable_dt);
    let created = regia_render::frame_path_counters()
        .since(counters_before)
        .pipelines;
    stats.record(dt, created);
    if view.settings.realtime && !crate::window_visibility::panes_paused(ui.ctx(), world) {
        ui.ctx().request_repaint();
    }
    drawn
}

/// The toolbar's resolution preview: a toggle for the frame and a combo of the play resolution
/// presets (`editor.viewport_resolution_preview`, ADR-7744).
fn resolution_preview_toolbar(ui: &mut egui::Ui, world: &mut World, instance: Option<u64>) {
    use crate::resolution_preview::ResolutionPreview;
    let mut preview = world
        .get_resource::<ResolutionPreview>()
        .copied()
        .unwrap_or_default();
    let before = preview;
    crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_RESOLUTION_PREVIEW, &mut preview.on)
        .on_hover_text(tr!(
            "ed-viewport-frame-the-picture-the-play",
            "Frame the picture the play window would have at a chosen resolution, with safe-area guides"
        ));
    if preview.on {
        let combo = match instance {
            None => egui::ComboBox::from_id_salt("viewport-resolution-preview"),
            Some(id) => egui::ComboBox::from_id_salt(("viewport-resolution-preview", id)),
        };
        combo
            .selected_text(crate::resolution_preview::combo_text(preview.resolution))
            .show_ui(ui, |ui| {
                for preset in crate::play_window::RESOLUTION_PRESETS {
                    ui.selectable_value(&mut preview.resolution, preset.resolution, preset.label);
                }
            });
    }
    if preview != before {
        world.insert_resource(preview);
    }
}

/// The last AI Show flags applied to [`regia_ai::AiDebugDraw`], and the egui frame that applied them.
///
/// A missing stamp means the flags have never been applied, which is the same as all off. The
/// toolbar's first frame therefore does not clobber layers an agent already set.
#[derive(Resource, Clone, Copy)]
struct AiDebugShowSync {
    frame: Option<u64>,
    bits: [bool; 7],
}

/// Copies the seven AI Show flags into [`regia_ai::AiDebugDraw`] and the `ai_debug` gizmo group.
///
/// `frame` is the egui `cumulative_frame_nr` when the toolbar calls this. A second call in that
/// same frame returns immediately. `None` (an agent `editor.set_viewport`) always applies the
/// flags. Layers are written only when they differ from the last applied stamp, or when `frame`
/// is `None`. The gizmo group is enabled when any of the seven is on, and disabled when a change
/// leaves all seven off. An absent [`Selection`] does not clear an agent-set entity; a present
/// selection copies its primary entity (or the first, or none).
pub(crate) fn sync_ai_debug_from_show(world: &mut World, show: &crate::views::ShowFlags, frame: Option<u64>) {
    if let Some(n) = frame
        && world
            .get_resource::<AiDebugShowSync>()
            .is_some_and(|stamp| stamp.frame == Some(n))
    {
        return;
    }
    let bits = [
        show.ai_bt,
        show.ai_state_tree,
        show.ai_goap,
        show.ai_squad,
        show.ai_formation,
        show.ai_move_to,
        show.ai_blackboard,
    ];
    let previous = world
        .get_resource::<AiDebugShowSync>()
        .map(|stamp| stamp.bits)
        .unwrap_or([false; 7]);
    let layers_changed = frame.is_none() || previous != bits;
    let selected = world.get_resource::<Selection>().map(|selection| {
        selection
            .primary()
            .or_else(|| selection.entities().first().copied())
    });
    if layers_changed || selected.is_some() {
        let mut draw = world.get_resource_or_insert_with(regia_ai::AiDebugDraw::default);
        if layers_changed {
            draw.layers = regia_ai::AiDebugLayers::from_flags(bits);
        }
        if let Some(entity) = selected {
            draw.selected = entity;
        }
    }
    if layers_changed
        && let Some(mut store) = world.get_resource_mut::<regia_render::gizmos::GizmoConfigStore>()
    {
        let _ = store.set_enabled(regia_render::gizmos::AiDebugGizmos::NAME, bits.contains(&true));
    }
    world.insert_resource(AiDebugShowSync { frame, bits });
}

/// The active pane's independent control groups (ADR-8199). Their areas allocate no parent
/// space, so placement, collapse and orientation cannot resize the rendered pane.
fn viewport_toolbar(
    ui: &mut egui::Ui,
    world: &mut World,
    layout: &mut ViewportLayout,
    instance: Option<u64>,
    camera: &mut EditorCamera,
    active_kind: crate::views::ViewKind,
    ease_key: (u64, usize),
) {
    let full = ui.available_rect_before_wrap().intersect(ui.clip_rect());
    let pane = layout
        .pane_rects(
            Vec2::new(full.min.x, full.min.y),
            Vec2::new(full.width(), full.height()),
        )
        .into_iter()
        .find(|(index, _, _)| *index == layout.active)
        .map(|(_, min, size)| egui::Rect::from_min_size(egui::pos2(min.x, min.y), egui::vec2(size.x, size.y)))
        .unwrap_or(full);
    let active_pane = layout.active_pane();
    // Once per egui frame: a second pass in the same frame must not write the overlay again.
    sync_ai_debug_from_show(
        world,
        &layout.display(active_pane).show,
        Some(ui.ctx().cumulative_frame_nr()),
    );
    let game_view = layout.game_view;
    crate::viewport_overlays::show(
        ui,
        world,
        instance,
        active_kind,
        pane,
        game_view,
        |ui, world, group| {
            use crate::viewport_overlays::Group;
            match group {
                Group::View => {
                    // A named toolbar for screen readers (ADR-7746).
                    crate::a11y_bridge::region(
                        ui,
                        egui::accesskit::Role::Toolbar,
                        crate::a11y_bridge::VIEWPORT_TOOLBAR,
                    );
                    let combo = match instance {
                        None => egui::ComboBox::from_id_salt("viewport-quality"),
                        Some(id) => egui::ComboBox::from_id_salt(("viewport-quality", id)),
                    };
                    let pane_quality = &mut layout.display_mut(active_pane).quality;
                    let quality = combo
                        .selected_text(tr!(
                            "ed-viewport-quality",
                            "Quality: { $name }",
                            name = pane_quality.name()
                        ))
                        .show_ui(ui, |ui| {
                            for quality in crate::views::ViewportQuality::ALL {
                                ui.selectable_value(pane_quality, quality, quality.name());
                            }
                        });
                    // A combo box shows only its value: give it a spoken name (ADR-7746).
                    crate::a11y_bridge::name_node(&quality.response, "Viewport quality");
                    crate::camera_nav::layout_combo(ui, layout, instance);
                    ui.toggle_value(
                        &mut layout.game_view,
                        tr!("ed-viewport-game-view-g", "Game view (G)"),
                    );
                    resolution_preview_toolbar(ui, world, instance);
                    // The active pane's view mode, exposure and screen percentage (ADR-7770).
                    pane_display_menus(ui, layout, world);
                    world.insert_resource(regia_terrain::ScatterLodDebug {
                        enabled: layout.display(active_pane).view_mode == crate::views::ViewMode::ScatterLod,
                    });
                    // Theme, language and text picker for the viewed world's runtime UI (ADR-13377).
                    crate::ui_theme_preview::ui_preview_menu(ui, world);
                    ui.menu_button(tr!("ed-viewport-show", "Show"), |ui| {
            {
                let show = &mut layout.display_mut(active_pane).show;
                ui.checkbox(&mut show.grid, tr!("ed-viewport-grid", "Grid"));
                // The adaptive grid's plane and major interval, and the origin marker (VPD-01).
                crate::grid_display::grid_settings_menu(ui, world);
                ui.checkbox(&mut show.origin, tr!("ed-viewport-world-origin", "World origin"));
                ui.checkbox(&mut show.icons, tr!("ed-viewport-icons", "Icons"));
                ui.checkbox(&mut show.bounds, tr!("ed-viewport-bounds-and-ranges", "Bounds and ranges"));
                ui.checkbox(&mut show.outline, tr!("ed-viewport-selection-outline", "Selection outline"));
                ui.checkbox(&mut show.proxies, tr!("ed-viewport-proxies-for-empty-entities", "Proxies for empty entities"));
                ui.checkbox(&mut show.audio, tr!("ed-viewport-audio-ranges", "Audio ranges"));
                ui.checkbox(
                    &mut show.preview_light,
                    tr!("ed-viewport-preview-sun-when-the-level", "Preview sun when the level has none"),
                );
                // Aim the preview sun, or add it to the level (ADR-13270): `editor.preview_sun`.
                crate::preview_sun::open_button(ui, world);
                ui.checkbox(&mut show.stats, tr!("ed-viewport-stats", "Stats"));
                // Camera, resolution and view mode as selectable text (VPD-08):
                // `editor.set_viewport { info }`, read by `editor.viewport_info`.
                ui.checkbox(&mut show.info, tr!("ed-viewport-pane-info", "Pane information"));
            }
            // Per-kind icon filters, size and opacity of the active pane (ADR-7770):
            // `editor.set_viewport { icon_filters, icon_size, icon_opacity }`.
            icon_filter_menu(ui, layout);
            {
                let show = &mut layout.display_mut(active_pane).show;
                // The baked nav mesh (ADR-7468): `editor.set_viewport { navigation }`.
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_NAVIGATION, &mut show.navigation);
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_PATHS, &mut show.paths);
                // The det-sim indexes of play (ADR-8562): `editor.set_viewport { lockstep }`.
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_LOCKSTEP, &mut show.lockstep);
                // Every collider, every light's reach, every post volume (ADR-7217, ADR-7593):
                // `editor.set_viewport { colliders, light_radii, post_volumes }`.
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_COLLIDERS, &mut show.colliders);
                // Collider outlines of the selection only (ADR-13310): `editor.set_viewport { colliders_selected }`.
                // Disabled (still drawn and named) while Colliders is off, where it changes nothing.
                ui.indent("colliders_selected", |ui| {
                    ui.add_enabled_ui(show.colliders, |ui| {
                        crate::agent_parity::action_toggle(
                            ui,
                            &crate::agent_parity::VIEW_SHOW_COLLIDERS_SELECTED,
                            &mut show.colliders_selected,
                        );
                    });
                });
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_LIGHT_RADII, &mut show.light_radii);
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_POST_VOLUMES, &mut show.post_volumes);
                // The fog of war debug view: `editor.set_viewport { fog }`.
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_FOG, &mut show.fog);
                if show.fog {
                    ui.indent("fog_debug", |ui| crate::fog_debug::fog_menu(ui, world));
                }
                // The selection's mesh data: `editor.set_viewport { mesh_normals, mesh_tangents,
                // mesh_vertices, mesh_pivots }`.
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_MESH_NORMALS, &mut show.mesh_normals);
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_MESH_TANGENTS, &mut show.mesh_tangents);
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_MESH_VERTICES, &mut show.mesh_vertices);
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_MESH_PIVOTS, &mut show.mesh_pivots);
                // In-world AI layers (ADR-8463): `editor.set_viewport { ai_bt, ai_state_tree, ... }`.
                // Game view keeps these; they are not helper overlays.
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_AI_BT, &mut show.ai_bt);
                crate::agent_parity::action_toggle(
                    ui,
                    &crate::agent_parity::VIEW_SHOW_AI_STATE_TREE,
                    &mut show.ai_state_tree,
                );
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_AI_GOAP, &mut show.ai_goap);
                crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SHOW_AI_SQUAD, &mut show.ai_squad);
                crate::agent_parity::action_toggle(
                    ui,
                    &crate::agent_parity::VIEW_SHOW_AI_FORMATION,
                    &mut show.ai_formation,
                );
                crate::agent_parity::action_toggle(
                    ui,
                    &crate::agent_parity::VIEW_SHOW_AI_MOVE_TO,
                    &mut show.ai_move_to,
                );
                crate::agent_parity::action_toggle(
                    ui,
                    &crate::agent_parity::VIEW_SHOW_AI_BLACKBOARD,
                    &mut show.ai_blackboard,
                );
            }
            ui.separator();
            // The editor's own nav mesh from the level's static collision (ADR-7593):
            // `editor.nav_preview { action }`. Building also turns Show ▸ Navigation on.
            // The bake is editor job `nav_preview:<n>` (ADR-7664): its end turns Show ▸ Navigation on.
            if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::VIEW_NAV_PREVIEW_BUILD).clicked() {
                if let Err(err) = crate::nav_preview::start_build(world, true) {
                    tracing::warn!(target: "regia_editor", code = err.code(), "navigation preview: {err:?}");
                }
                ui.close();
            }
            if world.contains_resource::<crate::nav_preview::NavPreviewJob>()
                && crate::agent_parity::action_menu_item(ui, &crate::agent_parity::VIEW_NAV_PREVIEW_CANCEL).clicked()
            {
                crate::nav_preview::cancel(world);
                ui.close();
            }
            if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::VIEW_NAV_PREVIEW_CLEAR).clicked() {
                if let Err(err) = crate::nav_preview::clear(world) {
                    tracing::warn!(target: "regia_editor", code = err.code(), "navigation preview: {err:?}");
                }
                ui.close();
            }
            // Rebuild while editing (ADR-13247): the `nav.auto_rebuild` preference and its state.
            crate::nav_auto_rebuild::show_menu_items(ui, world);
            ui.separator();
            // Agent changes outline (spec 146 § 7): not a ShowFlags bit.
            let mut agent_changes = crate::agent_presence::highlight_menu_on(world);
            if crate::agent_parity::action_toggle(
                ui,
                &crate::agent_parity::VIEW_SHOW_AGENT_CHANGES,
                &mut agent_changes,
            )
            .changed()
            {
                crate::agent_presence::set_highlight_menu(world, agent_changes);
            }
            if crate::agent_presence::has_focus(world)
                && crate::agent_parity::action_menu_item(ui, &crate::agent_parity::VIEW_FOLLOW).clicked()
            {
                let _ = crate::agent_presence::follow_agent(world);
                ui.close();
            }
            if crate::agent_presence::is_following(world)
                && crate::agent_parity::action_menu_item(ui, &crate::agent_parity::VIEW_STOP_FOLLOWING)
                    .clicked()
            {
                crate::agent_presence::stop_following(world);
                ui.close();
            }
        });
                }
                Group::Tools => {
                    ui.menu_button(tr!("ed-viewport-tools", "Tools"), |ui| {
            tool_picker(ui, world);
            ui.separator();
            let mut options =
                world.get_resource_or_insert_with(crate::surface_tools::PlacementOptions::default);
            ui.checkbox(&mut options.align_to_normal, tr!("ed-viewport-align-to-surface", "Align to surface"))
                .on_hover_text(tr!("ed-viewport-drop-to-floor-end-also", "Drop to floor (End) also turns the selection's up onto the surface normal"));
            // Vertex snap modes: `editor.placement_options { vertex_mode, vertex_colliders }`.
            let mut to_vertex = options.vertex_mode == crate::surface_tools::VertexSnapMode::VertexToVertex;
            ui.checkbox(&mut to_vertex, tr!("ed-viewport-vertex-to-vertex", "Vertex snap: vertex to vertex"))
                .on_hover_text(tr!("ed-viewport-vertex-to-vertex-hint", "Vertex snap lands the selection's nearest vertex on the target instead of the pivot"));
            options.vertex_mode = if to_vertex {
                crate::surface_tools::VertexSnapMode::VertexToVertex
            } else {
                crate::surface_tools::VertexSnapMode::PivotToVertex
            };
            ui.checkbox(
                &mut options.vertex_colliders,
                tr!("ed-viewport-vertex-snap-colliders", "Vertex snap on collision shapes"),
            )
            .on_hover_text(tr!("ed-viewport-vertex-snap-colliders-hint", "Collision-shape vertices are vertex snap targets and moving points"));
            // Surface snap while dragging (ADR-7756): `editor.placement_options { surface_* }`.
            let mut surface = world
                .get_resource::<crate::surface_tools::SurfaceSnap>()
                .copied()
                .unwrap_or_default();
            crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SURFACE_SNAP, &mut surface.enabled)
                .on_hover_text(tr!("ed-viewport-while-translating-the-selection-slides", "While translating, the selection slides on the surface under the pointer"));
            crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SURFACE_ALIGN, &mut surface.align)
                .on_hover_text(tr!("ed-viewport-surface-snap-also-turns-the", "Surface snap also turns the selection's up onto the surface normal"));
            crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_SURFACE_REST, &mut surface.rest)
                .on_hover_text(tr!("ed-viewport-surface-rest-hint", "Surface snap keeps the height and turn the selection has on the surface below it, instead of aligning it"));
            ui.horizontal(|ui| {
                let label = ui.label(tr!("ed-viewport-offset-along-the-normal", "Offset along the normal"));
                let response = ui
                    .add(egui::DragValue::new(&mut surface.offset).speed(0.01).suffix(" m"))
                    .labelled_by(label.id);
                crate::a11y_audit::named_drag_value(response, &tr!("ed-viewport-surface-snap-offset", "Surface snap offset"), f64::from(surface.offset));
            });
            if world.get_resource::<crate::surface_tools::SurfaceSnap>() != Some(&surface) {
                world.insert_resource(surface);
            }
            let slide = ui
                .button(tr!("ed-viewport-slide-to-contact", "Slide to contact"))
                .on_hover_text(tr!("ed-viewport-slide-to-contact-hint", "Move the selection along the last move, or the view, until its collision shape touches a surface (one undo step)"));
            if slide.clicked() {
                let status = crate::surface_tools::slide_selection(world);
                tracing::info!(target: "regia_editor", "{status}");
            }
            let settle = ui
                .button(tr!("ed-viewport-settle", "Settle"))
                .on_hover_text(tr!("ed-viewport-settle-hint", "Drop the selection and let it come to rest on collision shapes, terrain and itself (one undo step)"));
            if settle.clicked() {
                let status = crate::placement_settle::settle_selection(world);
                tracing::info!(target: "regia_editor", "{status}");
            }
            let separate = ui
                .button(tr!("ed-viewport-separate", "Separate overlaps"))
                .on_hover_text(tr!("ed-viewport-separate-hint", "Push overlapping selected props apart by the shortest way out, without turning them (one undo step)"));
            if separate.clicked() {
                let status = crate::placement_settle::separate_selection(world);
                tracing::info!(target: "regia_editor", "{status}");
            }
            let mut tool =
                world.get_resource_or_insert_with(crate::collider_handles::ColliderHandleTool::default);
            ui.checkbox(&mut tool.enabled, tr!("ed-viewport-collider-handles-c", "Collider handles (C)")).on_hover_text(
                tr!("ed-viewport-grips-on-the-selection-s", "Grips on the selection's collider (or reflection capture box and margin) replace its gizmo; each drag is one undo step"),
            );
            // Extension viewport tools and overlays, then extension actions that joined the
            // viewport's menu, on the level selection (ADR-7791).
            crate::extension::viewport_tools::tool_buttons(ui, world);
            let selection = crate::extension::actions::MenuSelection::level(world);
            if let Some(message) = crate::extension::actions::context_menu(
                ui,
                world,
                crate::extension::actions::ActionPlace::Viewport,
                &selection,
            ) {
                tracing::info!(target: "regia_editor", "{message}");
            }
        });
                }
                Group::Transform => {
                    // Gizmo pivot and snap toggle (ADR-7204); Ctrl inverts snapping while held.
                    let mut pivot = world
                        .get_resource::<crate::viewport_ops::GizmoPivot>()
                        .copied()
                        .unwrap_or_default();
                    let pivot_combo = match instance {
                        None => egui::ComboBox::from_id_salt("viewport-pivot"),
                        Some(id) => egui::ComboBox::from_id_salt(("viewport-pivot", id)),
                    };
                    let pivot_menu = pivot_combo
                        .selected_text(tr!(
                            "ed-viewport-pivot",
                            "Pivot: { $label }",
                            label = pivot.0.label()
                        ))
                        .show_ui(ui, |ui| {
                            for mode in crate::viewport_ops::PivotMode::ALL {
                                ui.selectable_value(&mut pivot.0, mode, mode.label());
                            }
                        });
                    crate::a11y_bridge::name_node(&pivot_menu.response, "Gizmo pivot");
                    if world.get_resource::<crate::viewport_ops::GizmoPivot>() != Some(&pivot) {
                        world.insert_resource(pivot);
                    }
                    // The reference space (ADR-7756): Ctrl+` cycles it; `editor.set_gizmo { space }`.
                    let gizmo_now = world.get_resource::<GizmoState>().cloned().unwrap_or_default();
                    let space_combo = match instance {
                        None => egui::ComboBox::from_id_salt("viewport-space"),
                        Some(id) => egui::ComboBox::from_id_salt(("viewport-space", id)),
                    };
                    let mut space = gizmo_now.space;
                    let space_response = space_combo
                        .truncate()
                        .selected_text(tr!(
                            "ed-viewport-space",
                            "Space: { $label }",
                            label = space.label()
                        ))
                        .show_ui(ui, |ui| {
                            for option in GizmoSpace::ALL {
                                ui.selectable_value(&mut space, option, option.label());
                            }
                        })
                        .response;
                    // Hover: its name; the axes are world, the entity's own, its parent's or the camera's (Ctrl+`).
                    crate::a11y_audit::name(
                        space_response,
                        egui::WidgetType::ComboBox,
                        &tr!("ed-viewport-reference-space-ctrl", "Reference space (Ctrl+`)"),
                    );
                    if space != gizmo_now.space
                        && let Some(mut gizmo) = world.get_resource_mut::<GizmoState>()
                    {
                        gizmo.space = space;
                    }
                }
                Group::Snap => snap_group(ui, world, instance),
                Group::Camera => {
                    // The camera menu of the active pane (ADR-7768, ADR-14929): scene cameras,
                    // pilot, the preview size, composition guides.
                    crate::viewport_pilot::camera_menu(
                        ui,
                        world,
                        crate::viewport_pilot::PaneKey {
                            instance,
                            pane: layout.active.min(3),
                        },
                        active_kind == crate::views::ViewKind::Perspective,
                    );
                    if world.contains_resource::<crate::render::PlayWorld>() {
                        ui.toggle_value(
                            &mut layout.possessed,
                            tr!("ed-viewport-possess-f8", "Possess (F8)"),
                        );
                    }
                    // The SpaceMouse Object tool (specs/29 § 2.3b): offered while a device is connected.
                    let connected = world
                        .get_resource::<crate::spacemouse::SpaceMouseDevices>()
                        .is_some_and(|d| d.connected() > 0);
                    if let Some(mut toggles) = world.get_resource_mut::<SpaceMouseNav>()
                        && (connected || toggles.object_tool)
                    {
                        crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEWPORT_SPACEMOUSE_OBJECT, &mut toggles.object_tool)
                .on_hover_text(tr!("ed-viewport-spacemouse-object-tool-the-cap", "SpaceMouse Object tool: the cap moves the selected object instead of the camera; each gesture is one undo step"));
                    }
                    // SpaceMouse fly mode for the perspective panes (specs/29 § 2.3, ADR-7235), beside the
                    // Object tool (the v0.7.0 toolbar groups put both in the Camera group).
                    if connected
                        || world
                            .get_resource::<crate::spacemouse_panes::SpaceMouseFly>()
                            .is_some_and(|f| f.on)
                    {
                        let mut fly = world
                            .get_resource_or_insert_with::<crate::spacemouse_panes::SpaceMouseFly>(
                                Default::default,
                            );
                        ui.toggle_value(&mut fly.on, tr!("ed-viewport-spacemouse-fly", "SpaceMouse fly")).on_hover_text(
                        tr!("ed-viewport-the-cap-flies-the-perspective", "The cap flies the perspective camera (it also flies while the right mouse button is held)"),
                    );
                    }
                    // Speed slider, orbit-selection toggle and the Camera menu (ADR-7755).
                    crate::camera_nav::toolbar(
                        ui,
                        world,
                        camera,
                        !active_kind.is_ortho(),
                        ease_key,
                        &mut layout.display_mut(active_pane).nav,
                    );
                }
                Group::Select => {} // The overlay module owns the shared Box/Lasso operation.
            }
        },
    );
}

/// The Snap overlay group's controls: the master snap toggle, then the step menus and the snap
/// options button of [`snap_step_menus`].
fn snap_group(ui: &mut egui::Ui, world: &mut World, instance: Option<u64>) {
    if let Some(mut gizmo) = world.get_resource_mut::<GizmoState>() {
        let mut snap = gizmo.snap;
        if ui
            .toggle_value(&mut snap, tr!("ed-viewport-snap", "Snap"))
            .on_hover_ui(|ui| {
                ui.label(tr!(
                    "ed-viewport-snap-gizmo-drags-to-the",
                    "Snap gizmo drags to the grid, angle and scale steps; hold Ctrl to invert"
                ));
            })
            .changed()
        {
            gizmo.snap = snap;
        }
    }
    // The snap steps (ADR-7756), saved per project: `editor.set_snap`.
    crate::viewport_ops::ensure_snap_steps(world);
    snap_step_menus(ui, world, instance);
}

/// The smallest width of a snap step menu button; a longer step text widens its button.
const SNAP_STEP_MENU_MIN_WIDTH: f32 = 72.0;

/// The grid, angle and scale step menus beside the snap toggle (ADR-7756): presets plus a typed
/// custom value, each a focusable widget; a change goes through `viewport_ops::set_snap_steps`,
/// which saves the steps to the project.
fn snap_step_menus(ui: &mut egui::Ui, world: &mut World, instance: Option<u64>) {
    struct SnapStepRow {
        salt: &'static str,
        name_fn: fn() -> String,
        presets: &'static [f32],
        value: f32,
        unit: &'static str,
    }
    let gizmo = world.get_resource::<GizmoState>().cloned().unwrap_or_default();
    let rows = [
        SnapStepRow {
            salt: "viewport-snap-grid",
            name_fn: || tr!("ed-viewport-snap-grid", "Grid"),
            presets: crate::viewport_ops::GRID_STEP_PRESETS,
            value: gizmo.snap_distance,
            unit: " m", // l10n: verbatim
        },
        SnapStepRow {
            salt: "viewport-snap-angle",
            name_fn: || tr!("ed-viewport-snap-angle", "Angle"),
            presets: crate::viewport_ops::ANGLE_STEP_PRESETS,
            value: gizmo.snap_angle_deg,
            unit: "°",
        },
        SnapStepRow {
            salt: "viewport-snap-scale",
            name_fn: || tr!("ed-viewport-snap-scale", "Scale"),
            presets: crate::viewport_ops::SCALE_STEP_PRESETS,
            value: gizmo.snap_scale,
            unit: "",
        },
    ];
    let mut changed = [None; 3];
    // The per-tool snap switches (session state, off the undo stack) and the grid ladder actions.
    let mut kinds = [gizmo.grid_snap, gizmo.angle_snap, gizmo.scale_snap];
    let mut power_of_two = gizmo.grid_power_of_two;
    let mut ladder: Option<bool> = None;
    // A custom value being dragged applies each frame and is saved when the drag ends.
    let (mut dragging, mut released) = (false, false);
    for (
        slot,
        SnapStepRow {
            salt,
            name_fn,
            presets,
            value,
            unit,
        },
    ) in rows.into_iter().enumerate()
    {
        let combo = match instance {
            None => egui::ComboBox::from_id_salt(salt),
            Some(id) => egui::ComboBox::from_id_salt((salt, id)),
        }
        .width(SNAP_STEP_MENU_MIN_WIDTH);
        let mut chosen = value;
        // A menu shows its step and unit only, sized to that text above a small minimum, so the
        // toggle, the three menus and the options button fit the Snap group's row (ADR-14059); the
        // hover text and the accessible name say which step it is. A scale step reads as a factor.
        let text = if unit.is_empty() {
            format!("\u{d7}{}", step_text(value))
        } else {
            format!("{}{unit}", step_text(value))
        };
        // An off step reads dimmed at the width of an on one, so switching snap never widens the
        // Snap group; its hover text carries the word "off".
        let on = kinds[slot] && gizmo.snap;
        let shown = if on {
            egui::RichText::new(text)
        } else {
            egui::RichText::new(text).weak()
        };
        let response = combo
            .selected_text(shown)
            .height(420.0)
            .show_ui(ui, |ui| {
                for preset in presets {
                    ui.selectable_value(&mut chosen, *preset, format!("{}{unit}", step_text(*preset)));
                }
                ui.separator();
                ui.horizontal(|ui| {
                    let label = ui.label(tr!("ed-viewport-custom", "Custom"));
                    let response = ui
                        .add(
                            egui::DragValue::new(&mut chosen)
                                .speed(0.01)
                                .range(0.001..=10_000.0),
                        )
                        .labelled_by(label.id);
                    dragging |= response.dragged();
                    released |= response.drag_stopped();
                    let name = name_fn();
                    crate::a11y_audit::named_drag_value(
                        response,
                        &tr!(
                            "ed-viewport-custom-snap-step",
                            "Custom { $to_lowercase } snap step",
                            to_lowercase = name.to_lowercase()
                        ),
                        f64::from(chosen),
                    );
                });
            })
            .response;
        let response = response.on_hover_ui(|ui| {
            let name = name_fn();
            let step = format!("{}{unit}", step_text(value));
            let tip = if on {
                tr!(
                    "ed-viewport-snap-step-on",
                    "{ $name }: { $step }",
                    name = name,
                    step = step
                )
            } else {
                tr!(
                    "ed-viewport-snap-step-off",
                    "{ $name }: { $step } (off)",
                    name = name,
                    step = step
                )
            };
            ui.label(tip);
        });
        crate::a11y_audit::name_lazy(response, egui::WidgetType::ComboBox, move || {
            let name = name_fn();
            tr!("ed-viewport-snap-step-spoken", "{ $name } snap step", name = name)
        });
        if chosen != value && chosen.is_finite() && chosen > 0.0 {
            changed[slot] = Some(chosen);
        }
    }
    // The per-tool switches and the grid step ladder sit behind one compact button: inside the
    // step menus' labels they widened the group past the width that keeps Snap on the
    // Transform group's row in a narrow pane (ADR-14059).
    let options = ui.menu_button("\u{25be}", |ui| {
        for (kind_on, name) in kinds.iter_mut().zip(["grid", "angle", "scale"]) {
            let label = tr!(
                "ed-viewport-snap-to-the-step",
                "Snap to the { $to_lowercase } step",
                to_lowercase = name
            );
            let check = ui.checkbox(kind_on, label.clone());
            crate::a11y_audit::name(check, egui::WidgetType::Checkbox, &label);
        }
        ui.separator();
        let check = ui
            .checkbox(&mut power_of_two, tr!("ed-viewport-power-of-two-steps", "Power-of-two steps"))
            .on_hover_text(tr!(
                "ed-viewport-power-of-two-steps-hint",
                "Double and halve move along powers of two; turning this on rounds the step to the nearest one"
            ));
        crate::a11y_audit::name(
            check,
            egui::WidgetType::Checkbox,
            &tr!("ed-viewport-power-of-two-grid-steps", "Power-of-two grid steps"),
        );
        ui.horizontal(|ui| {
            let halve = ui.button(tr!("ed-viewport-halve-step", "Halve (Ctrl+[)"));
            if halve.clicked() {
                ladder = Some(false);
            }
            crate::a11y_audit::name(
                halve,
                egui::WidgetType::Button,
                &tr!("ed-viewport-halve-the-grid-step", "Halve the grid step"),
            );
            let double = ui.button(tr!("ed-viewport-double-step", "Double (Ctrl+])"));
            if double.clicked() {
                ladder = Some(true);
            }
            crate::a11y_audit::name(
                double,
                egui::WidgetType::Button,
                &tr!("ed-viewport-double-the-grid-step", "Double the grid step"),
            );
        });
    });
    let options = options.response.on_hover_ui(|ui| {
        ui.label(tr!(
            "ed-viewport-snap-options-hint",
            "Per-tool snap switches and the grid step ladder"
        ));
    });
    crate::a11y_audit::name_lazy(options, egui::WidgetType::Button, || {
        tr!("ed-viewport-snap-options", "Snap options")
    });
    if let Some(mut state) = world.get_resource_mut::<GizmoState>() {
        let [grid, angle, scale] = kinds;
        if (state.grid_snap, state.angle_snap, state.scale_snap) != (grid, angle, scale) {
            (state.grid_snap, state.angle_snap, state.scale_snap) = (grid, angle, scale);
        }
    }
    if power_of_two != gizmo.grid_power_of_two
        && let Err(err) = crate::viewport_ops::set_grid_power_of_two(world, power_of_two)
    {
        tracing::warn!(target: "regia_editor", code = err.code(), "grid step: {err}");
    }
    if let Some(up) = ladder
        && let Err(err) = crate::viewport_ops::step_grid(world, up)
    {
        tracing::warn!(target: "regia_editor", code = err.code(), "grid step: {err}");
    }
    if dragging && !released {
        let mut gizmo = world.get_resource_or_insert_with(GizmoState::default);
        let [distance, angle, scale] = changed;
        gizmo.snap_distance = distance.unwrap_or(gizmo.snap_distance);
        gizmo.snap_angle_deg = angle.unwrap_or(gizmo.snap_angle_deg);
        gizmo.snap_scale = scale.unwrap_or(gizmo.snap_scale);
    } else if (changed.iter().any(Option::is_some) || released)
        && let Err(err) = crate::viewport_ops::set_snap_steps(world, changed[0], changed[1], changed[2])
    {
        tracing::warn!(target: "regia_editor", code = err.code(), "snap steps: {err}");
    }
}

/// The text of the cue drawn under the scale handle while scale drags snap: the Scale tool is
/// active and the master and scale switches (with Ctrl's live inversion) are on. `None` hides it.
#[must_use]
pub fn scale_snap_cue(state: &GizmoState, ctrl_held: bool) -> Option<String> {
    (state.mode == GizmoMode::Scale && state.snaps(GizmoMode::Scale, ctrl_held)).then(|| {
        tr!(
            "ed-viewport-scale-snap-cue",
            "Snap { $step }",
            step = step_text(state.snap_scale)
        )
    })
}

/// A snap step as the menus show it: up to four decimals, no trailing zeros.
fn step_text(value: f32) -> String {
    let text = format!("{value:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The egui frame whose Shift+H toggled the isolate (a second UI pass of that frame skips it).
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
struct IsolateKeyFrame(u64);

/// The View mode, Exposure, Scale and Audio menus of the active pane (ADR-7770, ADR-12904); every
/// choice is also `editor.set_viewport { pane, view_mode, exposure, exposure_ev, screen_percentage,
/// level_audio, level_doppler }` and `editor.set_matcap` (ADR-15975).
fn pane_display_menus(ui: &mut egui::Ui, layout: &mut ViewportLayout, world: &mut World) {
    let pane = layout.active.min(3);
    let display = layout.display_mut(pane);
    ui.menu_button(
        tr!(
            "ed-viewport-view",
            "View: { $label }",
            label = display.view_mode.label()
        ),
        |ui| {
            for (i, mode) in crate::views::ViewMode::KEYED.into_iter().enumerate() {
                ui.selectable_value(
                    &mut display.view_mode,
                    mode,
                    tr!(
                        "ed-viewport-alt",
                        "{ $label }  (Alt+{ $n })",
                        label = mode.label(),
                        n = i + 1
                    ),
                );
            }
            ui.selectable_value(
                &mut display.view_mode,
                crate::views::ViewMode::ScatterLod,
                tr!("ed-viewport-scatter-lod", "Scatter LOD"),
            );
            if display.view_mode == crate::views::ViewMode::ScatterLod {
                ui.label(tr!(
                    "ed-viewport-scatter-lod-legend",
                    "Green mesh LOD 0, yellow LOD 1, orange LOD 2, red LOD 3+, magenta fading, cyan impostor"
                ));
            }
            ui.selectable_value(
                &mut display.view_mode,
                crate::views::ViewMode::Matcap,
                tr!("ed-viewport-matcap", "Matcap"),
            );
            ui.menu_button(tr!("ed-viewport-matcap-image", "Matcap image"), |ui| {
                let current_source = world
                    .get_resource::<regia_render::MatcapSettings>()
                    .map(|m| m.source.clone())
                    .unwrap_or_default();
                for preset in regia_render::MatcapPreset::ALL {
                    let selected = current_source.preset() == Some(preset);
                    if ui.selectable_label(selected, preset.label()).clicked() {
                        world
                            .get_resource_or_insert_with(regia_render::MatcapSettings::default)
                            .source = regia_render::MatcapSource::Builtin(preset);
                        if let Some(mut prefs) =
                            world.get_resource_mut::<crate::editor_prefs::EditorPreferences>()
                        {
                            let _ = prefs.set(
                                "viewport.matcap",
                                &crate::editor_prefs::PrefValue::Text(preset.name().to_owned()),
                            );
                        }
                        display.view_mode = crate::views::ViewMode::Matcap;
                        ui.close();
                    }
                }
                ui.separator();
                if current_source.preset().is_none() {
                    let _ = ui.selectable_label(
                        true,
                        tr!(
                            "ed-viewport-matcap-custom-active",
                            "Custom: { $label }",
                            label = current_source.label()
                        ),
                    );
                }
                if ui
                    .button(tr!("ed-viewport-matcap-load-custom", "Load custom image..."))
                    .clicked()
                {
                    if let Some(path) = crate::file_dialog::FileDialog::new()
                        .add_filter("Images", &["png", "jpg", "jpeg", "webp", "bmp", "tga"])
                        .pick_file()
                    {
                        match std::fs::read(&path)
                            .map_err(|err| err.to_string())
                            .and_then(|bytes| crate::viewport_agent::decode_matcap_bytes(&bytes))
                        {
                            Ok(image) => {
                                let label = path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("custom")
                                    .to_owned();
                                world
                                    .get_resource_or_insert_with(regia_render::MatcapSettings::default)
                                    .source =
                                    regia_render::MatcapSource::custom(label, std::sync::Arc::new(image));
                                display.view_mode = crate::views::ViewMode::Matcap;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    target: "regia_editor",
                                    path = %path.display(),
                                    "failed to load custom matcap image: {err}"
                                );
                            }
                        }
                    }
                    ui.close();
                }
                if ui
                    .button(tr!("ed-viewport-matcap-reset", "Reset to Clay"))
                    .clicked()
                {
                    world
                        .get_resource_or_insert_with(regia_render::MatcapSettings::default)
                        .source = regia_render::MatcapSource::default();
                    if let Some(mut prefs) =
                        world.get_resource_mut::<crate::editor_prefs::EditorPreferences>()
                    {
                        let _ = prefs.set(
                            "viewport.matcap",
                            &crate::editor_prefs::PrefValue::Text(
                                regia_render::MatcapPreset::Clay.name().to_owned(),
                            ),
                        );
                    }
                    ui.close();
                }
            });
            ui.menu_button(tr!("ed-viewport-buffer-views", "Buffer views"), |ui| {
                for (name, label) in crate::views::BUFFER_VIEWS {
                    if let Some(mode) = crate::views::ViewMode::from_name(name) {
                        ui.selectable_value(&mut display.view_mode, mode, label);
                    }
                }
            });
        },
    )
    .response
    .on_hover_ui(|ui| {
        ui.label(tr!(
            "ed-viewport-what-the-active-pane-shows",
            "What the active pane shows (Alt+1 to Alt+8)"
        ));
    });
    let exposure_text = match display.exposure.fixed_ev() {
        Some(ev) => tr!(
            "ed-viewport-exposure-ev",
            "Exposure: EV { $ev }",
            ev = format!("{ev:.1}")
        ),
        None => tr!(
            "ed-viewport-exposure-mode",
            "Exposure: { $mode }",
            mode = exposure_label(display.exposure)
        ),
    };
    ui.menu_button(exposure_text, |ui| {
        ui.selectable_value(
            &mut display.exposure,
            crate::views::ViewportExposure::Auto,
            tr!("ed-viewport-auto", "Auto"),
        );
        let fixed = display
            .exposure
            .fixed_ev()
            .unwrap_or(crate::render::VIEWPORT_EXPOSURE_EV);
        ui.selectable_value(
            &mut display.exposure,
            crate::views::ViewportExposure::Fixed(fixed),
            tr!("ed-viewport-fixed-ev", "Fixed EV"),
        );
        ui.selectable_value(
            &mut display.exposure,
            crate::views::ViewportExposure::LevelBand,
            tr!("ed-viewport-level-band", "Level band"),
        );
        if let Some(mut ev) = display.exposure.fixed_ev()
            && ui
                .add(
                    egui::Slider::new(&mut ev, crate::views::ViewportExposure::EV_RANGE)
                        .text(tr!("ed-viewport-ev100", "EV100")),
                )
                .changed()
        {
            display.exposure = crate::views::ViewportExposure::Fixed(ev);
        }
    })
    .response
    .on_hover_ui(|ui| {
        ui.label(tr!(
            "ed-viewport-how-the-active-pane-sets",
            "How the active pane sets its exposure"
        ));
    });
    ui.menu_button(
        tr!(
            "ed-viewport-scale",
            "Scale: { $screen_percentage } %",
            screen_percentage = display.screen_percentage()
        ),
        |ui| {
            let mut percent = display.screen_percentage();
            if ui
                .add(
                    egui::Slider::new(&mut percent, crate::views::PaneDisplay::SCREEN_PERCENTAGE_RANGE)
                        .text(tr!("ed-viewport-screen-percentage", "Screen percentage"))
                        .suffix(" %"),
                )
                .changed()
            {
                display.screen_percentage = percent;
            }
        },
    )
    .response
    .on_hover_ui(|ui| {
        ui.label(tr!(
            "ed-viewport-the-active-pane-s-internal",
            "The active pane's internal render scale; the upscaler brings it to the pane size"
        ));
    });
    // The pane's forced level of detail (`editor.set_viewport { lod }`); not automatic shows a
    // badge on the pane.
    let lod_label = match display.lod {
        crate::views::PaneLod::Auto => tr!("ed-viewport-lod-auto", "LOD: auto"),
        crate::views::PaneLod::Fixed(level) => tr!("ed-viewport-lod-fixed", "LOD: { $level }", level = level),
    };
    ui.menu_button(lod_label, |ui| {
        ui.selectable_value(
            &mut display.lod,
            crate::views::PaneLod::Auto,
            tr!("ed-viewport-lod-automatic", "Automatic"),
        );
        for level in 0..=crate::views::PaneLod::MAX_LEVEL {
            ui.selectable_value(
                &mut display.lod,
                crate::views::PaneLod::Fixed(level),
                tr!("ed-viewport-lod-level", "Level { $level }", level = level),
            );
        }
    })
    .response
    .on_hover_ui(|ui| {
        ui.label(tr!(
            "ed-viewport-lod-hint",
            "Draw every mesh with levels of detail at one level in the active pane, or let distance choose"
        ));
    });
    let audio_label = if display.level_audio {
        tr!("ed-viewport-audio-on", "Audio: on")
    } else {
        tr!("ed-viewport-audio-off", "Audio: off")
    };
    ui.menu_button(audio_label, |ui| {
        ui.checkbox(
            &mut display.level_audio,
            tr!("ed-viewport-hear-level-audio", "Hear level audio from this pane"),
        )
        .on_hover_text(tr!(
            "ed-viewport-hear-level-audio-hint",
            "This pane's camera is the listener of the level's sound emitters while not playing"
        ));
        ui.add_enabled_ui(display.level_audio, |ui| {
            ui.checkbox(
                &mut display.level_doppler,
                tr!("ed-viewport-level-doppler", "Doppler"),
            )
            .on_hover_text(tr!(
                "ed-viewport-level-doppler-hint",
                "Pitch shifts with camera and emitter motion (each emitter's Doppler factor)"
            ));
        });
    })
    .response
    .on_hover_ui(|ui| {
        ui.label(tr!(
            "ed-viewport-audio-hint",
            "Hear the level's sounds from the active pane's camera"
        ));
    });
}

/// The menu label of an exposure mode.
fn exposure_label(exposure: crate::views::ViewportExposure) -> String {
    match exposure {
        crate::views::ViewportExposure::Auto => tr!("ed-viewport-auto", "Auto"),
        crate::views::ViewportExposure::Fixed(_) => tr!("ed-viewport-fixed-ev", "Fixed EV"),
        crate::views::ViewportExposure::LevelBand => tr!("ed-viewport-level-band", "Level band"),
    }
}

/// The translated name of icon kind `name` (an [`crate::views::IconFilters::KINDS`] entry).
fn icon_kind_label(name: &str) -> String {
    match name {
        "lights" => tr!("ed-viewport-icon-kind-lights", "Lights"),
        "cameras" => tr!("ed-viewport-icon-kind-cameras", "Cameras"),
        "audio" => tr!("ed-viewport-icon-kind-audio", "Audio"),
        "decals" => tr!("ed-viewport-icon-kind-decals", "Decals"),
        "player_starts" => tr!("ed-viewport-icon-kind-player-starts", "Player starts"),
        "match_rules" => tr!("ed-viewport-icon-kind-match-rules", "Match rules"),
        "colliders" => tr!("ed-viewport-icon-kind-colliders", "Colliders and triggers"),
        "captures" => tr!("ed-viewport-icon-kind-captures", "Reflection captures"),
        "volumes" => tr!("ed-viewport-icon-kind-volumes", "Volumes"),
        "nav" => tr!("ed-viewport-icon-kind-navigation", "Navigation"),
        "splines" => tr!("ed-viewport-icon-kind-splines", "Splines"),
        other => other.to_string(),
    }
}

/// The translated name of an icon state.
fn icon_state_label(state: crate::views::IconState) -> String {
    match state {
        crate::views::IconState::Shown => tr!("ed-viewport-icon-state-shown", "Shown"),
        crate::views::IconState::XRay => tr!("ed-viewport-icon-state-xray", "Through geometry"),
        crate::views::IconState::Hidden => tr!("ed-viewport-icon-state-hidden", "Hidden"),
    }
}

/// Show ▸ Icons of the active pane: shown, through geometry or hidden per kind (VPD-05), icon
/// size and opacity (ADR-7770). Every option is a radio button whose accessible name carries the
/// kind ("Lights: Hidden").
fn icon_filter_menu(ui: &mut egui::Ui, layout: &mut ViewportLayout) {
    let pane = layout.active.min(3);
    let icons = &mut layout.display_mut(pane).icons;
    ui.menu_button(tr!("ed-viewport-icons-by-kind", "Icons by kind"), |ui| {
        egui::Grid::new("icon_states").num_columns(4).show(ui, |ui| {
            for (name, _) in crate::views::IconFilters::KINDS {
                let Some(mut state) = icons.state(name) else {
                    continue;
                };
                let before = state;
                let kind = icon_kind_label(name);
                ui.label(&kind);
                for option in crate::views::IconState::ALL {
                    let text = icon_state_label(option);
                    let response = ui.radio_value(&mut state, option, &text);
                    let spoken = format!("{kind}: {text}");
                    let selected = state == option;
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(egui::WidgetType::RadioButton, true, selected, &spoken)
                    });
                }
                ui.end_row();
                if state != before {
                    icons.set_state(name, state);
                }
            }
        });
        ui.separator();
        ui.add(
            egui::Slider::new(&mut icons.size_percent, crate::views::IconFilters::SIZE_RANGE)
                .text(tr!("ed-viewport-icon-size", "Icon size"))
                .suffix(" %"),
        );
        ui.add(
            egui::Slider::new(
                &mut icons.opacity_percent,
                crate::views::IconFilters::OPACITY_RANGE,
            )
            .text(tr!("ed-viewport-icon-opacity", "Icon opacity"))
            .suffix(" %"),
        );
    });
}

/// The largest side, in pixels, a pane renders at (egui's texture limit is 2048).
const PANE_MAX_SIDE: f32 = 2040.0;

/// The pixel size a viewport pane of `points` (egui points) renders at, on a window of
/// `pixels_per_point`: the pixels the pane covers on screen (a Retina or HiDPI window has more
/// than one per point; X04), rounded to whole pixels, then sized by [`pane_buffer_size`] (neither
/// side past `PANE_MAX_SIDE`, at least 16 pixels a side, the pane's aspect kept). A scale that is
/// not a positive finite number counts as one pixel per point.
fn pane_render_size(points: egui::Vec2, pixels_per_point: f32) -> Vec2 {
    let scale = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let size = points * scale;
    let [width, height] = pane_buffer_size(Vec2::new(size.x.round(), size.y.round()));
    Vec2::new(width as f32, height as f32)
}

/// Pixel size of the picture requested for a pane of `pane` pixels.
///
/// Clamps the long side to `PANE_MAX_SIDE`, then grows both axes by the same factor so the short
/// side can reach 16 without changing the pane's aspect. Each axis is then floored to an integer
/// of at least 16 and capped at `PANE_MAX_SIDE` again: a pane thinner than 16 : `PANE_MAX_SIDE`
/// (a squeezed panel, a zero-height pane under a wrapped toolbar) would otherwise grow its long
/// side past egui's texture limit (a 268 × 0 pane asked for 4288 × 16; ADR-8366), so such a pane
/// alone loses its aspect. The picture is still drawn stretched across the whole pane; any other
/// buffer has the pane's aspect, so the projection matches what the user sees.
#[must_use]
pub(crate) fn pane_buffer_size(pane: Vec2) -> [u32; 2] {
    const FLOOR: f32 = 16.0;
    let pane_x = pane.x.max(1.0);
    let pane_y = pane.y.max(1.0);
    let shrink = (pane_x / PANE_MAX_SIDE).max(pane_y / PANE_MAX_SIDE).max(1.0);
    let fit_x = pane_x / shrink;
    let fit_y = pane_y / shrink;
    let grow = (FLOOR / fit_x).max(FLOOR / fit_y).max(1.0);
    let width = (fit_x * grow).floor().clamp(FLOOR, PANE_MAX_SIDE) as u32;
    let height = (fit_y * grow).floor().clamp(FLOOR, PANE_MAX_SIDE) as u32;
    [width, height]
}

/// Maps a pointer in pane points into the picture's pixels.
///
/// X uses the integer buffer width over the pane width, and Y the integer buffer height over
/// the pane height. The result is clamped to the last pixel so an edge click is inside the
/// id buffer.
#[must_use]
pub(crate) fn pane_pointer_px(local: Vec2, pane: Vec2, buffer: [u32; 2]) -> Vec2 {
    let pane_x = pane.x.max(1.0);
    let pane_y = pane.y.max(1.0);
    let x = (local.x * buffer[0] as f32 / pane_x).clamp(0.0, buffer[0].saturating_sub(1) as f32);
    let y = (local.y * buffer[1] as f32 / pane_y).clamp(0.0, buffer[1].saturating_sub(1) as f32);
    Vec2::new(x, y)
}

/// Aspect ratio the transform gizmo's projection uses: the integer picture, which matches the
/// buffer the pane draws.
#[must_use]
pub(crate) fn pane_gizmo_aspect(buffer: [u32; 2]) -> f32 {
    buffer[0] as f32 / buffer[1].max(1) as f32
}

/// Runs and draws pane `rect`'s transform gizmo over `targets`: what transform-gizmo-egui's
/// `GizmoExt::interact` does, without its cursor widget (ADR-7674, amending ADR-8870 and
/// ADR-7593 (3)).
///
/// `GizmoExt::interact` registers a 1x1 click-and-drag widget under the pointer every frame
/// (id `ui.id().with("_interaction")`, the same in every pane) only to learn whether anything
/// covers the gizmo. egui gives that topmost widget the hover and every drag, so a pane tool that
/// reads the pane's response after the press (the spline grips) lost the pointer position for the
/// whole drag whenever the gizmo was shown. Here no widget is registered: the pane's own response answers the gizmo's question, so each
/// press has one owner, decided at press time. The gizmo takes it when a handle was under the
/// pointer (its focus; the pane reads it as `gizmo_active` and keeps its box select, picking,
/// Alt-orbit and spline grips off); otherwise the pane and its tools do.
///
/// The gizmo sees the pointer only while the pane is hovered and no button is held, or on the
/// press frame itself, so a drag that began elsewhere never highlights or grabs a handle it
/// passes over. The drag then runs on the raw primary button, as the crate's does.
///
/// The update-and-paint sequence follows transform-gizmo-egui 0.11.0 `GizmoExt::interact`
/// (MIT OR Apache-2.0, THIRD_PARTY_NOTICES.md; docs/provenance.md row of ADR-7674).
fn gizmo_update(
    ui: &egui::Ui,
    gizmo: &mut transform_gizmo_egui::Gizmo,
    response: &egui::Response,
    targets: &[transform_gizmo_egui::math::Transform],
    enabled: bool,
    final_sample: bool,
) -> Option<(
    transform_gizmo_egui::GizmoResult,
    Vec<transform_gizmo_egui::math::Transform>,
)> {
    let (cursor, pressed, down, any_down, any_pressed) = ui.input(|i| {
        (
            i.pointer.hover_pos().unwrap_or_default(),
            i.pointer.button_pressed(egui::PointerButton::Primary),
            i.pointer.button_down(egui::PointerButton::Primary),
            i.pointer.any_down(),
            i.pointer.any_pressed(),
        )
    });
    gizmo.update(
        transform_gizmo_egui::GizmoInteraction {
            cursor_pos: (cursor.x, cursor.y),
            hovered: enabled && response.hovered() && (!any_down || any_pressed),
            drag_started: enabled && pressed,
            dragging: enabled && (down || final_sample),
        },
        targets,
    )
}

fn paint_gizmo(ui: &egui::Ui, gizmo: &transform_gizmo_egui::Gizmo) {
    let viewport = gizmo.config().viewport;
    let clip = if viewport.is_finite() {
        viewport
    } else {
        ui.clip_rect()
    };
    let draw = gizmo.draw();
    let vertices = draw
        .vertices
        .into_iter()
        .zip(draw.colors)
        .map(|(pos, [r, g, b, a])| egui::epaint::Vertex {
            pos: pos.into(),
            uv: egui::Pos2::ZERO,
            color: egui::Rgba::from_rgba_premultiplied(r, g, b, a).into(),
        })
        .collect();
    egui::Painter::new(ui.ctx().clone(), ui.layer_id(), clip).add(egui::Mesh {
        indices: draw.indices,
        vertices,
        ..Default::default()
    });
}

/// Applies view changes (the axis widget's, the camera step keys') to pane `index` of
/// `instance`, and stops the pane's running eased moves so they do not undo them.
fn apply_view_ops(
    world: &mut World,
    instance: &mut ViewportInstance,
    panel: PanelKind,
    index: usize,
    ops: &[crate::pane_view::ViewOp],
) {
    let kind = instance.layout.panes[index.min(3)].kind;
    let mut perspective = instance.camera.clone();
    for op in ops {
        crate::pane_view::apply(&mut instance.layout, &mut perspective, index, *op);
    }
    instance.camera = perspective;
    if let Some(mut eases) = world.get_resource_mut::<crate::viewport_ops::CameraEases>() {
        eases
            .moves
            .remove(&pane_ease_key(panel, kind, instance.id, index));
        eases.moves.remove(&pane_ease_key(
            panel,
            crate::views::ViewKind::Perspective,
            instance.id,
            index,
        ));
    }
}

/// Makes [`main_viewport_warming`] answer `true` without a render device.
#[cfg(test)]
#[derive(Resource)]
struct ForceViewportWarming;

/// Whether the edit viewport's pipelines are still compiling on the background thread, so a main
/// pane shows its placeholder: no picture and no id buffer. `false` without a device, for an
/// instance panel and while the pane shows a play world.
fn main_viewport_warming(
    world: &mut World,
    device: Option<&regia_render::RenderDevice>,
    panel: PanelKind,
) -> bool {
    #[cfg(test)]
    if world.contains_resource::<ForceViewportWarming>() {
        return true;
    }
    matches!(panel, PanelKind::Main)
        && !world.contains_resource::<crate::render::PlayWorld>()
        && device.is_some_and(|device| !crate::play_warm::prepare_main_viewport(world, device))
}

/// One pane of `instance`: render, overlays, input. Returns what it drew.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)] // one pane's draw + input in order
fn viewport_pane(
    ui: &mut egui::Ui,
    world: &mut World,
    device: Option<&regia_render::RenderDevice>,
    state: &mut ViewportPanelState,
    instance: &mut ViewportInstance,
    stats: &mut ViewportStats,
    panel: PanelKind,
    index: usize,
    rect: egui::Rect,
) -> InstancePane {
    let id = match panel {
        PanelKind::Main => ui.id().with(("viewport-pane", index)),
        PanelKind::Instance => ui.id().with(("viewport-pane", instance.id, index)),
    };
    // Who holds the keyboard before the pane's `interact` can hand it on: the gate of the Rig
    // Graph's Tab in the pane (`rig_graph_panel::gesture::PaneKeyboard`).
    let pane_keyboard = crate::rig_graph_panel::gesture::PaneKeyboard::before_layout(ui, id);
    let response = ui.interact(rect, id, egui::Sense::click_and_drag());
    // FU-9 (`docs/evidence/editor-a11y-2026-11.md`): the pane is a focusable widget named for
    // screen readers. Keyboard focus on it makes it the active pane below, so Tab reaches the
    // viewport and its hotkeys without a click. No hover text: a pane-sized tooltip would
    // follow the pointer across the whole viewport.
    let mut pane_name = tr!(
        "ed-viewport-pane-name",
        "Viewport pane { $index }",
        index = index + 1
    );
    // A running keyboard box select names its keys on the pane (`selection.keyboard_box`).
    if crate::region_select::keyboard_box_in(world, id) {
        let anchored = world
            .get_resource::<crate::region_select::KeyboardBox>()
            .is_some_and(|b| b.anchor.is_some());
        pane_name = crate::region_select::keyboard_box_name(&pane_name, anchored);
    }
    let drag_pane = DragPane(panel, instance.id, index, ui.ctx().viewport_id());
    let gizmo_modal = LevelGizmoDrag::capture_input(ui.ctx(), world);
    let response = crate::a11y_audit::spoken_only(response, egui::WidgetType::Panel, &pane_name);
    // The localization text picker reads the runtime UI text under the pointer (ADR-13377).
    let picked_world = if world.contains_resource::<crate::render::PlayWorld>() {
        crate::loc_panel::text_pick::PickWorld::Play
    } else {
        crate::loc_panel::text_pick::PickWorld::Edit
    };
    crate::loc_panel::text_pick::pane_hover(world, &response, rect, picked_world);
    crate::ortho_panes::ensure_cache(world);
    let mut layout = instance.layout.clone();
    crate::clean_capture::mask(world, &mut layout);
    let settings = instance.settings.clone();
    let (kind, mut camera) = instance.pane_camera(index);
    let camera_before = camera.clone();
    // The axis orientation widget registers over the pane so its clicks and drags are its own;
    // it is drawn later, above the picture. None in game view or on the possessed play view.
    let axis_widget = (!instance.layout.game_view
        && !(instance.layout.possessed && world.contains_resource::<crate::render::PlayWorld>()))
    .then(|| crate::axis_widget::interact(ui, id, rect, index, kind, &camera))
    .flatten();
    let over_axis_widget = axis_widget
        .as_ref()
        .is_some_and(crate::axis_widget::AxisWidget::owns_pointer);
    let axis_widget_active = axis_widget
        .as_ref()
        .is_some_and(|w| w.response.hovered() || w.response.has_focus());
    let selection = world.resource::<Selection>().clone();
    // The pane's own icon filters (ADR-7770).
    let show = layout.pane_show(index);
    let grid_on = show.grid && settings.grid;
    let size = rect.size();
    // Hotkeys go to the panel the pointer was last over (ctx-wide, so several instance panels
    // never all react); the main viewport keeps them until an instance panel is hovered.
    // Keyboard focus on the pane activates it the same way (FU-9).
    if response.hovered() || response.clicked() || response.has_focus() || axis_widget_active {
        instance.layout.active = index;
        let keys = keys_id(ui, panel, instance.id);
        ui.ctx().data_mut(|data| data.insert_temp(key_focus_id(), keys));
    }
    // The pane pilot commands and the camera preview act on (ADR-14929): the active pane of the
    // panel that holds the keys.
    let pane_key = crate::viewport_pilot::PaneKey {
        instance: (panel == PanelKind::Instance).then_some(instance.id),
        pane: index,
    };
    let focused = instance.layout.active == index && panel_has_keys(ui, panel, instance.id);
    if focused {
        crate::viewport_pilot::note_focus(world, pane_key);
    }
    let paused = crate::window_visibility::panes_paused(ui.ctx(), world);
    // A main pane on its placeholder has no id buffer: nothing on it can be picked or boxed.
    let viewport_warming = main_viewport_warming(world, device.filter(|_| !paused), panel);
    if viewport_warming {
        ui.ctx().request_repaint();
    }
    // The keyboard box select's keys are read before the id buffer is requested, so the frame
    // that confirms it draws the ids it selects from.
    let keyboard_box = {
        let has_keys = panel_has_keys(ui, panel, instance.id);
        let keys_free = !ui.ctx().egui_wants_keyboard_input() || response.has_focus();
        let active = instance.layout.active == index && has_keys && keys_free && !gizmo_modal;
        if viewport_warming && active && crate::region_select::keyboard_box_in(world, id) {
            crate::region_select::hold_keyboard_box_confirm(ui);
        }
        crate::region_select::keyboard_box_keys(ui, world, &response, active)
    };

    // Render at the pane's physical pixels (clamped to egui's texture limit, aspect kept);
    // pointers map from points into that buffer per axis.
    let render_size = pane_render_size(size, ui.ctx().pixels_per_point());
    let pane = Vec2::new(size.x, size.y);
    let buffer = [render_size.x as u32, render_size.y as u32];
    // The id buffer also depth-tests the grid. Only a real pointer click over the pane picks
    // (ADR-8870): `response.clicked()` is also true for Enter or Space on the focused pane
    // (egui's fake click). The gizmo's own handles keep the click from picking through
    // `gizmo_active` below (ADR-7674).
    // A click on the axis widget is the widget's, not a pick.
    let pointer_clicked =
        ui.input(|i| i.pointer.primary_clicked()) && response.contains_pointer() && !over_axis_widget;
    let wants_ids = pointer_clicked
        || response.drag_stopped()
        || matches!(
            keyboard_box,
            crate::region_select::KeyboardBoxStep::Confirm { .. }
        )
        || grid_on
        || (show.outline && !selection.entities().is_empty())
        || (show.outline && crate::collab::needs_ids(world));
    // The hover pre-highlight reads this same buffer and never asks for one (ADR-7769).
    if wants_ids {
        PANE_ID_REQUESTS.with(|count| count.set(count.get() + 1));
    }
    // `ViewportReferences` belongs to the main viewport's panes; instances have none (F2).
    let reference = match panel {
        PanelKind::Main => world
            .get_resource::<crate::reference::ViewportReferences>()
            .and_then(|r| r.panes.get(&index).cloned()),
        PanelKind::Instance => None,
    };
    // The GPU path (ADR-1555) keeps the picture in a texture egui samples; a reference image is
    // composited on the CPU, so such a pane reads back.
    let textures = world
        .get_resource::<crate::pane_texture::PaneTextures>()
        .filter(|t| t.gpu_enabled() && reference.is_none())
        .cloned();
    // Nobody sees the panes of a hidden main window: no render, and the last picture stays
    // registered for the moment the window comes back (ADR-16811).
    let texture_key = crate::pane_texture::PaneKey {
        instance: match panel {
            PanelKind::Main => None,
            PanelKind::Instance => Some(instance.id),
        },
        pane: index,
    };
    if paused && let Some(textures) = &textures {
        textures.hold(texture_key);
    }
    let drawn = device
        .filter(|_| !paused && !viewport_warming)
        .and_then(|device| {
            let request = crate::render::PaneRequest {
                pane: index,
                kind,
                camera: camera.clone(),
                width: render_size.x as u32,
                height: render_size.y as u32,
                ids: wants_ids,
                warm_frames: 0,
                // The pane's View mode (ADR-7770): the same field `editor.capture_viewport` sets.
                debug_view: layout.display(index).view_mode.debug_view(),
                reference,
            };
            match (panel, textures.is_some()) {
                (PanelKind::Main, false) => {
                    crate::render::render_pane(device, world, &request).map(PaneDrawn::Cpu)
                }
                (PanelKind::Main, true) => {
                    crate::render::render_pane_gpu(device, world, &request).map(PaneDrawn::Gpu)
                }
                (PanelKind::Instance, false) => {
                    crate::render::render_instance_pane(device, world, instance, &request).map(PaneDrawn::Cpu)
                }
                (PanelKind::Instance, true) => {
                    crate::render::render_instance_pane_gpu(device, world, instance, &request)
                        .map(PaneDrawn::Gpu)
                }
            }
        });
    if viewport_warming {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Preparing viewport…",
            egui::FontId::proportional(13.0),
            ui.visuals().weak_text_color(),
        );
    }
    // The main viewport's Lit perspective picture is the project thumbnail's source: the handle
    // only, no copy (ADR-8886).
    if matches!(panel, PanelKind::Main)
        && matches!(kind, crate::views::ViewKind::Perspective)
        && matches!(
            layout.display(index).view_mode.debug_view(),
            regia_render::DebugViewMode::Lit
        )
        && let (Some(device), Some(PaneDrawn::Gpu(frame))) = (device, drawn.as_ref())
    {
        crate::last_viewport_frame::note(world, device, &frame.target);
    }
    let view = drawn.as_ref().map_or_else(
        || crate::ortho_panes::pane_view(world, kind, &camera),
        PaneDrawn::view,
    );
    // Content drops run after this UI, so keep the pointer ray while the cursor is over the pane.
    if response.hovered()
        && let Some(pointer) = response.hover_pos()
    {
        let delta = pointer - rect.left_top();
        let local = pane_pointer_px(Vec2::new(delta.x, delta.y), pane, buffer);
        let (origin, direction) = view.ray(local, render_size);
        let target_depth = (view.target - origin).dot(direction);
        world.insert_resource(crate::content::ViewportDropAim {
            origin,
            direction,
            target_depth,
        });
        // The ghost of an asset dragged from the Content Browser (P-067, ADR-7769).
        crate::content::update_drop_preview(ui.ctx(), world);
        // What a release does with the held modifiers (ADR-14938).
        crate::content_place::hint_ui(ui, world, rect);
    }
    // A paused pane keeps its size, so pointer and agent coordinates stay valid.
    let unpainted_size = if paused && device.is_some() {
        buffer
    } else {
        [0, 0]
    };
    let drawn_size = drawn.as_ref().map_or(unpainted_size, PaneDrawn::size);
    let drawn_pane = InstancePane {
        index,
        kind,
        view,
        size: drawn_size,
    };
    let possessed = drawn.as_ref().is_some_and(|d| d.info().possessed);
    // Hover pre-highlight (P-071, ADR-7769): the entity under the pointer, from the id buffer the
    // pane already read, while no drag, button or content drag is active.
    let hover = (!possessed
        && show.outline
        && response.hovered()
        && state.drag.is_none()
        && !ui.input(|i| i.pointer.any_down())
        && !egui::DragAndDrop::has_any_payload(ui.ctx())
        && !crate::measure_tool::MeasureTool::is_active(world)
        && !crate::grow_select::ui::GrowTool::is_active(world))
    .then(|| response.hover_pos())
    .flatten()
    .and_then(|pointer| {
        let ids = drawn.as_ref().and_then(PaneDrawn::ids)?;
        let delta = pointer - rect.left_top();
        let local = pane_pointer_px(Vec2::new(delta.x, delta.y), pane, buffer);
        crate::overlays::hover_target(
            world,
            ids,
            local,
            ui.input(|i| crate::os_input::primary_held(i.modifiers, crate::os_input::KeyOs::host())),
        )
    });
    // A click on the possessed play view captures the mouse (Shift+F1 releases it; specs/19 § 4).
    // A pointer click only: Enter or Space on the focused pane is not a click (ADR-8870).
    if possessed && pointer_clicked {
        world.insert_resource(crate::play_input::CaptureClick);
    }
    let mut drawn = drawn;
    let view_label = if possessed {
        tr!("ed-viewport-game-camera-f8-ejects", "game camera (F8 ejects)")
    } else {
        format!("{} · {}", kind.label(), layout.pane_quality(index).label())
    };
    let overlay_blur = settings.overlay_blur;
    if let Some(drawn) = drawn.as_mut() {
        stats.last = Some(drawn.info().clone());
        stats.record_pane(ui.input(|input| input.time), drawn.path());
        // The chips go behind the text below; the picture under them is blurred before egui reads it.
        if overlay_blur > 0.0 {
            let mut chips = vec![view_label_chip(rect, &view_label_galley(ui, view_label.clone()))];
            if layout.display(index).show.stats {
                chips.push(stats_chip(ui, rect, stats).1);
            }
            match &mut *drawn {
                PaneDrawn::Cpu(frame) => {
                    let blurred = crate::viewport_blur::blur_image_behind_chips(
                        &mut frame.image,
                        rect,
                        &chips,
                        overlay_blur,
                    );
                    world
                        .get_resource_or_insert_with(crate::viewport_blur::ViewportBlurState::default)
                        .chips = blurred;
                }
                PaneDrawn::Gpu(frame) => {
                    if let Some(device) = device {
                        crate::viewport_blur::blur_behind_chips(
                            world,
                            device,
                            &frame.target,
                            rect,
                            &chips,
                            overlay_blur,
                        );
                    }
                }
            }
        }
        let name = match panel {
            PanelKind::Main => format!("viewport-render-{index}"),
            PanelKind::Instance => format!("viewport-render-{}-{index}", instance.id),
        };
        let full_uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0));
        match &mut *drawn {
            PaneDrawn::Cpu(frame) => {
                if grid_on && !possessed {
                    crate::overlays::paint_grid_spec(
                        frame,
                        kind,
                        &crate::theme::tokens(world).overlay,
                        &crate::grid_display::GridSpec::of(world),
                    );
                }
                if show.outline && !possessed {
                    crate::overlays::paint_outline(frame, world);
                }
                if let Some(hover) = hover {
                    crate::overlays::paint_hover_outline(frame, world, hover);
                }
                // One kept texture per pane, updated in place; the picture moves into it (nothing
                // reads it after this), no full-pane copy (ADR-10809).
                let picture = std::mem::take(&mut frame.image);
                let texture = crate::pane_stamps::show(ui.ctx(), world, &name, picture, false);
                ui.painter().image(texture, rect, full_uv, egui::Color32::WHITE);
                crate::last_viewport_frame::note_presentation(ui.ctx());
            }
            PaneDrawn::Gpu(frame) => {
                match textures
                    .as_ref()
                    .and_then(|t| t.submit(texture_key, &frame.target))
                {
                    Some(id) => {
                        ui.painter().image(id, rect, full_uv, egui::Color32::WHITE);
                        crate::last_viewport_frame::note_presentation(ui.ctx());
                    }
                    // Registered at the end of this frame: the next one paints the picture.
                    None => {
                        ui.painter()
                            .rect_filled(rect, 2.0, egui::Color32::from_rgb(24, 24, 28));
                    }
                }
                // Grid and outline are opaque pixel stamps over the picture: stamp them into a
                // transparent image (they need the id buffer on the CPU) and lay it on top.
                let stamp_grid = grid_on && !possessed;
                let stamp_outline = show.outline && !possessed;
                if stamp_grid || stamp_outline || hover.is_some() {
                    let [width, height] = frame.size();
                    let stamp_name = format!("{name}-overlay");
                    // The stamp's buffer is kept between draws and its upload skipped while the
                    // stamped pixels stay the same, as in an idle editor (ADR-10809).
                    let mut overlay = crate::render::PaneFrame {
                        image: crate::pane_stamps::blank(
                            world,
                            &stamp_name,
                            [width as usize, height as usize],
                        ),
                        view: frame.view,
                        ids: frame.ids.take(),
                        info: crate::render::PaneInfo::default(),
                    };
                    if stamp_grid {
                        crate::overlays::paint_grid_spec(
                            &mut overlay,
                            kind,
                            &crate::theme::tokens(world).overlay,
                            &crate::grid_display::GridSpec::of(world),
                        );
                    }
                    if stamp_outline {
                        crate::overlays::paint_outline(&mut overlay, world);
                    }
                    if let Some(hover) = hover {
                        crate::overlays::paint_hover_outline(&mut overlay, world, hover);
                    }
                    frame.ids = overlay.ids.take();
                    let texture = crate::pane_stamps::show(ui.ctx(), world, &stamp_name, overlay.image, true);
                    ui.painter().image(texture, rect, full_uv, egui::Color32::WHITE);
                }
            }
        }
    } else {
        ui.painter()
            .rect_filled(rect, 2.0, egui::Color32::from_rgb(24, 24, 28));
    }
    // A fullscreen video section of the sequence preview, over the perspective pane (ADR-8591).
    if kind == crate::views::ViewKind::Perspective {
        crate::seq_tracks::paint_preview_overlay(ui, rect, world);
    }
    let frame = drawn;
    let drawn = drawn_pane;

    // Overlays (in pane points: the shapes are built at the pane's logical size).
    let size_vec = Vec2::new(size.x, size.y);
    let mut review_pin_active = false;
    if !possessed {
        let mut flags = show;
        flags.grid = frame.is_none() && grid_on; // stamped into the picture when there is one
        // Shown helper kinds are tested against the pane's id buffer (VPD-05, ADR-14912).
        let depth = frame
            .as_ref()
            .and_then(PaneDrawn::ids)
            .and_then(|ids| crate::overlays::OverlayDepth::new(ids, size_vec));
        let mut shapes = crate::overlays::build_overlays_with_depth(
            world,
            &view,
            kind,
            size_vec,
            flags,
            settings.audio,
            depth.as_ref(),
        );
        // Show ▸ Post volumes (ADR-7593); in the shown state under the x-ray helpers.
        if flags.post_volumes {
            if flags.icon_filter.is_depth_tested("volumes") {
                let mut behind = crate::volume_overlay::post_volume_shapes_with_depth(
                    world,
                    &view,
                    size_vec,
                    depth.as_ref(),
                );
                behind.append(&mut shapes);
                shapes = behind;
            } else {
                shapes.extend(crate::volume_overlay::post_volume_shapes(world, &view, size_vec));
            }
        }
        if !layout.game_view {
            shapes.extend(crate::volume_overlay::weather_volume_shapes(
                world, &view, size_vec,
            ));
        }
        if settings.labels && !layout.game_view {
            for entity in selection.entities() {
                if let Some(position) = world_position(world, *entity)
                    && let Some(p) = view.project(position, size_vec)
                {
                    shapes.push(crate::overlays::OverlayShape::Text {
                        at: p + Vec2::new(6.0, -6.0),
                        text: crate::outliner::display_name(world, *entity),
                        color: egui::Color32::from_rgb(255, 220, 120),
                    });
                }
            }
        }
        crate::overlays::paint_shapes_egui(ui.painter(), rect, &shapes);
        // The resolution preview frame and safe-area guides (ADR-7744), in the perspective pane.
        if kind == crate::views::ViewKind::Perspective
            && let Some(preview) = world.get_resource::<crate::resolution_preview::ResolutionPreview>()
        {
            crate::resolution_preview::paint(ui.painter(), rect, preview);
        }
    }
    if possessed {
        let shapes = crate::overlays::play_debug_shapes_for_pane(world, &view, size_vec, &layout, index);
        crate::overlays::paint_shapes_egui(ui.painter(), rect, &shapes);
    } else {
        // The selected entity's debug overlays and the visual log's shapes are part of
        // `build_overlays_for` above; building and painting them a second time here doubled
        // their cost and their alpha (ADR-10809).
        if !layout.game_view {
            review_pin_active = crate::review_notes::pins(ui, world, &view, rect, (instance.id, index));
        }
    }
    if overlay_blur > 0.0 {
        let chip = view_label_chip(rect, &view_label_galley(ui, view_label.clone()));
        ui.painter().rect_filled(
            chip,
            3.0,
            egui::Color32::from_black_alpha(crate::viewport_blur::FROSTED_CHIP_ALPHA),
        );
    }
    ui.painter().text(
        rect.right_top() + egui::vec2(-6.0, 4.0),
        egui::Align2::RIGHT_TOP,
        view_label,
        egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
        egui::Color32::from_gray(200),
    );
    if let Some(widget) = axis_widget.as_ref().filter(|_| !possessed) {
        crate::axis_widget::paint(ui, crate::theme::tokens(world), widget);
    }
    // Pane badges (ADR-7770): Realtime off, and the settings that differ from their defaults.
    let warn = crate::theme::tokens(world).warn;
    let actions = crate::viewport_badges::draw_badges(
        ui,
        rect,
        &layout,
        instance.settings.realtime,
        index,
        warn,
        crate::viewport_badges::fov_badge(kind, camera.fov_deg),
    );
    // The field-of-view badge's click: the camera is this function's (ADR-14911).
    if actions.reset_fov {
        camera.fov_deg = crate::pane_nav_modes::default_fov();
    }
    if crate::viewport_badges::apply_actions(&actions, &mut instance.layout, &mut instance.settings, index)
        && panel == PanelKind::Main
    {
        let realtime = instance.settings.realtime;
        world
            .get_resource_or_insert_with(ViewportSettings::default)
            .realtime = realtime;
    }
    // Split-screen play (specs/19 § 4): one outlined, labeled viewport per local player.
    if possessed {
        for (player, pane) in crate::pie::split_screen_panes(world, rect) {
            ui.painter().rect_stroke(
                pane,
                0.0,
                egui::Stroke::new(1.0, egui::Color32::from_white_alpha(140)),
                egui::StrokeKind::Inside,
            );
            ui.painter().text(
                pane.left_top() + egui::vec2(6.0, 4.0),
                egui::Align2::LEFT_TOP,
                format!("P{}", u16::from(player) + 1),
                egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
                egui::Color32::from_gray(220),
            );
        }
    }
    if layout.display(index).show.stats {
        let (galley, bg) = stats_chip(ui, rect, stats);
        let alpha = if overlay_blur > 0.0 {
            crate::viewport_blur::FROSTED_CHIP_ALPHA
        } else {
            160
        };
        ui.painter()
            .rect_filled(bg, 3.0, egui::Color32::from_black_alpha(alpha));
        ui.painter()
            .galley(bg.left_top() + egui::vec2(4.0, 3.0), galley, egui::Color32::WHITE);
    }
    // The information overlay (VPD-08): the drawn frame's camera, resolution and view mode.
    if matches!(panel, PanelKind::Main)
        && let Some(frame) = frame.as_ref()
    {
        world
            .get_resource_or_insert_with(crate::pane_info::PaneRenderSizes::default)
            .panes[index.min(3)] = Some(frame.info().render_size);
    }
    if layout.display(index).show.info {
        let pane_info = match frame.as_ref() {
            Some(frame) => {
                let info = frame.info();
                crate::pane_info::PaneInfoText::new(
                    kind,
                    &view,
                    Some(info.render_size),
                    info.screen_percentage,
                    info.view_mode,
                )
            }
            None => crate::pane_info::pane_info_text(world, &layout, index),
        };
        crate::pane_info::paint(ui, world, rect, index, &pane_info);
    }

    let kit_painting = kind == crate::views::ViewKind::Perspective
        && !possessed
        && crate::kit_paint::viewport_input(ui, world, &response, &camera, size_vec);
    if kit_painting {
        crate::kit_paint::paint_overlay(ui, world, &camera, response.rect);
    }
    // The grow select tool takes the primary button the same way.
    let growing = kind == crate::views::ViewKind::Perspective
        && !possessed
        && !kit_painting
        && crate::grow_select::ui::viewport_input(ui, world, &response, &camera, size_vec);
    if growing {
        crate::grow_select::ui::paint_overlay(ui, world, &camera, response.rect);
    }
    let kit_painting = kit_painting || growing;
    // Terrain tool (perspective panes): brush outline + status, then its input. While it is
    // on, the left button sculpts instead of box-selecting or picking.
    if kind == crate::views::ViewKind::Perspective && !possessed && !kit_painting {
        crate::terrain_corridor::paint_overlay(ui, world, &camera, response.rect);
        crate::terrain_tool::paint_overlay(ui, world, &camera, response.rect);
        crate::terrain_tool::viewport_input(ui, world, &response, &camera, size_vec);
        // The cloth panel's paint mode (spec 55 § 6): left-drag paints the sim mesh.
        crate::cloth_panel::viewport_input(ui, world, &response, &camera, size_vec);
    }
    // The Fracture panel's click modes (ADR-9750): a click picks a support chunk or hits the test.
    let fracture_clicking = kind == crate::views::ViewKind::Perspective
        && !kit_painting
        && !possessed
        && crate::fracture_tools::viewport_input(ui, world, &response, &camera, size_vec);
    // 2D mode (front panes, ADR-1889): bounds, grid and hover cell, then tile strokes. While it
    // is on, the left button paints instead of box-selecting or picking.
    let mode2d_pane = kind == crate::views::ViewKind::Front && !possessed && crate::mode2d::is_active(world);
    if mode2d_pane {
        crate::mode2d::paint_overlay(ui, world, &view, response.rect);
        crate::mode2d::viewport_input(ui, world, &response, &view, size_vec);
        // The zoom readout (ADR-12771) changes this pane's camera, stored at the end of the frame.
        crate::zoom2d::pane_readout(ui, world, &mut camera, response.rect, index);
    }
    // Interactive 3D UV projection gizmo handles (ADR-16593): while active, draws the oriented
    // planar/box/cylinder cage and handles over the 3D pane and claims handle drags before
    // polygon-modeling selection or entity picking.
    let uv_projection_gizmo = kind == crate::views::ViewKind::Perspective
        && !possessed
        && !kit_painting
        && crate::uv_editor::is_projection_gizmo_live(world)
        && {
            crate::uv_editor::paint_projection_gizmo_overlay(ui, world, &camera, response.rect);
            crate::uv_editor::viewport_projection_gizmo_input(ui, world, &response, &camera, size_vec)
        };
    // Polygon modeling (spec 127 § 8, ADR-10879): wireframe and selection overlay, then its keys
    // and pointer. While it owns the pointer, box select and entity picking stand aside.
    let modeling = kind == crate::views::ViewKind::Perspective && !possessed && !kit_painting && {
        crate::modeling::paint_overlay(ui, world, &camera, response.rect);
        !uv_projection_gizmo && crate::modeling::viewport_input(ui, world, &response, &camera, size_vec)
    };
    let sculpting = kit_painting
        || uv_projection_gizmo
        || modeling
        || world
            .get_resource::<crate::terrain_tool::TerrainTool>()
            .is_some_and(|tool| tool.active);
    // Cloth paint mode (ADR-2884) owns the pointer while it paints a loaded document.
    let cloth_painting = world
        .get_resource::<crate::cloth_panel::ClothPanel>()
        .is_some_and(|panel| panel.painting && panel.doc().is_some());
    // Collider handles (ADR-2696): grips under the pointer take it from box select and picking. They
    // show where the transform gizmo would.
    // Procedural Path and Area (spec 67 § 5): click, drag, Backspace, C, Enter, Esc. While armed
    // the primary button draws instead of box-selecting. Spline handle drags take the pointer only
    // when that tool does not.
    let proc_size = egui::vec2(size_vec.x, size_vec.y);
    // One owner per press, decided at press time (ADR-7674): the gizmo owns a press that lands on
    // one of its handles (its focus, from last frame's hover, when this pane drew it), so the
    // spline grips, box select, picking and Alt-orbit leave it alone; any other press is the
    // pane's and its tools'.
    let gizmo_active = gizmo_modal || (state.gizmo_shown[index] && state.gizmos[index].is_focused());
    let proc_tool = kind == crate::views::ViewKind::Perspective
        && !kit_painting
        && !possessed
        && crate::procgen::tools::viewport_input(ui, world, &response, &camera, proc_size);
    let spline_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !proc_tool
        && !gizmo_active
        && crate::procgen::view::viewport_input(ui, world, &response, &camera, proc_size);
    let collider_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && crate::collider_handles::viewport_input(ui, world, &view, rect, index);
    // Reflection capture box and margin grips (ADR-7663), under the same tool toggle.
    let capture_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && !collider_grip
        && crate::capture_helper::viewport_input(ui, world, &view, rect, index);
    // Shared volume box face grips (post, fog, decal, audio, exposure; GIZ-07, ADR-14141).
    let volume_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && !collider_grip
        && !capture_grip
        && crate::volume_handles::viewport_input(ui, world, &view, rect, index);
    // Water spline width, depth and flow handles (WLD-13, ADR-14915).
    let water_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && !collider_grip
        && !capture_grip
        && !volume_grip
        && crate::water_spline::viewport_input(ui, world, &view, rect, index);
    // Grab points of the selection's vector fields marked for a handle (GIZ-19, ADR-14914). They
    // draw next to the transform gizmo, so a focused gizmo keeps the pointer unless a handle drag
    // is already running.
    let vector_dragging = world
        .get_resource::<crate::handles::vector_field::VectorHandleDrag>()
        .is_some_and(crate::handles::vector_field::VectorHandleDrag::dragging);
    let vector_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && !collider_grip
        && !capture_grip
        && !volume_grip
        && !water_grip
        && (!gizmo_active || vector_dragging)
        && crate::handles::vector_field::viewport_input(ui, world, &view, rect, index);
    // Smart-object slot and entrance handles of the open definition (ADR-7736), which replace the
    // gizmo on that object as the collider grips do.
    let slot_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && !collider_grip
        && !capture_grip
        && !volume_grip
        && !vector_grip
        && crate::smart_object_handles::viewport_input(ui, world, &view, rect, index);
    // The open VFX effect's emission-shape handles at the selection (FX-03, ADR-13331), which
    // replace the gizmo there while the VFX editor's switch is on.
    let vfx_shape_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && !collider_grip
        && !capture_grip
        && !volume_grip
        && !vector_grip
        && !slot_grip
        && crate::vfx_shape_handles::viewport_input(ui, world, &view, rect, index);
    // The Rig Graph's control gizmos while its viewport posing is on (spec 104 § 7, ADR-13591):
    // they draw over the pane and own the pointer on a control or during a drag.
    let rig_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && !collider_grip
        && !capture_grip
        && !vector_grip
        && !slot_grip
        && !vfx_shape_grip
        && !gizmo_active
        && crate::rig_graph_panel::gesture::viewport_input(
            ui,
            world,
            &view,
            rect,
            index,
            response.has_focus(),
            pane_keyboard,
        );
    // The active extension viewport tool's handles (ADR-7791), after every built-in owner.
    let extension_grip = !possessed
        && !instance.layout.game_view
        && !mode2d_pane
        && !sculpting
        && !cloth_painting
        && !proc_tool
        && !spline_grip
        && !collider_grip
        && !capture_grip
        && !volume_grip
        && !vector_grip
        && !slot_grip
        && !vfx_shape_grip
        && !rig_grip
        && !gizmo_active
        && crate::extension::viewport_tools::viewport_input(ui, world, &view, rect, index);
    if !instance.layout.game_view {
        crate::extension::viewport_tools::draw_overlays(ui, world, rect, index);
    }
    // The measure tool (P-069, ADR-7769) owns the primary button while it is on.
    let measuring = !possessed && !gizmo_active && {
        let to_pixel = |p: egui::Pos2| {
            let d = p - rect.left_top();
            pane_pointer_px(Vec2::new(d.x, d.y), pane, buffer)
        };
        let snap = crate::command_palette::hold_chord(world, "gizmo.vertex_snap").is_some_and(|chord| {
            crate::editor_keymap::chord_held(ui.ctx(), chord, crate::editor_keymap::physical_keys(world))
        });
        crate::measure_tool::viewport_input(
            ui,
            world,
            &response,
            &crate::measure_tool::MeasurePane {
                view: &view,
                pane: index,
                to_pixel: &to_pixel,
                buffer: render_size,
                snap,
            },
        )
    };
    let tool_active = measuring
        || review_pin_active
        || mode2d_pane
        || collider_grip
        || capture_grip
        || volume_grip
        || vector_grip
        || water_grip
        || slot_grip
        || vfx_shape_grip
        || rig_grip
        || extension_grip
        || sculpting
        || cloth_painting
        || proc_tool
        || spline_grip
        || fracture_clicking;

    // Box select: LMB drag (no Alt) in the pane, released → the ids inside the rectangle. A lasso
    // (P-064, ADR-7769) when the selection shape is Lasso or the lasso key (L) is held at the
    // drag start: the ids inside the freehand outline. Shift adds, Ctrl+Shift subtracts, Ctrl
    // toggles (`RegionMode`).
    let alt = ui.input(|i| i.modifiers.alt);
    if response.drag_started_by(egui::PointerButton::Primary)
        && !alt
        && !gizmo_active
        && !tool_active
        && let Some(pos) = response.interact_pointer_pos()
    {
        let start = ui.input(|i| i.pointer.press_origin()).unwrap_or(pos);
        state.drag = Some((index, start));
        let lasso_key = crate::command_palette::hold_chord(world, "selection.lasso").is_some_and(|chord| {
            crate::editor_keymap::chord_held(ui.ctx(), chord, crate::editor_keymap::physical_keys(world))
        });
        state.lasso.clear();
        if lasso_key || crate::selection::SelectionShape::lasso_on(world) {
            state.lasso.push(start);
        }
    }
    if let Some((drag_pane, start)) = state.drag
        && drag_pane == index
    {
        let stroke = egui::Stroke::new(1.0, crate::theme::tokens(world).overlay.selection_outline);
        if let Some(now) = ui.input(|i| i.pointer.hover_pos()) {
            if state.lasso.is_empty() {
                let band = egui::Rect::from_two_pos(start, now);
                ui.painter()
                    .rect_stroke(band, 0.0, stroke, egui::StrokeKind::Inside);
            } else {
                if state
                    .lasso
                    .last()
                    .is_none_or(|last| (*last - now).length() >= 2.0)
                {
                    state.lasso.push(now);
                }
                ui.painter()
                    .add(egui::Shape::closed_line(state.lasso.clone(), stroke));
            }
        }
        if response.drag_stopped() {
            state.drag = None;
            let outline = std::mem::take(&mut state.lasso);
            let end = response
                .interact_pointer_pos()
                .or_else(|| ui.input(|i| i.pointer.interact_pos()))
                .unwrap_or(start);
            let to_px = |p: egui::Pos2| {
                let d = p - rect.left_top();
                pane_pointer_px(Vec2::new(d.x, d.y), pane, buffer)
            };
            let ids = frame.as_ref().and_then(PaneDrawn::ids);
            // The box select mode and include-occluded preferences decide what the outline
            // selects (`region_select`); locked entities stay out.
            let shape = if outline.len() >= 3 {
                Some(crate::region_select::RegionShape::Lasso(
                    outline.iter().map(|p| to_px(*p).to_array()).collect(),
                ))
            } else if (end - start).length() > 4.0 {
                Some(crate::region_select::RegionShape::Rect(
                    to_px(start).to_array(),
                    to_px(end).to_array(),
                ))
            } else {
                None
            };
            let chosen = shape.filter(|_| !viewport_warming).map(|shape| {
                crate::region_select::select_in_shape(world, ids, &view, buffer, &shape, (None, None)).0
            });
            if let Some(chosen) = chosen {
                let mode = ui.input(|i| {
                    crate::selection::RegionMode::from_modifiers(
                        crate::os_input::primary_held(i.modifiers, crate::os_input::KeyOs::host()),
                        i.modifiers.shift,
                    )
                });
                let mut next = selection.clone();
                next.apply_region(&chosen, mode);
                world.insert_resource(next);
            }
        }
    }
    // The keyboard box select: Enter selects the box with the held modifiers' `RegionMode`,
    // under the same box select preferences as a drag.
    if let crate::region_select::KeyboardBoxStep::Confirm { anchor, cursor, mode } = keyboard_box {
        let to_px = |p: [f32; 2]| pane_pointer_px(Vec2::new(p[0], p[1]), pane, buffer).to_array();
        let shape = crate::region_select::RegionShape::Rect(to_px(anchor), to_px(cursor));
        let ids = frame.as_ref().and_then(PaneDrawn::ids);
        let (chosen, _) =
            crate::region_select::select_in_shape(world, ids, &view, buffer, &shape, (None, None));
        let mut next = world.resource::<Selection>().clone();
        next.apply_region(&chosen, mode);
        world.insert_resource(next);
    }
    crate::region_select::paint_keyboard_box(ui, world, &response);
    // The drop ghost (P-067) and the measure overlay (P-069), in pane points.
    if !possessed {
        let mut shapes = Vec::new();
        if response.hovered()
            && world
                .get_resource::<crate::content::DropPreview>()
                .is_some_and(|p| p.frame == ui.ctx().cumulative_frame_nr())
        {
            shapes.extend(crate::overlays::drop_preview_shapes(world, &view, size_vec));
        }
        shapes.extend(crate::measure_tool::overlay_shapes(world, &view, size_vec));
        if !shapes.is_empty() {
            crate::overlays::paint_shapes_egui(ui.painter(), rect, &shapes);
        }
    }
    // The pane's context menu (right-click or Shift+F10; ADR-13225): Play from here.
    let to_pixel = |local: egui::Vec2| pane_pointer_px(Vec2::new(local.x, local.y), pane, buffer);
    crate::viewport_context_menu::pane_menu(
        world,
        &response,
        &crate::viewport_context_menu::PaneHit {
            view: &view,
            render_size,
            to_pixel: &to_pixel,
        },
        !possessed && !kit_painting && !gizmo_modal,
    );

    // The camera before this frame's navigation input: any change below is navigation input,
    // which ends follow selection (ADR-14911).
    let camera_before_input = camera.clone();
    // Camera input. A primary drag that began on a gizmo handle stays the gizmo's (ADR-7674).
    // The navigation preset's chord table picks the gesture and `camera_nav` applies the invert
    // options, the orbit pivot, zoom toward the cursor and the fly speed (ADR-7755).
    let nav = world
        .get_resource::<crate::camera_nav::CameraNav>()
        .copied()
        .unwrap_or_default();
    // A secondary or middle drag that began on an overlay group belongs to the group's area in
    // egui; it still orbits and pans this pane (ADR-8532).
    let through = crate::viewport_overlays::camera_drag_through(ui.ctx(), rect);
    let held = |button| through && ui.input(|i| i.pointer.button_down(button));
    let hovered = !gizmo_modal && (response.hovered() || through);
    let primary_down = response.dragged_by(egui::PointerButton::Primary);
    let secondary_down = !kit_painting
        && (response.dragged_by(egui::PointerButton::Secondary) || held(egui::PointerButton::Secondary));
    let middle_down = response.dragged_by(egui::PointerButton::Middle) || held(egui::PointerButton::Middle);
    let drag_delta = if through {
        ui.input(|i| i.pointer.delta())
    } else {
        response.drag_delta()
    };
    let drag = Vec2::new(drag_delta.x, drag_delta.y);
    let (alt_held, shift_held) = ui.input(|i| (i.modifiers.alt, i.modifiers.shift));
    let held_button = if middle_down {
        Some(crate::camera_nav::NavButton::Middle)
    } else if secondary_down {
        Some(crate::camera_nav::NavButton::Secondary)
    } else if primary_down && !gizmo_active {
        // Alt+LMB on the gizmo is the duplicate drag (ADR-7204), not an orbit.
        Some(crate::camera_nav::NavButton::Primary)
    } else {
        None
    };
    // A pane with its rotation locked ignores orbit and look gestures (ADR-14911).
    let gesture = held_button
        .and_then(|button| nav.preset.gesture(button, alt_held, shift_held))
        .filter(|gesture| crate::pane_nav_modes::gesture_allowed(&instance.layout, index, *gesture));
    if hovered && let Some(gesture) = gesture {
        if kind.is_ortho() {
            // Orthographic panes pan with every gesture but orbit: a grab pan, the target-plane
            // point under the pointer when the drag step began stays under it (the invert options
            // flip the step first, so an inverted axis moves the other way).
            if gesture != crate::camera_nav::NavGesture::Orbit
                && let Some(pointer) = ui.input(|i| i.pointer.interact_pos())
            {
                let d = nav.drag_delta(crate::camera_nav::NavGesture::Pan, drag);
                let now = pointer - rect.left_top();
                let to = Vec2::new(now.x, now.y);
                crate::ortho_panes::grab_pan(&mut camera, &view, to - d, to, pane);
            }
        } else {
            let pivot = if gesture == crate::camera_nav::NavGesture::Orbit {
                crate::camera_nav::orbit_pivot(world, &nav)
            } else {
                None
            };
            crate::camera_nav::apply_drag(&mut camera, &nav, gesture, drag, pivot);
        }
    }
    if hovered {
        // Trackpad gestures (ADR-10152): with `camera.trackpad_scroll` panning (macOS by default),
        // two-finger scroll pans and the wheel zooms a step a line, from the raw events (no egui
        // smoothing tail, so the camera stops when the OS's momentum ends); pinch zooms and a twist
        // turns the perspective view on every OS. Flying (secondary held) keeps the wheel's speed path.
        let flying = secondary_down && !kind.is_ortho();
        let pans = crate::os_input::trackpad_pans(world);
        let gesture = ui.input(|i| crate::os_input::gesture_from_events(&i.events, pans));
        if !flying && gesture.is_active() {
            let ortho = kind
                .screen_axes()
                .map(|(right, up)| (right, up, view.units_per_pixel(size.y)));
            let anchor = response
                .hover_pos()
                .filter(|_| nav.zoom_to_cursor)
                .and_then(|pointer| {
                    let at = pointer - rect.left_top();
                    crate::camera_nav::cursor_anchor(
                        &crate::views::ViewCamera::of(kind, &camera),
                        Vec2::new(at.x, at.y),
                        pane,
                    )
                });
            crate::os_input::apply_view_gesture_anchored(&mut camera, &nav, &gesture, ortho, anchor);
        }
        let scroll = if pans && !flying {
            0.0
        } else {
            ui.input(|i| i.smooth_scroll_delta.y)
        };
        if scroll != 0.0 {
            if secondary_down && !kind.is_ortho() {
                camera.speed = nav.wheel_speed(camera.speed, scroll);
            } else {
                let factor = nav.wheel_factor(scroll);
                let anchor = response
                    .hover_pos()
                    .filter(|_| nav.zoom_to_cursor)
                    .and_then(|pointer| {
                        let at = pointer - rect.left_top();
                        crate::camera_nav::cursor_anchor(
                            &crate::views::ViewCamera::of(kind, &camera),
                            Vec2::new(at.x, at.y),
                            pane,
                        )
                    });
                match anchor {
                    Some(anchor) => crate::camera_nav::zoom_toward(&mut camera, factor, anchor),
                    None => camera.zoom(factor),
                }
            }
        }
        if secondary_down && !kind.is_ortho() {
            // "Speed scales with distance" flies the same keys farther (ADR-7755).
            let d = ui.input(|i| i.stable_dt) * nav.fly_speed(&camera) / camera.speed.max(1e-6);
            // The fly keys are commands: a user shortcut moves them (ADR-2696).
            let held = |id: &str| {
                crate::command_palette::hold_chord(world, id).is_some_and(|chord| {
                    crate::editor_keymap::chord_held(
                        ui.ctx(),
                        chord,
                        crate::editor_keymap::physical_keys(world),
                    )
                })
            };
            let axis = |pos: &str, neg: &str| {
                if held(pos) {
                    1.0
                } else if held(neg) {
                    -1.0
                } else {
                    0.0
                }
            };
            camera.fly(
                d,
                axis("camera.fly_forward", "camera.fly_back"),
                axis("camera.fly_right", "camera.fly_left"),
                axis("camera.fly_up", "camera.fly_down"),
            );
        }
    }

    // SpaceMouse (specs/29): the active pane, while no text field has keyboard focus. Keep
    // repainting while the cap is deflected (samples only arrive when it moves).
    // With the Object tool on (§ 2.3b) the cap moves the selection and the camera stays put; it
    // runs every frame until its gesture closes after 0.3 s of rest.
    // The panel's active pane, and only in the panel that has the hotkeys. The pane itself
    // having focus does not count as egui wanting the keyboard (FU-9): egui reports it whenever
    // any widget has focus.
    let has_keys = panel_has_keys(ui, panel, instance.id);
    let keys_free = (!ui.ctx().egui_wants_keyboard_input() || response.has_focus())
        && !crate::uv_editor::is_canvas_focused(world);
    if !gizmo_modal && instance.layout.active == index && has_keys && keys_free {
        let dt = ui.input(|i| i.stable_dt);
        let deflected = world
            .get_resource::<SpaceMouseState>()
            .is_some_and(|s| s.axes().iter().any(|v| *v != 0.0));
        let object_tool = world
            .get_resource::<SpaceMouseNav>()
            .is_some_and(|n| n.object_tool)
            || world
                .get_resource::<SpaceMouseObjectTool>()
                .is_some_and(SpaceMouseObjectTool::is_active);
        if object_tool {
            spacemouse_object_step(world, &camera, kind, dt);
            if deflected
                || world
                    .get_resource::<SpaceMouseObjectTool>()
                    .is_some_and(SpaceMouseObjectTool::is_active)
            {
                ui.ctx().request_repaint();
            }
        } else if deflected && !crate::spacemouse_panes::pointer_over_canvas(ui.ctx()) {
            // Fly (spec 29 § 2.3, ADR-7235) while the fly chord is held over a perspective pane,
            // or always with the fly toggle; Orbit otherwise.
            let fly = !kind.is_ortho()
                && ((hovered && secondary_down)
                    || world
                        .get_resource::<crate::spacemouse_panes::SpaceMouseFly>()
                        .is_some_and(|f| f.on));
            match crate::spacemouse_panes::PaneNav::read(world).filter(|_| fly) {
                Some(pane_nav) => {
                    let speed = nav.fly_speed(&camera);
                    crate::spacemouse_panes::fly_step_with_speed(&pane_nav, &mut camera, speed, dt);
                }
                None => {
                    spacemouse_step(world, &mut camera, kind, dt);
                }
            }
            ui.ctx().request_repaint();
        }
    }
    // The trackpad twist and the SpaceMouse orbit turn the view too: a locked pane keeps its
    // rotation. Whatever input moved the camera ends follow selection (ADR-14911).
    crate::pane_nav_modes::hold_rotation(&instance.layout, index, &camera_before_input, &mut camera);
    if camera != camera_before_input {
        crate::pane_nav_modes::note_nav_input(&mut instance.layout, index);
    }

    // Click picking (GPU id buffer + terrain; the CPU mesh ray without a GPU). A pointer click
    // only: with the pane focused (FU-9) egui reports Enter and Space as a primary click, which
    // would replace the selection with whatever is under the last pointer position (ADR-8870).
    // A selection root (P-074) takes a click on its descendants unless Ctrl is held; Alt+click
    // (P-073) lists everything under the cursor instead of picking (ADR-7769).
    // Ctrl on Linux and Windows, Cmd on macOS, where Control+click is a secondary click (ADR-10152).
    let (ctrl, shift) = ui.input(|i| {
        (
            crate::os_input::primary_held(i.modifiers, crate::os_input::KeyOs::host()),
            i.modifiers.shift,
        )
    });
    let stack_request = !viewport_warming
        && instance.layout.active == index
        && has_keys
        && world
            .remove_resource::<crate::pick_stack::PickStackRequest>()
            .is_some();
    if (pointer_clicked || stack_request) && !viewport_warming && !gizmo_active && !possessed && !tool_active
    {
        let pointer = if pointer_clicked {
            response.interact_pointer_pos().unwrap_or(rect.center())
        } else {
            response.hover_pos().unwrap_or(rect.center())
        };
        let local_px = pointer - rect.left_top();
        let local = pane_pointer_px(Vec2::new(local_px.x, local_px.y), pane, buffer);
        if stack_request || crate::pick_stack::click_opens(world, alt) {
            crate::mesh_source::resolve_mesh_sources(world);
            let (stack_view, stack_size) = frame
                .as_ref()
                .map_or((view, [render_size.x as u32, render_size.y as u32]), |f| {
                    (f.view(), f.size())
                });
            let entries = crate::pick_stack::pick_stack(
                world,
                &stack_view,
                stack_size,
                frame.as_ref().and_then(PaneDrawn::ids),
                local,
            );
            if !entries.is_empty() {
                world.insert_resource(crate::pick_stack::PickStackPopup::new(
                    response.id,
                    [pointer.x, pointer.y],
                    entries,
                    crate::selection::RegionMode::from_modifiers(ctrl, shift),
                ));
            }
        } else {
            let hit = match frame.as_ref() {
                Some(frame) => {
                    let size = frame.size();
                    pick_in_view(world, &frame.view(), size, frame.ids(), local).map(|(e, _)| e)
                }
                None => {
                    // No id buffer: the CPU ray against each mesh's BVH and the terrain (ADR-7204).
                    let (origin, direction) = view.ray(local, render_size);
                    crate::viewport_ops::cpu_pick(world, origin, direction, view.far).map(|(e, _)| e)
                }
            };
            // The Outliner lock: a locked entity is never picked.
            let hit = hit
                .filter(|e| !crate::viewport_ops::is_locked(world, *e))
                .map(|e| crate::selection::selection_root_of(world, e, ctrl));
            // Ctrl+click toggles: egui's second pass of the frame must not toggle it back.
            let mut stamps = world.get_resource::<StepKeyFrame>().copied().unwrap_or_default();
            if first_in_frame(&mut stamps.click, ui.ctx().cumulative_frame_nr()) {
                world.insert_resource(stamps);
                let mut next = selection.clone();
                match hit {
                    Some(entity) => next.apply_region(
                        &[entity],
                        crate::selection::RegionMode::from_modifiers(ctrl, shift),
                    ),
                    None => next.clear(),
                }
                world.insert_resource(next);
            }
        }
    }
    // A right click without a drag opens the place menu at the clicked point (ADR-14938); a right
    // drag stays the camera's.
    if response.secondary_clicked()
        && !gizmo_active
        && !possessed
        && !tool_active
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let delta = pointer - rect.left_top();
        let local = pane_pointer_px(Vec2::new(delta.x, delta.y), pane, buffer);
        let (origin, direction) = view.ray(local, render_size);
        let aim = crate::content::ViewportDropAim {
            origin,
            direction,
            target_depth: (view.target - origin).dot(direction),
        };
        crate::content_place::open_place_menu(world, pointer, aim);
    }
    crate::pick_stack::popup_ui(ui, world, response.id);
    // Measure mode keys (P-069): M (the `viewport.measure` command's built-in key) toggles it in
    // the active pane, Escape leaves it.
    if !gizmo_modal && instance.layout.active == index && has_keys && keys_free {
        let bare = ui.input(|i| i.modifiers.is_none());
        let toggle = !crate::command_palette::user_bound(world, "viewport.measure")
            && bare
            && !secondary_down
            && ui.input(|i| i.key_pressed(egui::Key::M));
        let measuring_now = crate::measure_tool::MeasureTool::is_active(world);
        let follow_stopped = crate::agent_presence::take_escape(ui, world);
        let leave = !follow_stopped
            && measuring_now
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let mut stamps = world.get_resource::<StepKeyFrame>().copied().unwrap_or_default();
        if (toggle || leave) && first_in_frame(&mut stamps.measure, ui.ctx().cumulative_frame_nr()) {
            world.insert_resource(stamps);
            let mut tool = world
                .get_resource::<crate::measure_tool::MeasureTool>()
                .cloned()
                .unwrap_or_default();
            tool.set_active(toggle && !measuring_now);
            world.insert_resource(tool);
        }
    }

    // Hotkeys for the active pane of the panel that has them (the pane's own focus keeps them,
    // FU-9).
    let active = instance.layout.active == index && has_keys;
    // The key of this pane's eased camera moves: the main viewport's perspective pane moves the
    // world's camera, which the agent's `editor.view_preset` eases too.
    let ease_key = pane_ease_key(panel, kind, instance.id, index);
    // The digits the physical keypad sent this frame follow the keypad layout's tables.
    let keypad = world
        .get_resource::<crate::camera_nav::KeypadDigits>()
        .copied()
        .unwrap_or_default();
    let mut view_ops: Vec<crate::pane_view::ViewOp> = Vec::new();
    if !gizmo_modal && active && keys_free {
        let pressed = |k: egui::Key| ui.input(|i| i.key_pressed(k));
        // A user shortcut for a gizmo or framing command replaces its built-in key (ADR-2321).
        let own = |id: &str| !crate::command_palette::user_bound(world, id);
        let (own_w, own_e, own_r, own_f) = (
            own("gizmo.translate"),
            own("gizmo.rotate"),
            own("gizmo.scale"),
            own("view.frame_selection"),
        );
        let (own_drop, own_handles) = (own("selection.drop_to_floor"), own("collider.toggle_handles"));
        // ADR-7756: the select tool, the space toggle and the fixed-step rotate keys.
        let (own_q, own_space, own_step, own_step_back) = (
            own("gizmo.select"),
            own("gizmo.toggle_space"),
            own("gizmo.rotate_step"),
            own("gizmo.rotate_step_back"),
        );
        let own_note = own("review.add_note");
        let (own_modal_t, own_modal_r, own_modal_s, own_cycle) = (
            own("gizmo.modal_translate"),
            own("gizmo.modal_rotate"),
            own("gizmo.modal_scale"),
            own("gizmo.cycle_tool"),
        );
        let (own_double, own_halve) = (own("gizmo.grid_step_double"), own("gizmo.grid_step_halve"));
        let mut gizmo_state = world.get_resource::<GizmoState>().cloned().unwrap_or_default();
        let key_frame = ui.ctx().cumulative_frame_nr();
        let mut stepped = world.get_resource::<StepKeyFrame>().copied().unwrap_or_default();
        // Shift+W/E/R: move, rotate or scale the selection from the pointer with no handle
        // grabbed. Consumed before the bare tool keys, which match with Shift held too.
        for (owned, key, mode) in [
            (own_modal_t, egui::Key::W, GizmoMode::Translate),
            (own_modal_r, egui::Key::E, GizmoMode::Rotate),
            (own_modal_s, egui::Key::R, GizmoMode::Scale),
        ] {
            if owned
                && !secondary_down
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, key))
                && first_in_frame(&mut stepped.modal, key_frame)
                && !world.resource::<Selection>().is_empty()
            {
                LevelGizmoDrag::request_modal(world, mode);
            }
        }
        // Space: the next transform tool.
        if own_cycle
            && !secondary_down
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
            && first_in_frame(&mut stepped.cycle, key_frame)
        {
            gizmo_state.mode = gizmo_state.mode.next();
        }
        if own_w && pressed(egui::Key::W) && !secondary_down {
            gizmo_state.mode = GizmoMode::Translate;
        }
        if own_e && pressed(egui::Key::E) && !secondary_down {
            gizmo_state.mode = GizmoMode::Rotate;
        }
        if own_r && pressed(egui::Key::R) {
            gizmo_state.mode = GizmoMode::Scale;
        }
        // Q: the select-only tool (ADR-7756); bare Q with the right button held flies down.
        if own_q && pressed(egui::Key::Q) && !secondary_down {
            gizmo_state.mode = GizmoMode::Select;
        }
        // Ctrl+`: the next reference space (ADR-7756), once per egui frame (a second UI pass of
        // the frame sees the same key).
        if own_space
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Backtick))
            && stepped.space != Some(key_frame)
        {
            gizmo_state.space = gizmo_state.space.next();
            stepped.space = Some(key_frame);
        }
        // `snap` is the toggle; Ctrl inverts it while held (applied in the gizmo config).
        world.insert_resource(gizmo_state);
        // U / Shift+U: turn the selection by the angle step about the world up (ADR-7756).
        if !possessed && !world.contains_resource::<crate::render::PlayWorld>() && !secondary_down {
            let (back, ahead) = (
                own_step_back && ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::U)),
                own_step && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::U)),
            );
            if (back || ahead)
                && stepped.rotate != Some(key_frame)
                && !world.resource::<Selection>().is_empty()
            {
                stepped.rotate = Some(key_frame);
                if let Err(err) = crate::viewport_ops::rotate_step(world, if back { -1.0 } else { 1.0 }) {
                    tracing::warn!(target: "regia_editor", "rotate step: {err}");
                }
            }
        }
        // Ctrl+] / Ctrl+[: double or halve the grid step along its ladder, saved per project.
        let (double, halve) = ui.input_mut(|i| {
            (
                own_double && i.consume_key(egui::Modifiers::COMMAND, egui::Key::CloseBracket),
                own_halve && i.consume_key(egui::Modifiers::COMMAND, egui::Key::OpenBracket),
            )
        });
        if (double || halve)
            && first_in_frame(&mut stepped.grid, key_frame)
            && let Err(err) = crate::viewport_ops::step_grid(world, double)
        {
            tracing::warn!(target: "regia_editor", "grid step: {err}");
        }
        world.insert_resource(stepped);
        // Plain F only: Ctrl+F (Cmd+F) belongs to the search box of the panel it is pressed over
        // (otherwise the Inspector's Ctrl+F also frames the selection
        // when the viewport draws first).
        let plain_f = ui.input(|i| {
            i.key_pressed(egui::Key::F) && !i.modifiers.command && !i.modifiers.ctrl && !i.modifiers.mac_cmd
        });
        if own_f && plain_f {
            // An eased move of `EASE_SECONDS` (ADR-7204).
            let selected = world.resource::<Selection>().entities().to_vec();
            let to = crate::viewport_ops::focus_pose(world, &camera, &selected);
            world
                .get_resource_or_insert_with::<crate::viewport_ops::CameraEases>(Default::default)
                .start(ease_key, camera.clone(), to);
            // Framing twice in a row turns follow selection on (ADR-14911); once per egui frame.
            let mut stamps = world.get_resource::<StepKeyFrame>().copied().unwrap_or_default();
            if first_in_frame(&mut stamps.frame, key_frame) {
                world.insert_resource(stamps);
                crate::pane_nav_modes::note_framing(world, &mut instance.layout, index, &selected);
            }
        }
        // Placement keys (ADR-2696); edits go to the edit world, so not while playing.
        if !possessed && !world.contains_resource::<crate::render::PlayWorld>() {
            if own_note
                && !secondary_down
                && ui.input(|input| input.modifiers.is_none())
                && pressed(egui::Key::N)
            {
                crate::review_notes::begin_note(world);
            }
            if own_drop && pressed(egui::Key::End) {
                crate::surface_tools::drop_selection(world);
            }
            // Ctrl+D duplicates the selection, one undo step (the Outliner's binding, ADR-7204).
            let ctrl_d = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::D));
            if ctrl_d
                && !world.resource::<Selection>().is_empty()
                && let Err(err) = crate::viewport_ops::duplicate_selection(world)
            {
                tracing::warn!(target: "regia_editor", "duplicate: {err}");
            }
            // Bare C: Ctrl+C belongs to the text and the panels under it.
            let bare = ui.input(|i| i.modifiers.is_none());
            if own_handles && bare && pressed(egui::Key::C) && !secondary_down {
                crate::command_palette::run(world, "collider.toggle_handles");
            }
        }
        if pressed(egui::Key::G) {
            instance.layout.game_view = !instance.layout.game_view;
        }
        // ADR-7770: Alt+1..Alt+8 pick this pane's view mode (consumed, so the bare-digit view
        // presets below do not see them); H hides the selection in the editor only, Alt+H shows
        // everything hidden that way, Shift+H isolates the selection and restores. A user shortcut
        // for the command replaces the built-in key.
        let mode_keys = [
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
            egui::Key::Num5,
            egui::Key::Num6,
            egui::Key::Num7,
            egui::Key::Num8,
        ];
        for (slot, key) in mode_keys.into_iter().enumerate() {
            // The navigation preset's own Alt view keys come first (ADR-7755: the default preset's
            // Alt+2/3/4 turn to the bottom, back and opposite side): such a digit is not consumed
            // here and reaches the view keys below (ADR-8039). So do the keypad layout's Alt step
            // keys when the digit follows it.
            let preset_view_key = u8::try_from(slot + 1).ok().is_some_and(|digit| {
                let table = nav.digit_preset(keypad.has(digit));
                table.view_key(digit, true).is_some() || table.step_key(digit, true).is_some()
            });
            if !preset_view_key
                && !crate::command_palette::user_bound(world, &format!("view.mode_{}", slot + 1))
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::ALT, key))
            {
                instance.layout.display_mut(index).view_mode = crate::views::ViewMode::KEYED[slot];
            }
        }
        if !crate::command_palette::user_bound(world, "view.unhide_all")
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::H))
        {
            crate::view_state::unhide_all(world);
        }
        // A toggle: once per egui frame (the UI pass can run twice with the same input).
        let isolate_key = !crate::command_palette::user_bound(world, "view.isolate")
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::H));
        let frame_nr = ui.ctx().cumulative_frame_nr();
        if isolate_key
            && world
                .get_resource::<IsolateKeyFrame>()
                .is_none_or(|f| f.0 != frame_nr)
        {
            world.insert_resource(IsolateKeyFrame(frame_nr));
            if let Err(err) = crate::view_state::toggle_isolate(world) {
                tracing::info!(target: "regia_editor", code = err.code(), "isolate: nothing selected");
            }
        }
        if !crate::command_palette::user_bound(world, "view.hide_selection")
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::H))
        {
            let selected = world.resource::<Selection>().entities().to_vec();
            crate::view_state::set_view_hidden(world, &selected, true);
        }
        if pressed(egui::Key::F8) {
            instance.layout.possessed = !instance.layout.possessed;
        }
        // Pilot the selection from this pane, again to eject (ADR-7768, ADR-14929); a user
        // shortcut for `view.pilot` replaces it.
        if !crate::command_palette::user_bound(world, "view.pilot")
            && ui
                .input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::L))
        {
            crate::command_palette::run(world, "view.pilot");
        }
        // 2D mode's zoom presets (bare 1-9 in the front pane, ADR-12771) take the digit before
        // the navigation preset's view keys; Ctrl and Shift digits stay bookmarks.
        if mode2d_pane && let Some(zoom) = crate::zoom2d::take_digit_preset(ui) {
            let height = world
                .get_resource::<crate::zoom2d::View2dZoom>()
                .map_or(size_vec.y * ui.ctx().pixels_per_point(), |state| state.pane_px[1]);
            crate::zoom2d::set_zoom(&mut camera, zoom, height);
        }
        let digits = [
            egui::Key::Num0,
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
            egui::Key::Num5,
            egui::Key::Num6,
            egui::Key::Num7,
            egui::Key::Num8,
            egui::Key::Num9,
        ];
        for (slot, key) in digits.iter().enumerate() {
            if pressed(*key) {
                let (ctrl, shift) = ui.input(|i| (i.modifiers.command, i.modifiers.shift));
                if ctrl || shift {
                    // Bookmarks: Ctrl+digit stores, Shift+digit recalls (ADR-7204). Ctrl+0 is only
                    // bookmark 0: egui's keyboard zoom, whose reset was Ctrl+0, is off and the
                    // interface zoom is View ▸ Reset zoom (ADR-7733).
                    let mut marks = world
                        .get_resource_or_insert_with::<crate::views::CameraBookmarks>(Default::default)
                        .clone();
                    if ctrl {
                        marks.set(slot, camera.clone());
                    } else if let Some(stored) = marks.get(slot) {
                        crate::pane_nav_modes::note_nav_input(&mut instance.layout, index);
                        let to = stored.clone();
                        world
                            .get_resource_or_insert_with::<crate::viewport_ops::CameraEases>(Default::default)
                            .start(ease_key, camera.clone(), to);
                    }
                    world.insert_resource(marks);
                } else if let Some(step) = u8::try_from(slot).ok().and_then(|digit| {
                    nav.digit_preset(keypad.has(digit))
                        .step_key(digit, ui.input(|i| i.modifiers.alt))
                }) {
                    // The keypad layout's camera steps (orbit, turn around, projection), applied
                    // with the widget's changes below.
                    view_ops.push(crate::pane_view::ViewOp::Step(step));
                } else if let Some(preset) = u8::try_from(slot).ok().and_then(|digit| {
                    nav.digit_preset(keypad.has(digit))
                        .view_key(digit, ui.input(|i| i.modifiers.alt))
                }) {
                    // The navigation preset's view keys (bare 1-4, Alt for the opposite views;
                    // ADR-7755): eased in a perspective pane (specs/19 § 3); an orthographic pane
                    // turns to that view and keeps its camera.
                    if kind.is_ortho() {
                        if let Some(ortho) = preset.ortho_kind() {
                            instance.layout.panes[index.min(3)].kind = ortho;
                        }
                    } else if !instance.layout.display(index).nav.rotation_locked {
                        // A preset turns the view: not in a pane with its rotation locked.
                        crate::pane_nav_modes::note_nav_input(&mut instance.layout, index);
                        let to = preset.pose(&camera);
                        world
                            .get_resource_or_insert_with::<crate::viewport_ops::CameraEases>(Default::default)
                            .start(ease_key, camera.clone(), to);
                    }
                }
            }
        }
    }
    // A running eased move (focus, preset, bookmark) advances by the frame time; once per egui
    // frame (the UI pass can run twice).
    let frame_nr = ui.ctx().cumulative_frame_nr();
    let step_ease = world
        .get_resource::<EaseFrame>()
        .is_none_or(|f| !f.0.contains(&(ease_key, frame_nr)));
    if step_ease && let Some(mut eases) = world.remove_resource::<crate::viewport_ops::CameraEases>() {
        let dt = ui.input(|i| i.stable_dt);
        if let Some(pose) = eases.advance(ease_key, dt) {
            camera = pose;
            ui.ctx().request_repaint();
        }
        world.insert_resource(eases);
        let mut seen = world.remove_resource::<EaseFrame>().unwrap_or_default();
        seen.0.retain(|(_, nr)| *nr == frame_nr);
        seen.0.push((ease_key, frame_nr));
        world.insert_resource(seen);
    } else if let Some(pose) = world
        .get_resource::<crate::viewport_ops::CameraEases>()
        .and_then(|eases| eases.moves.get(&ease_key))
        .map(crate::viewport_ops::CameraEase::sample)
    {
        camera = pose;
    }
    // 2D mode hotkeys (`B`, `,` `.` `[` `]`) and framing the map in the front pane.
    // The pane's own keyboard focus keeps them, as for the viewport hotkeys (ADR-8870).
    crate::mode2d::viewport_frame(
        ui,
        world,
        &mut instance.layout,
        index,
        &mut camera,
        active,
        response.has_focus(),
    );
    // Pilot and look-through follow and composition guides in every perspective pane, the camera
    // preview in the focused pane (ADR-7768, ADR-14929).
    if !possessed {
        let perspective = instance.layout.panes[index.min(3)].kind == crate::views::ViewKind::Perspective;
        let noted = match panel {
            PanelKind::Main => None,
            PanelKind::Instance => Some(instance.id),
        };
        crate::screenshot::note_addressed_pane_size(world, noted, index, buffer);
        if focused {
            crate::screenshot::note_focused_pane(world, noted, index);
        }
        if panel == PanelKind::Main && index == 0 && perspective {
            crate::screenshot::note_pane_size(world, buffer);
        }
        crate::viewport_pilot::pane_hook(ui, world, rect, pane_key, perspective, &mut camera);
        if focused {
            crate::camera_preview::draw(ui, world, device, rect, pane_key);
        }
    }
    // Follow selection (ADR-14911): the target moves with the selection's center, in the edit
    // world and in a play world alike; it waits while a framing ease still runs.
    let easing = world
        .get_resource::<crate::viewport_ops::CameraEases>()
        .is_some_and(|eases| eases.moves.contains_key(&ease_key));
    if crate::pane_nav_modes::step_follow(world, &mut instance.layout, index, &mut camera, easing)
        != Vec3::ZERO
    {
        ui.ctx().request_repaint();
    }
    // A piloted entity sits at the eye: no gizmo on it while it is piloted (ADR-7768).
    let tool_active = tool_active || crate::viewport_pilot::hides_gizmo(world);
    // Linked orthographic panes (`camera.link_ortho`): the others follow this pane's pan and zoom.
    if kind.is_ortho() && camera != camera_before && crate::ortho_panes::linked(world) {
        instance.set_pane_camera(index, camera.clone());
        crate::ortho_panes::link_panes(&mut instance.layout, index);
    }
    instance.set_pane_camera(index, camera.clone());
    // The axis widget's and the step keys' view changes, after the write-back above so the
    // pane's camera of this frame does not overwrite them; once per egui frame.
    view_ops.extend(axis_widget.map(|w| w.ops).unwrap_or_default());
    if !view_ops.is_empty() {
        let ops_frame = id.with("view-ops-frame");
        let frame_nr = ui.ctx().cumulative_frame_nr();
        let fresh = ui.ctx().data_mut(|d| {
            let fresh = d.get_temp::<u64>(ops_frame) != Some(frame_nr);
            d.insert_temp(ops_frame, frame_nr);
            fresh
        });
        if fresh {
            apply_view_ops(world, instance, panel, index, &view_ops);
            ui.ctx().request_repaint();
        }
    }

    state.gizmo_shown[index] = false;
    // A temporary pivot offset lapses once the selection changes (ADR-7756), also to an empty
    // selection or while no gizmo shows: before the early returns below.
    let selected: Vec<Entity> = world.resource::<Selection>().entities().to_vec();
    if !gizmo_modal {
        crate::viewport_ops::lapse_pivot_offset(world, &selected);
    }
    let gizmo_state = world.get_resource::<GizmoState>().cloned().unwrap_or_default();
    let primary = world.resource::<Selection>().primary();
    let target = primary.and_then(|entity| world.get::<Transform>(entity).map(|pose| (entity, *pose)));
    let base = !possessed && !tool_active && !instance.layout.game_view;
    // GIZ-14: a pane can hide the handle; the keyboard transform still runs there (GIZ-09).
    let handle =
        base && gizmo_state.mode != GizmoMode::Select && !instance.layout.display(index).gizmo_hidden;
    let keyboard = base
        && ((active && world.contains_resource::<gizmo_drag::ModalRequest>())
            || LevelGizmoDrag::modal_in(world, drag_pane));
    let eligible = handle || keyboard;
    if !eligible
        || target.is_none_or(|(entity, _)| {
            world.get::<regia_scene::prelude::FeedOwned>(entity).is_some()
                || crate::blockout::handles_show(world, entity)
                || crate::collider_handles::tool_shows(world, entity)
                || crate::capture_helper::handles_show(world, entity)
                || crate::volume_handles::handles_show(world, entity)
                || crate::smart_object_handles::handles_show(world, entity)
                || crate::vfx_shape_handles::handles_show(world, entity)
        })
    {
        LevelGizmoDrag::cancel_owner(world, drag_pane);
        if active {
            // The pane with the keys cannot run a keyboard transform now: drop the request rather
            // than start it later.
            world.remove_resource::<gizmo_drag::ModalRequest>();
        }
        return drawn;
    }
    if let Some((primary, current)) = target {
        gizmo_drag::level_gizmo(
            ui,
            world,
            &response,
            &mut state.gizmos[index],
            GizmoPane {
                id: drag_pane,
                handle,
                active,
                view: crate::ortho_panes::pane_view(world, kind, &camera),
                aspect: pane_gizmo_aspect(buffer),
                settings: &gizmo_state,
                selected: &selected,
                primary,
                current,
            },
        );
        state.gizmo_shown[index] = handle;
    }
    drawn
}

/// The egui frame whose Ctrl+` and U presses already acted (a second UI pass of a frame sees the
/// same key events; ADR-7756).
#[derive(Resource, Debug, Clone, Copy, Default)]
struct StepKeyFrame {
    space: Option<u64>,
    rotate: Option<u64>,
    /// The Ctrl+] / Ctrl+[ grid step keys.
    grid: Option<u64>,
    /// The M / Escape measure toggle.
    measure: Option<u64>,
    /// The pick click's selection change.
    click: Option<u64>,
    /// The Shift+W/E/R keyboard transform request.
    modal: Option<u64>,
    /// The Space tool cycle.
    cycle: Option<u64>,
    /// The F framing key's count toward follow selection.
    frame: Option<u64>,
}

/// Whether a once-per-frame action stamped in `slot` may act in egui frame `frame` (it then stamps
/// it): egui's second UI pass of a frame sees the same key and click events.
fn first_in_frame(slot: &mut Option<u64>, frame: u64) -> bool {
    if *slot == Some(frame) {
        return false;
    }
    *slot = Some(frame);
    true
}

/// glam (column-major) → the gizmo's `mint` row matrix.
fn to_row(m: Mat4) -> mint::RowMatrix4<f64> {
    mint::RowMatrix4 {
        x: [
            f64::from(m.x_axis.x),
            f64::from(m.y_axis.x),
            f64::from(m.z_axis.x),
            f64::from(m.w_axis.x),
        ]
        .into(),
        y: [
            f64::from(m.x_axis.y),
            f64::from(m.y_axis.y),
            f64::from(m.z_axis.y),
            f64::from(m.w_axis.y),
        ]
        .into(),
        z: [
            f64::from(m.x_axis.z),
            f64::from(m.y_axis.z),
            f64::from(m.z_axis.z),
            f64::from(m.w_axis.z),
        ]
        .into(),
        w: [
            f64::from(m.x_axis.w),
            f64::from(m.y_axis.w),
            f64::from(m.z_axis.w),
            f64::from(m.w_axis.w),
        ]
        .into(),
    }
}

/// `Transform` → gizmo transform (glam versions differ across crates; convert through scalars,
/// per the docs/03 note on transform-gizmo-egui).
fn gizmo_target(t: &Transform) -> transform_gizmo_egui::math::Transform {
    transform_gizmo_egui::math::Transform {
        scale: mint::Vector3 {
            x: f64::from(t.scale.x),
            y: f64::from(t.scale.y),
            z: f64::from(t.scale.z),
        },
        rotation: mint::Quaternion {
            s: f64::from(t.rotation.w),
            v: mint::Vector3 {
                x: f64::from(t.rotation.x),
                y: f64::from(t.rotation.y),
                z: f64::from(t.rotation.z),
            },
        },
        translation: mint::Vector3 {
            x: f64::from(t.translation.x),
            y: f64::from(t.translation.y),
            z: f64::from(t.translation.z),
        },
    }
}

/// Gizmo transform → `Transform`.
fn transform_from_gizmo(value: &transform_gizmo_egui::math::Transform) -> Option<Transform> {
    let quat = Quat::from_xyzw(
        value.rotation.v.x as f32,
        value.rotation.v.y as f32,
        value.rotation.v.z as f32,
        value.rotation.s as f32,
    );
    if !quat.is_finite() {
        return None;
    }
    let translation = Vec3::new(
        value.translation.x as f32,
        value.translation.y as f32,
        value.translation.z as f32,
    );
    let scale = Vec3::new(value.scale.x as f32, value.scale.y as f32, value.scale.z as f32);
    if !translation.is_finite() || !scale.is_finite() {
        return None;
    }
    let quat = if quat.length_squared() < 1e-8 {
        Quat::IDENTITY
    } else {
        quat.normalize()
    };
    Some(Transform {
        translation,
        rotation: quat,
        scale,
    })
}

/// Clips the world-space segment `a→b` to the plane a `near_offset` metres in front of the eye
/// along `forward`: `None` when the whole segment is behind, the clipped pair otherwise.
/// Grid lines crossing the camera horizon stay straight instead of skewing through the
/// projection's behind-camera singularity.
#[must_use]
pub fn clip_segment_to_near(
    eye: Vec3,
    forward: Vec3,
    near_offset: f32,
    a: Vec3,
    b: Vec3,
) -> Option<(Vec3, Vec3)> {
    let in_front = |p: Vec3| (p - eye).dot(forward) > near_offset;
    let va = in_front(a);
    let vb = in_front(b);
    if va && vb {
        return Some((a, b));
    }
    if !va && !vb {
        return None;
    }
    let along = (b - a).dot(forward);
    if along.abs() < 1e-6 {
        return None;
    }
    let t = (near_offset - (a - eye).dot(forward)) / along;
    let cut = a + (b - a) * t;
    Some(if va { (a, cut) } else { (cut, b) })
}

/// Major grid line (the axes through the target).
pub const GRID_MAJOR: egui::Color32 = egui::Color32::from_rgb(120, 120, 130);
/// Minor grid line.
pub const GRID_MINOR: egui::Color32 = egui::Color32::from_rgb(60, 60, 68);

/// Translate/scale gizmo axis colours. Saturated so a capture can count them apart
/// from the sky and the lit proxies.
pub const GIZMO_X: egui::Color32 = egui::Color32::from_rgb(220, 40, 40);
/// Y axis.
pub const GIZMO_Y: egui::Color32 = egui::Color32::from_rgb(40, 200, 60);
/// Z axis.
pub const GIZMO_Z: egui::Color32 = egui::Color32::from_rgb(50, 90, 230);
/// Rotate-mode ring.
pub const GIZMO_RING: egui::Color32 = egui::Color32::from_rgb(230, 190, 60);

/// The interactive transform gizmo's look from the theme's overlay tokens: the axis colors, the
/// size in points, the opacity of handles the pointer is not on, and the hovered handle's color (a
/// fully transparent token keeps the handle's own axis color).
#[must_use]
pub fn gizmo_visuals(overlay: &crate::theme::OverlayTokens) -> transform_gizmo_egui::GizmoVisuals {
    let defaults = transform_gizmo_egui::GizmoVisuals::default();
    transform_gizmo_egui::GizmoVisuals {
        x_color: overlay.gizmo_x,
        y_color: overlay.gizmo_y,
        z_color: overlay.gizmo_z,
        inactive_alpha: overlay.gizmo_opacity,
        highlight_alpha: 1.0,
        highlight_color: (overlay.gizmo_hover.a() > 0).then_some(overlay.gizmo_hover),
        gizmo_size: overlay.gizmo_size,
        ..defaults
    }
}

/// Measurements of one viewport capture (`specs/19` § 3, the M11 recheck).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportReport {
    /// Mean luminance of the top band (the sky), 0..1.
    pub sky_luminance: f32,
    /// Mean blue−red of that band, 0..1. Positive is a blue sky.
    pub sky_blue_bias: f32,
    /// Brightest luminance in the central half, ignoring overlay pixels, 0..1.
    pub lit_peak: f32,
    /// The lit-object shading variation in that half: the widest luminance range
    /// within any single scan line. The sky dome's gradient runs top-to-bottom,
    /// so a sky-only frame has a near-zero value; a lit object (and its shadowed
    /// faces) breaks a scan line and raises it.
    pub shading_range: f32,
    /// The selection outline is on screen (at least 8 pixels of
    /// [`crate::overlays::SELECTION_OUTLINE`]).
    pub selection_highlight: bool,
    /// Pixels painted in the reference-grid colours.
    pub grid_pixels: u32,
    /// How many of the three axis colours are present (3 = translate/scale gizmo).
    pub gizmo_axes: u32,
    /// Pixels of the rotate ring.
    pub gizmo_ring_pixels: u32,
}

impl ViewportReport {
    /// The sky band is a lit horizon, not the renderer's near-black clear.
    #[must_use]
    pub fn sky_visible(self) -> bool {
        self.sky_luminance > 0.35 && self.sky_blue_bias > 0.02
    }

    /// Something in the middle of the frame is lit, and not the sky's flat
    /// vertical gradient: a lit object shows scan-line shading variation.
    #[must_use]
    pub fn shading_visible(self) -> bool {
        self.lit_peak > 0.40 && self.shading_range > 0.04
    }

    /// The reference grid was painted.
    #[must_use]
    pub fn grid_visible(self) -> bool {
        self.grid_pixels >= 40
    }

    /// The translate/scale gizmo's three axes are on screen.
    #[must_use]
    pub fn gizmo_visible(self) -> bool {
        self.gizmo_axes == 3
    }

    /// What this frame fails, for an assertion message. Empty when it passes
    /// `sky`, `shading`, `grid`, `gizmo` and `highlight`.
    #[must_use]
    pub fn failures(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.sky_visible() {
            out.push("sky/background");
        }
        if !self.shading_visible() {
            out.push("lit shading");
        }
        if !self.selection_highlight {
            out.push("selection highlight");
        }
        if !self.gizmo_visible() {
            out.push("gizmo");
        }
        if !self.grid_visible() {
            out.push("grid");
        }
        out
    }
}

/// Measures `image` the way the M11 viewport check does.
#[must_use]
pub fn measure_viewport(image: &egui::ColorImage) -> ViewportReport {
    measure_viewport_with(image, &crate::theme::OverlayTokens::regia_default())
}

/// [`measure_viewport`] for a themed editor: the overlay colors come from `colors`.
#[must_use]
pub fn measure_viewport_with(
    image: &egui::ColorImage,
    colors: &crate::theme::OverlayTokens,
) -> ViewportReport {
    let overlay_colors = colors.colors();
    let w = image.width().max(1);
    let h = image.height().max(1);
    let sky_rows = (h / 8).max(1);
    let mut sky_luma = 0.0_f64;
    let mut sky_bias = 0.0_f64;
    let mut sky_n = 0_u64;
    for y in 0..sky_rows {
        for x in 0..w {
            let p = image.pixels[y * w + x];
            if overlay_colors.contains(&p) {
                continue;
            }
            sky_luma += f64::from(luma(p));
            sky_bias += f64::from(p.b()) - f64::from(p.r());
            sky_n += 1;
        }
    }
    let sky_n = sky_n.max(1) as f64;
    let x0 = w / 4;
    let x1 = 3 * w / 4;
    let y0 = h / 4;
    let y1 = 3 * h / 4;
    let mut outline_pixels = 0_u32;
    let mut grid_pixels = 0_u32;
    let mut axis_x = false;
    let mut axis_y = false;
    let mut axis_z = false;
    let mut ring = 0_u32;
    for p in &image.pixels {
        if *p == colors.grid_major || *p == colors.grid_minor {
            grid_pixels += 1;
        }
        if *p == colors.gizmo_x {
            axis_x = true;
        }
        if *p == colors.gizmo_y {
            axis_y = true;
        }
        if *p == colors.gizmo_z {
            axis_z = true;
        }
        if *p == colors.gizmo_ring {
            ring += 1;
        }
        // The selection reads as its outline (a warm material is not a selection).
        if *p == colors.selection_outline {
            outline_pixels += 1;
        }
    }

    // Lit-object shading variation in the central half. The sky dome's gradient
    // runs top-to-bottom, so a single scan line is nearly uniform; a lit object
    // and its shadowed faces break that and widen the per-row luminance range.
    let mut lit_peak = 0.0_f32;
    let mut shading_range = 0.0_f32;
    for y in y0..y1 {
        let mut row_lo = 1.0_f32;
        let mut row_hi = 0.0_f32;
        let mut row_n = 0_u32;
        for x in x0..x1 {
            let p = image.pixels[y * w + x];
            if overlay_colors.contains(&p) {
                continue;
            }
            let value = luma(p);
            row_lo = row_lo.min(value);
            row_hi = row_hi.max(value);
            row_n += 1;
        }
        if row_n == 0 {
            continue;
        }
        lit_peak = lit_peak.max(row_hi);
        shading_range = shading_range.max(row_hi - row_lo);
    }
    let axes = u32::from(axis_x) + u32::from(axis_y) + u32::from(axis_z);
    ViewportReport {
        sky_luminance: (sky_luma / sky_n) as f32,
        sky_blue_bias: (sky_bias / sky_n / 255.0) as f32,
        lit_peak,
        shading_range,
        selection_highlight: outline_pixels >= 8,
        grid_pixels,
        gizmo_axes: axes,
        gizmo_ring_pixels: ring,
    }
}

fn luma(p: egui::Color32) -> f32 {
    (f32::from(p.r()) * 0.2126 + f32::from(p.g()) * 0.7152 + f32::from(p.b()) * 0.0722) / 255.0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// VPD-07: the interactive gizmo reads its size, opacity, axis and hover colors from the
    /// theme; a transparent hover token keeps each handle's own color.
    #[test]
    fn vpd07_gizmo_visuals_read_the_theme_tokens() {
        let mut overlay = crate::theme::OverlayTokens::regia_default();
        let visuals = gizmo_visuals(&overlay);
        assert_eq!(visuals.gizmo_size, crate::theme::DEFAULT_GIZMO_SIZE);
        assert_eq!(visuals.inactive_alpha, crate::theme::DEFAULT_GIZMO_OPACITY);
        assert_eq!(visuals.x_color, GIZMO_X);
        assert_eq!(visuals.highlight_color, None);
        overlay.gizmo_size = 140.0;
        overlay.gizmo_opacity = 0.3;
        overlay.gizmo_hover = egui::Color32::from_rgb(1, 2, 3);
        overlay.gizmo_z = egui::Color32::from_rgb(4, 5, 6);
        let visuals = gizmo_visuals(&overlay);
        assert_eq!(visuals.gizmo_size, 140.0);
        assert_eq!(visuals.inactive_alpha, 0.3);
        assert_eq!(visuals.highlight_color, Some(egui::Color32::from_rgb(1, 2, 3)));
        assert_eq!(visuals.z_color, egui::Color32::from_rgb(4, 5, 6));
    }

    /// The measure toggle and the pick click act once per egui
    /// frame, so the second pass neither turns measure mode back off nor toggles a Ctrl+click back.
    #[test]
    fn once_per_frame_stamps_skip_the_second_pass() {
        let mut slot = None;
        assert!(first_in_frame(&mut slot, 4));
        assert!(!first_in_frame(&mut slot, 4), "the second pass of frame 4");
        assert!(first_in_frame(&mut slot, 5));
        let mut stamps = StepKeyFrame::default();
        assert!(first_in_frame(&mut stamps.measure, 9));
        assert!(
            first_in_frame(&mut stamps.click, 9),
            "each action has its own stamp"
        );
    }
    use crate::selection::SelectMode;

    /// ADR-8366: a pane thinner than 16 : PANE_MAX_SIDE (here no height at all, as under a wrapped
    /// toolbar in a small window) still asks for a texture egui can hold: neither side past
    /// `PANE_MAX_SIDE`, neither under 16. It asked for 4288 × 16, and egui's 2048 limit panicked.
    #[test]
    fn a_pane_with_no_height_stays_inside_the_texture_limit() {
        for pane in [
            Vec2::new(268.0, 0.0),
            Vec2::new(5000.0, 1.0),
            Vec2::new(1.0, 3000.0),
            Vec2::new(0.0, 0.0),
        ] {
            let [width, height] = pane_buffer_size(pane);
            for side in [width, height] {
                assert!(
                    (16..=PANE_MAX_SIDE as u32).contains(&side),
                    "{pane:?} -> {width} x {height}"
                );
            }
        }
        assert_eq!(pane_buffer_size(Vec2::new(268.0, 0.0)), [2040, 16]);
    }

    #[test]
    fn pane_buffer_keeps_aspect_and_the_pointer_scales_each_axis() {
        let pane = Vec2::new(10.0, 298.0);
        let buffer = pane_buffer_size(pane);
        assert!(buffer[0] >= 16 && buffer[1] >= 16, "{buffer:?}");
        let pane_aspect = pane.x / pane.y;
        let buffer_aspect = buffer[0] as f32 / buffer[1] as f32;
        assert!(
            (pane_aspect - buffer_aspect).abs() < 0.002,
            "pane {pane_aspect} buffer {buffer_aspect} ({buffer:?})"
        );
        let center = pane_pointer_px(Vec2::new(5.0, 149.0), pane, buffer);
        let expected_x = 5.0 * buffer[0] as f32 / pane.x;
        let expected_y = 149.0 * buffer[1] as f32 / pane.y;
        assert!((center.x - expected_x).abs() < 1e-3, "{center:?}");
        assert!((center.y - expected_y).abs() < 1e-3, "{center:?}");
        assert!(center.x < buffer[0] as f32 && center.y < buffer[1] as f32);
        let low = pane_pointer_px(Vec2::new(1.0, 250.0), pane, buffer);
        assert!(
            low.y < buffer[1] as f32,
            "y=250 mapped to {} on a buffer {} rows tall",
            low.y,
            buffer[1]
        );
        let gizmo = pane_gizmo_aspect(buffer);
        assert!(
            (gizmo - buffer_aspect).abs() < 0.002,
            "gizmo {gizmo} buffer {buffer_aspect}"
        );

        let wide = Vec2::new(800.9, 600.0);
        let wide_buffer = pane_buffer_size(wide);
        assert_eq!(wide_buffer[0], 800, "{wide_buffer:?}");
        let edge = pane_pointer_px(Vec2::new(800.4, 10.0), wide, wide_buffer);
        assert!(
            edge.x < wide_buffer[0] as f32,
            "x {} landed on or past width {}",
            edge.x,
            wide_buffer[0]
        );
        let far = pane_pointer_px(wide, wide, wide_buffer);
        assert!(far.x <= (wide_buffer[0] - 1) as f32, "{}", far.x);
        assert!(far.y <= (wide_buffer[1] - 1) as f32, "{}", far.y);
    }

    #[test]
    fn transform_from_gizmo_rejects_non_finite_translation_and_scale() {
        fn xform(translation: [f64; 3], scale: [f64; 3]) -> transform_gizmo_egui::math::Transform {
            transform_gizmo_egui::math::Transform {
                translation: mint::Vector3 {
                    x: translation[0],
                    y: translation[1],
                    z: translation[2],
                },
                rotation: mint::Quaternion {
                    s: 1.0,
                    v: mint::Vector3 {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                    },
                },
                scale: mint::Vector3 {
                    x: scale[0],
                    y: scale[1],
                    z: scale[2],
                },
            }
        }
        assert!(transform_from_gizmo(&xform([1e40, 0.0, 0.0], [1.0, 1.0, 1.0])).is_none());
        assert!(transform_from_gizmo(&xform([f64::NAN, 0.0, 0.0], [1.0, 1.0, 1.0])).is_none());
        assert!(transform_from_gizmo(&xform([0.0, 0.0, 0.0], [f64::NAN, 1.0, 1.0])).is_none());
        let kept = transform_from_gizmo(&xform([1.0, 2.0, 3.0], [1.0, 1.0, 1.0])).expect("finite");
        assert_eq!(kept.translation, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(kept.scale, Vec3::new(1.0, 1.0, 1.0));
    }

    #[test]
    fn grid_segments_clip_at_the_near_plane() {
        let eye = Vec3::new(0.0, 4.0, 8.0);
        let forward = (-eye).normalize(); // looking at the origin
        let near = 0.2;

        // Fully behind the eye: dropped.
        let behind = Vec3::new(0.0, 0.0, 20.0);
        assert_eq!(
            clip_segment_to_near(eye, forward, near, behind, behind + Vec3::X),
            None
        );
        // Fully in front: unchanged.
        let front = Vec3::new(0.0, 0.0, -5.0);
        assert_eq!(
            clip_segment_to_near(eye, forward, near, front, front + Vec3::X),
            Some((front, front + Vec3::X))
        );
        // Crossing: the cut point sits on the near plane.
        let a = Vec3::new(0.0, 4.0, -8.0); // beside the eye, in front
        let b = Vec3::new(0.0, 4.0, 24.0); // behind
        let (kept, cut) = clip_segment_to_near(eye, forward, near, a, b).expect("clipped");
        assert_eq!(kept, a, "the in-front end is kept");
        assert!(
            ((cut - eye).dot(forward) - near).abs() < 1e-4,
            "the cut lies on the near plane: {cut:?}"
        );
        // A line parallel to the plane with one endpoint behind is dropped, not skewed.
        let side = Vec3::new(1.0, 0.0, 0.0);
        assert_eq!(
            clip_segment_to_near(eye, forward, near, behind, behind + side),
            None
        );
    }

    /// Fills `image` with a vertical sky gradient: a blue zenith at the top, a
    /// bright near-neutral horizon at the vertical centre, and dark ground below.
    /// Every scan line is uniform, so the sky alone has no horizontal variation.
    fn fill_sky_gradient(image: &mut egui::ColorImage) {
        let w = image.width();
        let h = image.height();
        let half = h as f32 / 2.0;
        for y in 0..h {
            // t = -1 at the top, +1 at the bottom, 0 at the horizon.
            let t = (y as f32 - half) / half;
            let (r, g, b) = if t < 0.0 {
                let f = -t;
                (120.0 - 80.0 * f, 160.0 - 50.0 * f, 230.0 - 15.0 * f)
            } else {
                let f = t;
                (200.0 - 170.0 * f, 215.0 - 185.0 * f, 235.0 - 210.0 * f)
            };
            let color = egui::Color32::from_rgb(r as u8, g as u8, b as u8);
            for x in 0..w {
                image.pixels[y * w + x] = color;
            }
        }
    }

    #[test]
    fn measure_accepts_a_lit_frame_and_rejects_a_black_one() {
        let w = 64;
        let h = 48;
        let mut image = egui::ColorImage::filled([w, h], egui::Color32::from_rgb(5, 5, 6));
        let black = measure_viewport(&image);
        assert!(!black.sky_visible(), "{black:?}");
        assert!(!black.shading_visible(), "{black:?}");
        assert!(black.failures().len() >= 4, "{black:?}");

        // A sky-only frame passes `sky_visible` but must fail `shading_visible`:
        // the gradient is not lit-object variation.
        fill_sky_gradient(&mut image);
        let sky_only = measure_viewport(&image);
        assert!(sky_only.sky_visible(), "{sky_only:?}");
        assert!(
            !sky_only.shading_visible(),
            "sky alone must not shade: {sky_only:?}"
        );

        // A gizmo-only frame must not read as a selection: the warm X axis is an
        // overlay, not a proxy.
        image.pixels[24 * w + 28] = GIZMO_X;
        image.pixels[24 * w + 30] = GIZMO_Y;
        image.pixels[24 * w + 32] = GIZMO_Z;
        let gizmo_only = measure_viewport(&image);
        assert!(!gizmo_only.selection_highlight, "gizmo alone: {gizmo_only:?}");

        // A warm material alone is not a selection: only the outline colour is.
        image.pixels[24 * w + 26] = egui::Color32::from_rgb(230, 130, 50);
        assert!(
            !measure_viewport(&image).selection_highlight,
            "warm material is not a selection"
        );

        // A lit object in the centre: a grey cube whose bright and shadowed faces
        // share scan lines (horizontal shading variation), the selection outline,
        // the grid and the three axes.
        for y in 18..30 {
            for x in 24..40 {
                image.pixels[y * w + x] = if x < 32 {
                    egui::Color32::from_rgb(220, 220, 220) // lit face
                } else {
                    egui::Color32::from_rgb(90, 90, 96) // shadowed face
                };
            }
        }
        for x in 23..41 {
            image.pixels[17 * w + x] = crate::overlays::SELECTION_OUTLINE; // outline above the cube
        }
        for x in 0..48 {
            image.pixels[40 * w + x] = GRID_MINOR;
        }
        image.pixels[20 * w + 20] = GIZMO_X;
        image.pixels[20 * w + 22] = GIZMO_Y;
        image.pixels[20 * w + 24] = GIZMO_Z;
        let report = measure_viewport(&image);
        assert!(
            report.failures().is_empty(),
            "{report:?} failed {:?}",
            report.failures()
        );
    }

    #[test]
    fn shading_visible_rejects_a_sky_only_frame() {
        let mut image = egui::ColorImage::filled([64, 48], egui::Color32::BLACK);
        fill_sky_gradient(&mut image);
        let report = measure_viewport(&image);
        assert!(report.sky_visible(), "the frame is a sky: {report:?}");
        assert!(
            !report.shading_visible(),
            "the sky gradient is not lit-object shading: {report:?}"
        );
        assert!(report.shading_range < 0.04, "range: {report:?}");
    }

    #[test]
    fn selection_highlight_rejects_a_gizmo_only_frame() {
        let w = 64;
        let mut image = egui::ColorImage::filled([w, 48], egui::Color32::from_rgb(120, 160, 230));
        // Only the gizmo's warm X axis (and the other axes) are painted: no proxy.
        for x in 24..34 {
            image.pixels[24 * w + x] = GIZMO_X;
        }
        image.pixels[24 * w + 30] = GIZMO_Y;
        image.pixels[24 * w + 32] = GIZMO_Z;
        let report = measure_viewport(&image);
        assert_eq!(report.gizmo_axes, 3, "the axes are on screen: {report:?}");
        assert!(
            !report.selection_highlight,
            "gizmo axes are overlays, not a selection: {report:?}"
        );
    }

    #[test]
    fn hidden_entities_are_not_pickable() {
        let mut world = World::new();
        let visible = world
            .spawn(regia_scene::prelude::Transform {
                translation: Vec3::new(0.0, 0.0, -5.0),
                ..Default::default()
            })
            .id();
        let hidden = world
            .spawn(regia_scene::prelude::Transform {
                translation: Vec3::new(0.0, 0.0, -6.0),
                ..Default::default()
            })
            .id();
        world
            .get_entity_mut(hidden)
            .expect("alive")
            .insert(crate::visibility::EditorHidden);

        let hits = pick_entities(&world, Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0), 0.4);
        assert_eq!(hits.len(), 1, "only the visible entity is pickable");
        assert_eq!(hits[0].entity, visible);
    }

    /// Spec 29 § 5: an injected SpaceMouse state moves the editor camera by exactly
    /// `nav::step`'s delta (the test every Regia Engine app has, pinning "same across the board").
    #[cfg(not(target_os = "android"))]
    #[test]
    fn spacemouse_injection_moves_the_camera_by_nav_step() {
        use regia_app::prelude::App;
        use regia_input::spacemouse::{FakeSpaceMouse, SpaceMouseInjection, SpaceMousePlugin};

        let mut app = App::new();
        app.add_plugins(SpaceMousePlugin::with_backend(
            FakeSpaceMouse::default().backend(),
        ));
        let injected = SpaceMouseState {
            translation: [0.6, -0.3, -0.8],
            rotation: [0.5, 0.9, 0.0],
            buttons: 0,
        };
        app.world_mut()
            .resource_mut::<SpaceMouseInjection>()
            .inject(injected, 1);
        app.update();
        assert_eq!(*app.world().resource::<SpaceMouseState>(), injected);

        let before = EditorCamera::default();
        let mut camera = before.clone();
        let dt = 1.0 / 60.0;
        let delta = spacemouse_step(app.world(), &mut camera, crate::views::ViewKind::Perspective, dt);
        let expected = nav::step(
            &injected,
            dt,
            NavContext::orbit(before.distance).with_pitch(before.pitch),
        );
        assert_eq!(delta, expected, "the editor uses the shared function unchanged");
        assert!(!delta.is_identity());

        let right = before.right();
        let up = right.cross(before.forward()).normalize_or_zero();
        let target = before.target + right * expected.pan.x + up * expected.pan.y;
        assert!(
            (camera.target - target).length() < 1e-5,
            "{:?} vs {target:?}",
            camera.target
        );
        assert!((camera.distance - before.distance * expected.zoom).abs() < 1e-5);
        assert!(camera.distance < before.distance, "cap pushed away zooms in");
        assert!((camera.yaw - (before.yaw + expected.orbit.x)).abs() < 1e-6);
        assert!((camera.pitch - (before.pitch + expected.orbit.y)).abs() < 1e-6);
        assert!(
            camera.yaw > before.yaw && camera.pitch > before.pitch,
            "twist CCW, tilt away"
        );

        // Orthographic panes pan and zoom but never orbit.
        let mut top = before.clone();
        let flat = spacemouse_step(app.world(), &mut top, crate::views::ViewKind::Top, dt);
        assert_eq!(top.yaw, before.yaw);
        assert!((top.target.x - (before.target.x + flat.pan.x)).abs() < 1e-6);
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn spacemouse_home_button_resets_the_active_pane() {
        use regia_app::prelude::App;
        use regia_input::spacemouse::{FakeSpaceMouse, SpaceMouseInjection, SpaceMousePlugin};

        let mut app = App::new();
        app.add_plugins(SpaceMousePlugin::with_backend(
            FakeSpaceMouse::default().backend(),
        ));
        app.world_mut().insert_resource(ViewportLayout::default());
        app.world_mut().insert_resource(EditorCamera {
            yaw: 2.0,
            distance: 40.0,
            speed: 20.0,
            ..EditorCamera::default()
        });
        let home = SpaceMouseState {
            buttons: 0b10,
            ..SpaceMouseState::default()
        };
        app.world_mut()
            .resource_mut::<SpaceMouseInjection>()
            .inject(home, 1);
        app.update();
        // While typing, the press is consumed without moving the camera (it must not fire later).
        let mut typing = MessageCursor::default();
        assert_eq!(handle_spacemouse_actions(app.world_mut(), &mut typing, false), 0);
        assert_eq!(app.world().resource::<EditorCamera>().yaw, 2.0);
        assert_eq!(
            handle_spacemouse_actions(app.world_mut(), &mut typing, true),
            0,
            "not replayed"
        );

        let mut cursor = MessageCursor::default();
        assert_eq!(handle_spacemouse_actions(app.world_mut(), &mut cursor, true), 1);
        let camera = app.world().resource::<EditorCamera>().clone();
        let default = EditorCamera::default();
        assert_eq!((camera.yaw, camera.distance), (default.yaw, default.distance));
        assert_eq!(camera.speed, 20.0, "fly speed kept");
        assert_eq!(
            handle_spacemouse_actions(app.world_mut(), &mut cursor, true),
            0,
            "handled once"
        );
    }

    /// Spec 29 § 5: with the Object tool on, one gesture (pushes with short pauses, then 0.3 s of
    /// rest) moves the selection, leaves the camera alone and is exactly one undo entry.
    #[cfg(not(target_os = "android"))]
    #[test]
    fn spacemouse_object_tool_gesture_is_one_undo_entry() {
        let mut world = World::new();
        let entity = world.spawn(Transform::IDENTITY).id();
        let mut selection = Selection::default();
        selection.select(entity, SelectMode::Replace);
        world.insert_resource(selection);
        world.insert_resource(UndoStack::new());
        world.insert_resource(SpaceMouseNav {
            object_tool: true,
            ..SpaceMouseNav::default()
        });
        let camera = EditorCamera::default();
        let kind = crate::views::ViewKind::Perspective;
        let dt = 1.0 / 60.0;
        let push = SpaceMouseState {
            translation: [0.8, 0.0, 0.0],
            rotation: [0.0, 0.7, 0.0],
            buttons: 0,
        };
        let run = |world: &mut World, state: SpaceMouseState, frames: usize| {
            world.insert_resource(state);
            for _ in 0..frames {
                spacemouse_object_step(world, &camera, kind, dt);
            }
        };
        // Push 0.5 s, rest 0.1 s (shorter than the rest time), push 0.2 s, rest 0.5 s.
        run(&mut world, push, 30);
        run(&mut world, SpaceMouseState::default(), 6);
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            0,
            "still one open gesture"
        );
        run(&mut world, push, 12);
        run(&mut world, SpaceMouseState::default(), 30);
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            1,
            "one gesture, one entry"
        );
        let moved = *world.get::<Transform>(entity).expect("transform");
        let right = camera.right();
        assert!(
            moved.translation.dot(right) > 0.1,
            "moved along view right: {moved:?}"
        );
        let (axis, angle) = moved.rotation.to_axis_angle();
        assert!(
            axis.y > 0.99 && angle > 0.0,
            "twist CCW spins the object CCW from above"
        );

        // A second gesture on the same entity is a second entry, not merged into the first.
        run(&mut world, push, 10);
        run(&mut world, SpaceMouseState::default(), 30);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);

        // Undo both: back at the start. The camera was never touched (it is borrowed immutably).
        world.resource_scope(|world, mut undo: Mut<UndoStack>| {
            assert!(undo.undo(world) && undo.undo(world));
        });
        assert_eq!(
            *world.get::<Transform>(entity).expect("transform"),
            Transform::IDENTITY
        );

        // Switching the tool off mid-gesture closes the entry at once.
        run(&mut world, push, 5);
        world.resource_mut::<SpaceMouseNav>().object_tool = false;
        spacemouse_object_step(&mut world, &camera, kind, dt);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn spacemouse_recorded_report_pans_2d_by_visible_extent() {
        use regia_input::spacemouse::report::DeviceDecoder;
        let mut decoder = DeviceDecoder::new(None, 0xC635);
        decoder.feed(&[1, 0x5e, 1, 0xa2, 0xfe, 0xa2, 0xfe]);
        let mut world = World::new();
        world.insert_resource(decoder.state());
        for kind in crate::views::ViewKind::EVERY.into_iter().filter(|k| k.is_ortho()) {
            let mut camera = EditorCamera {
                fov_deg: 90.0,
                distance: 10.0,
                ..Default::default()
            };
            let before = camera.clone();
            let delta = spacemouse_step(&world, &mut camera, kind, 0.1);
            assert_eq!(delta.pan, Vec3::new(2.0, 2.0, 0.0), "2D panes use visible height");
            let (right, up) = kind.screen_axes().expect("orthographic screen axes");
            assert_eq!(camera.target, before.target + right * 2.0 + up * 2.0);
            assert!(camera.distance < before.distance, "push away zooms in");
            assert_eq!((camera.yaw, camera.pitch), (before.yaw, before.pitch));
        }
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn spacemouse_fly_translation_is_applied() {
        let mut camera = EditorCamera::default();
        let before = camera.target;
        let right = camera.right();
        let delta = NavDelta {
            translate: Vec3::X,
            ..NavDelta::IDENTITY
        };
        apply_nav_delta(&mut camera, crate::views::ViewKind::Perspective, &delta);
        assert_eq!(
            camera.target,
            before + right,
            "fly translation must reach the camera"
        );
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn spacemouse_fly_uses_speed_mode_and_rotates_about_eye() {
        let nav_prefs = crate::camera_nav::CameraNav {
            speed_with_distance: true,
            ..Default::default()
        };
        let mut camera = EditorCamera {
            distance: 40.0,
            speed: 6.0,
            ..Default::default()
        };
        let effective = nav_prefs.fly_speed(&camera);
        assert!(
            effective > camera.speed,
            "distance scaling increases effective fly speed"
        );
        let start = camera.clone();
        let pane_nav = crate::spacemouse_panes::PaneNav {
            state: SpaceMouseState {
                translation: [0.0, 0.0, -1.0],
                rotation: [0.0, 0.0, 0.0],
                buttons: 0,
            },
            ..Default::default()
        };
        crate::spacemouse_panes::fly_step_with_speed(&pane_nav, &mut camera, effective, 0.1);
        let moved = (camera.eye() - start.eye()).length();
        assert!(
            (moved - effective * 0.1).abs() < 1e-3,
            "fly translation uses effective speed: {moved} vs {}",
            effective * 0.1
        );
        assert!(
            (camera.distance - start.distance).abs() < 1e-5,
            "fly translation keeps orbit distance"
        );
        let eye_before_rot = camera.eye();
        let turn = crate::spacemouse_panes::PaneNav {
            state: SpaceMouseState {
                translation: [0.0, 0.0, 0.0],
                rotation: [0.2, 0.8, 0.0],
                buttons: 0,
            },
            ..Default::default()
        };
        crate::spacemouse_panes::fly_step_with_speed(&turn, &mut camera, effective, 0.1);
        assert!(
            (camera.eye() - eye_before_rot).length() < 1e-4,
            "fly rotation preserves eye position"
        );
        assert!(
            (camera.distance - start.distance).abs() < 1e-5,
            "fly rotation keeps orbit distance"
        );
    }

    #[test]
    fn orbit_camera_positions_eye_behind_target() {
        let camera = EditorCamera::default();
        let eye = camera.eye();
        // Eye above and away from the target.
        assert!(eye.y > camera.target.y, "pitch puts the eye above: {eye:?}");
        let forward = camera.forward();
        assert!(
            forward.dot(camera.target - eye) > 0.99,
            "forward points at the target"
        );
    }

    #[test]
    fn drag_moving_orbit_and_pan() {
        let mut camera = EditorCamera::default();
        let before = camera.eye();
        camera.orbit(10.0, 0.0);
        assert_ne!(camera.eye(), before, "orbit moves the eye");
        let target_before = camera.target;
        camera.pan(5.0, 0.0);
        assert_ne!(camera.target, target_before, "pan moves the target");
    }

    #[test]
    fn fly_moves_target_forward() {
        let mut camera = EditorCamera::default();
        let before = camera.target;
        camera.fly(1.0, 1.0, 0.0, 0.0);
        let expected = before + camera.forward() * camera.speed;
        assert!(
            camera.target.distance(expected) < 1e-4,
            "flying forward moves along the view direction: {:?} vs {expected:?}",
            camera.target
        );
        let distance = camera.target.distance(before);
        assert!(
            (distance - camera.speed).abs() < 0.01,
            "one second at speed 6 moves ~6 m: {distance}"
        );
    }

    /// `up` is a world-Y axis. Scroll dolly ([`EditorCamera::zoom`]) changes distance and
    /// leaves yaw alone. The default fly-up / fly-down chords are E and Q.
    #[test]
    fn fly_up_raises_the_target_and_zoom_dollies_without_orbiting() {
        let mut camera = EditorCamera::default();
        let y = camera.target.y;
        camera.fly(1.0, 0.0, 0.0, 1.0);
        assert!(camera.target.y > y, "a positive up axis raises the target");
        let mut camera = EditorCamera::default();
        let yaw = camera.yaw;
        let distance = camera.distance;
        camera.zoom(0.9);
        assert!((camera.yaw - yaw).abs() < 1e-6, "dolly does not orbit");
        assert!(camera.distance < distance, "dolly shortens the orbit distance");
        let up = crate::command_palette::COMMANDS
            .iter()
            .find(|command| command.id == "camera.fly_up")
            .expect("fly up");
        let down = crate::command_palette::COMMANDS
            .iter()
            .find(|command| command.id == "camera.fly_down")
            .expect("fly down");
        assert_eq!(up.shortcut, "E");
        assert_eq!(down.shortcut, "Q");
    }

    #[test]
    fn frame_fits_selection() {
        let mut camera = EditorCamera {
            distance: 50.0,
            ..Default::default()
        };
        camera.frame(&[Vec3::new(10.0, 0.0, 0.0), Vec3::new(-10.0, 0.0, 0.0)]);
        assert_eq!(camera.target, Vec3::ZERO);
        // Radius 10 around the centre, framed at three radii.
        assert!((camera.distance - 30.0).abs() < 1e-4, "{}", camera.distance);
    }

    #[test]
    fn picking_hits_nearest_sphere_on_ray() {
        let mut world = World::new();
        let propagate = |world: &mut World| regia_scene::prelude::propagate_transforms(world);
        let near = world
            .spawn(regia_scene::prelude::Transform {
                translation: Vec3::new(0.0, 0.0, -5.0),
                ..Default::default()
            })
            .id();
        let far = world
            .spawn(regia_scene::prelude::Transform {
                translation: Vec3::new(0.0, 0.0, -15.0),
                ..Default::default()
            })
            .id();

        // `Transform` requires a `GlobalTransform`; propagate so the world pose is current.
        propagate(&mut world);
        let hits = pick_entities(&world, Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0), 0.4);
        assert_eq!(hits.len(), 2, "both spheres on the ray");
        assert_eq!(hits[0].entity, near, "nearest first");
        assert_eq!(hits[1].entity, far);
        assert!(
            (hits[0].distance - 4.5).abs() < 0.01,
            "sphere of r=0.5 centered on the ray"
        );

        let empty = pick_entities(&world, Vec3::ZERO, Vec3::new(1.0, 0.0, 0.0), 0.4);
        assert!(empty.is_empty(), "ray misses both spheres");
    }

    #[test]
    fn ray_sphere_math() {
        // Straight through the centre.
        assert_eq!(
            ray_sphere(Vec3::ZERO, Vec3::Z, Vec3::new(0.0, 0.0, 5.0), 1.0),
            Some(4.0)
        );
        // Smaller sphere, still centred on the ray.
        assert_eq!(
            ray_sphere(Vec3::ZERO, Vec3::Z, Vec3::new(0.0, 0.0, 5.0), 0.5),
            Some(4.5)
        );
        // Off the axis: misses when the offset exceeds the radius.
        assert_eq!(
            ray_sphere(Vec3::ZERO, Vec3::Z, Vec3::new(1.0, 0.0, 5.0), 0.5),
            None,
            "offset larger than the radius"
        );
        // Grazes the surface (offset == radius): a single tangential hit.
        let tangent = ray_sphere(Vec3::ZERO, Vec3::Z, Vec3::new(0.5, 0.0, 5.0), 0.5);
        assert!(tangent.is_some(), "tangent rays hit the surface");
        // From z=5 toward -Z: straight through the origin sphere.
        assert_eq!(
            ray_sphere(
                Vec3::new(0.0, 0.0, 5.0),
                Vec3::new(0.0, 0.0, -1.0),
                Vec3::ZERO,
                1.0
            ),
            Some(4.0),
            "through the center"
        );
        // Origin inside the sphere returns the far intersection.
        assert_eq!(ray_sphere(Vec3::ZERO, Vec3::Z, Vec3::ZERO, 2.0), Some(2.0));
    }

    #[test]
    fn a_hidpi_pane_renders_at_physical_pixels() {
        // X04 (Mac Retina, 2 pixels per point): a 421x282-point pane covers 842x564 pixels, and
        // rendering it at 421x282 showed the viewport upscaled 2x.
        let points = egui::vec2(421.0, 282.0);
        assert_eq!(pane_render_size(points, 2.0), Vec2::new(842.0, 564.0));
        assert_eq!(pane_render_size(points, 1.0), Vec2::new(421.0, 282.0));
        // Whole pixels: the request is in u32 and `to_pixels` must map onto it exactly.
        assert_eq!(pane_render_size(points, 1.5), Vec2::new(632.0, 423.0));
        // The texture limit still holds in pixels, aspect kept: 1600x800 points at 2x would be
        // 3200x1600 pixels.
        assert_eq!(
            pane_render_size(egui::vec2(1600.0, 800.0), 2.0),
            Vec2::new(PANE_MAX_SIDE, PANE_MAX_SIDE / 2.0)
        );
        // A scale that is not a usable number renders at one pixel per point.
        for bad in [0.0, -2.0, f32::NAN, f32::INFINITY] {
            assert_eq!(pane_render_size(points, bad), Vec2::new(421.0, 282.0), "{bad}");
        }
        // Tiny panes keep the 16-pixel floor.
        assert_eq!(pane_render_size(egui::vec2(4.0, 4.0), 2.0), Vec2::new(16.0, 16.0));
    }

    #[test]
    fn screen_projection_round_trips() {
        let camera = EditorCamera::default();
        let size = Vec2::new(800.0, 600.0);
        let world_point = camera.target;
        let screen = project_to_screen(&camera, world_point, size).expect("in front");
        let (origin, direction) = pick_ray(&camera, Vec2::new(screen.x, screen.y), size);
        let hit = ray_sphere(origin, direction, world_point, 0.1);
        assert!(hit.is_some(), "the pixel through the target hits the target");
        // The near intersection of a 0.1 m sphere sits just in front of the target.
        assert!((hit.unwrap_or(0.0) - (camera.distance - 0.1)).abs() < 0.05);
    }
    #[test]
    fn cpu_pick_order_is_total_for_nan_and_ties() {
        let mut world = World::new();
        let a = world
            .spawn(Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)))
            .id();
        let b = world
            .spawn(Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)))
            .id();
        let far = world
            .spawn(Transform::from_translation(Vec3::new(0.0, 0.0, -9.0)))
            .id();
        world
            .entity_mut(a)
            .insert(regia_scene::prelude::EntityGuid::new_random());
        // `Transform` requires `GlobalTransform`, which stays at the origin until propagated.
        regia_scene::prelude::propagate_transforms(&mut world);
        let hits = pick_entities(&world, Vec3::ZERO, Vec3::NEG_Z, 0.5);
        let ids: Vec<Entity> = hits.iter().map(|h| h.entity).collect();
        // The tie at 5 m breaks on `Entity`'s own order, not spawn order in bevy_ecs 0.20 (ADR-1389).
        assert_eq!(
            ids,
            [a.min(b), a.max(b), far],
            "ties break on entity id, then distance"
        );
        // A NaN position never panics and never outranks a finite hit.
        world.spawn(Transform::from_translation(Vec3::new(f32::NAN, 0.0, 0.0)));
        regia_scene::prelude::propagate_transforms(&mut world);
        let hits = pick_entities(&world, Vec3::ZERO, Vec3::NEG_Z, 0.5);
        assert_eq!(hits.first().map(|h| h.entity), Some(a.min(b)));
    }

    /// FU-4 (ADR-7733): Ctrl+0 is camera bookmark 0 only; it leaves the interface zoom alone.
    #[test]
    fn ctrl_0_stores_bookmark_0_and_leaves_the_interface_zoom() {
        // With the editor's preferences applied (UI scale 1.5), Ctrl+0 on a focused pane stores
        // camera bookmark 0 and the interface zoom stays at 1.5.
        let mut world = World::new();
        world.insert_resource(Selection::default());
        let mut prefs = crate::editor_prefs::EditorPreferences::default();
        prefs
            .set("appearance.ui_scale", &crate::editor_prefs::PrefValue::Float(1.5))
            .expect("ui_scale");
        world.insert_resource(prefs);
        let mut state = ViewportPanelState::default();
        let mut instance = ViewportInstance::new(0);
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 400.0));
        let mut frame = |events: Vec<egui::Event>, world: &mut World| {
            crate::editor_prefs::apply_prefs(Some(&ctx), world);
            let raw = egui::RawInput {
                events,
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut stats = ViewportStats::default();
            let mut output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    viewport_pane(
                        ui,
                        world,
                        None,
                        &mut state,
                        &mut instance,
                        &mut stats,
                        PanelKind::Main,
                        0,
                        rect,
                    );
                });
            });
            output.textures_delta.clear();
        };
        let key = |key: egui::Key, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        frame(Vec::new(), &mut world);
        frame(vec![key(egui::Key::Tab, egui::Modifiers::NONE)], &mut world);
        frame(Vec::new(), &mut world);
        assert!(ctx.memory(|m| m.focused()).is_some(), "Tab focused the pane");
        assert!((ctx.zoom_factor() - 1.5).abs() < 1e-6, "the UI scale is applied");
        // egui 0.36 takes the held modifiers from ModifiersChanged, not from the key event.
        frame(
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::COMMAND),
                key(egui::Key::Num0, egui::Modifiers::COMMAND),
            ],
            &mut world,
        );
        frame(
            vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)],
            &mut world,
        );
        assert!(
            world
                .get_resource::<crate::views::CameraBookmarks>()
                .is_some_and(|m| m.get(0).is_some()),
            "Ctrl+0 stored bookmark 0"
        );
        assert!(
            (ctx.zoom_factor() - 1.5).abs() < 1e-6,
            "Ctrl+0 left the interface zoom at 1.5, got {}",
            ctx.zoom_factor()
        );
    }

    /// FU-9 (`docs/evidence/editor-a11y-2026-11.md`): each viewport pane is a focusable widget
    /// named "Viewport pane \<n\>"; keyboard focus alone (Tab, no pointer event) makes it the
    /// active pane, so a viewport hotkey (`F`, frame selection) acts on the focused pane's
    /// camera instead of the last-clicked one.
    #[test]
    fn keyboard_focus_activates_a_pane_and_its_hotkey() {
        let key = |key: egui::Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        // One selected entity 30 m along +X: framing (F) centers a pane's camera on it.
        let mut world = World::new();
        let mut selection = Selection::default();
        let transform = Transform::from_translation(Vec3::new(30.0, 0.0, 0.0));
        selection.select(
            world
                .spawn((transform, GlobalTransform(transform.compute_affine())))
                .id(),
            SelectMode::Replace,
        );
        world.insert_resource(selection);
        let mut state = ViewportPanelState::default();
        let mut instance = ViewportInstance::new(0);
        let perspective_camera = instance.camera.clone();
        let top_distance_before = instance.layout.panes[1].camera.distance;

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 400.0));
        let mut pane2_slot: Option<egui::Id> = None;
        let frame = |events: Vec<egui::Event>,
                     world: &mut World,
                     state: &mut ViewportPanelState,
                     instance: &mut ViewportInstance,
                     pane2: &mut Option<egui::Id>|
         -> Option<egui::accesskit::TreeUpdate> {
            let raw = egui::RawInput {
                events,
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut stats = ViewportStats::default();
            let mut taken = None;
            let mut output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let full = ui.available_rect_before_wrap();
                    let half = full.size() * 0.5;
                    let left = egui::Rect::from_min_size(full.left_top(), half - egui::vec2(2.0, 2.0));
                    let right = egui::Rect::from_min_size(
                        full.left_top() + egui::vec2(half.x, 0.0),
                        half - egui::vec2(2.0, 2.0),
                    );
                    viewport_pane(
                        ui,
                        world,
                        None,
                        state,
                        instance,
                        &mut stats,
                        PanelKind::Main,
                        0,
                        left,
                    );
                    viewport_pane(
                        ui,
                        world,
                        None,
                        state,
                        instance,
                        &mut stats,
                        PanelKind::Main,
                        1,
                        right,
                    );
                    *pane2 = Some(ui.id().with(("viewport-pane", 1)));
                });
            });
            output.textures_delta.clear();
            std::mem::swap(&mut taken, &mut output.platform_output.accesskit_update);
            taken
        };

        // Settle one frame so both panes are registered, then Tab (keyboard only) until pane 2
        // has focus. No pointer event is ever sent.
        let update = frame(Vec::new(), &mut world, &mut state, &mut instance, &mut pane2_slot);
        let pane2_id = pane2_slot.expect("the pane id");
        let mut named = false;
        if let Some(update) = update.as_ref() {
            named = update.nodes.iter().any(|(_, node)| {
                node.role() == egui::accesskit::Role::Pane && node.label() == Some("Viewport pane 2")
            });
        }
        assert!(named, "the pane carries its spoken name in the AccessKit tree");
        let mut reached = false;
        for _ in 0..8 {
            frame(
                vec![key(egui::Key::Tab)],
                &mut world,
                &mut state,
                &mut instance,
                &mut pane2_slot,
            );
            if ctx.memory(|m| m.focused()) == Some(pane2_id) {
                reached = true;
                break;
            }
        }
        assert!(
            reached,
            "Tab reaches pane 2; focus is {:?}",
            ctx.memory(|m| m.focused())
        );
        // Focus alone makes pane 2 the active pane (the click path stays: hovered() or clicked()).
        assert_eq!(instance.layout.active, 1, "pane 2 is active after focus");

        // F frames the selection on the active pane: pane 2's own camera moves, the perspective
        // pane's camera does not.
        frame(
            vec![key(egui::Key::F)],
            &mut world,
            &mut state,
            &mut instance,
            &mut pane2_slot,
        );
        // Focus eases over `EASE_SECONDS` (ADR-7204): let the move finish.
        for _ in 0..40 {
            frame(Vec::new(), &mut world, &mut state, &mut instance, &mut pane2_slot);
        }
        let framed = instance.layout.panes[1].camera.clone();
        assert!(
            (framed.target - Vec3::new(30.0, 0.0, 0.0)).length() < 1e-3,
            "pane 2 looks at the entity: {:?}",
            framed.target
        );
        assert_ne!(
            framed.distance, top_distance_before,
            "pane 2's camera distance fit the entity"
        );
        assert_eq!(
            instance.camera, perspective_camera,
            "the perspective pane's camera is untouched"
        );
    }

    /// Two main-viewport panes side by side (pane 1 left, perspective; pane 2 right, top)
    /// drawn through `viewport_pane` with no render device, and optionally a text field above
    /// them (first in the Tab order). For the keyboard-focus tests (ADR-8870).
    struct FocusRig {
        ctx: egui::Context,
        world: World,
        state: ViewportPanelState,
        instance: ViewportInstance,
        /// The text field's contents, when the rig draws one.
        text: Option<String>,
        /// The ids of pane 1 and pane 2 and the text field, as of the last frame.
        pane_ids: [Option<egui::Id>; 2],
        text_id: egui::Id,
        /// The panes' rectangles, as of the last frame.
        rects: [egui::Rect; 2],
        axis_guides: [usize; 3],
        /// The text of every painted text shape, as of the last frame.
        texts: Vec<String>,
    }

    impl FocusRig {
        fn new(mut world: World, text_field: bool) -> Self {
            // `viewport_pane` reads the selection every frame (the editor always has one).
            if !world.contains_resource::<Selection>() {
                world.insert_resource(Selection::default());
            }
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut rig = Self {
                ctx,
                world,
                state: ViewportPanelState::default(),
                instance: ViewportInstance::new(0),
                text: text_field.then(String::new),
                pane_ids: [None; 2],
                text_id: egui::Id::new("focus-rig-text"),
                rects: [egui::Rect::NOTHING; 2],
                axis_guides: [0; 3],
                texts: Vec::new(),
            };
            // Settle one frame so every widget is registered for Tab.
            rig.frame(Vec::new());
            rig
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let Self {
                ctx,
                world,
                state,
                instance,
                text,
                pane_ids,
                text_id,
                rects,
                axis_guides,
                texts,
            } = self;
            let raw = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 440.0),
                )),
                ..Default::default()
            };
            let mut stats = ViewportStats::default();
            let mut output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    if let Some(text) = text.as_mut() {
                        ui.add(crate::controls::floor_singleline(ui, text).id(*text_id));
                    }
                    let full = ui.available_rect_before_wrap();
                    let half = egui::vec2(full.width() * 0.5, full.height()) - egui::vec2(2.0, 2.0);
                    rects[0] = egui::Rect::from_min_size(full.left_top(), half);
                    rects[1] = egui::Rect::from_min_size(
                        full.left_top() + egui::vec2(full.width() * 0.5, 0.0),
                        half,
                    );
                    for (index, rect) in rects.iter().copied().enumerate() {
                        viewport_pane(
                            ui,
                            world,
                            None,
                            state,
                            instance,
                            &mut stats,
                            PanelKind::Main,
                            index,
                            rect,
                        );
                        pane_ids[index] = Some(ui.id().with(("viewport-pane", index)));
                    }
                });
            });
            let colors = crate::theme::tokens(world).overlay;
            // The orientation widget draws the same axis colors in each pane's corner.
            // Those segments are not the gizmo's constraint guides.
            let geo = crate::axis_widget::Geometry::default();
            let widget_centers: Vec<egui::Pos2> = rects
                .iter()
                .copied()
                .filter_map(|rect| crate::axis_widget::center_in(rect, &geo))
                .collect();
            *axis_guides = [colors.gizmo_x, colors.gizmo_y, colors.gizmo_z].map(|color| {
                output
                    .shapes
                    .iter()
                    .filter(|shape| match &shape.shape {
                        egui::Shape::LineSegment { points, stroke } if stroke.color == color => {
                            let mid = egui::pos2(
                                (points[0].x + points[1].x) * 0.5,
                                (points[0].y + points[1].y) * 0.5,
                            );
                            !widget_centers.iter().any(|center| {
                                let d = *center - mid;
                                d.x * d.x + d.y * d.y <= geo.radius * geo.radius
                            })
                        }
                        _ => false,
                    })
                    .count()
            });
            *texts = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
            output.textures_delta.clear();
        }

        /// Presses Tab (keyboard only, no pointer event) until `id` has focus.
        fn tab_to(&mut self, id: egui::Id) {
            for _ in 0..8 {
                if self.ctx.memory(|m| m.focused()) == Some(id) {
                    return;
                }
                self.frame(vec![focus_key(egui::Key::Tab)]);
            }
            assert_eq!(self.ctx.memory(|m| m.focused()), Some(id), "Tab reaches {id:?}");
        }

        fn pane_id(&self, index: usize) -> egui::Id {
            self.pane_ids[index].unwrap_or_else(|| panic!("pane {index} was drawn"))
        }

        /// A key typed with keyboard focus wherever it is: the key press and, for a printable
        /// key, its text (what a text field reads).
        fn type_key(&mut self, key: egui::Key, text: Option<&str>) {
            let mut events = vec![focus_key(key)];
            if let Some(text) = text {
                events.push(egui::Event::Text(text.to_owned()));
            }
            self.frame(events);
        }

        fn tap(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
            for pressed in [true, false] {
                self.frame(vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers,
                }]);
            }
        }

        /// A real primary click at `pos`: move there, press, release.
        fn click(&mut self, pos: egui::Pos2) {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            self.frame(vec![button(true)]);
            self.frame(vec![button(false)]);
        }

        fn selected(&self) -> Vec<Entity> {
            self.world.resource::<Selection>().entities().to_vec()
        }

        /// A real pointer drag with `button` from `from` to `to`: hover still for a frame (so
        /// the gizmo reads the hover, as in a real session), press, move
        /// in `steps` frames, release. `mid` runs after the last move, before the release.
        fn drag(
            &mut self,
            button: egui::PointerButton,
            from: egui::Pos2,
            to: egui::Pos2,
            mid: impl FnOnce(&Self),
        ) {
            let press = |pos, pressed| egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(vec![egui::Event::PointerMoved(from)]);
            self.frame(Vec::new());
            self.frame(vec![press(from, true)]);
            let steps = 6;
            for step in 1..=steps {
                let t = step as f32 / steps as f32;
                self.frame(vec![egui::Event::PointerMoved(from.lerp(to, t))]);
            }
            mid(self);
            self.frame(vec![press(to, false)]);
            self.frame(Vec::new());
        }
    }

    /// `true` while the transform gizmo is drawn for the selection (pane 0's gizmo has a target).
    fn gizmo_shown(rig: &FocusRig) -> bool {
        rig.world
            .resource::<Selection>()
            .primary()
            .is_some_and(|primary| rig.world.get::<Transform>(primary).is_some())
    }

    #[test]
    fn giz_01_level_drag_constraints_and_cancel() {
        let mut world = World::new();
        let start = Transform::from_translation(EditorCamera::default().target);
        let entity = world.spawn(start).id();
        let mut selection = Selection::default();
        selection.select_only(&[entity]);
        world.insert_resource(selection);
        world.insert_resource(UndoStack::new());
        let mut rig = FocusRig::new(world, false);
        let rect = rig.rects[0];
        let view = crate::views::ViewCamera::of(crate::views::ViewKind::Perspective, &rig.instance.camera);
        let along_x = view
            .project(
                start.translation + Vec3::X,
                Vec2::new(rect.width(), rect.height()),
            )
            .expect("visible X axis");
        let direction = (rect.left_top() + egui::vec2(along_x.x, along_x.y) - rect.center()).normalized();
        let from = (10..90)
            .step_by(4)
            .map(|n| rect.center() + direction * n as f32)
            .find(|&pos| {
                rig.frame(vec![egui::Event::PointerMoved(pos)]);
                rig.state.gizmos[0].is_focused()
            })
            .expect("visible move handle");
        let to = from + direction * 60.0;
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        rig.frame(vec![button(from, true)]);
        rig.frame(vec![egui::Event::PointerMoved(to)]);
        assert_ne!(*rig.world.get::<Transform>(entity).expect("pose"), start);
        rig.type_key(egui::Key::Escape, None);
        assert_eq!(*rig.world.get::<Transform>(entity).expect("pose"), start);
        rig.frame(vec![egui::Event::PointerMoved(to + direction * 20.0)]);
        rig.frame(vec![button(to, false)]);
        assert_eq!(*rig.world.get::<Transform>(entity).expect("pose"), start);
        assert_eq!(rig.world.resource::<UndoStack>().top_entry_id(), None);
    }

    /// One translate drag of 60 points along the X handle from the camera target, with the snap
    /// switches of `gizmo`; returns how far the entity moved along X.
    fn x_drag_with(gizmo: GizmoState) -> f32 {
        let mut world = World::new();
        let start = Transform::from_translation(EditorCamera::default().target);
        let entity = world.spawn(start).id();
        let mut selection = Selection::default();
        selection.select_only(&[entity]);
        world.insert_resource(selection);
        world.insert_resource(gizmo);
        world.insert_resource(UndoStack::new());
        let mut rig = FocusRig::new(world, false);
        let rect = rig.rects[0];
        let view = crate::views::ViewCamera::of(crate::views::ViewKind::Perspective, &rig.instance.camera);
        let along_x = view
            .project(
                start.translation + Vec3::X,
                Vec2::new(rect.width(), rect.height()),
            )
            .expect("visible X axis");
        let direction = (rect.left_top() + egui::vec2(along_x.x, along_x.y) - rect.center()).normalized();
        let from = (10..90)
            .step_by(4)
            .map(|n| rect.center() + direction * n as f32)
            .find(|&pos| {
                rig.frame(vec![egui::Event::PointerMoved(pos)]);
                rig.state.gizmos[0].is_focused()
            })
            .expect("visible move handle");
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let to = from + direction * 60.0;
        rig.frame(vec![button(from, true)]);
        for step in 1..=6 {
            rig.frame(vec![egui::Event::PointerMoved(from.lerp(to, step as f32 / 6.0))]);
        }
        rig.frame(vec![button(to, false)]);
        rig.frame(Vec::new());
        rig.world.get::<Transform>(entity).expect("pose").translation.x - start.translation.x
    }

    #[test]
    fn giz_11_master_snap_switch_and_per_tool_switches_gate_drag_snapping() {
        let step = 0.37;
        let on_step = |moved: f32| ((moved / step) - (moved / step).round()).abs() < 1e-3;
        let base = GizmoState {
            snap: true,
            snap_distance: step,
            ..GizmoState::default()
        };
        let snapped = x_drag_with(base.clone());
        assert!(
            snapped.abs() > 1e-3 && on_step(snapped),
            "snap on moves by whole steps: {snapped}"
        );
        let grid_off = x_drag_with(GizmoState {
            grid_snap: false,
            ..base.clone()
        });
        assert!(
            grid_off.abs() > 1e-3 && !on_step(grid_off),
            "grid snap off moves freely: {grid_off}"
        );
        let master_off = x_drag_with(GizmoState {
            snap: false,
            ..base.clone()
        });
        assert!(
            !on_step(master_off),
            "the master switch off moves freely: {master_off}"
        );
        // The master switch turns every kind off together; the kinds only narrow it.
        let state = GizmoState {
            snap: false,
            ..base.clone()
        };
        for mode in [GizmoMode::Translate, GizmoMode::Rotate, GizmoMode::Scale] {
            assert!(!state.snaps(mode, false), "{mode:?} with the master off");
            assert!(state.snaps(mode, true), "{mode:?} with Ctrl inverting the master");
            assert!(base.snaps(mode, false), "{mode:?} with the master on");
        }
        let angle_off = GizmoState {
            angle_snap: false,
            ..base.clone()
        };
        assert!(!angle_off.snaps(GizmoMode::Rotate, false));
        assert!(angle_off.snaps(GizmoMode::Translate, false) && angle_off.snaps(GizmoMode::Scale, false));
    }

    /// The Snap group's controls fit its overlay row at the default UI scale in every snap state,
    /// so a narrow pane keeps the Transform and Snap groups on one row (ADR-14059).
    #[test]
    fn snap_group_controls_fit_the_snap_overlay_row() {
        use crate::viewport_overlays::{Group, row_width};
        assert!(
            row_width(Group::Snap, &egui::Style::default()) + 16.0 <= 420.0,
            "the Snap group is at most 420 points at the default UI scale"
        );
        let snapping = GizmoState {
            snap: true,
            ..GizmoState::default()
        };
        let states = [
            GizmoState::default(),
            snapping.clone(),
            GizmoState {
                grid_snap: false,
                angle_snap: false,
                scale_snap: false,
                ..snapping.clone()
            },
            GizmoState {
                snap_distance: 0.0625,
                snap_angle_deg: 22.5,
                snap_scale: 0.125,
                ..snapping
            },
        ];
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &crate::theme::ThemeTokens::default());
        let mut widths = Vec::new();
        for state in states {
            let mut world = World::new();
            world.insert_resource(state.clone());
            let (mut used, mut budget) = (0.0_f32, 0.0_f32);
            // The theme's fonts are installed by the first pass; the later ones measure with them.
            for _ in 0..3 {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(2000.0, 400.0),
                    )),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(raw, |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let row = ui.horizontal(|ui| snap_group(ui, &mut world, None));
                        used = row.response.rect.width();
                        budget = row_width(Group::Snap, ui.style());
                    });
                });
                // No renderer consumes the font atlas upload; dropping it unapplied asserts.
                output.textures_delta.clear();
            }
            widths.push((used, budget, state));
        }
        let over: Vec<_> = widths
            .iter()
            .filter(|(used, budget, _)| *used <= 100.0 || used > budget)
            .collect();
        assert!(
            over.is_empty(),
            "the Snap controls must fit their row in every state (points used, row width, state): {over:?}"
        );
    }

    #[test]
    fn giz_11_scale_handle_cue_shows_while_scale_drags_snap() {
        let scale = GizmoState {
            mode: GizmoMode::Scale,
            snap: true,
            snap_scale: 0.25,
            ..GizmoState::default()
        };
        let cue = scale_snap_cue(&scale, false).expect("cue while scale snaps");
        assert!(cue.contains("0.25"), "{cue}");
        assert_eq!(scale_snap_cue(&scale, true), None, "Ctrl inverts the master off");
        let kind_off = GizmoState {
            scale_snap: false,
            ..scale.clone()
        };
        assert_eq!(scale_snap_cue(&kind_off, false), None);
        let master_off = GizmoState {
            snap: false,
            ..scale.clone()
        };
        assert_eq!(scale_snap_cue(&master_off, false), None);
        assert!(
            scale_snap_cue(&master_off, true).is_some(),
            "Ctrl inverts the master on"
        );
        let translate = GizmoState {
            mode: GizmoMode::Translate,
            ..scale
        };
        assert_eq!(
            scale_snap_cue(&translate, false),
            None,
            "only on the scale handle"
        );
    }

    #[test]
    fn giz_01_axes_planes_exact_input_and_secondary_cancel_in_every_tool() {
        use crate::viewport::gizmo_drag::LevelGizmoDrag;

        for mode in [GizmoMode::Translate, GizmoMode::Rotate, GizmoMode::Scale] {
            let mut world = World::new();
            let start = Transform {
                translation: EditorCamera::default().target,
                rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
                ..Transform::IDENTITY
            };
            let entity = world.spawn(start).id();
            let mut selection = Selection::default();
            selection.select_only(&[entity]);
            world.insert_resource(selection);
            world.insert_resource(GizmoState {
                mode,
                ..GizmoState::default()
            });
            world.insert_resource(UndoStack::new());
            let mut rig = FocusRig::new(world, false);
            let center = rig.rects[0].center();
            let handle = (12..86)
                .step_by(6)
                .find_map(|radius| {
                    (0..16).find_map(|step| {
                        let angle = step as f32 * std::f32::consts::TAU / 16.0;
                        let pos = center + egui::vec2(angle.cos(), angle.sin()) * radius as f32;
                        rig.frame(vec![egui::Event::PointerMoved(pos)]);
                        rig.state.gizmos[0].is_focused().then_some(pos)
                    })
                })
                .expect("visible transform handle");
            let button = |button, pressed| egui::Event::PointerButton {
                pos: handle,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let primary = egui::PointerButton::Primary;
            let secondary = egui::PointerButton::Secondary;
            let amount = if mode == GizmoMode::Rotate { "90" } else { "2" };
            let pose = |rig: &FocusRig| *rig.world.get::<Transform>(entity).expect("pose");
            let along = |axis: Vec3| match mode {
                GizmoMode::Translate => Transform {
                    translation: start.translation + axis * 2.0,
                    ..start
                },
                GizmoMode::Rotate => Transform {
                    rotation: Quat::from_axis_angle(axis, std::f32::consts::FRAC_PI_2) * start.rotation,
                    ..start
                },
                GizmoMode::Scale => Transform {
                    scale: Vec3::ONE + (start.rotation.inverse() * axis).abs(),
                    ..start
                },
                GizmoMode::Select | GizmoMode::Combined => unreachable!("transform tool"),
            };
            let verify = |actual: Transform, expected: Transform| {
                assert!(
                    (actual.translation - expected.translation).length() < 1e-5,
                    "{mode:?}: {actual:?}"
                );
                assert!(
                    (actual.rotation - expected.rotation).length() < 1e-5,
                    "{mode:?}: {actual:?}"
                );
                assert!(
                    (actual.scale - expected.scale).length() < 1e-5,
                    "{mode:?}: {actual:?}"
                );
            };
            rig.frame(vec![button(primary, true)]);
            assert!(LevelGizmoDrag::previewing(&rig.world), "{mode:?} started a drag");
            rig.tap(egui::Key::X, egui::Modifiers::NONE);
            rig.frame(vec![egui::Event::Text(amount.to_string())]);
            assert_eq!(rig.axis_guides, [1, 0, 0]);
            verify(pose(&rig), along(Vec3::X));
            rig.tap(egui::Key::X, egui::Modifiers::NONE);
            verify(pose(&rig), along(Vec3::Y));
            rig.tap(egui::Key::Z, egui::Modifiers::SHIFT);
            assert_eq!(rig.axis_guides, [1, 1, 0]);
            let plane_pose = if mode == GizmoMode::Scale {
                Transform {
                    scale: Vec3::new(2.0, 2.0, 1.0),
                    ..start
                }
            } else {
                along(Vec3::X)
            };
            verify(pose(&rig), plane_pose);
            assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 0);
            let camera = rig.instance.camera.clone();
            rig.frame(vec![button(secondary, true)]);
            rig.frame(vec![egui::Event::PointerMoved(rig.rects[1].center())]);
            rig.frame(vec![button(secondary, false), button(primary, false)]);
            verify(pose(&rig), start);
            assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 0);
            assert_eq!(rig.instance.camera, camera);

            rig.frame(vec![egui::Event::PointerMoved(handle)]);
            rig.frame(vec![button(primary, true)]);
            rig.tap(egui::Key::X, egui::Modifiers::NONE);
            rig.frame(vec![egui::Event::Text(amount.to_string())]);
            if mode != GizmoMode::Scale {
                rig.tap(egui::Key::Enter, egui::Modifiers::NONE);
            }
            rig.frame(vec![button(primary, false)]);
            verify(pose(&rig), along(Vec3::X));
            assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1);
            assert!(crate::command::undo_world(&mut rig.world));
            verify(pose(&rig), start);
        }
    }

    /// A pointer position over one of the gizmo's handles in pane 0, found by hovering rings
    /// around the pane's center until the gizmo reports focus.
    fn gizmo_handle(rig: &mut FocusRig) -> egui::Pos2 {
        let center = rig.rects[0].center();
        (12..86)
            .step_by(6)
            .find_map(|radius| {
                (0..16).find_map(|step| {
                    let angle = step as f32 * std::f32::consts::TAU / 16.0;
                    let pos = center + egui::vec2(angle.cos(), angle.sin()) * radius as f32;
                    rig.frame(vec![egui::Event::PointerMoved(pos)]);
                    rig.state.gizmos[0].is_focused().then_some(pos)
                })
            })
            .expect("visible transform handle")
    }

    /// GIZ-02: each transform tool shows its step beside the gizmo in the project's length unit,
    /// a snapped step says so, and the game view shows no readout.
    #[test]
    fn giz_02_level_drag_readout_in_every_tool_hidden_in_game_view() {
        use crate::viewport::drag_readout::{DisplayUnits, LengthUnit};
        use crate::viewport::gizmo_drag::LevelGizmoDrag;

        for (mode, amount, expected) in [
            (GizmoMode::Translate, "2", "Moved 200.00 cm"),
            (GizmoMode::Rotate, "90", "Turned 90.0°"),
            (GizmoMode::Scale, "2", "Scale ×2.000"),
        ] {
            let mut world = World::new();
            let start = Transform::from_translation(EditorCamera::default().target);
            let entity = world.spawn(start).id();
            let mut selection = Selection::default();
            selection.select_only(&[entity]);
            world.insert_resource(selection);
            world.insert_resource(GizmoState {
                mode,
                ..GizmoState::default()
            });
            world.insert_resource(DisplayUnits::with_length(LengthUnit::Centimeters));
            world.insert_resource(UndoStack::new());
            let mut rig = FocusRig::new(world, false);
            let handle = gizmo_handle(&mut rig);
            let button = |pressed| egui::Event::PointerButton {
                pos: handle,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            assert!(
                LevelGizmoDrag::readout(&rig.world).is_none(),
                "no readout before a drag"
            );
            rig.frame(vec![button(true)]);
            rig.tap(egui::Key::X, egui::Modifiers::NONE);
            rig.frame(vec![egui::Event::Text(amount.to_owned())]);
            let readout = LevelGizmoDrag::readout(&rig.world).expect("readout while dragging");
            assert_eq!(readout.text(), expected, "{mode:?}");
            assert!(!readout.snapped, "{mode:?}: a typed amount is exact");
            assert!(
                rig.texts.iter().any(|text| text == expected),
                "{mode:?}: the readout is painted: {:?}",
                rig.texts
            );

            rig.instance.layout.game_view = true;
            rig.frame(Vec::new());
            assert!(
                LevelGizmoDrag::readout(&rig.world).is_none(),
                "{mode:?}: game view"
            );
            assert!(
                !rig.texts.iter().any(|text| text == expected),
                "{mode:?}: nothing painted in game view: {:?}",
                rig.texts
            );
            assert_eq!(*rig.world.get::<Transform>(entity).expect("pose"), start);
            rig.frame(vec![button(false)]);
            assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 0);
        }

        // A constrained pointer step with snapping on is marked as snapped.
        let mut world = World::new();
        let entity = world
            .spawn(Transform::from_translation(EditorCamera::default().target))
            .id();
        let mut selection = Selection::default();
        selection.select_only(&[entity]);
        world.insert_resource(selection);
        world.insert_resource(GizmoState {
            mode: GizmoMode::Translate,
            snap: true,
            ..GizmoState::default()
        });
        world.insert_resource(UndoStack::new());
        let mut rig = FocusRig::new(world, false);
        let handle = gizmo_handle(&mut rig);
        rig.frame(vec![egui::Event::PointerButton {
            pos: handle,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        rig.tap(egui::Key::X, egui::Modifiers::NONE);
        rig.frame(vec![egui::Event::PointerMoved(handle + egui::vec2(80.0, 0.0))]);
        let readout = LevelGizmoDrag::readout(&rig.world).expect("readout while dragging");
        assert!(readout.snapped, "{readout:?}");
        assert!(readout.text().ends_with("(snapped)"), "{}", readout.text());
        assert!(
            readout.text().contains(" m"),
            "the default unit is meters: {}",
            readout.text()
        );
        assert!(rig.texts.contains(&readout.text()), "{:?}", rig.texts);
    }

    /// GIZ-13: during an Alt duplicate drag each further Alt tap leaves a copy where the dragged
    /// copy is, holding Alt leaves no more, and the whole drag is one undo step.
    #[test]
    fn giz_13_alt_taps_leave_copies_in_one_undo_step() {
        use crate::viewport::gizmo_drag::LevelGizmoDrag;
        use regia_scene::prelude::{EntityGuid, Name};

        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let mut world = std::mem::take(app.world_mut());
        let start = Transform::from_translation(EditorCamera::default().target);
        let original = world
            .spawn((
                Name::new("Crate"),
                start,
                GlobalTransform(start.compute_affine()),
                EntityGuid::new_random(),
            ))
            .id();
        let mut selection = Selection::default();
        selection.select_only(&[original]);
        world.insert_resource(selection);
        world.insert_resource(UndoStack::new());
        let mut rig = FocusRig::new(world, false);
        let guids = |world: &mut World| world.query::<&EntityGuid>().iter(world).count();
        let rect = rig.rects[0];
        let view = crate::views::ViewCamera::of(crate::views::ViewKind::Perspective, &rig.instance.camera);
        let along_x = view
            .project(
                start.translation + Vec3::X,
                Vec2::new(rect.width(), rect.height()),
            )
            .expect("visible X axis");
        let direction = (rect.left_top() + egui::vec2(along_x.x, along_x.y) - rect.center()).normalized();
        let from = (10..90)
            .step_by(4)
            .map(|n| rect.center() + direction * n as f32)
            .find(|&pos| {
                rig.frame(vec![egui::Event::PointerMoved(pos)]);
                rig.state.gizmos[0].is_focused()
            })
            .expect("visible move handle");
        let alt = |held: bool| {
            egui::Event::ModifiersChanged(if held {
                egui::Modifiers::ALT
            } else {
                egui::Modifiers::NONE
            })
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::ALT,
        };
        rig.frame(vec![alt(true)]);
        rig.frame(vec![button(from, true)]);
        assert!(
            LevelGizmoDrag::previewing(&rig.world),
            "the Alt press started a drag"
        );
        assert_eq!(guids(&mut rig.world), 2, "the Alt drag moves a copy");
        assert!(
            LevelGizmoDrag::left_copies(&rig.world).is_empty(),
            "the starting Alt is no tap"
        );

        for tap in 1..=2_usize {
            rig.frame(vec![egui::Event::PointerMoved(
                from + direction * (30.0 * tap as f32),
            )]);
            rig.frame(vec![alt(false)]);
            rig.frame(vec![alt(true)]);
            assert_eq!(LevelGizmoDrag::left_copies(&rig.world).len(), tap, "tap {tap}");
            assert_eq!(guids(&mut rig.world), 2 + tap, "tap {tap} left one copy");
            rig.frame(Vec::new());
            assert_eq!(
                LevelGizmoDrag::left_copies(&rig.world).len(),
                tap,
                "a held Alt is one tap"
            );
        }
        let to = from + direction * 90.0;
        rig.frame(vec![egui::Event::PointerMoved(to)]);
        let left = LevelGizmoDrag::left_copies(&rig.world);
        rig.frame(vec![button(to, false)]);
        rig.frame(vec![alt(false)]);
        assert!(
            !LevelGizmoDrag::previewing(&rig.world),
            "the release committed the drag"
        );
        assert_eq!(
            guids(&mut rig.world),
            4,
            "the original, two left copies and the dragged copy"
        );
        assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1, "one undo step");
        assert_eq!(*rig.world.get::<Transform>(original).expect("pose"), start);
        let spots: Vec<Vec3> = left
            .iter()
            .map(|&copy| rig.world.get::<Transform>(copy).expect("left copy").translation)
            .collect();
        assert!(
            spots
                .iter()
                .all(|spot| (*spot - start.translation).length() > 1e-3),
            "{spots:?}"
        );
        assert!(
            (spots[0] - spots[1]).length() > 1e-3,
            "each tap is its own spot: {spots:?}"
        );

        assert!(crate::command::undo_world(&mut rig.world));
        assert_eq!(guids(&mut rig.world), 1, "one undo removes every copy");
        assert_eq!(*rig.world.get::<Transform>(original).expect("pose"), start);
        assert!(crate::command::redo_world(&mut rig.world));
        assert_eq!(guids(&mut rig.world), 4, "redo brings every copy back");
        let mut redone: Vec<Vec3> = rig
            .world
            .query::<(&EntityGuid, &Transform)>()
            .iter(&rig.world)
            .map(|(_, transform)| transform.translation)
            .collect();
        redone.sort_by(|a, b| {
            a.x.total_cmp(&b.x)
                .then(a.y.total_cmp(&b.y))
                .then(a.z.total_cmp(&b.z))
        });
        for spot in spots {
            assert!(
                redone.iter().any(|at| (*at - spot).length() < 1e-4),
                "redo puts a copy back at {spot:?}: {redone:?}"
            );
        }
    }

    /// A world with one selected entity on the perspective camera's target, the transform tool
    /// set to `tool`, and an empty undo stack.
    fn transform_world(tool: GizmoMode) -> (World, Entity, Transform) {
        let mut world = World::new();
        let start = Transform::from_translation(EditorCamera::default().target);
        let entity = world.spawn(start).id();
        let mut selection = Selection::default();
        selection.select_only(&[entity]);
        world.insert_resource(selection);
        world.insert_resource(GizmoState {
            mode: tool,
            ..GizmoState::default()
        });
        world.insert_resource(UndoStack::new());
        (world, entity, start)
    }

    /// GIZ-09: Shift+W, Shift+E and Shift+R move, rotate and scale the selection from the
    /// pointer with no handle grabbed (the select tool shows no handles). The pointer drives the
    /// preview, X/Y/Z constrain it, typed numbers set the exact amount, Esc restores the start
    /// pose with nothing on the undo stack, and Enter commits one undo step.
    #[test]
    fn giz_09_modal_transform_keys_pointer_typed_amount_enter_and_escape() {
        use crate::viewport::gizmo_drag::LevelGizmoDrag;

        for (key, mode, amount) in [
            (egui::Key::W, GizmoMode::Translate, "2"),
            (egui::Key::E, GizmoMode::Rotate, "90"),
            (egui::Key::R, GizmoMode::Scale, "2"),
        ] {
            let (world, entity, start) = transform_world(GizmoMode::Select);
            let mut rig = FocusRig::new(world, false);
            let center = rig.rects[0].center();
            rig.frame(vec![egui::Event::PointerMoved(center + egui::vec2(60.0, 20.0))]);
            let pane = rig.pane_id(0);
            rig.tab_to(pane);
            let pose = |rig: &FocusRig| *rig.world.get::<Transform>(entity).expect("pose");
            let close = |actual: Transform, expected: Transform| {
                (actual.translation - expected.translation).length() < 1e-4
                    && (actual.rotation - expected.rotation).length() < 1e-4
                    && (actual.scale - expected.scale).length() < 1e-4
            };
            let along_x = match mode {
                GizmoMode::Translate => Transform {
                    translation: start.translation + Vec3::X * 2.0,
                    ..start
                },
                GizmoMode::Rotate => Transform {
                    rotation: Quat::from_rotation_x(std::f32::consts::FRAC_PI_2),
                    ..start
                },
                _ => Transform {
                    scale: Vec3::new(2.0, 1.0, 1.0),
                    ..start
                },
            };
            let depth = |rig: &FocusRig| rig.world.resource::<UndoStack>().undo_depth();

            rig.tap(key, egui::Modifiers::SHIFT);
            assert!(
                LevelGizmoDrag::previewing(&rig.world),
                "{mode:?}: Shift+{key:?} started"
            );
            assert_eq!(LevelGizmoDrag::modal_status(&rig.world).live, Some(mode));
            assert_eq!(
                rig.world.resource::<GizmoState>().mode,
                GizmoMode::Select,
                "{mode:?}: the modifier key leaves the tool alone"
            );
            rig.frame(vec![egui::Event::PointerMoved(center + egui::vec2(110.0, 50.0))]);
            assert!(
                !close(pose(&rig), start),
                "{mode:?}: the pointer drives the preview"
            );
            assert_eq!(depth(&rig), 0, "{mode:?}: a preview is not an edit");
            rig.tap(egui::Key::X, egui::Modifiers::NONE);
            rig.frame(vec![egui::Event::Text("9".to_owned())]);
            rig.tap(egui::Key::Backspace, egui::Modifiers::NONE);
            assert_eq!(LevelGizmoDrag::modal_status(&rig.world).typed, "");
            rig.frame(vec![egui::Event::Text(amount.to_owned())]);
            assert_eq!(LevelGizmoDrag::modal_status(&rig.world).typed, amount);
            assert!(close(pose(&rig), along_x), "{mode:?}: {:?}", pose(&rig));
            // Repeating the same axis chord toggles World and Local; Shift selects a plane.
            rig.tap(egui::Key::X, egui::Modifiers::NONE);
            assert!(
                LevelGizmoDrag::modal_status(&rig.world)
                    .constraint
                    .is_some_and(|c| c.local && !c.key.plane),
                "{mode:?}: repeat X switches to local"
            );
            rig.tap(egui::Key::Z, egui::Modifiers::SHIFT);
            assert!(
                LevelGizmoDrag::modal_status(&rig.world)
                    .constraint
                    .is_some_and(|c| c.key.axis == 2 && c.key.plane),
                "{mode:?}: Shift+Z selects the XY plane"
            );
            rig.type_key(egui::Key::Escape, None);
            assert!(close(pose(&rig), start), "{mode:?}: Esc restores");
            assert!(!LevelGizmoDrag::previewing(&rig.world));
            assert_eq!(depth(&rig), 0);

            rig.tap(key, egui::Modifiers::SHIFT);
            assert!(LevelGizmoDrag::previewing(&rig.world), "{mode:?}: started again");
            rig.tap(egui::Key::X, egui::Modifiers::NONE);
            rig.frame(vec![egui::Event::Text(amount.to_owned())]);
            rig.tap(egui::Key::Enter, egui::Modifiers::NONE);
            assert!(
                !LevelGizmoDrag::previewing(&rig.world),
                "{mode:?}: Enter ended it"
            );
            assert!(close(pose(&rig), along_x), "{mode:?}: {:?}", pose(&rig));
            assert_eq!(depth(&rig), 1, "{mode:?}: one undo step");
            assert!(crate::command::undo_world(&mut rig.world));
            assert!(close(pose(&rig), start));
        }
    }

    /// GIZ-09: a click confirms the keyboard transform at the pointer without picking, and with
    /// nothing selected the keys start nothing.
    #[test]
    fn giz_09_a_click_confirms_and_an_empty_selection_starts_nothing() {
        use crate::viewport::gizmo_drag::LevelGizmoDrag;

        let (world, entity, start) = transform_world(GizmoMode::Translate);
        let mut rig = FocusRig::new(world, false);
        let center = rig.rects[0].center();
        rig.frame(vec![egui::Event::PointerMoved(center + egui::vec2(40.0, 10.0))]);
        rig.tab_to(rig.pane_id(0));
        rig.tap(egui::Key::W, egui::Modifiers::SHIFT);
        assert!(LevelGizmoDrag::previewing(&rig.world));
        rig.click(center + egui::vec2(90.0, 30.0));
        assert!(!LevelGizmoDrag::previewing(&rig.world), "the click confirmed");
        assert_ne!(*rig.world.get::<Transform>(entity).expect("pose"), start);
        assert_eq!(rig.selected(), [entity], "the confirming click is not a pick");
        assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1);

        rig.world.resource_mut::<Selection>().clear();
        rig.tap(egui::Key::W, egui::Modifiers::SHIFT);
        assert!(!LevelGizmoDrag::previewing(&rig.world));
        assert_eq!(LevelGizmoDrag::modal_status(&rig.world).pending, None);

        // Secondary press cancels without touching undo history; snapping does not collapse scale.
        rig.world.resource_mut::<Selection>().select_only(&[entity]);
        rig.world.resource_mut::<GizmoState>().snap = true;
        let before = *rig.world.get::<Transform>(entity).expect("pose");
        rig.frame(vec![egui::Event::PointerMoved(center + egui::vec2(40.0, 0.0))]);
        rig.tap(egui::Key::R, egui::Modifiers::SHIFT);
        assert!(LevelGizmoDrag::previewing(&rig.world));
        rig.frame(vec![egui::Event::PointerMoved(center + egui::vec2(1.0, 0.0))]);
        let scaled = *rig.world.get::<Transform>(entity).expect("pose");
        assert!(
            scaled.scale.min_element() > 0.0,
            "modal scale stays positive with snap on"
        );
        rig.frame(vec![egui::Event::PointerButton {
            pos: center + egui::vec2(1.0, 0.0),
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(!LevelGizmoDrag::previewing(&rig.world), "secondary press cancels");
        assert_eq!(*rig.world.get::<Transform>(entity).expect("pose"), before);
        assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1);
    }

    /// Calls agent method `name` from the viewport tool methods.
    fn tool_call(
        world: &mut World,
        name: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let (_, handler) = crate::viewport_ops_agent::methods()
            .into_iter()
            .find(|(schema, _)| schema.name == name)
            .unwrap_or_else(|| panic!("{name} is registered"));
        handler(world, &params).map_err(|error| {
            error
                .data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| error.message.clone(), str::to_owned)
        })
    }

    /// GIZ-09: `editor.modal_transform` queues the keyboard transform, the next drawn frame
    /// makes it live, and later calls press axes, type the amount and confirm or cancel it with
    /// the same result as the keys. GIZ-14: `editor.set_tool { cycle }` steps the tool.
    #[test]
    fn giz_09_modal_transform_agent_method() {
        use serde_json::json;

        let (world, entity, start) = transform_world(GizmoMode::Select);
        let mut rig = FocusRig::new(world, false);
        let pose = |rig: &FocusRig| *rig.world.get::<Transform>(entity).expect("pose");
        assert_eq!(
            tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": 1 })),
            Err("modal_transform_not_live".to_owned())
        );
        assert!(
            tool_call(
                &mut rig.world,
                "editor.modal_transform",
                json!({ "start": "rotate", "amount": 1 })
            )
            .is_err(),
            "start takes no step parameters"
        );
        assert!(
            tool_call(
                &mut rig.world,
                "editor.modal_transform",
                json!({ "confirm": true, "cancel": true })
            )
            .is_err()
        );
        let queued = tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "start": "translate" }),
        )
        .expect("start");
        assert_eq!(queued["pending"], "translate");
        assert_eq!(queued["live"], serde_json::Value::Null);
        rig.frame(Vec::new());
        let status = tool_call(&mut rig.world, "editor.modal_transform", json!({})).expect("status");
        assert_eq!(
            (status["pending"].clone(), status["live"].clone()),
            (json!(null), json!("translate"))
        );
        let stepped = tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "constraints": [{ "axis": "y" }], "amount": "1.5" }),
        )
        .expect("step");
        assert_eq!(stepped["typed"], "1.5");
        assert_eq!(stepped["constraint"]["axis"], "y");
        assert_eq!(stepped["constraint"]["space"], "world");
        assert!((pose(&rig).translation - (start.translation + Vec3::Y * 1.5)).length() < 1e-4);
        let toggled = tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "constraints": [{ "axis": "y" }] }),
        )
        .expect("toggle space");
        assert_eq!(toggled["constraint"]["space"], "local");
        assert!(
            tool_call(
                &mut rig.world,
                "editor.modal_transform",
                json!({ "amount": "1e40" })
            )
            .is_err(),
            "an amount past f32 is refused"
        );
        let done = tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "confirm": true }),
        )
        .expect("confirm");
        assert_eq!(
            (done["committed"].clone(), done["live"].clone()),
            (json!(true), json!(null))
        );
        assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1);

        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "start": "scale" }),
        )
        .expect("start");
        rig.frame(Vec::new());
        tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": 3 })).expect("step");
        let canceled = tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "cancel": true }),
        )
        .expect("cancel");
        assert_eq!(
            (canceled["committed"].clone(), canceled["canceled"].clone()),
            (json!(false), json!(true))
        );
        assert!((pose(&rig).scale - Vec3::ONE).length() < 1e-6, "cancel restores");
        assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1);

        rig.world.resource_mut::<Selection>().clear();
        assert_eq!(
            tool_call(
                &mut rig.world,
                "editor.modal_transform",
                json!({ "start": "translate" })
            ),
            Err("modal_transform_no_selection".to_owned())
        );
        let cycled = tool_call(&mut rig.world, "editor.set_tool", json!({ "cycle": true })).expect("cycle");
        assert_eq!(cycled["tool"], "translate");
        assert!(
            tool_call(
                &mut rig.world,
                "editor.set_tool",
                json!({ "cycle": true, "tool": "scale" })
            )
            .is_err()
        );
    }

    /// ADR-15263: the typed-entry grammar drives the keyboard transform. Each entry names a final
    /// destination computed from the drag's start (an absolute position, or an offset from the
    /// start), so it is independent of the pointer. Escape restores the start pose with nothing
    /// on the undo stack.
    #[test]
    fn giz_09_typed_coordinates_set_position_relative_offset_and_units() {
        use serde_json::json;

        let (world, entity, start) = transform_world(GizmoMode::Select);
        let mut rig = FocusRig::new(world, false);
        let pose = |rig: &FocusRig| *rig.world.get::<Transform>(entity).expect("pose");
        let close = |a: Vec3, b: Vec3| (a - b).length() < 1e-4;

        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "start": "translate" }),
        )
        .expect("start");
        rig.frame(Vec::new());

        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "amount": "5,2,0" }),
        )
        .expect("absolute");
        assert!(
            close(pose(&rig).translation, Vec3::new(5.0, 2.0, 0.0)),
            "absolute x,y,z places the selection: {:?}",
            pose(&rig).translation
        );

        // A relative offset is measured from the drag's start, not the last typed value.
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "amount": "@1,2,0" }),
        )
        .expect("relative");
        assert!(
            close(
                pose(&rig).translation,
                start.translation + Vec3::new(1.0, 2.0, 0.0)
            ),
            "relative @dx,dy,dz moves from the start: {:?}",
            pose(&rig).translation
        );

        // A length unit on a relative component converts to meters.
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "amount": "@300cm,0,0" }),
        )
        .expect("unit");
        assert!(
            close(
                pose(&rig).translation,
                start.translation + Vec3::new(3.0, 0.0, 0.0)
            ),
            "300 cm converts to 3 m along x: {:?}",
            pose(&rig).translation
        );

        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "cancel": true }),
        )
        .expect("cancel");
        assert!(
            close(pose(&rig).translation, start.translation),
            "Esc restores the start pose: {:?}",
            pose(&rig).translation
        );
        assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 0);
    }

    /// Regression coverage for polar up direction, axis-masked coordinates, mode/unit validation,
    /// structured error codes, keyboard Tab/Shift+Tab/Backspace field cycling, stray-letter
    /// filtering, byte-cap safety, partial-entry preview retention, and single-step undo/redo.
    #[test]
    fn giz_09_typed_entry_polar_constraints_keyboard_tab_undo_and_mode_validation() {
        use crate::viewport::gizmo_drag::LevelGizmoDrag;
        use crate::viewport_ops::view_rotation;
        use serde_json::json;

        let (world, entity, start) = transform_world(GizmoMode::Select);
        let mut rig = FocusRig::new(world, false);
        let pose = |rig: &FocusRig| *rig.world.get::<Transform>(entity).expect("pose");
        let close = |a: Vec3, b: Vec3| (a - b).length() < 1e-3;
        let view = crate::views::ViewCamera::of(crate::views::ViewKind::Perspective, &rig.instance.camera);
        let view_axes = view_rotation(&view);
        let view_right = view_axes * Vec3::X;
        let view_up = view_axes * Vec3::Y;

        // Polar `5@90` moves upward along view +Y, `5@0` moves right along view +X, and axis
        // constraints mask the coordinate components.
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "start": "translate" }),
        )
        .expect("start translate");
        rig.frame(Vec::new());

        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "amount": "5@90" }),
        )
        .expect("polar 90");
        assert!(
            close(pose(&rig).translation, start.translation + view_up * 5.0),
            "5@90 must move upward along view +Y: got {:?}, expected {:?}",
            pose(&rig).translation,
            start.translation + view_up * 5.0
        );

        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "amount": "5@0" }),
        )
        .expect("polar 0");
        assert!(
            close(pose(&rig).translation, start.translation + view_right * 5.0),
            "5@0 must move right along view +X: got {:?}",
            pose(&rig).translation
        );

        // Constrain to X: polar and absolute entries only change the X component.
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "constraints": [{ "axis": "x" }], "amount": "5@45" }),
        )
        .expect("polar masked to X");
        assert!(
            (pose(&rig).translation.y - start.translation.y).abs() < 1e-4
                && (pose(&rig).translation.z - start.translation.z).abs() < 1e-4,
            "X constraint masks polar Y and Z: {:?}",
            pose(&rig).translation
        );

        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "amount": "9,4,7" }),
        )
        .expect("absolute masked to X");
        assert!(
            close(
                pose(&rig).translation,
                Vec3::new(9.0, start.translation.y, start.translation.z)
            ),
            "X constraint keeps Y and Z from start: {:?}",
            pose(&rig).translation
        );

        // Whitespace unit converts cleanly along the active constraint.
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "amount": "3 ft" }),
        )
        .expect("3 ft");
        assert!(
            close(
                pose(&rig).translation,
                start.translation + Vec3::X * (3.0 * 0.3048)
            ),
            "3 ft moves along X in meters: {:?}",
            pose(&rig).translation
        );

        // Translate rejects angle forms/units and propagates structured typed_* error codes.
        for (bad, code) in [
            ("<45", "typed_unit_mismatch"),
            ("90deg", "typed_unit_mismatch"),
            ("1e40", "typed_not_finite"),
            ("1,,2", "typed_syntax"),
            ("123456789012345678901234567890123", "typed_too_long"),
        ] {
            assert_eq!(
                tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": bad })),
                Err(code.to_owned()),
                "translate must reject `{bad}` with `{code}`"
            );
        }
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "cancel": true }),
        )
        .expect("cancel translate");

        // Rotate accepts `<angle` and `deg`, rejects coordinates, polar and length units.
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "start": "rotate" }),
        )
        .expect("start rotate");
        rig.frame(Vec::new());
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "constraints": [{ "axis": "y" }], "amount": "<90" }),
        )
        .expect("angle-only rotate");
        let expected_rot = Quat::from_rotation_y(90.0_f32.to_radians()) * start.rotation;
        assert!(
            pose(&rig).rotation.dot(expected_rot).abs() > 0.999,
            "rotate <90 turns 90 deg about Y: {:?}",
            pose(&rig).rotation
        );
        for bad in ["1,2,3", "@1,2,3", "5@45", "3cm"] {
            assert_eq!(
                tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": bad })),
                Err("typed_unit_mismatch".to_owned()),
                "rotate must reject `{bad}`"
            );
        }
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "cancel": true }),
        )
        .expect("cancel rotate");

        // Scale rejects units and coordinate forms with typed_unit_mismatch.
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "start": "scale" }),
        )
        .expect("start scale");
        rig.frame(Vec::new());
        for bad in ["3cm", "90deg", "1,2,3", "<45"] {
            assert_eq!(
                tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": bad })),
                Err("typed_unit_mismatch".to_owned()),
                "scale must reject `{bad}`"
            );
        }
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "cancel": true }),
        )
        .expect("cancel scale");

        // Keyboard flow: stray letter never hijacks an untyped drag; Tab / Shift+Tab cycle fields;
        // partial entry keeps the last valid preview; Backspace and modal_step clamp `field`;
        // Enter commits one undo step and Undo/Redo round-trip cleanly.
        rig.tap(egui::Key::W, egui::Modifiers::SHIFT);
        assert!(LevelGizmoDrag::previewing(&rig.world));
        rig.frame(vec![egui::Event::Text("w".to_owned())]);
        assert_eq!(
            LevelGizmoDrag::modal_status(&rig.world).typed,
            "",
            "stray letter on empty buffer must not enter typed mode"
        );
        rig.frame(vec![egui::Event::Text("5,2,0".to_owned())]);
        assert!(close(pose(&rig).translation, Vec3::new(5.0, 2.0, 0.0)));
        assert_eq!(LevelGizmoDrag::modal_status(&rig.world).field, 0);
        rig.tap(egui::Key::Tab, egui::Modifiers::NONE);
        assert_eq!(LevelGizmoDrag::modal_status(&rig.world).field, 1);
        rig.tap(egui::Key::Tab, egui::Modifiers::NONE);
        assert_eq!(LevelGizmoDrag::modal_status(&rig.world).field, 2);
        rig.tap(egui::Key::Tab, egui::Modifiers::NONE);
        assert_eq!(LevelGizmoDrag::modal_status(&rig.world).field, 0);
        rig.tap(egui::Key::Tab, egui::Modifiers::SHIFT);
        assert_eq!(LevelGizmoDrag::modal_status(&rig.world).field, 2);

        // Partial/invalid suffix keeps last valid preview at (5, 2, 0).
        rig.frame(vec![egui::Event::Text(",".to_owned())]);
        assert!(
            close(pose(&rig).translation, Vec3::new(5.0, 2.0, 0.0)),
            "partial `5,2,0,` keeps last valid preview: {:?}",
            pose(&rig).translation
        );

        // Agent amount replacement clamps `field` to the new entry's field count.
        let shrunk = tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": "5" }))
            .expect("shrink amount");
        assert_eq!(shrunk["field"], 0);

        // Byte-length cap keeps multi-byte `°` within MAX_ENTRY_LEN bytes.
        tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": "" })).expect("clear amount");
        let chunk = format!("{}°", "1".repeat(31));
        rig.frame(vec![egui::Event::Text(chunk)]);
        assert!(
            LevelGizmoDrag::modal_status(&rig.world).typed.len()
                <= crate::viewport::typed_entry::MAX_ENTRY_LEN,
            "typed buffer must stay within MAX_ENTRY_LEN bytes"
        );

        // Reset to `5,2,0` and commit with Enter -> one undo step, clean undo & redo.
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "amount": "5,2,0" }),
        )
        .expect("set 5,2,0");
        rig.tap(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!LevelGizmoDrag::previewing(&rig.world));
        assert!(close(pose(&rig).translation, Vec3::new(5.0, 2.0, 0.0)));
        assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1);
        assert!(crate::command::undo_world(&mut rig.world));
        assert!(close(pose(&rig).translation, start.translation));
        assert!(crate::command::redo_world(&mut rig.world));
        assert!(close(pose(&rig).translation, Vec3::new(5.0, 2.0, 0.0)));
    }

    /// GIZ-09, GIZ-14: the keyboard transform, tool cycle and pane gizmo commands are bindable
    /// palette commands whose default keys no other command or fixed editor key uses.
    #[test]
    fn giz_14_transform_commands_are_bindable_and_their_keys_are_free() {
        use crate::command_palette::{COMMANDS, KeyChord};
        use crate::editor_keymap::FIXED_EDITOR_KEYS;

        let ours = [
            ("gizmo.cycle_tool", "Space"),
            ("gizmo.modal_translate", "Shift+W"),
            ("gizmo.modal_rotate", "Shift+E"),
            ("gizmo.modal_scale", "Shift+R"),
            ("gizmo.toggle_pane", ""),
        ];
        for (id, shortcut) in ours {
            let def = crate::command_palette::find(id).unwrap_or_else(|| panic!("{id} is a command"));
            assert_eq!(def.shortcut, shortcut, "{id}");
            let Some(chord) = KeyChord::parse(shortcut) else {
                assert!(shortcut.is_empty(), "{shortcut} parses");
                continue;
            };
            for other in COMMANDS.iter().filter(|o| o.id != id && !o.shortcut.is_empty()) {
                assert_ne!(
                    KeyChord::parse(other.shortcut),
                    Some(chord),
                    "{id} and {}",
                    other.id
                );
            }
            for (keys, what) in FIXED_EDITOR_KEYS {
                assert_ne!(KeyChord::parse(keys), Some(chord), "{id} and {what}");
            }
        }
        // The palette runs each one.
        let (mut world, _, _) = transform_world(GizmoMode::Scale);
        assert!(crate::command_palette::run(&mut world, "gizmo.cycle_tool").is_some());
        assert_eq!(world.resource::<GizmoState>().mode, GizmoMode::Translate);
        assert!(crate::command_palette::run(&mut world, "gizmo.modal_rotate").is_some());
        assert_eq!(
            crate::viewport::gizmo_drag::LevelGizmoDrag::modal_status(&world).pending,
            Some(GizmoMode::Rotate)
        );
        assert!(crate::command_palette::run(&mut world, "gizmo.toggle_pane").is_some());
        assert!(world.resource::<ViewportLayout>().display(0).gizmo_hidden);
        assert!(crate::command_palette::run(&mut world, "gizmo.toggle_pane").is_some());
        assert!(!world.resource::<ViewportLayout>().display(0).gizmo_hidden);
    }

    /// GIZ-14: Space steps the tool through translate, rotate and scale (the select tool steps
    /// to translate) and keeps the selection; a user binding for `gizmo.cycle_tool` replaces Space.
    #[test]
    fn giz_14_space_cycles_the_transform_tool() {
        let (world, entity, _) = transform_world(GizmoMode::Select);
        let mut rig = FocusRig::new(world, false);
        rig.tab_to(rig.pane_id(0));
        let tool = |rig: &FocusRig| rig.world.resource::<GizmoState>().mode;
        for expected in [
            GizmoMode::Translate,
            GizmoMode::Rotate,
            GizmoMode::Scale,
            GizmoMode::Translate,
        ] {
            rig.tap(egui::Key::Space, egui::Modifiers::NONE);
            assert_eq!(tool(&rig), expected);
            assert_eq!(rig.selected(), [entity], "Space is not a pick");
        }
        let mut keymap = crate::command_palette::CommandKeymap::default();
        keymap.bindings.insert(
            "gizmo.cycle_tool",
            crate::command_palette::KeyChord::parse("F9").expect("chord"),
        );
        rig.world.insert_resource(keymap);
        rig.tap(egui::Key::Space, egui::Modifiers::NONE);
        assert_eq!(tool(&rig), GizmoMode::Translate, "a user binding replaces Space");
    }

    /// GIZ-14: a pane that hides its gizmo draws no handles and badges it, the other pane keeps
    /// its gizmo, and the keyboard transform still runs in the hiding pane.
    #[test]
    fn giz_14_a_pane_hides_its_gizmo_and_badges_it() {
        use crate::viewport::gizmo_drag::LevelGizmoDrag;

        let (world, entity, start) = transform_world(GizmoMode::Translate);
        let mut rig = FocusRig::new(world, false);
        assert_eq!(rig.state.gizmo_shown[..2], [true, true]);
        rig.instance.layout.display_mut(0).gizmo_hidden = true;
        rig.frame(Vec::new());
        assert_eq!(rig.state.gizmo_shown[..2], [false, true], "only pane 0 hides it");
        let center = rig.rects[0].center();
        for radius in (12..86).step_by(6) {
            rig.frame(vec![egui::Event::PointerMoved(
                center + egui::vec2(radius as f32, 0.0),
            )]);
            assert!(!rig.state.gizmos[0].is_focused(), "no handle at {radius}");
        }
        let badges = crate::viewport_badges::badges_json(&rig.instance.layout, &rig.instance.settings, 0);
        assert_eq!(badges["gizmo_hidden"], true);
        rig.tab_to(rig.pane_id(0));
        rig.tap(egui::Key::W, egui::Modifiers::SHIFT);
        assert!(
            LevelGizmoDrag::previewing(&rig.world),
            "the keys work without handles"
        );
        rig.tap(egui::Key::X, egui::Modifiers::NONE);
        rig.frame(vec![egui::Event::Text("3".to_owned())]);
        rig.tap(egui::Key::Enter, egui::Modifiers::NONE);
        let moved = *rig.world.get::<Transform>(entity).expect("pose");
        assert!((moved.translation - (start.translation + Vec3::X * 3.0)).length() < 1e-4);

        let actions = crate::viewport_badges::BadgeActions {
            show_gizmo: true,
            ..Default::default()
        };
        assert!(crate::viewport_badges::apply_actions(
            &actions,
            &mut rig.instance.layout,
            &mut rig.instance.settings,
            0,
        ));
        rig.frame(Vec::new());
        assert_eq!(
            rig.state.gizmo_shown[..2],
            [true, true],
            "the badge shows it again"
        );

        // Agent surface: editor.set_viewport { gizmo_hidden } and editor.viewport_badges { show_gizmo }.
        let (_, set_vp) = crate::viewport_agent::methods()
            .into_iter()
            .find(|(s, _)| s.name == "editor.set_viewport")
            .expect("editor.set_viewport");
        let (_, vp_badges) = crate::viewport_badges::methods()
            .into_iter()
            .find(|(s, _)| s.name == "editor.viewport_badges")
            .expect("editor.viewport_badges");
        let hidden = set_vp(
            &mut rig.world,
            &serde_json::json!({ "pane": 0, "gizmo_hidden": true }),
        )
        .expect("set_viewport hide");
        assert_eq!(hidden["gizmo_hidden"], true);
        let b = vp_badges(&mut rig.world, &serde_json::json!({ "pane": 0 })).expect("badges");
        assert_eq!(b["gizmo_hidden"], true);
        let shown = vp_badges(
            &mut rig.world,
            &serde_json::json!({ "pane": 0, "show_gizmo": true }),
        )
        .expect("badges show");
        assert_eq!(shown["gizmo_hidden"], false);
    }

    /// GIZ-02 + GIZ-09 + GIZ-14: cycling through translate, rotate and scale with Space while
    /// running modal transforms (Shift+W/E/R and `editor.modal_transform`) shows the live drag
    /// readout in project display units alongside the modal prompt, even with the pane gizmo
    /// hidden, and clears it on commit or cancel.
    #[test]
    fn giz_09_giz_02_modal_cycle_shows_live_readout() {
        use crate::viewport::drag_readout::{DisplayUnits, LengthUnit, ReadoutKind};
        use crate::viewport::gizmo_drag::LevelGizmoDrag;
        use serde_json::json;

        let (mut world, entity, start) = transform_world(GizmoMode::Select);
        world.insert_resource(DisplayUnits::with_length(LengthUnit::Centimeters));
        world.resource_mut::<GizmoState>().snap = true;
        let mut rig = FocusRig::new(world, false);
        let center = rig.rects[0].center();
        rig.frame(vec![egui::Event::PointerMoved(center + egui::vec2(40.0, 10.0))]);
        rig.tab_to(rig.pane_id(0));

        let steps = [
            (
                GizmoMode::Translate,
                egui::Key::W,
                egui::vec2(100.0, 30.0),
                ReadoutKind::Distance,
                "cm",
                "Moving: Enter or click confirms, Esc cancels",
                Some(egui::Key::X),
                "2",
                "Moved 200.00 cm",
                false,
            ),
            (
                GizmoMode::Rotate,
                egui::Key::E,
                egui::vec2(40.0, 80.0),
                ReadoutKind::Angle,
                "°",
                "Rotating: Enter or click confirms, Esc cancels",
                Some(egui::Key::Y),
                "90",
                "Turned 90.0°",
                false,
            ),
            (
                GizmoMode::Scale,
                egui::Key::R,
                egui::vec2(90.0, 20.0),
                ReadoutKind::Factor,
                "",
                "Scaling: Enter or click confirms, Esc cancels",
                None,
                "2",
                "Scale ×2.000",
                true,
            ),
        ];

        for (step_idx, (mode, key, drag_offset, kind, unit, prompt, axis_key, typed, expected, hide_gizmo)) in
            steps.into_iter().enumerate()
        {
            rig.tap(egui::Key::Space, egui::Modifiers::NONE);
            assert_eq!(rig.world.resource::<GizmoState>().mode, mode);
            rig.instance.layout.display_mut(0).gizmo_hidden = hide_gizmo;
            rig.frame(vec![egui::Event::PointerMoved(center + egui::vec2(40.0, 10.0))]);

            rig.tap(key, egui::Modifiers::SHIFT);
            assert_eq!(LevelGizmoDrag::modal_status(&rig.world).live, Some(mode));

            rig.frame(vec![egui::Event::PointerMoved(center + drag_offset)]);
            let live_readout = LevelGizmoDrag::readout(&rig.world).expect("modal pointer readout");
            assert_eq!(live_readout.kind, kind, "{mode:?}");
            assert_eq!(live_readout.unit, unit, "{mode:?}");
            assert!(!live_readout.snapped, "{mode:?}: modal transforms do not snap");
            assert!(
                rig.texts.iter().any(|text| text == prompt),
                "{mode:?}: modal prompt painted: {:?}",
                rig.texts
            );
            assert!(
                rig.texts.iter().any(|text| text == &live_readout.text()),
                "{mode:?}: live readout painted: {:?}",
                rig.texts
            );

            if let Some(axis_key) = axis_key {
                rig.tap(axis_key, egui::Modifiers::NONE);
            }
            rig.frame(vec![egui::Event::Text(typed.to_owned())]);
            let exact = LevelGizmoDrag::readout(&rig.world).expect("modal typed readout");
            assert_eq!(exact.text(), expected, "{mode:?}");
            assert!(
                rig.texts.iter().any(|text| text == expected),
                "{mode:?}: typed readout painted: {:?}",
                rig.texts
            );

            rig.tap(egui::Key::Enter, egui::Modifiers::NONE);
            assert!(!LevelGizmoDrag::previewing(&rig.world));
            assert!(LevelGizmoDrag::readout(&rig.world).is_none());
            assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), step_idx + 1);
        }

        // Cycling past Scale wraps back to Translate.
        rig.tap(egui::Key::Space, egui::Modifiers::NONE);
        assert_eq!(rig.world.resource::<GizmoState>().mode, GizmoMode::Translate);

        // Agent modal_transform updates the readout, rejects non-positive scale, and clears
        // queued requests on cancel_preview.
        let before_agent = *rig.world.get::<Transform>(entity).expect("pose");
        tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "start": "scale" }),
        )
        .expect("start scale");
        rig.frame(Vec::new());
        for bad in [json!(0), json!(-2)] {
            assert!(
                tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": bad })).is_err(),
                "non-positive scale {bad} must fail"
            );
        }
        assert_eq!(LevelGizmoDrag::modal_status(&rig.world).typed, "");
        tool_call(&mut rig.world, "editor.modal_transform", json!({ "amount": 2.5 })).expect("scale step");
        let agent_readout = LevelGizmoDrag::readout(&rig.world).expect("agent modal readout");
        assert_eq!(agent_readout.text(), "Scale ×2.500");
        rig.frame(Vec::new());
        assert!(
            rig.texts.iter().any(|text| text == "Scale ×2.500"),
            "agent modal readout painted: {:?}",
            rig.texts
        );

        // Starting another modal transform while one is live cancels the previous preview cleanly.
        let replaced = tool_call(
            &mut rig.world,
            "editor.modal_transform",
            json!({ "start": "translate" }),
        )
        .expect("replace live modal");
        assert_eq!(replaced["pending"], "translate");
        assert_eq!(replaced["live"], serde_json::Value::Null);
        assert_eq!(*rig.world.get::<Transform>(entity).expect("pose"), before_agent);
        assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 3);

        // cancel_preview drops any pending request as well.
        LevelGizmoDrag::cancel_preview(&mut rig.world);
        assert_eq!(LevelGizmoDrag::modal_status(&rig.world).pending, None);

        for _ in 0..3 {
            assert!(crate::command::undo_world(&mut rig.world));
        }
        let undone = *rig.world.get::<Transform>(entity).expect("pose");
        assert!((undone.translation - start.translation).length() < 1e-4);
        assert!((undone.rotation - start.rotation).length() < 1e-4);
        assert!((undone.scale - start.scale).length() < 1e-4);
    }

    /// ADR-8870, ADR-7593: with the transform gizmo
    /// shown, transform-gizmo-egui's `interact` put a 1x1 click-and-drag widget under the pointer
    /// every frame and egui gave the press to it (the viewport no longer calls it, ADR-7674). A
    /// box select that starts away from the gizmo's
    /// handles must still run: it ends with the box over empty ground, which (Replace mode)
    /// clears the selection. The control is the same drag with nothing selected (no gizmo).
    #[test]
    fn a_box_select_that_starts_off_the_gizmo_handles_still_selects() {
        let (world, selected, _) = picking_world();
        let mut rig = FocusRig::new(world, false);
        assert!(gizmo_shown(&rig), "the selection shows the gizmo");
        let from = rig.rects[0].left_top() + egui::vec2(12.0, 12.0);
        let to = from + egui::vec2(60.0, 40.0);
        let mut banding = false;
        rig.drag(egui::PointerButton::Primary, from, to, |rig| {
            assert!(
                !rig.state.gizmos[0].is_focused(),
                "no gizmo handle under the drag"
            );
            banding = rig.state.drag.is_some_and(|(pane, _)| pane == 0);
        });
        assert!(banding, "the box select started with the gizmo shown");
        assert!(rig.state.drag.is_none(), "the release ended it");
        assert!(
            !rig.selected().contains(&selected),
            "a box over empty ground replaced the selection: {:?}",
            rig.selected()
        );
    }

    /// ADR-8870 follow-up (ADR-7593, ADR-7674): a right-button orbit and a middle-button pan
    /// that start under the pointer with the gizmo shown move the camera, as they do with nothing
    /// selected.
    #[test]
    fn a_camera_drag_over_the_gizmo_cursor_still_moves_the_camera() {
        for button in [egui::PointerButton::Secondary, egui::PointerButton::Middle] {
            for with_gizmo in [false, true] {
                let (mut world, _, _) = picking_world();
                if !with_gizmo {
                    world.resource_mut::<Selection>().clear();
                }
                let mut rig = FocusRig::new(world, false);
                assert_eq!(gizmo_shown(&rig), with_gizmo);
                let before = rig.instance.camera.clone();
                let from = rig.rects[0].center() + egui::vec2(-40.0, 30.0);
                rig.drag(button, from, from + egui::vec2(50.0, 20.0), |_| {});
                assert_ne!(
                    rig.instance.camera, before,
                    "{button:?} drag moved the camera (gizmo shown: {with_gizmo})"
                );
            }
        }
    }

    /// ADR-8870 follow-up (ADR-7593): the wheel zooms the pane the pointer rests on while the
    /// gizmo is shown (no gizmo widget covers the pane, ADR-7674).
    #[test]
    fn the_wheel_zooms_with_the_gizmo_shown() {
        let (world, _, _) = picking_world();
        let mut rig = FocusRig::new(world, false);
        assert!(gizmo_shown(&rig));
        let at = rig.rects[0].center() + egui::vec2(-40.0, 30.0);
        rig.frame(vec![egui::Event::PointerMoved(at)]);
        rig.frame(Vec::new());
        let before = rig.instance.camera.distance;
        rig.frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 3.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        }]);
        for _ in 0..20 {
            rig.frame(Vec::new());
        }
        assert!(
            rig.instance.camera.distance < before,
            "the wheel zoomed in: {before} -> {}",
            rig.instance.camera.distance
        );
    }

    #[test]
    fn pinch_zooms_toward_the_pointer_when_zoom_to_cursor_is_on() {
        let (mut world, _, _) = picking_world();
        let nav = crate::camera_nav::CameraNav {
            zoom_to_cursor: true,
            ..Default::default()
        };
        world.insert_resource(nav);
        let mut rig = FocusRig::new(world, false);
        let at = rig.rects[0].center() + egui::vec2(-120.0, 60.0);
        rig.frame(vec![egui::Event::PointerMoved(at)]);
        rig.frame(Vec::new());
        let before_dist = rig.instance.camera.distance;
        let before_target = rig.instance.camera.target;
        rig.frame(vec![egui::Event::Zoom(2.0)]);
        assert!(
            rig.instance.camera.distance < before_dist,
            "pinch zoomed in: {before_dist} -> {}",
            rig.instance.camera.distance
        );
        assert!(
            (rig.instance.camera.target - before_target).length() > 1e-3,
            "pinch moves the camera target toward the hovered pointer, not view center: {before_target:?} -> {:?}",
            rig.instance.camera.target
        );
    }

    fn focus_key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// A world with `selected` (30 m along +X, outside every pane's center) selected and
    /// `target` sitting on the perspective camera's orbit target, so the perspective pane's
    /// center ray hits it.
    fn picking_world() -> (World, Entity, Entity) {
        let mut world = World::new();
        let place = |world: &mut World, at: Vec3| {
            let transform = Transform::from_translation(at);
            world
                .spawn((transform, GlobalTransform(transform.compute_affine())))
                .id()
        };
        let selected = place(&mut world, Vec3::new(30.0, 0.0, 0.0));
        let target = place(&mut world, EditorCamera::default().target);
        // The CPU pick casts meshes (ADR-7204): the target is a 1 m cube.
        let (vertices, indices) = regia_render::box_mesh([0.5, 0.5, 0.5]);
        world.entity_mut(target).insert(regia_render::MeshRenderer::new(
            std::sync::Arc::new(regia_render::CpuMesh { vertices, indices }),
            std::sync::Arc::new(regia_render::CpuMaterial::default()),
        ));
        let mut selection = Selection::default();
        selection.select(selected, SelectMode::Replace);
        world.insert_resource(selection);
        (world, selected, target)
    }

    /// While the main viewport shows its placeholder nothing on it can be aimed at: a box drag and a
    /// click leave the selection alone, and a keyboard box keeps its corners until the picture is
    /// there to confirm it on.
    #[test]
    fn a_warming_viewport_keeps_the_selection() {
        use crate::region_select::KeyboardBox;
        let (world, selected, _) = picking_world();
        let mut rig = FocusRig::new(world, false);
        rig.world.insert_resource(ForceViewportWarming);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let center = rig.rects[0].center();
        let corner = center - egui::vec2(40.0, 30.0);

        rig.frame(vec![egui::Event::PointerMoved(corner), button(corner, true)]);
        for step in [0.3, 0.7, 1.0] {
            rig.frame(vec![egui::Event::PointerMoved(corner.lerp(center, step))]);
        }
        rig.frame(vec![button(center, false)]);
        assert_eq!(rig.selected(), [selected], "a box drag on the placeholder");
        assert!(
            rig.state.drag.is_none() && rig.state.lasso.is_empty(),
            "the drag ended"
        );

        for _ in 0..40 {
            rig.frame(Vec::new());
        }
        rig.click(center);
        assert_eq!(rig.selected(), [selected], "a click on the placeholder");

        let pane = rig.pane_id(0);
        rig.ctx.memory_mut(|m| m.request_focus(pane));
        rig.frame(Vec::new());
        assert!(crate::command_palette::run(&mut rig.world, "selection.keyboard_box").is_some());
        rig.frame(Vec::new());
        rig.type_key(egui::Key::Space, None);
        rig.frame(vec![focus_key(egui::Key::ArrowRight)]);
        let held = *rig.world.resource::<KeyboardBox>();
        assert!(held.anchor.is_some(), "the box still follows its other keys");
        rig.type_key(egui::Key::Enter, None);
        assert_eq!(rig.selected(), [selected], "Enter on the placeholder");
        assert_eq!(
            rig.world.get_resource::<KeyboardBox>().copied(),
            Some(held),
            "the box waits for the picture"
        );
        rig.world.remove_resource::<ForceViewportWarming>();
        rig.type_key(egui::Key::Enter, None);
        assert!(
            !rig.world.contains_resource::<KeyboardBox>(),
            "Enter confirms once the picture is there"
        );
    }

    /// ADR-8870: with a pane focused, egui turns
    /// Enter and Space into a fake primary click; they must not run click picking (which would
    /// replace the selection with whatever is under the pane center). A real pointer click on an
    /// entity still picks it.
    #[test]
    fn enter_or_space_on_a_focused_pane_keeps_the_selection() {
        let (world, selected, target) = picking_world();
        let mut rig = FocusRig::new(world, false);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        assert_eq!(rig.instance.layout.active, 0, "the focused pane is active");
        for key in [egui::Key::Enter, egui::Key::Space] {
            rig.type_key(key, None);
            assert_eq!(
                rig.ctx.memory(|m| m.focused()),
                Some(pane),
                "{key:?} keeps the focus"
            );
            assert_eq!(
                rig.selected(),
                [selected],
                "{key:?} on the focused pane is not a pick"
            );
        }
        // A real click on the entity at the pane center picks it.
        rig.click(rig.rects[0].center());
        assert_eq!(rig.selected(), [target], "a pointer click still picks");
    }

    /// GIZ-05 (ADR-13223): the keyboard box select runs from its command with no pointer. The
    /// focused pane takes it, the arrows move the cursor (the focus stays on the pane), Space
    /// anchors, the arrows extend the box and Enter selects with the `RegionMode` of the held
    /// modifiers: Shift adds, Ctrl+Shift subtracts. Escape cancels. With no id buffer the
    /// include-occluded preference makes the bounds count, as for a drag.
    #[test]
    fn keyboard_box_select_anchors_extends_and_confirms_with_modifiers() {
        use crate::region_select::KeyboardBox;
        let (mut world, selected, target) = picking_world();
        let mut prefs = crate::editor_prefs::EditorPreferences::default();
        prefs
            .set(
                crate::region_select::PREF_OCCLUDED,
                &crate::editor_prefs::PrefValue::Bool(true),
            )
            .expect("the include-occluded preference");
        world.insert_resource(prefs);
        let mut rig = FocusRig::new(world, false);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        let key_with = |key: egui::Key, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let shift = egui::Modifiers {
            shift: true,
            ..egui::Modifiers::NONE
        };
        let ctrl_shift = egui::Modifiers {
            shift: true,
            ctrl: true,
            command: true,
            ..egui::Modifiers::NONE
        };
        // Box the target at the pane center: anchor up-left of it, extend down-right past it.
        let run_box = |rig: &mut FocusRig, enter: egui::Modifiers| {
            assert!(crate::command_palette::run(&mut rig.world, "selection.keyboard_box").is_some());
            rig.frame(Vec::new());
            let claimed = *rig.world.resource::<KeyboardBox>();
            assert_eq!(
                claimed.owner,
                Some(pane.value()),
                "the focused pane takes the box"
            );
            let center = rig.rects[0].size() * 0.5;
            assert_eq!(
                claimed.cursor,
                [center.x, center.y],
                "the cursor starts at the center"
            );
            rig.frame(vec![
                focus_key(egui::Key::ArrowLeft),
                focus_key(egui::Key::ArrowLeft),
                focus_key(egui::Key::ArrowUp),
                focus_key(egui::Key::ArrowUp),
            ]);
            assert_eq!(
                rig.ctx.memory(|m| m.focused()),
                Some(pane),
                "the arrows keep the focus"
            );
            rig.type_key(egui::Key::Space, None);
            let anchored = *rig.world.resource::<KeyboardBox>();
            let anchor = anchored.anchor.expect("Space anchors");
            assert!(anchor[0] < center.x && anchor[1] < center.y, "{anchored:?}");
            rig.frame(
                [egui::Key::ArrowRight, egui::Key::ArrowDown]
                    .into_iter()
                    .cycle()
                    .take(8)
                    .map(focus_key)
                    .collect(),
            );
            let extended = *rig.world.resource::<KeyboardBox>();
            assert!(
                extended.cursor[0] > center.x && extended.cursor[1] > center.y,
                "{extended:?}"
            );
            assert_eq!(
                extended.anchor,
                Some(anchor),
                "the arrows move the cursor, not the anchor"
            );
            rig.frame(vec![key_with(egui::Key::Enter, enter)]);
            assert!(
                !rig.world.contains_resource::<KeyboardBox>(),
                "Enter ends the box"
            );
        };
        run_box(&mut rig, shift);
        let mut now = rig.selected();
        now.sort_by_key(|e| e.to_bits());
        let mut both = vec![selected, target];
        both.sort_by_key(|e| e.to_bits());
        assert_eq!(now, both, "Shift+Enter adds the boxed target");
        run_box(&mut rig, ctrl_shift);
        assert_eq!(rig.selected(), [selected], "Ctrl+Shift+Enter removes it");
        run_box(&mut rig, egui::Modifiers::NONE);
        assert_eq!(rig.selected(), [target], "Enter alone replaces");

        // Escape cancels and leaves the selection alone.
        assert!(crate::command_palette::run(&mut rig.world, "selection.keyboard_box").is_some());
        rig.frame(Vec::new());
        rig.type_key(egui::Key::Escape, None);
        assert!(!rig.world.contains_resource::<KeyboardBox>(), "Escape cancels");
        assert_eq!(rig.selected(), [target]);
        assert_eq!(
            rig.ctx.memory(|m| m.focused()),
            Some(pane),
            "Escape keeps the focus"
        );
    }

    /// ADR-8870: the 2D-mode keys reach a pane that
    /// holds keyboard focus (Tab, no pointer); with a text field focused the key types into it.
    #[test]
    fn a_focused_pane_takes_the_2d_mode_key_and_a_text_field_keeps_it() {
        let active = |rig: &FocusRig| {
            rig.world
                .get_resource::<crate::mode2d::Mode2d>()
                .is_some_and(|m| m.active)
        };
        let mut rig = FocusRig::new(World::new(), true);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        rig.type_key(egui::Key::B, Some("b"));
        assert!(active(&rig), "B turned the 2D mode on from the focused pane");
        assert_eq!(rig.text.as_deref(), Some(""), "the text field had no focus");

        let mut rig = FocusRig::new(World::new(), true);
        let text = rig.text_id;
        rig.tab_to(text);
        rig.type_key(egui::Key::B, Some("b"));
        assert!(
            !active(&rig),
            "B typed into the text field does not toggle the 2D mode"
        );
        assert_eq!(rig.text.as_deref(), Some("b"), "the text field got the key");
    }

    /// ADR-8870: the terrain brush keys reach a pane
    /// that holds keyboard focus; with a text field focused the key types into it.
    #[test]
    fn a_focused_pane_takes_the_terrain_brush_key_and_a_text_field_keeps_it() {
        let tool_world = || {
            // `TerrainTool` has private fields, so no struct-update literal here.
            let mut tool = crate::terrain_tool::TerrainTool::default();
            tool.active = true;
            let mut world = World::new();
            world.insert_resource(tool);
            world
        };
        let reach = |rig: &FocusRig| {
            rig.world
                .resource::<crate::terrain_tool::TerrainTool>()
                .brush
                .shape
                .reach()
        };
        let mut rig = FocusRig::new(tool_world(), true);
        let before = reach(&rig);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        rig.type_key(egui::Key::CloseBracket, Some("]"));
        assert!(
            (reach(&rig) - before * 1.15).abs() < 1e-4,
            "] grew the brush from the focused pane: {before} -> {}",
            reach(&rig)
        );
        assert_eq!(rig.text.as_deref(), Some(""), "the text field had no focus");

        let mut rig = FocusRig::new(tool_world(), true);
        let text = rig.text_id;
        rig.tab_to(text);
        rig.type_key(egui::Key::CloseBracket, Some("]"));
        assert_eq!(
            reach(&rig),
            before,
            "] typed into the text field leaves the brush alone"
        );
        assert_eq!(rig.text.as_deref(), Some("]"), "the text field got the key");
    }

    /// ADR-8870 (documented behavior):
    /// while a pane holds keyboard focus its keys stay with it even with the pointer over
    /// another pane, and `layout.active` ends the frame on the later-drawn of the two.
    #[test]
    fn a_focused_pane_keeps_its_keys_while_another_pane_is_hovered() {
        let (world, _, _) = picking_world();
        let mut rig = FocusRig::new(world, false);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        let top_before = rig.instance.layout.panes[1].camera.clone();
        rig.frame(vec![egui::Event::PointerMoved(rig.rects[1].center())]);
        assert_eq!(
            rig.ctx.memory(|m| m.focused()),
            Some(pane),
            "hover keeps the focus"
        );
        assert_eq!(
            rig.instance.layout.active, 1,
            "the later-drawn (hovered) pane is marked active"
        );
        rig.type_key(egui::Key::F, None);
        // Focus eases over `EASE_SECONDS` (ADR-7204): let the move finish.
        for _ in 0..40 {
            rig.frame(Vec::new());
        }
        assert!(
            (rig.instance.camera.target - Vec3::new(30.0, 0.0, 0.0)).length() < 1e-3,
            "F framed the focused pane 1: {:?}",
            rig.instance.camera.target
        );
        assert_eq!(
            rig.instance.layout.panes[1].camera, top_before,
            "the hovered pane 2 did not take the key"
        );
    }

    /// `key` pressed with `modifiers` held, the way egui 0.36 gets them: a `ModifiersChanged`
    /// event, the key event carrying the same modifiers, then the modifiers released.
    fn chord(rig: &mut FocusRig, key: egui::Key, modifiers: egui::Modifiers) {
        rig.frame(vec![
            egui::Event::ModifiersChanged(modifiers),
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            },
        ]);
        rig.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
    }

    /// KI-ED-071 (ADR-7204): the viewport's modified key paths have an input test: H hides the
    /// selection in the editor and Alt+H shows everything again, Alt+digit picks the pane's view
    /// mode, Ctrl+digit stores a camera bookmark and Shift+digit recalls it. Each key arrives with its modifiers as `Event::ModifiersChanged` and `Event::Key`.
    #[test]
    fn the_viewport_modified_keys_run_their_commands() {
        let (world, selected, _) = picking_world();
        let mut rig = FocusRig::new(world, false);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);

        // H hides the selection (it leaves the selection); Alt+H shows what H hid.
        rig.type_key(egui::Key::H, None);
        assert!(
            crate::view_state::is_view_hidden(&rig.world, selected),
            "H hid the selected entity"
        );
        assert!(rig.selected().is_empty(), "a hidden entity leaves the selection");
        chord(&mut rig, egui::Key::H, egui::Modifiers::ALT);
        assert!(
            !crate::view_state::is_view_hidden(&rig.world, selected),
            "Alt+H showed it again"
        );

        // Alt+5 picks the fifth keyed view mode (the default preset owns only Alt+1..4's views).
        chord(&mut rig, egui::Key::Num5, egui::Modifiers::ALT);
        assert_eq!(
            rig.instance.layout.display_mut(0).view_mode,
            crate::views::ViewMode::KEYED[4],
            "Alt+5 picked the view mode"
        );

        // Ctrl+7 stores a bookmark of the camera; Shift+7 flies back to it.
        let stored = rig.instance.camera.target;
        chord(&mut rig, egui::Key::Num7, egui::Modifiers::COMMAND);
        let marks = rig.world.resource::<crate::views::CameraBookmarks>();
        assert_eq!(
            marks.get(7).map(|camera| camera.target),
            Some(stored),
            "Ctrl+7 stored it"
        );
        rig.instance.camera.target = stored + Vec3::new(5.0, 0.0, 0.0);
        chord(&mut rig, egui::Key::Num7, egui::Modifiers::SHIFT);
        for _ in 0..40 {
            rig.frame(Vec::new());
        }
        assert!(
            (rig.instance.camera.target - stored).length() < 1e-3,
            "Shift+7 recalled the bookmark: {:?} vs {stored:?}",
            rig.instance.camera.target
        );
    }

    /// KI-ED-071 (ADR-7204): Ctrl+D in a focused pane duplicates the selection through the key
    /// path (`ModifiersChanged` plus a `Key` carrying the modifiers): one more entity with its own
    /// guid, and an unmodified D does nothing.
    #[test]
    fn ctrl_d_in_a_focused_pane_duplicates_the_selection() {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let mut world = std::mem::take(app.world_mut());
        let transform = Transform::default();
        let original = world
            .spawn((
                regia_scene::prelude::Name::new("Crate"),
                transform,
                GlobalTransform(transform.compute_affine()),
                regia_scene::prelude::EntityGuid::new_random(),
            ))
            .id();
        let mut selection = Selection::default();
        selection.select(original, SelectMode::Replace);
        world.insert_resource(selection);
        let mut rig = FocusRig::new(world, false);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        let guids = |world: &mut World| {
            world
                .query::<&regia_scene::prelude::EntityGuid>()
                .iter(world)
                .count()
        };
        assert_eq!(guids(&mut rig.world), 1);
        rig.type_key(egui::Key::D, None);
        assert_eq!(guids(&mut rig.world), 1, "a bare D duplicates nothing");
        chord(&mut rig, egui::Key::D, egui::Modifiers::COMMAND);
        assert_eq!(guids(&mut rig.world), 2, "Ctrl+D duplicated the selection");
    }

    /// A primary click at `pos` with `modifiers` held (egui 0.36 reads held modifiers from
    /// `ModifiersChanged`).
    fn click_with(rig: &mut FocusRig, pos: egui::Pos2, modifiers: egui::Modifiers) {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers,
        };
        rig.frame(vec![
            egui::Event::ModifiersChanged(modifiers),
            egui::Event::PointerMoved(pos),
        ]);
        rig.frame(vec![button(true)]);
        rig.frame(vec![button(false)]);
        rig.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
    }

    /// A 1 m cube with a transform at `at` (the CPU pick casts meshes).
    fn place_cube(world: &mut World, at: Vec3) -> Entity {
        let transform = Transform::from_translation(at);
        let (vertices, indices) = regia_render::box_mesh([0.5, 0.5, 0.5]);
        world
            .spawn((
                transform,
                GlobalTransform(transform.compute_affine()),
                regia_render::MeshRenderer::new(
                    std::sync::Arc::new(regia_render::CpuMesh { vertices, indices }),
                    std::sync::Arc::new(regia_render::CpuMaterial::default()),
                ),
            ))
            .id()
    }

    /// P-073 (ADR-7769): Alt+click lists every entity under the cursor nearest first and leaves
    /// the selection alone; Down then Enter (the keyboard path) selects the second row.
    #[test]
    fn alt_click_lists_the_stack_and_the_keyboard_picks_a_row() {
        let (mut world, selected, target) = picking_world();
        let camera = EditorCamera::default();
        let behind = camera.target + (camera.target - camera.eye()).normalize() * 3.0;
        let far = place_cube(&mut world, behind);
        let mut rig = FocusRig::new(world, false);
        let center = rig.rects[0].center();
        click_with(&mut rig, center, egui::Modifiers::ALT);
        let popup = rig
            .world
            .get_resource::<crate::pick_stack::PickStackPopup>()
            .cloned()
            .expect("Alt+click opened the list");
        let rows: Vec<Entity> = popup.entries.iter().map(|e| e.entity).collect();
        assert_eq!(&rows[..2], &[target, far], "nearest first: {rows:?}");
        assert_eq!(
            rig.selected(),
            vec![selected],
            "the list does not change the selection"
        );
        // Escape closes without picking.
        rig.type_key(egui::Key::Escape, None);
        assert!(!rig.world.contains_resource::<crate::pick_stack::PickStackPopup>());
        assert_eq!(rig.selected(), vec![selected]);
        // Open it again: Down, Enter picks the second row (the far cube's gizmo then sits under
        // the cursor, so this is the last click).
        click_with(&mut rig, center, egui::Modifiers::ALT);
        assert!(rig.world.contains_resource::<crate::pick_stack::PickStackPopup>());
        rig.type_key(egui::Key::ArrowDown, None);
        rig.type_key(egui::Key::Enter, None);
        assert!(!rig.world.contains_resource::<crate::pick_stack::PickStackPopup>());
        assert_eq!(rig.selected(), vec![far], "Down, Enter picked the second row");
    }

    /// P-074 (ADR-7769): a click on a child of a selection root selects the root; Ctrl+click
    /// still picks (toggles) the child; Ctrl+Shift+click subtracts it again.
    #[test]
    fn a_click_on_a_child_selects_its_selection_root_and_ctrl_picks_the_child() {
        let (mut world, _, target) = picking_world();
        let root = world
            // Away from the center ray, so its gizmo is not under the next clicks.
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 40.0, 0.0)),
                crate::selection::EditorSelectionRoot,
            ))
            .id();
        world.entity_mut(target).insert(ChildOf(root));
        let mut rig = FocusRig::new(world, false);
        let center = rig.rects[0].center();
        click_with(&mut rig, center, egui::Modifiers::NONE);
        assert_eq!(rig.selected(), vec![root], "the marked parent took the click");
        // The primary modifier: Ctrl on Linux and Windows, Cmd on macOS, where Control+click is a
        // secondary click (ADR-10152).
        click_with(&mut rig, center, egui::Modifiers::COMMAND);
        assert_eq!(
            rig.selected(),
            vec![root, target],
            "Ctrl+click toggled the child in"
        );
        click_with(
            &mut rig,
            center,
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        );
        assert_eq!(
            rig.selected(),
            vec![root],
            "Ctrl+Shift+click subtracted the child"
        );
    }

    /// P-069 (ADR-7769): M on the focused pane enters measure mode; a drag places two points
    /// (and starts no box select), a click the third; Escape leaves.
    #[test]
    fn m_enters_measure_mode_a_drag_and_a_click_measure_and_escape_leaves() {
        let (world, _, _) = picking_world();
        let mut rig = FocusRig::new(world, false);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        rig.type_key(egui::Key::M, Some("m"));
        assert!(
            crate::measure_tool::MeasureTool::is_active(&rig.world),
            "M entered measure mode"
        );
        let from = rig.rects[0].left_top() + egui::vec2(20.0, 150.0);
        let to = from + egui::vec2(80.0, 0.0);
        let mut banding = false;
        rig.drag(egui::PointerButton::Primary, from, to, |rig| {
            banding = rig.state.drag.is_some();
        });
        assert!(!banding, "measuring does not box-select");
        let tool = rig.world.resource::<crate::measure_tool::MeasureTool>().clone();
        assert_eq!(tool.points.len(), 2, "{tool:?}");
        assert!(tool.measurement().is_some_and(|m| m.distance > 0.0), "{tool:?}");
        click_with(&mut rig, to + egui::vec2(0.0, -60.0), egui::Modifiers::NONE);
        let tool = rig.world.resource::<crate::measure_tool::MeasureTool>().clone();
        assert_eq!(
            tool.points.len(),
            3,
            "the click added the angle's point: {tool:?}"
        );
        assert!(tool.measurement().and_then(|m| m.angle_deg).is_some());
        rig.tab_to(pane);
        rig.type_key(egui::Key::Escape, None);
        assert!(
            !crate::measure_tool::MeasureTool::is_active(&rig.world),
            "Escape left"
        );
    }

    /// P-071 (ADR-7769): hovering a pane asks for no extra id buffer (the pre-highlight reads
    /// the one the pane already has): the id requests over a run of hover frames equal those of
    /// the same frames with the pointer off the panes.
    #[test]
    fn the_hover_highlight_adds_no_id_buffer_request() {
        let (world, _, _) = picking_world();
        let mut rig = FocusRig::new(world, false);
        let run = |rig: &mut FocusRig, at: egui::Pos2| {
            rig.frame(vec![egui::Event::PointerMoved(at)]);
            let before = pane_id_requests();
            for _ in 0..8 {
                rig.frame(Vec::new());
            }
            pane_id_requests() - before
        };
        let off = run(&mut rig, egui::pos2(-50.0, -50.0));
        let center = rig.rects[0].center();
        let over = run(&mut rig, center);
        assert_eq!(
            over, off,
            "hover frames asked for {over} id buffers, idle ones {off}"
        );
    }

    /// Ctrl+F (a panel's search) never frames the selection;
    /// plain F still does.
    #[test]
    fn ctrl_f_never_frames_the_selection_and_plain_f_does() {
        let (world, _, _) = picking_world();
        let mut rig = FocusRig::new(world, false);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        let before = rig.instance.camera.target;
        // egui 0.36 takes the held modifiers from ModifiersChanged, not from the key event.
        rig.frame(vec![
            egui::Event::ModifiersChanged(egui::Modifiers::COMMAND),
            egui::Event::Key {
                key: egui::Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            },
        ]);
        rig.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
        for _ in 0..40 {
            rig.frame(Vec::new());
        }
        assert!(
            (rig.instance.camera.target - before).length() < 1e-6,
            "Ctrl+F left the camera alone: {:?}",
            rig.instance.camera.target
        );
        rig.type_key(egui::Key::F, None);
        for _ in 0..40 {
            rig.frame(Vec::new());
        }
        assert!(
            (rig.instance.camera.target - Vec3::new(30.0, 0.0, 0.0)).length() < 1e-3,
            "plain F framed the selection: {:?}",
            rig.instance.camera.target
        );
    }

    /// ADR-10879 (spec 127 § 8): with the Modeling mode on, a focused perspective pane gives `W`
    /// to the modeling Move tool (the entity gizmo's mode stays) and `1` / `3` to the selection
    /// modes, and a real click in the pane selects the face under the pointer.
    #[test]
    fn modeling_mode_takes_keys_and_clicks_through_the_viewport_pane() {
        use crate::modeling::{ModelTool, ModelingDocument, ModelingMode, SelectMode};
        let mut world = World::new();
        let doc = ModelingDocument::seed(
            regia_asset_pipeline::modeling_document::PrimitiveShape::Box,
            [2.0, 2.0, 2.0],
        )
        .expect("box seed");
        crate::modeling::open_document(&mut world, doc);
        crate::modeling::set_active(&mut world, true);
        let mut rig = FocusRig::new(world, false);
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        let gizmo_before = rig.world.get_resource::<GizmoState>().map(|g| g.mode);
        rig.type_key(egui::Key::W, Some("w"));
        assert_eq!(rig.world.resource::<ModelingMode>().tool, ModelTool::Move);
        assert_eq!(
            rig.world.get_resource::<GizmoState>().map(|g| g.mode),
            gizmo_before,
            "the modeling mode consumed W"
        );
        rig.type_key(egui::Key::Num1, Some("1"));
        assert_eq!(
            rig.world.resource::<ModelingDocument>().selection.mode,
            SelectMode::Vertex
        );
        rig.type_key(egui::Key::Num3, Some("3"));
        assert_eq!(
            rig.world.resource::<ModelingDocument>().selection.mode,
            SelectMode::Face
        );
        rig.type_key(egui::Key::Q, Some("q"));

        let (_, camera) = rig.instance.pane_camera(0);
        let rect = rig.rects[0];
        let mesh = rig.world.resource::<ModelingDocument>().mesh().clone();
        let (top, tri) = mesh
            .triangles
            .iter()
            .enumerate()
            .find(|(_, tri)| tri.iter().all(|&i| mesh.positions[i as usize][1] == 1.0))
            .expect("a top face");
        let centroid = tri
            .iter()
            .map(|&i| Vec3::from_array(mesh.positions[i as usize]))
            .sum::<Vec3>()
            / 3.0;
        let at = project_to_screen(&camera, centroid, Vec2::new(rect.width(), rect.height()))
            .expect("the box is in view");
        rig.click(rect.left_top() + egui::vec2(at.x, at.y));
        let faces = rig.world.resource::<ModelingDocument>().selection.faces.clone();
        assert_eq!(
            faces,
            [top as u32].into(),
            "the click in the pane picked the top face"
        );
    }

    #[test]
    fn modeling_review_second_perspective_pane_keeps_its_click() {
        use crate::modeling::{ModelingDocument, SelectMode as ModelSelectMode};
        let mut world = World::new();
        let document = ModelingDocument::seed(
            regia_asset_pipeline::modeling_document::PrimitiveShape::Box,
            [2.0; 3],
        )
        .expect("box seed");
        crate::modeling::open_document(&mut world, document);
        crate::modeling::set_active(&mut world, true);
        let mut rig = FocusRig::new(world, false);
        rig.instance.layout.panes[1].kind = crate::views::ViewKind::Perspective;
        rig.frame(Vec::new());
        crate::modeling::set_select_mode(&mut rig.world, ModelSelectMode::Face);
        let (_, camera) = rig.instance.pane_camera(1);
        let rect = rig.rects[1];
        let mesh = rig.world.resource::<ModelingDocument>().mesh().clone();
        let (top, tri) = mesh
            .triangles
            .iter()
            .enumerate()
            .find(|(_, tri)| tri.iter().all(|&i| mesh.positions[i as usize][1] == 1.0))
            .expect("a top face");
        let centroid = tri
            .iter()
            .map(|&i| Vec3::from_array(mesh.positions[i as usize]))
            .sum::<Vec3>()
            / 3.0;
        let pixel = project_to_screen(&camera, centroid, Vec2::new(rect.width(), rect.height()))
            .expect("box is visible");
        let pos = rect.left_top() + egui::vec2(pixel.x, pixel.y);
        rig.frame(vec![egui::Event::PointerMoved(pos)]);
        assert_eq!(
            rig.world.resource::<crate::modeling::ModelingMode>().hover,
            Some(crate::modeling::ModelPick::Face(top as u32)),
            "the target is pickable in the second pane before its click"
        );
        rig.click(pos);
        assert_eq!(
            rig.world.resource::<ModelingDocument>().selection.faces,
            [top as u32].into(),
            "the earlier unhovered pane must not consume the second pane's release"
        );
    }

    /// Drags with `button` across the middle of pane 0, clear of its badges and gizmo.
    fn nav_drag(rig: &mut FocusRig, button: egui::PointerButton) {
        let from = rig.rects[0].center() + egui::vec2(-40.0, 30.0);
        rig.drag(button, from, from + egui::vec2(50.0, 20.0), |_| {});
    }

    /// Runs frames until any eased camera move (`EASE_SECONDS`) has finished.
    fn settle(rig: &mut FocusRig) {
        for _ in 0..40 {
            rig.frame(Vec::new());
        }
    }

    fn badge_shown(rig: &FocusRig, text: &str) -> bool {
        rig.texts.iter().any(|t| t == text)
    }

    /// NAV-09: framing the selection twice in a row keeps pane 0's camera on the selection as it
    /// moves, in edit mode and in play, with a Following badge; camera input (a pan drag, the
    /// wheel) ends it.
    #[test]
    fn nav_09_framing_twice_follows_the_selection_until_camera_input() {
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 3.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        };
        for (play, end_with_wheel) in [(false, false), (true, false), (false, true)] {
            let (mut world, entity, _) = transform_world(GizmoMode::Select);
            // The editor propagates transforms every frame; framing and follow read the world
            // transform.
            regia_scene::prelude::propagate_transforms(&mut world);
            if play {
                world.insert_resource(crate::render::PlayWorld);
            }
            let mut rig = FocusRig::new(world, false);
            let pane = rig.pane_id(0);
            rig.tab_to(pane);
            rig.type_key(egui::Key::F, None);
            settle(&mut rig);
            assert!(
                !rig.instance.layout.display(0).nav.follow_selection,
                "one framing does not follow (play {play})"
            );
            rig.type_key(egui::Key::F, None);
            settle(&mut rig);
            assert!(
                rig.instance.layout.display(0).nav.follow_selection,
                "the second framing in a row follows (play {play})"
            );
            assert!(
                badge_shown(&rig, "Following"),
                "the Following badge shows (play {play})"
            );

            let step = Vec3::new(4.0, 0.0, -2.0);
            for _ in 0..3 {
                let target = rig.instance.camera.target;
                if let Some(mut transform) = rig.world.get_mut::<Transform>(entity) {
                    transform.translation += step;
                }
                regia_scene::prelude::propagate_transforms(&mut rig.world);
                rig.frame(Vec::new());
                assert!(
                    (rig.instance.camera.target - (target + step)).length() < 1e-3,
                    "the camera keeps its offset to the moving selection (play {play}): {target:?} -> {:?}",
                    rig.instance.camera.target
                );
            }

            if end_with_wheel {
                rig.frame(vec![egui::Event::PointerMoved(rig.rects[0].center())]);
                rig.frame(vec![wheel.clone()]);
            } else {
                nav_drag(&mut rig, egui::PointerButton::Middle);
            }
            rig.frame(Vec::new());
            let mode = rig.instance.layout.display(0).nav;
            assert!(
                !mode.follow_selection,
                "camera input ends follow (play {play}, wheel {end_with_wheel})"
            );
            assert_eq!(mode.framings, 0, "camera input starts the framing count over");
            assert!(!badge_shown(&rig, "Following"), "the badge goes with it");
            settle(&mut rig);
            let target = rig.instance.camera.target;
            if let Some(mut transform) = rig.world.get_mut::<Transform>(entity) {
                transform.translation += step;
            }
            regia_scene::prelude::propagate_transforms(&mut rig.world);
            rig.frame(Vec::new());
            assert_eq!(rig.instance.camera.target, target, "no follow after camera input");
        }
    }

    /// NAV-10: with its rotation locked (the command, the Camera menu's toggle) a pane ignores
    /// orbit and look drags while pan, zoom and framing still move it; the warning badge shows
    /// while the lock is on and `editor.viewport_badges` reports it.
    #[test]
    fn nav_10_rotation_lock_blocks_orbit_and_look_keeps_pan_zoom_and_framing() {
        let (mut world, _, start) = transform_world(GizmoMode::Select);
        regia_scene::prelude::propagate_transforms(&mut world);
        let mut rig = FocusRig::new(world, false);
        // The palette command acts on the main viewport's layout, which the main panel's panes
        // read every frame.
        rig.world.insert_resource(ViewportLayout::default());
        assert_eq!(
            crate::command_palette::run(&mut rig.world, "view.toggle_rotation_lock").as_deref(),
            Some("View rotation locked in this pane")
        );
        rig.instance.layout.display_mut(0).nav = rig.world.resource::<ViewportLayout>().display(0).nav;
        assert!(rig.instance.layout.display(0).nav.rotation_locked);
        rig.frame(Vec::new());
        assert!(badge_shown(&rig, "Rotation locked"), "the warning badge shows");
        assert_eq!(
            crate::viewport_badges::badges_json(&rig.instance.layout, &ViewportSettings::default(), 0)["rotation_locked"],
            true
        );

        // The right-button look drag (Alt+left orbit is filtered the same way:
        // `pane_nav_modes::gesture_allowed`, unit tested there).
        let before = rig.instance.camera.clone();
        nav_drag(&mut rig, egui::PointerButton::Secondary);
        assert_eq!(
            rig.instance.camera, before,
            "a look drag does not move a locked pane"
        );
        let before = rig.instance.camera.clone();
        nav_drag(&mut rig, egui::PointerButton::Middle);
        assert_ne!(
            rig.instance.camera.target, before.target,
            "pan still moves a locked pane"
        );
        assert_eq!(
            (rig.instance.camera.yaw, rig.instance.camera.pitch),
            (before.yaw, before.pitch)
        );
        let distance = rig.instance.camera.distance;
        rig.frame(vec![egui::Event::PointerMoved(rig.rects[0].center())]);
        rig.frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 3.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        }]);
        settle(&mut rig);
        assert!(rig.instance.camera.distance < distance, "zoom still works");
        let pane = rig.pane_id(0);
        rig.tab_to(pane);
        rig.type_key(egui::Key::F, None);
        settle(&mut rig);
        assert!(
            (rig.instance.camera.target - start.translation).length() < 1e-3,
            "framing still works: {:?}",
            rig.instance.camera.target
        );

        assert_eq!(
            crate::command_palette::run(&mut rig.world, "view.toggle_rotation_lock").as_deref(),
            Some("View rotation unlocked in this pane")
        );
        rig.instance.layout.display_mut(0).nav = rig.world.resource::<ViewportLayout>().display(0).nav;
        let before = rig.instance.camera.clone();
        nav_drag(&mut rig, egui::PointerButton::Secondary);
        assert_ne!(
            (rig.instance.camera.yaw, rig.instance.camera.pitch),
            (before.yaw, before.pitch),
            "unlocked, the drag turns the view again"
        );
        assert!(!badge_shown(&rig, "Rotation locked"));
    }

    /// NAV-11: the field-of-view commands narrow, widen and reset the focused pane's field of
    /// view within its range, can be bound to keys, refuse an orthographic pane, and the pane's
    /// badge shows the value while it differs from the default.
    #[test]
    fn nav_11_fov_commands_step_the_focused_pane_and_badge_the_value() {
        use crate::command_palette::{COMMANDS, CommandKeymap, KeyChord, run};
        let mut world = World::new();
        world.insert_resource(Selection::default());
        world.insert_resource(EditorCamera::default());
        world.insert_resource(ViewportLayout::default());
        let fov = |world: &World| world.resource::<EditorCamera>().fov_deg;
        assert_eq!(
            run(&mut world, "view.fov_narrow").as_deref(),
            Some("Field of view 55° in this pane")
        );
        assert_eq!(fov(&world), 55.0);
        run(&mut world, "view.fov_widen");
        run(&mut world, "view.fov_widen");
        assert_eq!(fov(&world), 65.0);
        for _ in 0..30 {
            run(&mut world, "view.fov_narrow");
        }
        assert_eq!(fov(&world), 20.0, "narrow stops at the range's end");
        run(&mut world, "view.fov_reset");
        assert_eq!(fov(&world), crate::pane_nav_modes::default_fov());

        // The focused pane: an orthographic active pane has no field of view to change.
        world.resource_mut::<ViewportLayout>().quad = true;
        world.resource_mut::<ViewportLayout>().active = 1;
        let top_before = world.resource::<ViewportLayout>().panes[1].camera.clone();
        assert_eq!(
            run(&mut world, "view.fov_widen").as_deref(),
            Some("Field of view: an orthographic pane has no field of view")
        );
        assert_eq!(world.resource::<ViewportLayout>().panes[1].camera, top_before);
        assert_eq!(
            fov(&world),
            crate::pane_nav_modes::default_fov(),
            "pane 0 is untouched"
        );

        // Bindable: every command is in the palette and takes a user chord.
        let mut keymap = CommandKeymap::default();
        for (id, chord) in crate::pane_nav_modes::COMMAND_IDS.iter().zip([
            "Alt+F6",
            "Alt+F7",
            "Alt+Minus",
            "Alt+Equals",
            "Alt+0",
        ]) {
            assert!(COMMANDS.iter().any(|c| c.id == *id), "{id} is a palette command");
            let chord = KeyChord::parse(chord).unwrap_or_else(|| panic!("{chord} parses"));
            assert!(keymap.bind(id, chord).is_ok(), "{id} takes a key");
        }

        // The badge shows a pane's field of view while it is not the default.
        let mut rig = FocusRig::new(World::new(), false);
        rig.frame(Vec::new());
        assert!(
            !rig.texts.iter().any(|t| t.starts_with("FOV ")),
            "no badge at the default"
        );
        rig.instance.camera.fov_deg = 45.0;
        rig.frame(Vec::new());
        assert!(
            badge_shown(&rig, "FOV 45°"),
            "the badge shows the value: {:?}",
            rig.texts
        );
        assert_eq!(
            crate::viewport_badges::fov_badge(crate::views::ViewKind::Perspective, 45.0),
            Some(45.0)
        );
        assert_eq!(
            crate::viewport_badges::fov_badge(crate::views::ViewKind::Top, 45.0),
            None
        );
    }

    /// A recording leaves the statistics chip and the information overlay out of the pane, and
    /// the user's own show flags bring both back when it stops (ADR-16768).
    #[test]
    fn clean_capture_hides_the_stats_and_info_overlays() {
        let mut rig = FocusRig::new(World::new(), false);
        rig.frame(Vec::new());
        let plain = rig.texts.clone();
        let show = &mut rig.instance.layout.display_mut(0).show;
        show.stats = true;
        show.info = true;
        rig.frame(Vec::new());
        let with_overlays = rig.texts.clone();
        assert_ne!(with_overlays, plain, "the overlays draw text");

        let clean = crate::clean_capture::CleanCapture::default();
        rig.world.insert_resource(clean.clone());
        clean.0.store(true, std::sync::atomic::Ordering::Release);
        rig.frame(Vec::new());
        assert_eq!(rig.texts, plain, "a clean frame has neither");

        clean.0.store(false, std::sync::atomic::Ordering::Release);
        rig.frame(Vec::new());
        assert_eq!(rig.texts, with_overlays, "both are back");
    }
}
