// SPDX-License-Identifier: MPL-2.0
//! Posing the Rig Graph from the level viewport (spec 104 § 7, ANI-05): the pointer gestures on
//! the control gizmos, the keys that go with them, and their drawing.
//!
//! A gesture is driven by level-space rays ([`ViewRay`]), so the viewport, the agent method
//! `riggraph.gesture` and the tests run the same code:
//!
//! - [`press`] picks with the ray ([`super::viewport::pick_sized`]). The nearest control under the
//!   pointer becomes the selection; with `through` (Alt-click) the control behind the selected
//!   one does and no drag starts; a miss keeps the selection. A double press on a bone of an IK
//!   chain selects the chain's effector control. Pressing a control starts its drag: a translating
//!   control or a skeleton root (the Both handle) moves on the plane through it facing the camera,
//!   an FK control turns, and with `turn` a root turns instead of moving.
//! - [`move_to`] follows the pointer: a move solves from the drag's start to where the ray meets
//!   that plane; a turn rotates the control about the view axis through it by the angle the
//!   pointer swept around the control on that plane.
//! - [`release`] pushes the one undo entry; [`cancel`] (Esc) puts the pose back and pushes nothing.
//! - [`toggle_mode`] (Tab) switches the selected IK effector between FK and IK, one undo entry.
//! - [`key_now`] (the Key pose button, K) keys the changed joints into the clip, one undo entry.
//!
//! [`viewport_input`] draws the gizmos over a level viewport pane and feeds it the pointer.
//! Gizmo sizes have a floor in points ([`MIN_HALF_PX`]), and the pick uses the same floor, so what
//! is drawn is what picks. The ray-to-bone distance is the closest-points-of-two-lines solution
//! clamped to the segment (Ericson, *Real-Time Collision Detection*, § 5.1.9).

use regia_animation::rig_graph::{CompiledBinding, ControlMode, ControlShape};
use regia_core::math::{Quat, Vec2, Vec3};
use regia_ecs::prelude::*;

use super::key::{KeyJoints, KeyPoseReport, key_pose};
use super::viewport::{
    ControlGizmo, GizmoHandle, GizmoHit, drag_along_ray, gizmos, pick_control, pick_sized, ray_plane,
};
use super::{RigGraphEditor, RigPanelError, begin_drag, cancel_drag, editor_mut, end_drag, not_open};
use crate::views::ViewCamera;

/// The smallest half size a control gizmo draws and picks at, in points (so it follows the UI
/// scale): a control far from the camera stays visible and pickable.
pub const MIN_HALF_PX: f32 = 6.0;

/// How close, in points, a double click must come to an IK chain's bone to select its effector.
pub const BONE_PICK_PX: f32 = 6.0;

/// The gap, in points, between a selected turning control and its turn ring.
const RING_GAP_PX: f32 = 8.0;

/// Line segments per drawn circle.
const STEPS: u32 = 24;

/// A level-space pointer ray with the camera's forward axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewRay {
    /// The ray's origin (level space).
    pub origin: Vec3,
    /// The ray's direction (any length > 0).
    pub direction: Vec3,
    /// The camera's forward axis: the normal of the drag plane and the turn axis.
    pub view_normal: Vec3,
}

/// What a gesture does while the pointer is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureKind {
    /// The control moves on the plane through it facing the camera.
    Move,
    /// The control turns about the view axis through it.
    Turn,
}

impl GestureKind {
    /// The kind's lowercase name in agent results.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Turn => "turn",
        }
    }
}

/// A pointer gesture in progress on one control (view state, not on the undo stack).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gesture {
    /// What the pointer does.
    pub kind: GestureKind,
    /// The control dragged.
    pub control: usize,
    /// The control's level position when the gesture began.
    pub center: Vec3,
    /// Where the press ray met the plane through `center` facing `view_normal`.
    pub press_point: Vec3,
    /// The camera's forward axis when the gesture began (unit length).
    pub view_normal: Vec3,
}

/// Options of one [`press`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PressOptions {
    /// Pick through (Alt-click): select the control behind the selected one, without a drag.
    pub through: bool,
    /// Turn a control that could also move (a root's Both handle; Shift in the viewport).
    pub turn: bool,
    /// A double press: a bone of an IK chain under the ray selects the chain's effector.
    pub double: bool,
    /// The pick floor: each control's half size is at least this many level units.
    pub min_half: f32,
    /// How near the ray must pass a bone, level units, for a double press to take its chain.
    pub bone_radius: f32,
}

/// What a [`press`] did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PressOutcome {
    /// The controls the ray met, nearest first.
    pub hits: Vec<GizmoHit>,
    /// The control the press picked (`None` on a miss).
    pub picked: Option<usize>,
    /// The IK chain whose bone a double press took, if any.
    pub chain: Option<usize>,
    /// The selection after the press.
    pub selected: Option<usize>,
    /// The gesture the press started, if any.
    pub gesture: Option<GestureKind>,
}

fn require_open(world: &World) -> Result<(), RigPanelError> {
    if world
        .get_resource::<RigGraphEditor>()
        .is_some_and(RigGraphEditor::is_open)
    {
        Ok(())
    } else {
        Err(not_open())
    }
}

/// The closest approach of the ray `origin + t·direction` (`direction` unit length, `t >= 0`) to
/// the segment `a`–`b`: the distance along the ray and the gap between them.
#[must_use]
pub fn ray_segment(origin: Vec3, direction: Vec3, a: Vec3, b: Vec3) -> (f32, f32) {
    let u = b - a;
    let w = origin - a;
    let uu = u.length_squared();
    let du = direction.dot(u);
    let dw = direction.dot(w);
    let uw = u.dot(w);
    let denom = uu - du * du;
    let mut s = if uu <= f32::EPSILON {
        0.0
    } else if denom > f32::EPSILON * uu {
        ((uw - dw * du) / denom).clamp(0.0, 1.0)
    } else {
        // Parallel: any point of the segment; take its start.
        0.0
    };
    let mut t = s * du - dw;
    if t < 0.0 {
        t = 0.0;
        s = if uu <= f32::EPSILON {
            0.0
        } else {
            (uw / uu).clamp(0.0, 1.0)
        };
    }
    let gap = (origin + direction * t - (a + u * s)).length();
    (t, gap)
}

/// The IK chain with a shown effector control whose bone the ray passes within `radius(p)` level
/// units of (`p` the ray's closest point to the bone, so a radius in points can follow depth),
/// nearest along the ray; with that effector. `None` when no bone is that near.
#[must_use]
pub fn pick_chain(
    editor: &RigGraphEditor,
    origin: Vec3,
    direction: Vec3,
    radius: &dyn Fn(Vec3) -> f32,
) -> Option<(usize, usize)> {
    let direction = direction.normalize_or_zero();
    if direction == Vec3::ZERO || !origin.is_finite() {
        return None;
    }
    let compiled = editor.compiled()?;
    let place = editor.viewport.rig_to_world;
    let globals = compiled.skeleton().globals(&editor.pose, None);
    let at = |j: u32| {
        globals
            .get(j as usize)
            .map(|m| place.transform_point3(m.w_axis.truncate()))
    };
    let mut best: Option<(f32, usize, usize)> = None;
    for (index, chain) in compiled.chains().iter().enumerate() {
        let Some(effector) = chain.effector.filter(|e| !editor.ui.is_hidden(*e)) else {
            continue;
        };
        for pair in chain.joints.joints.windows(2) {
            let (Some(a), Some(b)) = (at(pair[0]), at(pair[1])) else {
                continue;
            };
            let (t, gap) = ray_segment(origin, direction, a, b);
            if gap <= radius(origin + direction * t) && best.is_none_or(|(bt, _, _)| t < bt) {
                best = Some((t, index, effector));
            }
        }
    }
    best.map(|(_, chain, effector)| (chain, effector))
}

/// Selects the effector of the IK chain whose bone the ray passes within `radius` level units of
/// ([`pick_chain`]; a double click). Returns the chain and the effector, or `None` (nothing changes).
pub fn select_chain(world: &mut World, ray: ViewRay, radius: &dyn Fn(Vec3) -> f32) -> Option<(usize, usize)> {
    let taken = pick_chain(
        world.get_resource::<RigGraphEditor>()?,
        ray.origin,
        ray.direction,
        radius,
    )?;
    editor_mut(world).selected = Some(taken.1);
    Some(taken)
}

/// A press at the pointer ray (the rules in the module docs). A drag left open by a lost release
/// ends first, as one undo entry.
///
/// # Errors
///
/// `rig_not_open` when no document is open. A miss is not an error.
pub fn press(world: &mut World, ray: ViewRay, options: PressOptions) -> Result<PressOutcome, RigPanelError> {
    let min_half = options.min_half.max(0.0);
    press_sized(world, ray, options, &|_| min_half)
}

/// [`press`] with each control's pick half size at least `min_half(position)` (level units at the
/// gizmo's level position, matching [`pick_sized`]): the viewport passes the 6-point floor at each
/// control's depth so far controls and rim clicks pick as they draw.
fn press_sized(
    world: &mut World,
    ray: ViewRay,
    options: PressOptions,
    min_half: &dyn Fn(Vec3) -> f32,
) -> Result<PressOutcome, RigPanelError> {
    let _span = tracing::info_span!("riggraph_press").entered();
    require_open(world)?;
    if editor_mut(world).viewport.gesture.is_some() {
        release(world);
    }
    let mut outcome = PressOutcome::default();
    if options.double
        && let Some((chain, effector)) = select_chain(world, ray, &|_| options.bone_radius)
    {
        outcome.chain = Some(chain);
        outcome.picked = Some(effector);
        outcome.selected = Some(effector);
        return Ok(outcome);
    }
    let (hits, picked) = {
        let mut editor = editor_mut(world);
        let hits = pick_sized(&editor, ray.origin, ray.direction, &|p| min_half(p).max(0.0));
        let picked = pick_control(&hits, editor.selected, options.through);
        if let Some(control) = picked {
            editor.selected = Some(control);
        }
        (hits, picked)
    };
    outcome.hits = hits;
    outcome.picked = picked;
    outcome.selected = world.get_resource::<RigGraphEditor>().and_then(|e| e.selected);
    let Some(control) = picked else {
        return Ok(outcome);
    };
    if options.through {
        return Ok(outcome);
    }
    let (translates, moves, center) = {
        let editor = editor_mut(world);
        let mut list = Vec::new();
        gizmos(&editor, &mut list);
        let center = list.iter().find(|g| g.control == control).map(|g| g.position);
        (editor.translates(control), editor.moves(control), center)
    };
    let Some(center) = center else {
        return Ok(outcome);
    };
    let kind = if translates || (moves && !options.turn) {
        GestureKind::Move
    } else {
        GestureKind::Turn
    };
    let started = match kind {
        GestureKind::Move => begin_drag(world, control),
        GestureKind::Turn => super::viewport::begin_turn(world, control),
    };
    if !started {
        return Ok(outcome);
    }
    let view_normal = ray.view_normal.normalize_or_zero();
    let view_normal = if view_normal == Vec3::ZERO {
        ray.direction.normalize_or_zero()
    } else {
        view_normal
    };
    let press_point =
        ray_plane(ray.origin, ray.direction.normalize_or_zero(), center, view_normal).unwrap_or(center);
    editor_mut(world).viewport.gesture = Some(Gesture {
        kind,
        control,
        center,
        press_point,
        view_normal,
    });
    outcome.gesture = Some(kind);
    Ok(outcome)
}

/// The rig-space turn of a turn gesture whose pointer ray now meets the gesture's plane at
/// `point`: the signed angle swept around the center, about the view axis, brought into rig
/// space through the placement's rotation. Identity when the pointer is on the center.
fn turn_of(gesture: &Gesture, point: Vec3, place_rotation: Quat) -> Quat {
    let n = gesture.view_normal;
    let a = gesture.press_point - gesture.center;
    let b = point - gesture.center;
    let (a, b) = (a - n * a.dot(n), b - n * b.dot(n));
    if a.length_squared() <= 1e-12 || b.length_squared() <= 1e-12 {
        return Quat::IDENTITY;
    }
    let angle = n.dot(a.cross(b)).atan2(a.dot(b));
    let world_turn = Quat::from_axis_angle(n, angle);
    (place_rotation.inverse() * world_turn * place_rotation).normalize()
}

/// Follows the pointer ray with the gesture in progress (a solve from the drag's start). Returns
/// whether the pose was solved (`false` without a gesture or when the ray misses the plane).
pub fn move_to(world: &mut World, ray: ViewRay) -> bool {
    let _span = tracing::info_span!("riggraph_gesture_move").entered();
    let Some(gesture) = world
        .get_resource::<RigGraphEditor>()
        .and_then(|e| e.viewport.gesture)
    else {
        return false;
    };
    match gesture.kind {
        GestureKind::Move => drag_along_ray(world, ray.origin, ray.direction, gesture.view_normal),
        GestureKind::Turn => {
            let Some(point) = ray_plane(
                ray.origin,
                ray.direction.normalize_or_zero(),
                gesture.center,
                gesture.view_normal,
            ) else {
                return false;
            };
            let mut gesture = gesture;
            let n = gesture.view_normal;
            let a = gesture.press_point - gesture.center;
            let a_plane = a - n * a.dot(n);
            let b = point - gesture.center;
            let b_plane = b - n * b.dot(n);
            if a_plane.length_squared() <= 1e-12 && b_plane.length_squared() > 1e-12 {
                // Seed the reference direction from the first non-degenerate move when the
                // initial press landed on the turning control's center.
                gesture.press_point = point;
                if let Some(stored) = editor_mut(world).viewport.gesture.as_mut() {
                    stored.press_point = point;
                }
            }
            let (_, place_rotation, _) = editor_mut(world)
                .viewport
                .rig_to_world
                .to_scale_rotation_translation();
            let turn = turn_of(&gesture, point, place_rotation);
            super::viewport::turn_to(world, turn);
            true
        }
    }
}

/// Ends the gesture in progress: one undo entry when the pose changed. Returns whether it pushed.
pub fn release(world: &mut World) -> bool {
    if let Some(mut editor) = world.get_resource_mut::<RigGraphEditor>() {
        editor.viewport.gesture = None;
    }
    end_drag(world)
}

/// Cancels the gesture in progress (Esc): the pose and the targets go back to where it began and
/// nothing is pushed. Returns whether anything was in progress.
pub fn cancel(world: &mut World) -> bool {
    let had = world
        .get_resource_mut::<RigGraphEditor>()
        .is_some_and(|mut e| e.viewport.gesture.take().is_some());
    cancel_drag(world) || had
}

/// Switches the selected control between FK and IK (Tab), one undo entry. Returns the new mode.
///
/// # Errors
///
/// `rig_not_open`; `bad_setting` when nothing is selected or the selected control is not an IK
/// effector (only an effector has both modes); `invalid_document` when the rig does not compile.
pub fn toggle_mode(world: &mut World) -> Result<ControlMode, RigPanelError> {
    require_open(world)?;
    let (control, mode) = {
        let editor = editor_mut(world);
        let control = editor
            .selected
            .ok_or_else(|| RigPanelError::new("bad_setting", "no control is selected"))?;
        let compiled = editor
            .compiled()
            .ok_or_else(|| RigPanelError::new("invalid_document", "the rig does not compile"))?;
        let c = compiled
            .controls()
            .get(control)
            .ok_or_else(|| RigPanelError::new("unknown_control", "the selected control is gone"))?;
        if !matches!(c.binding, CompiledBinding::IkEffector { .. }) {
            return Err(RigPanelError::new(
                "bad_setting",
                format!(
                    "{} is not an IK effector: only an effector switches between FK and IK",
                    c.name
                ),
            ));
        }
        let mode = match c.mode {
            ControlMode::Fk => ControlMode::Ik,
            ControlMode::Ik => ControlMode::Fk,
        };
        (control, mode)
    };
    if editor_mut(world).viewport.gesture.is_some() {
        release(world);
    }
    super::set_mode(world, control, mode)?;
    Ok(mode)
}

/// The panel and viewport message for a key report.
fn key_message(report: &KeyPoseReport) -> String {
    if report.pushed {
        crate::tr!(
            "ed-rig-graph-panel-keyed",
            "Keyed { $count } joints on { $clip } at { $time } s",
            count = report.keys.len(),
            clip = report.clip.as_str(),
            time = format!("{:.3}", report.time)
        )
    } else {
        crate::tr!(
            "ed-rig-graph-panel-key-unchanged",
            "Nothing to key: the pose matches { $clip } at { $time } s",
            clip = report.clip.as_str(),
            time = format!("{:.3}", report.time)
        )
    }
}

/// Keys the joints the working pose changed into the clip ([`key_pose`] with
/// [`KeyJoints::Changed`], one undo entry when anything is keyed), and tells the user what
/// happened in the panel's message line and as a notification.
///
/// # Errors
///
/// As [`key_pose`]; the error is also shown.
pub fn key_now(world: &mut World) -> Result<KeyPoseReport, RigPanelError> {
    let result = key_pose(world, None, None, KeyJoints::Changed);
    let (level, text) = match &result {
        Ok(report) => (crate::notifications::NotificationLevel::Info, key_message(report)),
        Err(e) => (crate::notifications::NotificationLevel::Warning, e.to_string()),
    };
    world
        .get_resource_or_insert_with(RigGraphEditor::default)
        .toast
        .clone_from(&text);
    crate::notifications::post(world, level, "rig_graph", &text);
    result
}

/// Level units one point covers at `at` in a pane of `size` points (0 when `at` is behind the eye).
fn units_per_point(view: &ViewCamera, size: Vec2, at: Vec3) -> f32 {
    let right = view.forward().cross(Vec3::Y);
    let right = if right.length_squared() > 1e-8 {
        right.normalize()
    } else {
        Vec3::X
    };
    match (view.project(at, size), view.project(at + right, size)) {
        (Some(a), Some(b)) if a.distance(b) > 1e-4 => 1.0 / a.distance(b),
        _ => 0.0,
    }
}

/// The pointer ray of a point of the pane.
fn ray_at(view: &ViewCamera, rect: egui::Rect, point: egui::Pos2) -> ViewRay {
    let size = Vec2::new(rect.width(), rect.height());
    let (origin, direction) = view.ray(Vec2::new(point.x - rect.min.x, point.y - rect.min.y), size);
    ViewRay {
        origin,
        direction,
        view_normal: view.forward(),
    }
}

/// One gizmo's outline segments (level space) at half size `half`.
fn outline(g: &ControlGizmo, half: f32, out: &mut Vec<(Vec3, Vec3)>) {
    out.clear();
    let (x, y, z) = (g.rotation * Vec3::X, g.rotation * Vec3::Y, g.rotation * Vec3::Z);
    let p = g.position;
    match g.shape {
        ControlShape::Box => {
            let corner = |i: u32| {
                let s = |bit: u32| if i & bit == 0 { -half } else { half };
                p + x * s(1) + y * s(2) + z * s(4)
            };
            for i in 0..8u32 {
                for bit in [1u32, 2, 4] {
                    if i & bit == 0 {
                        out.push((corner(i), corner(i | bit)));
                    }
                }
            }
        }
        ControlShape::Circle | ControlShape::Sphere => {
            // A circle lies in the control's XZ plane; a sphere adds the two other great circles.
            let rings: &[(Vec3, Vec3)] = if matches!(g.shape, ControlShape::Circle) {
                &[(x, z)]
            } else {
                &[(x, z), (x, y), (y, z)]
            };
            for &(u, v) in rings {
                let at = |k: u32| {
                    let a = std::f32::consts::TAU * k as f32 / STEPS as f32;
                    p + (u * a.cos() + v * a.sin()) * half
                };
                for k in 0..STEPS {
                    out.push((at(k), at(k + 1)));
                }
            }
        }
        ControlShape::Arrow => {
            let tip = p + y * half;
            out.push((p, tip));
            out.push((tip, tip - y * (half * 0.3) + x * (half * 0.15)));
            out.push((tip, tip - y * (half * 0.3) - x * (half * 0.15)));
        }
        ControlShape::Null => {
            for axis in [x, y, z] {
                out.push((p - axis * half, p + axis * half));
            }
        }
    }
}

/// Who held the keyboard focus just before the level viewport pane was laid out in a frame.
///
/// egui moves the keyboard focus while it lays out the widgets: in a frame with a Tab, a focused
/// widget surrenders the focus when it is laid out and the next focusable widget takes it. The focus
/// read before the pane's own `interact` is therefore the one the frame began with, as far as the
/// pane's keys are concerned. A widget laid out earlier that already surrendered it reads as
/// [`Self::Nobody`]: the pending hand-off goes to the pane at its `interact`, so the pane's keys
/// still see the keyboard as taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneKeyboard {
    /// No widget: the keyboard was free.
    Nobody,
    /// The pane: it came into the frame with the keyboard and keeps it until its own `interact`.
    Pane,
    /// Another widget, one the pane's `interact` does not take the keyboard from.
    Other,
}

impl PaneKeyboard {
    /// Who holds the keyboard just before the pane `pane` is laid out. Call it right before the
    /// pane's `interact`: that is where egui moves the focus off the pane in a frame with a Tab.
    #[must_use]
    pub fn before_layout(ui: &egui::Ui, pane: egui::Id) -> Self {
        match ui.memory(|m| m.focused()) {
            Some(id) if id == pane => Self::Pane,
            Some(_) => Self::Other,
            None => Self::Nobody,
        }
    }
}

/// Draws the Rig Graph's controls over a level viewport pane and runs their pointer gestures and
/// keys (Esc, Tab, K) while the posing tool is on ([`super::viewport::ViewportPosing::active`]).
/// `pane_focused` is whether the pane widget holds the keyboard focus when this runs
/// (`response.has_focus()`): K keys the pose then, or when no widget holds it. `keyboard` is who
/// held the keyboard just before the pane was laid out ([`PaneKeyboard::before_layout`]), which is
/// the gate for Tab: egui has already moved the focus by the time this runs. A widget that holds
/// the keyboard is left untouched. Returns whether the tool owns the pointer this frame (a control
/// is under it or a gesture is in progress), so the viewport does not also box-select or pick
/// entities.
pub fn viewport_input(
    ui: &mut egui::Ui,
    world: &mut World,
    view: &ViewCamera,
    rect: egui::Rect,
    pane: usize,
    pane_focused: bool,
    keyboard: PaneKeyboard,
) -> bool {
    let _span = tracing::info_span!(target: "regia_editor", "riggraph_viewport_input").entered();
    let shown = world
        .get_resource::<RigGraphEditor>()
        .is_some_and(|e| e.is_open() && e.viewport.active);
    let gesture_pane = egui::Id::new("riggraph-gesture-pane");
    if !shown {
        // The tool went away under a gesture: what it did stays one undo entry.
        if world
            .get_resource::<RigGraphEditor>()
            .is_some_and(|e| e.viewport.gesture.is_some())
        {
            release(world);
        }
        return false;
    }
    let size = Vec2::new(rect.width(), rect.height());
    let floor = |at: Vec3| MIN_HALF_PX * units_per_point(view, size, at);
    let overlay = crate::theme::tokens(world).overlay;
    let mut list = Vec::new();
    let names: Vec<String> = {
        let editor = world.resource::<RigGraphEditor>();
        gizmos(editor, &mut list);
        editor
            .doc
            .as_ref()
            .map(|d| d.controls.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default()
    };
    let to_screen = |p: Vec3| {
        view.project(p, size)
            .map(|s| egui::pos2(rect.min.x + s.x, rect.min.y + s.y))
    };
    {
        let painter = ui.painter_at(rect);
        let mut segments = Vec::new();
        for g in &list {
            let color = if g.selected {
                overlay.selection_outline
            } else if g.partner {
                overlay.gizmo_ring
            } else {
                overlay.bounds
            };
            let width = if g.selected { 2.5 } else { 1.5 };
            let half = g.half_size.max(floor(g.position));
            outline(g, half, &mut segments);
            for &(a, b) in &segments {
                if let (Some(a), Some(b)) = (to_screen(a), to_screen(b)) {
                    painter.line_segment([a, b], egui::Stroke::new(width, color));
                }
            }
            if !g.selected {
                continue;
            }
            let Some(center) = to_screen(g.position) else {
                continue;
            };
            let per_point = units_per_point(view, size, g.position);
            let radius = if per_point > 0.0 {
                half / per_point
            } else {
                MIN_HALF_PX
            };
            if matches!(g.handle, GizmoHandle::Rotate | GizmoHandle::Both) {
                painter.circle_stroke(
                    center,
                    radius + RING_GAP_PX,
                    egui::Stroke::new(1.5, overlay.gizmo_ring),
                );
            }
            if matches!(g.handle, GizmoHandle::Translate | GizmoHandle::Both) {
                painter.rect_filled(
                    egui::Rect::from_center_size(center, egui::vec2(6.0, 6.0)),
                    1.0,
                    overlay.selection_outline,
                );
            }
            if let Some(name) = names.get(g.control) {
                painter.text(
                    center + egui::vec2(0.0, -(radius + RING_GAP_PX + 2.0)),
                    egui::Align2::CENTER_BOTTOM,
                    name,
                    egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
                    overlay.selection_outline,
                );
            }
        }
    }

    let (hover, pressed, down, released, double, alt, shift) = ui.input(|i| {
        (
            i.pointer.hover_pos(),
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
            i.pointer.primary_released(),
            i.pointer.button_double_clicked(egui::PointerButton::Primary),
            i.modifiers.alt,
            i.modifiers.shift,
        )
    });
    let inside = hover.filter(|p| rect.contains(*p));
    let id = ui.id().with(("riggraph-viewport", pane));
    let ours = ui.ctx().data(|d| d.get_temp::<usize>(gesture_pane)) == Some(pane);
    let mut active = world
        .get_resource::<RigGraphEditor>()
        .is_some_and(|e| e.viewport.gesture.is_some());

    // Keys: Esc cancels a gesture. With the pointer on the pane, K keys the pose when the pane holds
    // the keyboard or no widget does. Tab switches the selected effector's mode when the pane came
    // into the frame with the keyboard (egui hands the focus on to the next widget in that same
    // frame), or when the keyboard was free and stays free: a Tab that moves the focus from another
    // widget onto the pane, or off a badge inside the pane, is traversal and edits nothing.
    let keyboard_free = pane_focused || !ui.ctx().egui_wants_keyboard_input();
    let tab_free = keyboard == PaneKeyboard::Pane
        || (keyboard == PaneKeyboard::Nobody && !ui.ctx().egui_wants_keyboard_input());
    if active
        && ours
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        && crate::canvas_keys::first_in_this_frame(ui, id.with("cancel"))
    {
        cancel(world);
        active = false;
    }
    if inside.is_some()
        && tab_free
        && !active
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab))
        && crate::canvas_keys::first_in_this_frame(ui, id.with("mode"))
        && let Err(e) = toggle_mode(world)
    {
        world.get_resource_or_insert_with(RigGraphEditor::default).toast = e.to_string();
    }
    if inside.is_some()
        && keyboard_free
        && !active
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::K))
        && crate::canvas_keys::first_in_this_frame(ui, id.with("key"))
    {
        let _ = key_now(world);
    }

    // egui reports a double click on its second release: the second press already picked.
    if double
        && !active
        && let Some(point) = inside
        && crate::canvas_keys::first_in_this_frame(ui, id.with("double"))
    {
        let ray = ray_at(view, rect, point);
        let bone = |at: Vec3| BONE_PICK_PX * units_per_point(view, size, at);
        if select_chain(world, ray, &bone).is_some() {
            return true;
        }
    }
    if pressed
        && let Some(point) = inside
        && crate::canvas_keys::first_in_this_frame(ui, id.with("press"))
    {
        let ray = ray_at(view, rect, point);
        let options = PressOptions {
            through: alt,
            turn: shift,
            double: false,
            min_half: 0.0,
            bone_radius: 0.0,
        };
        if let Ok(outcome) = press_sized(world, ray, options, &floor) {
            active = outcome.gesture.is_some();
            if active {
                ui.ctx().data_mut(|d| d.insert_temp(gesture_pane, pane));
            }
            return outcome.picked.is_some() || active;
        }
        return false;
    }
    if active && ours {
        if released || !down {
            if crate::canvas_keys::first_in_this_frame(ui, id.with("release")) {
                release(world);
            }
            return true;
        }
        if let Some(point) = hover {
            move_to(world, ray_at(view, rect, point));
        }
        return true;
    }
    let Some(point) = inside else {
        return false;
    };
    let ray = ray_at(view, rect, point);
    let editor = world.resource::<RigGraphEditor>();
    !pick_sized(editor, ray.origin, ray.direction, &floor).is_empty()
}
