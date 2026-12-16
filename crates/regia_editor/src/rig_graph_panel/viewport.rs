// SPDX-License-Identifier: MPL-2.0
//! Rig Graph controls as level-viewport gizmos (spec 104 § 7, P-205, ANI-05): where each control
//! stands in the level, its pick bounds, the transform handle it shows, and the ray pick.
//!
//! The rig is posed in rig space; [`ViewportPosing::rig_to_world`] places it in the level (the
//! preview rig's placement). [`gizmos`] lists the visible controls at their world transforms:
//! an IK effector or pole at the target it was dragged to, any other control at its transform on
//! the working pose, all from one forward-kinematics pass. [`pick`] intersects a world ray with
//! each control's shape bounds (a box control's oriented box, every other shape's sphere) and
//! returns the hits nearest first; [`pick_control`] applies the selection rule: the nearest hit,
//! or with pick-through the hit behind the selected control (repeating cycles back to the
//! nearest).
//!
//! A viewport drag reuses the panel's drag: [`drag_along_ray`] moves a translating control on the
//! plane through its start position facing the camera, and [`begin_turn`] / [`turn_to`] turn an
//! FK control from its start rotation; [`super::end_drag`] pushes the one undo entry on release.
//! The selection, the tool's on/off and the placement are view state, never on the undo stack.
//!
//! Ray tests are the textbook slab method for the box and the quadratic for the sphere.

use regia_animation::rig_graph::{CompiledBinding, ControlShape};
use regia_core::math::{Mat4, Quat, Vec3};
use regia_ecs::prelude::*;

use super::{RigDrag, RigGraphEditor, editor_mut};

/// The level-viewport posing tool's view state (not on the undo stack).
#[derive(Clone, Debug, PartialEq)]
pub struct ViewportPosing {
    /// Whether the Rig Graph tool is active in the level viewport (controls draw and pick).
    pub active: bool,
    /// Rig space to level space: where the preview rig stands.
    pub rig_to_world: Mat4,
    /// The pointer gesture in progress ([`super::gesture`]), if any.
    pub gesture: Option<super::gesture::Gesture>,
}

impl Default for ViewportPosing {
    fn default() -> Self {
        Self {
            active: false,
            rig_to_world: Mat4::IDENTITY,
            gesture: None,
        }
    }
}

/// The transform handle a selected control shows (spec 104 § 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GizmoHandle {
    /// Translate: an IK effector in IK mode, or a pole.
    Translate,
    /// Rotate: an FK control.
    Rotate,
    /// Both: an FK control whose binding may also move its joint (a skeleton root).
    Both,
}

impl GizmoHandle {
    /// The handle's lowercase name in agent results.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Translate => "translate",
            Self::Rotate => "rotate",
            Self::Both => "both",
        }
    }
}

/// One control as a level-viewport gizmo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlGizmo {
    /// The control's index in the document.
    pub control: usize,
    /// Its world position (level space).
    pub position: Vec3,
    /// Its world rotation (level space).
    pub rotation: Quat,
    /// Its draw shape.
    pub shape: ControlShape,
    /// The pick bounds' half size, meters in level space: a box's half edge, every other
    /// shape's sphere radius.
    pub half_size: f32,
    /// The handle it shows when selected.
    pub handle: GizmoHandle,
    /// Whether it is the selected control.
    pub selected: bool,
    /// Whether it is the selected control's mirror partner (drawn tinted).
    pub partner: bool,
}

/// One ray hit on a control's pick bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GizmoHit {
    /// The control's index in the document.
    pub control: usize,
    /// Distance along the ray to the bounds' entry (0 when the ray starts inside), level units.
    pub distance: f32,
}

/// The largest scale factor of `m`'s upper 3×3 (how much a rig-space meter grows in the level).
fn max_scale(m: &Mat4) -> f32 {
    m.x_axis
        .truncate()
        .length()
        .max(m.y_axis.truncate().length())
        .max(m.z_axis.truncate().length())
}

/// Every visible control (not hidden by its Show box) of the open, compiling document as a gizmo,
/// in document order, written into `out` (cleared first). Empty when nothing is open or the rig
/// does not compile. One forward-kinematics pass for all controls.
pub fn gizmos(editor: &RigGraphEditor, out: &mut Vec<ControlGizmo>) {
    let _span = tracing::info_span!("riggraph_gizmos").entered();
    out.clear();
    let (Some(doc), Some(compiled)) = (editor.doc.as_ref(), editor.compiled()) else {
        return;
    };
    let mut worlds = Vec::with_capacity(compiled.controls().len());
    compiled.controls_world(&editor.pose, &mut worlds);
    let place = editor.viewport.rig_to_world;
    let (_, place_rotation, _) = place.to_scale_rotation_translation();
    let grow = max_scale(&place);
    let partner = editor
        .selected
        .and_then(|s| compiled.controls().get(s)?.partner)
        .filter(|p| Some(*p) != editor.selected);
    for (i, (control, compiled_control)) in doc.controls.iter().zip(compiled.controls()).enumerate() {
        if editor.ui.is_hidden(i) {
            continue;
        }
        let Some(&(rig_position, rig_rotation)) = worlds.get(i) else {
            continue;
        };
        let targeted = matches!(
            compiled_control.binding,
            CompiledBinding::IkEffector { .. } | CompiledBinding::IkPole { .. }
        );
        let rig_position = match editor.targets.get(i) {
            Some(Some(target)) if targeted => *target,
            _ => rig_position,
        };
        let handle = if editor.translates(i) {
            GizmoHandle::Translate
        } else if matches!(
            compiled_control.binding,
            CompiledBinding::Fk { translate: true, .. }
        ) {
            GizmoHandle::Both
        } else {
            GizmoHandle::Rotate
        };
        let half = match control.shape {
            // An arrow runs one size from its base; its sphere covers it from the base.
            ControlShape::Arrow => control.size,
            _ => control.size * 0.5,
        };
        out.push(ControlGizmo {
            control: i,
            position: place.transform_point3(rig_position),
            rotation: (place_rotation * rig_rotation).normalize(),
            shape: control.shape,
            half_size: (half * grow).max(0.0),
            handle,
            selected: editor.selected == Some(i),
            partner: partner == Some(i),
        });
    }
}

/// The entry distance of the ray `origin + t·direction` (`direction` unit length) into the
/// sphere at `center` of `radius`, or `None` on a miss or a sphere behind the ray.
fn ray_sphere(origin: Vec3, direction: Vec3, center: Vec3, radius: f32) -> Option<f32> {
    let to = origin - center;
    let b = to.dot(direction);
    let c = to.length_squared() - radius * radius;
    let disc = b * b - c;
    if disc < 0.0 {
        return None;
    }
    let root = disc.sqrt();
    let (near, far) = (-b - root, -b + root);
    if far < 0.0 {
        return None;
    }
    Some(near.max(0.0))
}

/// The entry distance of the ray into the box of half edge `half` centered at `center` and
/// turned by `rotation` (the slab method in the box's frame), or `None` on a miss.
fn ray_box(origin: Vec3, direction: Vec3, center: Vec3, rotation: Quat, half: f32) -> Option<f32> {
    let inverse = rotation.inverse();
    let o = inverse * (origin - center);
    let d = inverse * direction;
    let (mut near, mut far) = (f32::NEG_INFINITY, f32::INFINITY);
    for axis in 0..3 {
        let (oa, da) = (o[axis], d[axis]);
        if da.abs() <= f32::EPSILON {
            if oa.abs() > half {
                return None;
            }
            continue;
        }
        let (t0, t1) = ((-half - oa) / da, (half - oa) / da);
        near = near.max(t0.min(t1));
        far = far.min(t0.max(t1));
        if near > far {
            return None;
        }
    }
    if far < 0.0 {
        return None;
    }
    Some(near.max(0.0))
}

/// The controls the world ray from `origin` along `direction` meets, nearest first (ties by
/// document order). Empty for a zero or non-finite direction.
#[must_use]
pub fn pick(editor: &RigGraphEditor, origin: Vec3, direction: Vec3) -> Vec<GizmoHit> {
    pick_sized(editor, origin, direction, &|_| 0.0)
}

/// [`pick`] with each control's pick half size at least `min_half(position)` (level units at the
/// gizmo's level position): the viewport passes the size a few pixels cover at that depth, the
/// same floor it draws with, so a control far from the camera stays as pickable as it is visible.
#[must_use]
pub fn pick_sized(
    editor: &RigGraphEditor,
    origin: Vec3,
    direction: Vec3,
    min_half: &dyn Fn(Vec3) -> f32,
) -> Vec<GizmoHit> {
    let direction = direction.normalize_or_zero();
    if direction == Vec3::ZERO || !origin.is_finite() {
        return Vec::new();
    }
    let mut list = Vec::new();
    gizmos(editor, &mut list);
    let mut hits: Vec<GizmoHit> = list
        .iter()
        .filter_map(|g| {
            let half = g.half_size.max(min_half(g.position));
            let distance = match g.shape {
                ControlShape::Box => ray_box(origin, direction, g.position, g.rotation, half),
                _ => ray_sphere(origin, direction, g.position, half),
            }?;
            Some(GizmoHit {
                control: g.control,
                distance,
            })
        })
        .collect();
    hits.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.control.cmp(&b.control)));
    hits
}

/// The control a click picks from `hits` (nearest first): the nearest, or with `through` the
/// one behind the `selected` control (the nearest again after the farthest, or when the
/// selection was not hit).
#[must_use]
pub fn pick_control(hits: &[GizmoHit], selected: Option<usize>, through: bool) -> Option<usize> {
    let first = hits.first()?.control;
    if !through {
        return Some(first);
    }
    let at = selected.and_then(|s| hits.iter().position(|h| h.control == s));
    Some(at.and_then(|k| hits.get(k + 1)).map_or(first, |h| h.control))
}

/// Picks with the world ray and selects the result (view state: no undo entry). Returns the hits
/// and the selection; a miss leaves the selection as it was.
pub fn pick_and_select(
    world: &mut World,
    origin: Vec3,
    direction: Vec3,
    through: bool,
) -> (Vec<GizmoHit>, Option<usize>) {
    let mut editor = editor_mut(world);
    let hits = pick(&editor, origin, direction);
    if let Some(control) = pick_control(&hits, editor.selected, through) {
        editor.selected = Some(control);
    }
    let selected = editor.selected;
    (hits, selected)
}

/// The point where the ray `origin + t·direction` meets the plane through `point` with normal
/// `normal`, for `t >= 0`; `None` when the ray is parallel to the plane or points away.
#[must_use]
pub fn ray_plane(origin: Vec3, direction: Vec3, point: Vec3, normal: Vec3) -> Option<Vec3> {
    let denom = normal.dot(direction);
    if denom.abs() <= 1e-6 {
        return None;
    }
    let t = normal.dot(point - origin) / denom;
    (t >= 0.0 && t.is_finite()).then(|| origin + direction * t)
}

/// Moves the dragged control (a drag begun with [`super::begin_drag`]) to where the world ray
/// meets the plane through the drag's start position facing `view_normal` (the camera's
/// forward), and solves once from the drag's start. Returns whether the ray met the plane.
pub fn drag_along_ray(world: &mut World, origin: Vec3, direction: Vec3, view_normal: Vec3) -> bool {
    let mut editor = editor_mut(world);
    let Some(start) = editor.drag.as_ref().map(|d| d.start) else {
        return false;
    };
    let place = editor.viewport.rig_to_world;
    let inverse = place.inverse();
    if !inverse.is_finite() {
        return false;
    }
    let Some(hit) = ray_plane(
        origin,
        direction.normalize_or_zero(),
        place.transform_point3(start),
        view_normal.normalize_or_zero(),
    ) else {
        return false;
    };
    editor.drag_to(inverse.transform_point3(hit));
    true
}

/// Starts a rotate drag of FK control `control` (the rotate handle); `false` when nothing is
/// open, the rig does not compile, or the control translates instead.
pub fn begin_turn(world: &mut World, control: usize) -> bool {
    let mut editor = editor_mut(world);
    if editor.translates(control) {
        return false;
    }
    let (Some(before), Some(start)) = (editor.snapshot(), editor.widget_position(control)) else {
        return false;
    };
    if editor
        .compiled()
        .is_none_or(|c| c.controls().get(control).is_none())
    {
        return false;
    }
    editor.selected = Some(control);
    editor.drag = Some(RigDrag {
        control,
        before,
        start,
    });
    true
}

/// Turns the control of a rotate drag by `turn` (rig space) from the rotation it had when the
/// drag began, and solves once from the drag's start pose (a solve per pointer move).
pub fn turn_to(world: &mut World, turn: Quat) {
    let mut guard = editor_mut(world);
    let editor = &mut *guard;
    let Some(drag) = editor.drag.as_ref() else {
        return;
    };
    let (control, start) = (drag.control, drag.start);
    editor.pose.clone_from(&drag.before.pose);
    editor.targets.clone_from(&drag.before.targets);
    let Some(input) = editor.input(control, start, Some(turn.normalize())) else {
        return;
    };
    let inputs = regia_animation::rig_graph::RigInputs {
        controls: vec![input],
        mirror_follow: editor.mirror_follow,
    };
    editor.solve(&inputs);
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn ray_tests_hit_enter_and_miss() {
        let o = Vec3::new(0.0, 0.0, 5.0);
        let d = Vec3::NEG_Z;
        assert_eq!(ray_sphere(o, d, Vec3::ZERO, 1.0), Some(4.0));
        assert_eq!(ray_sphere(o, d, Vec3::new(2.0, 0.0, 0.0), 1.0), None);
        assert_eq!(ray_sphere(o, Vec3::Z, Vec3::ZERO, 1.0), None, "behind the ray");
        assert_eq!(
            ray_sphere(Vec3::ZERO, d, Vec3::ZERO, 1.0),
            Some(0.0),
            "from inside"
        );
        assert_eq!(ray_box(o, d, Vec3::ZERO, Quat::IDENTITY, 0.5), Some(4.5));
        // Turned 45° about Y, the box's corner faces the ray: entry at 5 − √2·0.5.
        let turned = ray_box(
            o,
            d,
            Vec3::ZERO,
            Quat::from_rotation_y(std::f32::consts::FRAC_PI_4),
            0.5,
        )
        .expect("hit");
        assert!((turned - (5.0 - std::f32::consts::SQRT_2 * 0.5)).abs() < 1e-5);
        assert_eq!(ray_box(o, d, Vec3::new(0.0, 0.6, 0.0), Quat::IDENTITY, 0.5), None);
        assert_eq!(ray_plane(o, d, Vec3::ZERO, Vec3::Z), Some(Vec3::ZERO));
        assert_eq!(ray_plane(o, Vec3::X, Vec3::ZERO, Vec3::Z), None, "parallel");
    }

    #[test]
    fn pick_through_cycles_behind_the_selection() {
        let hits = [
            GizmoHit {
                control: 4,
                distance: 1.0,
            },
            GizmoHit {
                control: 2,
                distance: 2.0,
            },
            GizmoHit {
                control: 7,
                distance: 3.0,
            },
        ];
        assert_eq!(pick_control(&hits, Some(7), false), Some(4), "nearest wins");
        assert_eq!(pick_control(&hits, None, true), Some(4));
        assert_eq!(pick_control(&hits, Some(4), true), Some(2));
        assert_eq!(pick_control(&hits, Some(2), true), Some(7));
        assert_eq!(
            pick_control(&hits, Some(7), true),
            Some(4),
            "wraps to the nearest"
        );
        assert_eq!(pick_control(&hits, Some(9), true), Some(4), "selection not hit");
        assert_eq!(pick_control(&[], Some(4), true), None);
    }
}
