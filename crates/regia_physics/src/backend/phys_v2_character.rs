// SPDX-License-Identifier: MPL-2.0
//! Kinematic character sweep for `phys_v2` (ADR-15738).
//!
//! `move_character`, `move_anchored_character` and `capsule_has_headroom` run here directly over
//! [`CoreQueryIndex`], the lazy core `AabbTree` index every other `phys_v2` query uses, so a move
//! never materializes rapier's body, collider or broad-phase views and allocates no traversal
//! scratch. Candidates are ordered by time of impact and then by collider handle, so the result
//! does not depend on the tree layout.

use std::cell::RefCell;

use rapier3d::dynamics::{LockedAxes, RigidBodyHandle};
use rapier3d::geometry::{ColliderHandle, ShapeType};
use rapier3d::math::{Pose, Vector};
use rapier3d::parry::query::{ShapeCastHit, ShapeCastOptions, ShapeCastStatus};
use rapier3d::parry::shape::Capsule;
use regia_core::math::det::{quat_mul, quat_rotate};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_phys_core::aabb_tree::BoxCastInput;

use super::phys_v2::{V2State, ckey, enqueue_apply_impulse, pose_point};
use super::phys_v2_query::{
    CoreQueryIndex, core_vec, finite_tree_distance, rapier_aabb_to_core, with_query_index_state,
};
use super::phys_v2_store::{OwnColliderRecord, OwnStore};
use crate::character::{CharacterMove, ground_point_velocity, ground_yaw};
use crate::components::CharacterBody;
use crate::convert::{from_rapier_vec3, to_rapier_pose, to_rapier_vec3};
use crate::world::PhysicsWorld;

/// How far outside the skin width a sweep over kinematic ground starts (metres).
const KINEMATIC_SKIN_MARGIN: f32 = 1.0e-3;

/// How far beyond its skin width the ground may be for a character to count as standing on it when
/// a move starts (meters). Only a standing character is snapped down to the ground; one farther up
/// is falling and lands when its move reaches the floor.
const GROUND_REACH: f32 = 0.05;

/// Below this squared length (metres squared) a platform's motion in one move counts as none.
const CARRY_EPSILON_SQ: f32 = 1.0e-12;

/// Relative velocity tolerance for bodies moving together with a kinematic deck.
const MOVES_WITH_GROUND_FRACTION: f32 = 1.0e-3;

/// Maximum collide-and-slide iterations per character sweep.
const MAX_SLIDE_ITERATIONS: usize = 12;

/// Maximum depenetration passes before sweeping a capsule.
const MAX_DEPENETRATION_PASSES: usize = 4;

/// Default maximum walkable climb angle (45 deg) used when a non-finite angle is passed.
const DEFAULT_CLIMB_ANGLE: f32 = core::f32::consts::FRAC_PI_4;

/// Default minimum slide angle (30 deg) used when a non-finite angle is passed.
const DEFAULT_SLIDE_ANGLE: f32 = core::f32::consts::FRAC_PI_6;

#[inline]
fn safe_slope_cos(angle: f32, fallback_rad: f32) -> f32 {
    let rad = if angle.is_finite() { angle } else { fallback_rad };
    regia_core::math::det_cos(rad).clamp(-1.0, 1.0)
}

#[inline]
fn safe_non_neg(v: f32) -> f32 {
    if v.is_finite() { v.max(0.0) } else { 0.0 }
}

/// Grazing normal dot threshold below which a zero-TOI contact blocks motion when
/// `stop_at_penetration` is `false`.
const GRAZING_BLOCK_DOT: f32 = -1.0e-4;

/// Distance past `target_distance` at which a cast that starts there counts as already in reach.
const PROXIMITY_SLACK: f32 = 1.0e-4;

/// Most distance queries one walked cast may take.
const ADVANCE_MAX_QUERIES: usize = 8;

/// Smallest gap at which a walked cast takes the library's closest-point query at its word
/// (meters). The query is a GJK iteration in `f32`: measured between a capsule and a deck 16 m
/// wide, its distance is within a tenth of a millimeter at a gap of 2 cm, and up to a millimeter
/// off at gaps under 3 mm and for a pair that touches or overlaps.
const WALK_STANDOFF: f32 = 2.0e-2;

/// Gap over the standoff at which a walked cast stops stepping (meters).
const WALK_TOLERANCE: f32 = 1.0e-4;

/// Largest difference between the measured gap at a library hit's pose and the target distance
/// (meters): a twentieth of the default skin width.
const CAST_CHECK_TOLERANCE: f32 = 1.0e-3;

/// Smallest cosine between a library hit's normal and the measured direction at its pose.
const CAST_CHECK_NORMAL_COS: f32 = 0.9;

/// Farthest a walked cast extrapolates to its hit against a composite collider, whose other
/// parts the nearest part's gap says nothing about (meters of travel).
const COMPOSITE_FINISH_TRAVEL: f32 = 2.0e-3;

/// One contact encountered during a character sweep.
#[derive(Clone, Copy, Debug)]
struct CharacterHit {
    handle: ColliderHandle,
    witness: Vec3,
    normal: Vec3,
    translation_remaining: Vec3,
}

/// Reusable collision buffers for `phys_v2` character sweeps (zero per-move scratch allocations).
struct V2MoveScratch {
    collisions: Vec<CharacterHit>,
    stair: Vec<CharacterHit>,
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static V2_MOVE_SCRATCH: RefCell<V2MoveScratch> = const {
        RefCell::new(V2MoveScratch {
            collisions: Vec::new(),
            stair: Vec::new(),
        })
    };
}

/// One shape-cast hit against a solid facade collider.
#[derive(Clone, Copy, Debug)]
struct SolidCastHit {
    handle: ColliderHandle,
    toi: f32,
    witness: Vec3,
    normal: Vec3,
}

/// Borrowed snapshot of the synchronized query index and untracked facade collider store.
#[derive(Clone, Copy)]
struct IndexWorld<'a> {
    physics: &'a PhysicsWorld,
    state: &'a V2State,
    index: &'a CoreQueryIndex,
    colliders: &'a OwnStore,
}

/// Deterministic slope cosines and ground threshold derived from character settings.
#[derive(Clone, Copy)]
struct SlopeThresholds {
    cos_climb: f32,
    cos_slide: f32,
    ground_up: f32,
}

/// Per-collider predicate passed to solid character casts.
type ColliderPredicate<'a> = &'a dyn Fn(ColliderHandle, &OwnColliderRecord) -> bool;

/// Optional body exclusion and per-collider predicate for character casts.
#[derive(Clone, Copy)]
struct SolidFilter<'a> {
    exclude_body: Option<RigidBodyHandle>,
    allow: Option<ColliderPredicate<'a>>,
}

/// Options for a single Index-backed solid shape cast.
#[derive(Clone, Copy)]
struct SolidCastOpts<'a> {
    dir: Vec3,
    max_toi: f32,
    target_distance: f32,
    stop_at_penetration: bool,
    filter: SolidFilter<'a>,
}

/// Parameters controlling [`slide_shape_indexed`].
#[derive(Clone, Copy)]
struct SlideParams {
    offset: f32,
    slide: bool,
    cos_climb: f32,
    cos_slide: f32,
    ground_up: f32,
    snap_to_ground: f32,
    was_grounded: bool,
    controller_dt: f32,
}

/// Result of [`slide_shape_indexed`].
#[derive(Clone, Copy, Debug)]
struct SlideOutcome {
    translation: Vec3,
    grounded: bool,
    sliding: bool,
}

/// Inputs for [`move_character_v2`] and [`move_anchored_character_v2`].
pub(crate) struct CharacterSweepInput<'a> {
    pub(crate) settings: &'a CharacterBody,
    pub(crate) radius: f32,
    pub(crate) half_height: f32,
    pub(crate) pose: (Vec3, Quat),
    pub(crate) desired_translation: Vec3,
    pub(crate) max_slope_climb_angle: f32,
    pub(crate) step_height: f32,
    pub(crate) snap_to_ground: f32,
    pub(crate) exclude_body: Option<RigidBodyHandle>,
    pub(crate) dt: f32,
    pub(crate) carry_dt: f32,
    pub(crate) carried_by_ground: bool,
    /// Bodies that block and carry like any other but get no push impulse.
    pub(crate) unpushed: &'a [crate::components::BodyHandle],
}

/// Inputs for [`step_over_stair_v2`].
pub(crate) struct StairSweepInput {
    pub(crate) horizontal: Vec3,
    pub(crate) blocked_advance: f32,
    pub(crate) step_height: f32,
    pub(crate) min_width: f32,
    pub(crate) offset: f32,
    pub(crate) slide: bool,
    pub(crate) max_slope_climb_angle: f32,
    pub(crate) min_slope_slide_angle: f32,
    pub(crate) ground_up: f32,
    pub(crate) dt: f32,
    pub(crate) exclude_body: Option<RigidBodyHandle>,
}

/// Index-backed `move_character` / `move_anchored_character` for `phys_v2`.
pub(crate) fn move_character_v2(world: &mut PhysicsWorld, input: CharacterSweepInput<'_>) -> CharacterMove {
    V2_MOVE_SCRATCH.with(|slot| {
        let mut scratch = slot.borrow_mut();
        sweep_character_v2(world, &input, input.pose.0, &mut scratch)
    })
}

/// Index-backed `capsule_has_headroom` for `phys_v2`.
pub(crate) fn capsule_has_headroom_v2(
    world: &PhysicsWorld,
    radius: f32,
    half_height: f32,
    center: Vec3,
    rise: f32,
    offset: f32,
    exclude_body: Option<RigidBodyHandle>,
) -> bool {
    if rise.is_nan() || rise <= 0.0 {
        return true;
    }
    let capsule = Capsule::new_y(half_height.max(0.0), radius);
    let pose = to_rapier_pose(center, Quat::IDENTITY);
    with_query_index_state(world, |state, index, colliders| {
        let bw = IndexWorld {
            physics: world,
            state,
            index,
            colliders,
        };
        cast_solid_shape_indexed(
            bw,
            &capsule,
            &pose,
            SolidCastOpts {
                dir: Vec3::Y,
                max_toi: rise + offset.max(0.0),
                target_distance: 0.0,
                stop_at_penetration: false,
                filter: SolidFilter {
                    exclude_body,
                    allow: None,
                },
            },
        )
        .is_none()
    })
}

/// Index-backed `step_over_stair` for `phys_v2` (used both by [`move_character_v2`] and directly by
/// unit tests).
#[cfg(test)]
pub(crate) fn step_over_stair_v2(
    world: &PhysicsWorld,
    shape: &dyn rapier3d::geometry::Shape,
    start: &Pose,
    step: StairSweepInput,
    out_hits: &mut Vec<(ColliderHandle, Vec3, Vec3)>,
) -> Option<Vec3> {
    out_hits.clear();
    V2_MOVE_SCRATCH.with(|slot| {
        let mut scratch = slot.borrow_mut();
        let result = with_query_index_state(world, |state, index, colliders| {
            let bw = IndexWorld {
                physics: world,
                state,
                index,
                colliders,
            };
            step_over_stair_inner(bw, shape, start, &step, &mut scratch.stair)
        });
        if result.is_some() {
            for hit in &scratch.stair {
                out_hits.push((hit.handle, hit.witness, hit.normal));
            }
        }
        result
    })
}

#[inline]
fn collider_is_dynamic_core(
    physics: &PhysicsWorld,
    state: &V2State,
    colliders: &OwnStore,
    handle: ColliderHandle,
) -> bool {
    colliders
        .collider(handle)
        .and_then(|co| co.parent)
        .is_some_and(|parent| state.is_body_dynamic_or_untracked(physics, parent))
}

#[inline]
fn collider_is_kinematic_core(
    physics: &PhysicsWorld,
    state: &V2State,
    colliders: &OwnStore,
    handle: ColliderHandle,
) -> bool {
    colliders
        .collider(handle)
        .and_then(|co| co.parent)
        .is_some_and(|parent| state.is_body_kinematic_or_untracked(physics, parent))
}

fn body_point_velocity_core(
    physics: &PhysicsWorld,
    state: &V2State,
    parent: RigidBodyHandle,
    point: Vec3,
) -> Vec3 {
    if !physics.bodies.has_pending_change_for(parent)
        && let Some(vel) = state.body_point_velocity(parent, point)
    {
        return vel;
    }
    if let Some(vel) = physics.bodies.with_existing_compat(|store| {
        let body = store.set.get(parent)?;
        let linvel = from_rapier_vec3(body.linvel());
        let angvel = from_rapier_vec3(body.angvel());
        let com = from_rapier_vec3(body.center_of_mass());
        Some(linvel + angvel.cross(point - com))
    }) {
        return vel.unwrap_or(Vec3::ZERO);
    }
    state.body_point_velocity(parent, point).unwrap_or(Vec3::ZERO)
}

fn collider_point_velocity_core(
    physics: &PhysicsWorld,
    state: &V2State,
    colliders: &OwnStore,
    handle: ColliderHandle,
    point: Vec3,
) -> Vec3 {
    let Some(parent) = colliders.collider(handle).and_then(|co| co.parent) else {
        return Vec3::ZERO;
    };
    body_point_velocity_core(physics, state, parent, point)
}

/// The gap between one collider and a character shape at one pose.
#[derive(Debug, Clone, Copy)]
struct Gap {
    /// The distance between the two; negative for an overlap.
    dist: f32,
    /// The unit world-space direction from the collider to the shape.
    normal: Vec3,
    /// The world-space point of the collider nearest the shape.
    point: Vec3,
}

/// The parameter in `[0, 1]` of the point of the segment from `a` to `b` nearest a box centered
/// on the origin with half extents `h`.
///
/// The squared distance from a point to the box is the sum over the axes of its squared excess
/// `max(|p| - h, 0)`. Along the segment that sum is convex, and its derivative is continuous,
/// nondecreasing, and linear between the parameters where the segment crosses a face plane. The
/// nearest point is where the derivative crosses zero: the crossings are walked in order and
/// the linear piece that holds the zero is solved.
fn segment_box_nearest_param(a: Vector, b: Vector, h: Vector) -> f32 {
    let (a, b, h) = (a.to_array(), b.to_array(), h.to_array());
    let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    // Half the derivative of the squared distance at parameter `t`.
    let slope = |t: f32| -> f32 {
        let mut sum = 0.0_f32;
        for axis in 0..3 {
            let p = a[axis] + d[axis] * t;
            let excess = p.abs() - h[axis];
            if excess > 0.0 {
                sum += if p < 0.0 {
                    -excess * d[axis]
                } else {
                    excess * d[axis]
                };
            }
        }
        sum
    };
    // The face-plane crossings inside the segment, in ascending order, then the far end.
    let mut cuts = [1.0_f32; 7];
    let mut count = 0;
    for axis in 0..3 {
        if d[axis] == 0.0 {
            continue;
        }
        for plane in [-h[axis], h[axis]] {
            let t = (plane - a[axis]) / d[axis];
            if t > 0.0 && t < 1.0 {
                let mut at = count;
                while at > 0 && cuts[at - 1] > t {
                    cuts[at] = cuts[at - 1];
                    at -= 1;
                }
                cuts[at] = t;
                count += 1;
            }
        }
    }
    let mut lo = 0.0_f32;
    let mut slope_lo = slope(lo);
    if slope_lo >= 0.0 {
        return lo;
    }
    for &hi in &cuts[..=count] {
        let slope_hi = slope(hi);
        if slope_hi >= 0.0 {
            return lo + (hi - lo) * (slope_lo / (slope_lo - slope_hi));
        }
        lo = hi;
        slope_lo = slope_hi;
    }
    1.0
}

/// The gap between a cuboid collider and a capsule or ball, in closed form; `None` for any other
/// pair.
///
/// The shape's axis (a ball's center) is taken into the cuboid's frame, where the nearest point
/// of the axis to the box and the offset between the two come from per-axis differences. The
/// library's closest-point query and shape cast are GJK iterations that compare squared
/// distances of support points: in `f32`, over a cuboid tens of meters wide, those cannot
/// resolve a gap of centimeters, and their answers are off by the gap itself. This form has no
/// such limit.
///
/// An axis that touches or enters the cuboid has no nearest direction: the normal is zero and
/// the distance is the overlap of at least one radius.
fn round_shape_cuboid_gap(
    co_pose: &Pose,
    co_shape: &dyn rapier3d::geometry::Shape,
    pose: &Pose,
    shape: &dyn rapier3d::geometry::Shape,
) -> Option<Gap> {
    let cuboid = co_shape.as_cuboid()?;
    let (a, b, radius) = if let Some(capsule) = shape.as_capsule() {
        (capsule.segment.a, capsule.segment.b, capsule.radius)
    } else {
        let ball = shape.as_ball()?;
        (Vector::ZERO, Vector::ZERO, ball.radius)
    };
    let into_cuboid = co_pose.rotation.conjugate();
    let local = |p: Vector| quat_rotate(into_cuboid, pose_point(pose, p) - co_pose.translation);
    let (a, b) = (local(a), local(b));
    let h = cuboid.half_extents;
    let on_axis = a + (b - a) * segment_box_nearest_param(a, b, h);
    let on_box = on_axis.clamp(-h, h);
    let offset = on_axis - on_box;
    Some(Gap {
        dist: offset.length() - radius,
        normal: from_rapier_vec3(quat_rotate(co_pose.rotation, offset.normalize_or_zero())),
        point: from_rapier_vec3(pose_point(co_pose, on_box)),
    })
}

/// Measures the gap between a collider and a character shape: in closed form where
/// [`round_shape_cuboid_gap`] has one (the flag is then `true`), else by the library's
/// closest-point query. `Ok(None)` is a gap over `prediction`; `Err` is a pair neither measures.
fn measure_gap(
    co_pose: &Pose,
    co_shape: &dyn rapier3d::geometry::Shape,
    pose: &Pose,
    shape: &dyn rapier3d::geometry::Shape,
    prediction: f32,
) -> Result<Option<(Gap, bool)>, ()> {
    if let Some(gap) = round_shape_cuboid_gap(co_pose, co_shape, pose, shape)
        && gap.normal != Vec3::ZERO
    {
        return Ok((gap.dist <= prediction).then_some((gap, true)));
    }
    // The query answers in world space.
    match rapier3d::parry::query::contact(co_pose, co_shape, pose, shape, prediction) {
        Ok(Some(contact)) => {
            if !contact.dist.is_finite() || contact.dist > prediction {
                return Ok(None);
            }
            let normal = from_rapier_vec3(contact.normal1).normalize_or_zero();
            if normal == Vec3::ZERO {
                return Err(());
            }
            let gap = Gap {
                dist: contact.dist,
                normal,
                point: from_rapier_vec3(contact.point1),
            };
            Ok(Some((gap, false)))
        }
        Ok(None) => Ok(None),
        Err(_) => Err(()),
    }
}

/// What a cast walked by gap measurements found.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Walked {
    /// The time of impact, with the world-space normal and witness point on the collider.
    Hit(f32, Vec3, Vec3),
    /// The cast does not reach the collider.
    Miss,
    /// The walk cannot tell: nothing measures the pair's gap, the measurements ran out, or the
    /// nearest part of a composite collider is not a part the cast closes on.
    Undecided,
}

/// Walks a cast by gap measurements (conservative advancement). It decides the casts the
/// library's shape cast has no trustworthy answer for ([`cast_against_collider`]).
///
/// Under a translation the gap between two convex shapes is a convex function of the travel, so
/// a step of `gap / closing speed` never passes the first touch, and a gap that is not closing
/// never closes later. Against a composite collider the gap is only 1-Lipschitz in the travel:
/// the step is the gap itself, and a nearest part the cast does not close on leaves the walk
/// undecided, because another part can lie ahead.
///
/// With a closed-form gap ([`measure_gap`]) the walk steps to the pose whose gap is
/// `target_distance`. With the library's closest-point query it steps toward the pose whose gap
/// is `target_distance` or [`WALK_STANDOFF`], whichever is larger, because that query loses its
/// accuracy as the gap closes, and covers the rest on the tangent line of the gap there. The
/// tangent line is a lower bound of a convex gap: the time it gives is the first touch for a
/// flat face, and earlier by the curvature of the gap over that last stretch otherwise, never
/// later. A cast that starts nearer than the standoff is answered from the query at its start
/// pose, with the query's error there.
///
/// A cast that starts within [`PROXIMITY_SLACK`] of a positive `target_distance` reports a hit
/// at time zero whatever its direction; the caller filters grazing touches.
fn advance_to_contact(
    co_pose: &Pose,
    co_shape: &dyn rapier3d::geometry::Shape,
    pose: &Pose,
    shape: &dyn rapier3d::geometry::Shape,
    opts: &SolidCastOpts<'_>,
    max_toi: f32,
    composite: bool,
) -> Walked {
    let speed = opts.dir.length();
    let dir_norm = opts.dir / speed;
    let velocity = to_rapier_vec3(opts.dir);
    let target = opts.target_distance.max(0.0);
    let unreached = if composite {
        Walked::Undecided
    } else {
        Walked::Miss
    };
    let mut toi = 0.0_f32;
    for _ in 0..ADVANCE_MAX_QUERIES {
        let reach = (max_toi - toi) * speed;
        let prediction = (target + reach + PROXIMITY_SLACK).min(f32::MAX);
        let moved = Pose::from_parts(pose.translation + velocity * toi, pose.rotation);
        let (gap, exact) = match measure_gap(co_pose, co_shape, &moved, shape, prediction) {
            Ok(Some(measured)) => measured,
            Ok(None) => return Walked::Miss,
            Err(()) => return Walked::Undecided,
        };
        if toi == 0.0 && opts.target_distance > 0.0 && gap.dist <= opts.target_distance + PROXIMITY_SLACK {
            return Walked::Hit(0.0, gap.normal, gap.point);
        }
        // The gap closes at `closing` per unit of travel.
        let closing = -dir_norm.dot(gap.normal);
        if closing <= -GRAZING_BLOCK_DOT {
            return unreached;
        }
        let standoff = if exact { target } else { target.max(WALK_STANDOFF) };
        if gap.dist <= standoff + WALK_TOLERANCE {
            let drop = (gap.dist - target).max(0.0);
            let rest = drop / closing;
            let hit_toi = toi + rest / speed;
            return if composite && (rest > COMPOSITE_FINISH_TRAVEL || hit_toi > max_toi) {
                Walked::Undecided
            } else if hit_toi <= max_toi {
                // The witness rides the tangent plane with the shape over the last stretch.
                Walked::Hit(
                    hit_toi,
                    gap.normal,
                    gap.point + dir_norm * rest + gap.normal * drop,
                )
            } else {
                Walked::Miss
            };
        }
        let lead = gap.dist - standoff;
        let step = if composite { lead } else { lead / closing };
        toi += step / speed;
        if toi.is_nan() || toi > max_toi {
            return Walked::Miss;
        }
    }
    Walked::Undecided
}

/// Whether the closed-form gap agrees with a library cast hit at `toi` with the world-space
/// `normal`.
///
/// At the hit's pose the gap between the shapes is `target_distance` and its direction is the
/// hit's normal. The hit agrees when [`round_shape_cuboid_gap`] measures that gap within
/// [`CAST_CHECK_TOLERANCE`] and that direction within [`CAST_CHECK_NORMAL_COS`]: bounds that
/// turn down a hit wrong by a millimeter or by tens of degrees, and keep every hit the library
/// merely rounds differently. A pair without a closed-form gap agrees unchecked.
fn hit_agrees_with_distance(
    co_pose: &Pose,
    co_shape: &dyn rapier3d::geometry::Shape,
    pose: &Pose,
    shape: &dyn rapier3d::geometry::Shape,
    opts: &SolidCastOpts<'_>,
    (toi, normal): (f32, Vec3),
) -> bool {
    let target = opts.target_distance;
    if target.is_nan() {
        return true;
    }
    let moved = Pose::from_parts(pose.translation + to_rapier_vec3(opts.dir) * toi, pose.rotation);
    let Some(gap) = round_shape_cuboid_gap(co_pose, co_shape, &moved, shape) else {
        return true;
    };
    (gap.dist - target.max(0.0)).abs() <= CAST_CHECK_TOLERANCE
        && gap.normal.dot(normal) >= CAST_CHECK_NORMAL_COS
}

/// One collider's answer to a solid cast: the time of impact with the world-space normal and
/// witness point on the collider, or `None` when the cast does not reach it within `max_toi`.
///
/// The library is always asked with `stop_at_penetration: true` first so a shape already within
/// `target_distance` still blocks motion directed into it; grazing and separating zero-TOI
/// touches are filtered here, with a composite-shape retry for trimeshes and heightfields.
///
/// The library's support-map cast is a GJK ray cast. Over a collider whose support points lie
/// far from the contact (a capsule over a deck many meters wide) it can end without a hit, or
/// with a hit whose time and normal are both wrong. A hit on a pair with a closed-form gap is
/// therefore kept only when that gap agrees with it ([`hit_agrees_with_distance`]); a hit on
/// any other pair is kept as the library gives it. A hit that fails the check, and every miss,
/// goes to [`advance_to_contact`], and the library's answer stands where the walk cannot tell.
///
/// With a positive `target_distance` a pair with a closed-form gap goes to the walk first, and
/// the library is asked only where the walk cannot tell. The grazing filter compares the normal
/// with the direction of the cast to [`GRAZING_BLOCK_DOT`], and over a wide floor the library's
/// normal is off by more than that bound at many poses, in touches at the start and in hits
/// after some travel, which would stop a walk parallel to the floor. An axis inside the cuboid
/// has no closed-form direction and is left to the library.
fn cast_against_collider(
    co_pose: &Pose,
    co_shape: &dyn rapier3d::geometry::Shape,
    pose: &Pose,
    shape: &dyn rapier3d::geometry::Shape,
    opts: &SolidCastOpts<'_>,
    max_toi: f32,
) -> Option<(f32, Vec3, Vec3)> {
    let velocity = to_rapier_vec3(opts.dir);
    let dir_norm = opts.dir.normalize_or_zero();
    let mut cast_opts = ShapeCastOptions {
        max_time_of_impact: max_toi,
        target_distance: opts.target_distance,
        stop_at_penetration: true,
        compute_impact_geometry_on_penetration: true,
    };
    let is_composite = matches!(
        co_shape.shape_type(),
        ShapeType::TriMesh | ShapeType::HeightField | ShapeType::Compound | ShapeType::Voxels
    );
    let resolve_hit = |h: &ShapeCastHit| -> (Vec3, Vec3) {
        let mut n = from_rapier_vec3(quat_rotate(co_pose.rotation, h.normal1)).normalize_or_zero();
        let mut w = from_rapier_vec3(pose_point(co_pose, h.witness1));
        if n == Vec3::ZERO {
            // Unlike the cast, the closest-point query answers in world space.
            if let Ok(Some(contact)) = rapier3d::parry::query::contact(
                co_pose,
                co_shape,
                pose,
                shape,
                opts.target_distance.max(0.0) + 1.0e-2,
            ) {
                n = from_rapier_vec3(contact.normal1).normalize_or_zero();
                w = from_rapier_vec3(contact.point1);
            }
            if n == Vec3::ZERO {
                n = -dir_norm;
            }
        }
        (n, w)
    };
    if opts.target_distance > 0.0
        && round_shape_cuboid_gap(co_pose, co_shape, pose, shape).is_some_and(|gap| gap.normal != Vec3::ZERO)
    {
        match advance_to_contact(co_pose, co_shape, pose, shape, opts, max_toi, false) {
            Walked::Hit(toi, normal, witness) => {
                let grazing = toi <= 0.0 && dir_norm.dot(normal) >= GRAZING_BLOCK_DOT;
                return (opts.stop_at_penetration || !grazing).then_some((toi, normal, witness));
            }
            Walked::Miss => return None,
            Walked::Undecided => {}
        }
    }
    let library = match rapier3d::parry::query::cast_shapes(
        co_pose,
        Vector::ZERO,
        co_shape,
        pose,
        velocity,
        shape,
        cast_opts,
    ) {
        Ok(Some(hit)) if hit.time_of_impact.is_finite() => {
            let (n, w) = resolve_hit(&hit);
            Some((hit.time_of_impact, n, w, hit.status))
        }
        _ => None,
    };
    let trusted = library.filter(|&(toi, n, _, status)| {
        status == ShapeCastStatus::PenetratingOrWithinTargetDist
            || hit_agrees_with_distance(co_pose, co_shape, pose, shape, opts, (toi, n))
    });
    let (mut hit_toi, mut normal, mut witness) = match trusted {
        Some((toi, n, w, _)) => (toi, n, w),
        None => match advance_to_contact(co_pose, co_shape, pose, shape, opts, max_toi, is_composite) {
            Walked::Hit(toi, n, w) => (toi, n, w),
            Walked::Miss => return None,
            Walked::Undecided => library.map(|(toi, n, w, _)| (toi, n, w))?,
        },
    };
    // When `stop_at_penetration` is false, ignore grazing/separating zero-TOI skin touches so
    // sliding parallel to a floor or wall never stalls at distance zero. For composite shapes,
    // retry with `stop_at_penetration: false` so a floor triangle never masks a wall or ceiling
    // triangle inside the same collider.
    if !opts.stop_at_penetration && hit_toi <= 0.0 && dir_norm.dot(normal) >= GRAZING_BLOCK_DOT {
        if !is_composite {
            return None;
        }
        cast_opts.stop_at_penetration = false;
        let Ok(Some(retry)) = rapier3d::parry::query::cast_shapes(
            co_pose,
            Vector::ZERO,
            co_shape,
            pose,
            velocity,
            shape,
            cast_opts,
        ) else {
            return None;
        };
        if !retry.time_of_impact.is_finite() {
            return None;
        }
        let (rn, rw) = resolve_hit(&retry);
        if retry.time_of_impact <= 0.0 && dir_norm.dot(rn) >= GRAZING_BLOCK_DOT {
            return None;
        }
        hit_toi = retry.time_of_impact;
        normal = rn;
        witness = rw;
    }
    Some((hit_toi, normal, witness))
}

/// Zero-allocation swept-shape query against solid non-sensor colliders in [`CoreQueryIndex`].
fn cast_solid_shape_indexed(
    bw: IndexWorld<'_>,
    shape: &dyn rapier3d::geometry::Shape,
    pose: &Pose,
    opts: SolidCastOpts<'_>,
) -> Option<SolidCastHit> {
    // NaN is not a distance; `+inf` is a cast without a limit.
    if opts.max_toi.is_nan() {
        return None;
    }
    let dir_len_sq = opts.dir.length_squared();
    if !dir_len_sq.is_finite() || dir_len_sq <= 1.0e-12 || opts.max_toi < 0.0 {
        return None;
    }
    let pad = opts.target_distance.max(0.0) + 1.0e-4;
    let start_aabb = rapier_aabb_to_core(shape.compute_aabb(pose)).inflate(pad);
    let tree_dist = finite_tree_distance(
        bw.index,
        core_vec(from_rapier_vec3(pose.translation)),
        opts.max_toi,
    );
    let core_dir = core_vec(opts.dir);

    let mut best: Option<SolidCastHit> = None;
    let test_handle = |handle: ColliderHandle, best: &mut Option<SolidCastHit>| -> f32 {
        let Some(co) = bw.colliders.collider(handle) else {
            return -1.0;
        };
        if !co.enabled || co.sensor {
            return -1.0;
        }
        if let Some(ex) = opts.filter.exclude_body
            && co.parent == Some(ex)
        {
            return -1.0;
        }
        if let Some(pred) = opts.filter.allow
            && !pred(handle, co)
        {
            return -1.0;
        }
        let Some(world_pose) = bw.index.pose_of(handle) else {
            return -1.0;
        };
        let co_shape = co.shape.shared_shape();
        let max_toi = best.map_or(opts.max_toi, |b| b.toi);
        let Some((hit_toi, normal, witness)) =
            cast_against_collider(&world_pose, co_shape.as_ref(), pose, shape, &opts, max_toi)
        else {
            return -1.0;
        };
        let better = best.is_none_or(|b| {
            hit_toi
                .total_cmp(&b.toi)
                .then_with(|| ckey(handle).cmp(&ckey(b.handle)))
                .is_lt()
        });
        if better {
            *best = Some(SolidCastHit {
                handle,
                toi: hit_toi,
                witness,
                normal,
            });
            if hit_toi > 0.0 && hit_toi.is_finite() {
                hit_toi.next_up()
            } else {
                -1.0
            }
        } else {
            -1.0
        }
    };

    let input = BoxCastInput {
        aabb: start_aabb,
        translation: core_dir,
        max_fraction: tree_dist,
    };
    bw.index.box_cast(&input, u64::MAX, false, true, |_, handle| {
        test_handle(handle, &mut best)
    });
    best
}

/// Resolves actual negative-distance penetrations (`dist < -1e-5`) without disturbing skin-width
/// separation.
fn depenetrate_shape_indexed(
    bw: IndexWorld<'_>,
    shape: &dyn rapier3d::geometry::Shape,
    rot: Quat,
    pos: &mut Vec3,
    filter: SolidFilter<'_>,
) {
    for _ in 0..MAX_DEPENETRATION_PASSES {
        let cur_pose = to_rapier_pose(*pos, rot);
        let query_aabb = rapier_aabb_to_core(shape.compute_aabb(&cur_pose)).inflate(1.0e-3);
        let mut deepest: Option<(ColliderHandle, f32, Vec3)> = None;
        let mut check_handle = |handle: ColliderHandle| {
            let Some(co) = bw.colliders.collider(handle) else {
                return;
            };
            if !co.enabled || co.sensor {
                return;
            }
            if let Some(ex) = filter.exclude_body
                && co.parent == Some(ex)
            {
                return;
            }
            if let Some(pred) = filter.allow
                && !pred(handle, co)
            {
                return;
            }
            let Some(world_pose) = bw.index.pose_of(handle) else {
                return;
            };
            let co_shape = co.shape.shared_shape();
            let Ok(Some(contact)) =
                rapier3d::parry::query::contact(&world_pose, co_shape.as_ref(), &cur_pose, shape, 0.0)
            else {
                return;
            };
            if !contact.dist.is_finite() || contact.dist >= -1.0e-5 {
                return;
            }
            // The query answers in world space.
            let normal = from_rapier_vec3(contact.normal1).normalize_or_zero();
            if normal == Vec3::ZERO {
                return;
            }
            let worse = deepest.is_none_or(|(bh, bd, _)| {
                contact
                    .dist
                    .total_cmp(&bd)
                    .then_with(|| ckey(handle).cmp(&ckey(bh)))
                    .is_lt()
            });
            if worse {
                deepest = Some((handle, contact.dist, normal));
            }
        };

        bw.index.query_aabb(query_aabb, u64::MAX, false, true, |handle| {
            check_handle(handle);
            true
        });

        let Some((_, dist, normal)) = deepest else {
            break;
        };
        let push = (-dist + 1.0e-4).min(0.5);
        *pos += normal * push;
    }
}

/// Deterministic collide-and-slide sweep over [`CoreQueryIndex`] (Melax 2000; Fauerby 2003).
fn slide_shape_indexed(
    bw: IndexWorld<'_>,
    shape: &dyn rapier3d::geometry::Shape,
    start: (Vec3, Quat),
    desired: Vec3,
    params: SlideParams,
    filter: SolidFilter<'_>,
    collisions: &mut Vec<CharacterHit>,
) -> SlideOutcome {
    let (start_pos, rot) = start;
    let mut cur_pos = start_pos;
    let mut remaining = desired;
    let mut grounded = false;
    let mut sliding = false;
    let mut clip_planes = [Vec3::ZERO; 6];
    let mut clip_count = 0usize;

    depenetrate_shape_indexed(bw, shape, rot, &mut cur_pos, filter);

    for _ in 0..MAX_SLIDE_ITERATIONS {
        let rem_len = remaining.length();
        if !rem_len.is_finite() || rem_len <= 1.0e-6 {
            break;
        }
        let dir = remaining / rem_len;
        let cur_pose = to_rapier_pose(cur_pos, rot);
        let Some(hit) = cast_solid_shape_indexed(
            bw,
            shape,
            &cur_pose,
            SolidCastOpts {
                dir,
                max_toi: rem_len,
                target_distance: params.offset,
                stop_at_penetration: false,
                filter,
            },
        ) else {
            cur_pos += remaining;
            break;
        };

        let travel = hit.toi.clamp(0.0, rem_len);
        cur_pos += dir * travel;
        let mut rem_after = dir * (rem_len - travel);

        collisions.push(CharacterHit {
            handle: hit.handle,
            witness: hit.witness,
            normal: hit.normal,
            translation_remaining: rem_after,
        });

        if hit.normal.y > params.ground_up {
            grounded = true;
        }
        if !params.slide {
            break;
        }

        // Moving kinematic obstacle pushing into the character when `controller_dt > 0`.
        if params.controller_dt > 0.0
            && collider_is_kinematic_core(bw.physics, bw.state, bw.colliders, hit.handle)
        {
            let kvel =
                collider_point_velocity_core(bw.physics, bw.state, bw.colliders, hit.handle, hit.witness);
            let k_push = (kvel * params.controller_dt).dot(hit.normal).max(0.0);
            if k_push > 0.0 {
                rem_after += hit.normal * k_push;
            }
        }

        let n = hit.normal;
        let horiz = Vec3::new(rem_after.x, 0.0, rem_after.z);
        let vert_y = rem_after.y;

        let (mut next_rem, eff_n) = if n.y < -1.0e-4 {
            // Ceiling or overhang: project out the inward normal component.
            let d = rem_after.dot(n);
            let proj = if d < 0.0 { rem_after - n * d } else { rem_after };
            (proj, n)
        } else if n.y >= params.cos_climb && n.y > 0.01 {
            // Walkable floor or ramp: climb along slope preserving horizontal direction, and
            // cancel downward gravity creep when flatter than `min_slope_slide_angle`.
            let h_next = if horiz.dot(n) < 0.0 {
                let dy = -(horiz.x * n.x + horiz.z * n.z) / n.y;
                let slope_vec = Vec3::new(horiz.x, dy, horiz.z);
                slope_vec.normalize_or_zero() * horiz.length()
            } else {
                horiz
            };
            let v_next = if vert_y < 0.0 {
                if n.y >= params.cos_slide {
                    Vec3::ZERO
                } else {
                    sliding = true;
                    let v = Vec3::new(0.0, vert_y, 0.0);
                    v - n * v.dot(n)
                }
            } else {
                Vec3::new(0.0, vert_y, 0.0)
            };
            (h_next + v_next, n)
        } else {
            // Vertical wall or too-steep slope: block uphill horizontal climb as a vertical wall
            // while allowing downward slide on steep slopes steeper than `min_slope_slide_angle`.
            let wall_n = Vec3::new(n.x, 0.0, n.z).normalize_or_zero();
            let h_next = if wall_n != Vec3::ZERO && horiz.dot(wall_n) < 0.0 {
                horiz - wall_n * horiz.dot(wall_n)
            } else {
                horiz
            };
            let v_next = if vert_y < 0.0 {
                if n.y > 1.0e-4 && n.y < params.cos_slide {
                    sliding = true;
                    let v = Vec3::new(0.0, vert_y, 0.0);
                    v - n * v.dot(n)
                } else {
                    Vec3::new(0.0, vert_y, 0.0)
                }
            } else {
                let v = Vec3::new(0.0, vert_y, 0.0);
                let d = v.dot(n);
                if d < 0.0 { v - n * d } else { v }
            };
            let eff = if wall_n != Vec3::ZERO && n.y >= 0.0 {
                wall_n
            } else {
                n
            };
            (h_next + v_next, eff)
        };

        // Record distinct blocking planes to resolve 2-plane creases and 3-plane corners cleanly.
        let already_recorded = clip_planes[..clip_count].iter().any(|p| p.dot(eff_n) > 0.999);
        if !already_recorded && clip_count < clip_planes.len() {
            clip_planes[clip_count] = eff_n;
            clip_count += 1;
        }
        if clip_count >= 2 {
            let mut violated = false;
            for &prev in &clip_planes[..clip_count] {
                if next_rem.dot(prev) < -1.0e-5 {
                    violated = true;
                    break;
                }
            }
            if violated {
                if clip_count == 2 {
                    let crease = clip_planes[0].cross(clip_planes[1]);
                    let c_sq = crease.length_squared();
                    if c_sq > 1.0e-8 {
                        next_rem = crease * (next_rem.dot(crease) / c_sq);
                    } else {
                        next_rem = Vec3::ZERO;
                    }
                } else {
                    next_rem = Vec3::ZERO;
                }
            }
        }
        if next_rem.dot(desired) <= 1.0e-8 {
            next_rem = Vec3::ZERO;
        }
        if travel <= 1.0e-6 && (next_rem - remaining).length_squared() <= 1.0e-12 {
            break;
        }
        remaining = next_rem;
    }

    // Snap-to-ground: keep feet glued on descents and recover the kinematic skin lift, without
    // teleporting an already-airborne falling character down to a floor below.
    if params.snap_to_ground > 0.0 && (params.was_grounded || grounded) && desired.y <= 1.0e-4 && !sliding {
        let cur_pose = to_rapier_pose(cur_pos, rot);
        if let Some(hit) = cast_solid_shape_indexed(
            bw,
            shape,
            &cur_pose,
            SolidCastOpts {
                dir: Vec3::NEG_Y,
                max_toi: params.snap_to_ground,
                target_distance: params.offset,
                stop_at_penetration: false,
                filter,
            },
        ) && hit.normal.y > params.ground_up
        {
            cur_pos.y -= hit.toi;
            grounded = true;
            if !collisions.iter().any(|c| c.handle == hit.handle) {
                collisions.push(CharacterHit {
                    handle: hit.handle,
                    witness: hit.witness,
                    normal: hit.normal,
                    translation_remaining: Vec3::ZERO,
                });
            }
        }
    }

    SlideOutcome {
        translation: cur_pos - start_pos,
        grounded,
        sliding,
    }
}

/// Stair climb helper (ADR-1387) implemented directly on [`CoreQueryIndex`].
fn step_over_stair_inner(
    bw: IndexWorld<'_>,
    shape: &dyn rapier3d::geometry::Shape,
    start: &Pose,
    step: &StairSweepInput,
    collisions: &mut Vec<CharacterHit>,
) -> Option<Vec3> {
    let length = step.horizontal.length();
    if length <= 1.0e-6 {
        return None;
    }
    let dir = step.horizontal / length;
    let start_pos = from_rapier_vec3(start.translation);
    let rot = crate::convert::from_rapier_rotation(start.rotation);
    let offset = if step.offset.is_finite() {
        step.offset.max(1.0e-4)
    } else {
        0.02
    };
    let flat_params = SlideParams {
        offset,
        slide: step.slide,
        cos_climb: safe_slope_cos(step.max_slope_climb_angle, DEFAULT_CLIMB_ANGLE),
        cos_slide: safe_slope_cos(step.min_slope_slide_angle, DEFAULT_SLIDE_ANGLE),
        ground_up: step.ground_up,
        snap_to_ground: 0.0,
        was_grounded: false,
        controller_dt: step.dt,
    };
    let filter = SolidFilter {
        exclude_body: step.exclude_body,
        allow: None,
    };

    let cast = |pos: Vec3, towards: Vec3, max_toi: f32| {
        let p = to_rapier_pose(pos, rot);
        cast_solid_shape_indexed(
            bw,
            shape,
            &p,
            SolidCastOpts {
                dir: towards,
                max_toi,
                target_distance: offset,
                stop_at_penetration: false,
                filter,
            },
        )
    };

    // 1. Up, as far as head clearance allows.
    let rise = cast(start_pos, Vec3::Y, step.step_height).map_or(step.step_height, |h| h.toi);
    if rise <= offset {
        return None;
    }
    let raised_pos = start_pos + Vec3::Y * rise;

    // 2. Clearance of `min_width` ahead on top of the stair and walkable footing under that point.
    if cast(raised_pos, dir, step.min_width).is_some() {
        return None;
    }
    let ground = cast(raised_pos + dir * step.min_width, Vec3::NEG_Y, rise)?;
    if ground.normal.y <= step.ground_up {
        return None;
    }

    // 3. Horizontal slide from the raised pose, then 4. drop back onto walkable footing.
    let reach = step.min_width.max(length);
    let mut wanted = length;
    loop {
        collisions.clear();
        let moved = slide_shape_indexed(
            bw,
            shape,
            (raised_pos, rot),
            dir * wanted,
            flat_params,
            filter,
            collisions,
        )
        .translation;
        if moved.dot(dir) <= step.blocked_advance + 1.0e-4 {
            return None;
        }
        let landing = cast(raised_pos + moved, Vec3::NEG_Y, rise);
        let footing = landing.as_ref().is_none_or(|hit| hit.normal.y > step.ground_up);
        if footing {
            let drop = landing.as_ref().map_or(rise, |hit| hit.toi);
            if let Some(hit) = landing
                && !collisions.iter().any(|c| c.handle == hit.handle)
            {
                collisions.push(CharacterHit {
                    handle: hit.handle,
                    witness: hit.witness,
                    normal: hit.normal,
                    translation_remaining: Vec3::ZERO,
                });
            }
            return Some(Vec3::Y * (rise - drop) + moved);
        }
        if wanted >= reach {
            return None;
        }
        wanted = (wanted * 2.0).min(reach);
    }
}

/// Applies push impulses to dynamic bodies touched during a character sweep, except the ones in
/// `unpushed`, without materializing rapier's `bodies`, `colliders`, or `broad_phase`.
fn apply_character_push_impulses(
    world: &mut PhysicsWorld,
    mass: f32,
    dt: f32,
    collisions: &[CharacterHit],
    unpushed: &[crate::components::BodyHandle],
) {
    if mass <= 0.0 || dt <= 1.0e-6 || collisions.is_empty() {
        return;
    }
    let inv_char_mass = 1.0 / mass;

    #[derive(Clone, Copy)]
    struct PendingPushImpulse {
        body: RigidBodyHandle,
        impulse: Vec3,
        torque_impulse: Vec3,
        witness: Vec3,
        committed: bool,
    }

    // Collect impulses under read lock first, then enqueue/apply without holding the lock.
    let mut pending: [Option<PendingPushImpulse>; 16] = [None; 16];
    let mut pending_len = 0usize;
    {
        let state = world.backend.v2.read();
        for hit in collisions {
            if pending_len >= pending.len() {
                break;
            }
            let Some(parent) = state.store.collider(hit.handle).and_then(|co| co.parent) else {
                continue;
            };
            if pending[..pending_len].iter().flatten().any(|p| p.body == parent)
                || unpushed.iter().any(|own| own.to_handle() == parent)
            {
                continue;
            }
            let Some((inv_mass, com, rot, inv_inertia, principal_frame, locked)) =
                state.dynamic_body_push_props(world, parent)
            else {
                continue;
            };
            let push_dir = -hit.normal;
            let char_vel = (hit.translation_remaining / dt).dot(push_dir);
            if char_vel <= 0.0 {
                continue;
            }
            let body_vel = body_point_velocity_core(world, &state, parent, hit.witness).dot(push_dir);
            let rel_vel = char_vel - body_vel;
            if rel_vel <= 0.0 {
                continue;
            }

            // Effective linear + angular inverse mass along `push_dir` at `hit.witness`.
            let mut lin_dir = push_dir;
            if locked.contains(LockedAxes::TRANSLATION_LOCKED_X) {
                lin_dir.x = 0.0;
            }
            if locked.contains(LockedAxes::TRANSLATION_LOCKED_Y) {
                lin_dir.y = 0.0;
            }
            if locked.contains(LockedAxes::TRANSLATION_LOCKED_Z) {
                lin_dir.z = 0.0;
            }
            let eff_lin = inv_mass * lin_dir.length_squared();

            let r = hit.witness - com;
            let mut rn = r.cross(push_dir);
            if locked.contains(LockedAxes::ROTATION_LOCKED_X) {
                rn.x = 0.0;
            }
            if locked.contains(LockedAxes::ROTATION_LOCKED_Y) {
                rn.y = 0.0;
            }
            if locked.contains(LockedAxes::ROTATION_LOCKED_Z) {
                rn.z = 0.0;
            }
            let frame = quat_mul(rot, principal_frame);
            let local_rn = quat_rotate(frame.inverse(), rn);
            let eff_ang = local_rn.x * local_rn.x * inv_inertia.x
                + local_rn.y * local_rn.y * inv_inertia.y
                + local_rn.z * local_rn.z * inv_inertia.z;

            let denom = inv_char_mass + eff_lin + eff_ang;
            if !denom.is_finite() || denom <= 1.0e-12 {
                continue;
            }
            let j = rel_vel / denom;
            if !j.is_finite() || j <= 0.0 {
                continue;
            }
            let impulse = push_dir * j;
            let torque_impulse = r.cross(impulse);
            let committed = state.has_committed_body(parent);
            pending[pending_len] = Some(PendingPushImpulse {
                body: parent,
                impulse,
                torque_impulse,
                witness: hit.witness,
                committed,
            });
            pending_len += 1;
        }
    }

    for entry in pending[..pending_len].iter().flatten() {
        if entry.committed {
            let _ = enqueue_apply_impulse(world, entry.body, entry.impulse, entry.torque_impulse);
        } else if let Some(rb) = world.bodies.get_mut(entry.body) {
            rb.apply_impulse_at_point(to_rapier_vec3(entry.impulse), to_rapier_vec3(entry.witness), true);
        }
    }
}

struct GroundCarryV2 {
    translation: Vec3,
    hits: Vec<Entity>,
    ceiling_hit: bool,
}

/// First part of a carried move over moving kinematic ground (ADR-5972), on [`CoreQueryIndex`].
fn carry_with_kinematic_ground_v2(
    world: &mut PhysicsWorld,
    input: &CharacterSweepInput<'_>,
    capsule: &Capsule,
    probe_dist: f32,
    slopes: SlopeThresholds,
    collisions: &mut Vec<CharacterHit>,
) -> Option<GroundCarryV2> {
    let rapier_pose = to_rapier_pose(input.pose.0, input.pose.1);
    let ground_handle = with_query_index_state(world, |state, index, colliders| {
        let bw = IndexWorld {
            physics: world,
            state,
            index,
            colliders,
        };
        let hit = cast_solid_shape_indexed(
            bw,
            capsule,
            &rapier_pose,
            SolidCastOpts {
                dir: Vec3::NEG_Y,
                max_toi: probe_dist,
                target_distance: 0.0,
                stop_at_penetration: true,
                filter: SolidFilter {
                    exclude_body: input.exclude_body,
                    allow: None,
                },
            },
        )?;
        collider_is_kinematic_core(world, state, colliders, hit.handle).then_some(hit.handle)
    })?;

    let ground_velocity = ground_point_velocity(world, ground_handle, input.pose.0);
    let carry = ground_velocity * input.carry_dt;
    if carry.length_squared() <= CARRY_EPSILON_SQ {
        return None;
    }

    let rounding = 4.0 * f32::EPSILON * input.pose.0.abs().max_element().max(1.0) / input.dt.max(1.0e-6);
    let slack = MOVES_WITH_GROUND_FRACTION * ground_velocity.length() + rounding;
    let slack_sq = slack * slack;

    collisions.clear();
    let (moved, hits, ceiling_hit) = with_query_index_state(world, |state, index, colliders| {
        let bw = IndexWorld {
            physics: world,
            state,
            index,
            colliders,
        };
        let stands_apart = |_h: ColliderHandle, co: &OwnColliderRecord| {
            let Some(parent) = co.parent else {
                return true;
            };
            if state.is_body_static_or_untracked(world, parent) {
                return true;
            }
            let vel = body_point_velocity_core(world, state, parent, input.pose.0);
            (vel - ground_velocity).length_squared() > slack_sq
        };
        let outcome = slide_shape_indexed(
            bw,
            capsule,
            input.pose,
            carry,
            SlideParams {
                offset: input.settings.offset.max(1.0e-4),
                slide: input.settings.slide,
                cos_climb: slopes.cos_climb,
                cos_slide: slopes.cos_slide,
                ground_up: slopes.ground_up,
                snap_to_ground: 0.0,
                was_grounded: false,
                controller_dt: 0.0,
            },
            SolidFilter {
                exclude_body: input.exclude_body,
                allow: Some(&stands_apart),
            },
            collisions,
        );
        let mut hits = Vec::new();
        let mut ceiling_hit = false;
        for c in collisions.iter() {
            if let Some(entity) = world.entity_of_collider_raw(c.handle) {
                hits.push(entity);
            }
            if c.normal.y < -0.3 {
                ceiling_hit = true;
            }
        }
        (outcome.translation, hits, ceiling_hit)
    });

    if input.settings.mass > 0.0 && !collisions.is_empty() {
        apply_character_push_impulses(world, input.settings.mass, input.dt, collisions, input.unpushed);
    }

    Some(GroundCarryV2 {
        translation: moved,
        hits,
        ceiling_hit,
    })
}

fn sweep_character_v2(
    world: &mut PhysicsWorld,
    input: &CharacterSweepInput<'_>,
    velocity_at: Vec3,
    scratch: &mut V2MoveScratch,
) -> CharacterMove {
    let capsule = Capsule::new_y(safe_non_neg(input.half_height), safe_non_neg(input.radius));
    let offset = if input.settings.offset.is_finite() {
        input.settings.offset.max(1.0e-4)
    } else {
        0.02
    };
    let snap_to_ground = safe_non_neg(input.snap_to_ground);
    let step_height = safe_non_neg(input.step_height);
    let desired_translation = if input.desired_translation.is_finite() {
        input.desired_translation
    } else {
        Vec3::ZERO
    };
    let cos_climb = safe_slope_cos(input.max_slope_climb_angle, DEFAULT_CLIMB_ANGLE);
    let cos_slide = safe_slope_cos(input.settings.min_slope_slide_angle, DEFAULT_SLIDE_ANGLE);
    let ground_up = (cos_climb - 1.0e-3).clamp(0.01, 0.999);
    let slopes = SlopeThresholds {
        cos_climb,
        cos_slide,
        ground_up,
    };
    let probe_dist = offset + snap_to_ground + 1.0e-4;

    scratch.collisions.clear();
    scratch.stair.clear();

    // 0. Over moving kinematic ground a carried move splits into carry + anchored move (ADR-5972).
    if input.carried_by_ground
        && let Some(with_ground) = carry_with_kinematic_ground_v2(
            world,
            input,
            &capsule,
            probe_dist,
            slopes,
            &mut scratch.collisions,
        )
    {
        let anchored = CharacterSweepInput {
            pose: (input.pose.0 + with_ground.translation, input.pose.1),
            carried_by_ground: false,
            ..*input
        };
        let mut result = sweep_character_v2(world, &anchored, velocity_at, scratch);
        result.translation += with_ground.translation;
        result.ceiling_hit |= with_ground.ceiling_hit;
        result.hits.extend(with_ground.hits);
        return result;
    }

    let V2MoveScratch { collisions, stair } = scratch;
    let rapier_pose = to_rapier_pose(input.pose.0, input.pose.1);
    let filter = SolidFilter {
        exclude_body: input.exclude_body,
        allow: None,
    };

    // 1. Pre-move ground probe & 1b. kinematic skin lift (ADR-1905), 3. slide, 3b. autostep.
    let (probe, platform_velocity, lift, mut outcome) =
        with_query_index_state(world, |state, index, colliders| {
            let bw = IndexWorld {
                physics: world,
                state,
                index,
                colliders,
            };
            let probe = cast_solid_shape_indexed(
                bw,
                &capsule,
                &rapier_pose,
                SolidCastOpts {
                    dir: Vec3::NEG_Y,
                    max_toi: probe_dist,
                    target_distance: 0.0,
                    stop_at_penetration: true,
                    filter,
                },
            );
            let platform_velocity = probe
                .map(|h| collider_point_velocity_core(world, state, colliders, h.handle, velocity_at))
                .unwrap_or(Vec3::ZERO);
            let lift = probe
                .filter(|h| collider_is_kinematic_core(world, state, colliders, h.handle))
                .map_or(0.0, |h| (offset + KINEMATIC_SKIN_MARGIN - h.toi).max(0.0));
            let start_pos = input.pose.0 + Vec3::Y * lift;
            let desired = if input.carried_by_ground {
                desired_translation + platform_velocity * input.carry_dt
            } else {
                desired_translation
            };
            let controller_dt = if input.carried_by_ground { input.dt } else { 0.0 };

            // The probe looks as far as the snap distance, so ground it finds may be well below.
            let was_grounded =
                probe.is_some_and(|h| h.normal.y > ground_up && h.toi <= offset + GROUND_REACH);
            let slide_params = SlideParams {
                offset,
                slide: input.settings.slide,
                cos_climb,
                cos_slide,
                ground_up,
                snap_to_ground,
                was_grounded,
                controller_dt,
            };
            let mut outcome = slide_shape_indexed(
                bw,
                &capsule,
                (start_pos, input.pose.1),
                desired,
                slide_params,
                filter,
                collisions,
            );

            // 3b. Stair climb (ADR-1387) when forward progress stalled against a riser or stair edge.
            let horizontal = Vec3::new(desired.x, 0.0, desired.z);
            let horiz_len = horizontal.length();
            let advance = outcome.translation.dot(horizontal.normalize_or_zero());
            let at_wall = collisions.iter().any(|c| {
                c.normal.y < 0.98
                    && c.normal.y > -0.3
                    && (input.settings.autostep_include_dynamic
                        || !collider_is_dynamic_core(world, state, colliders, c.handle))
            });
            if step_height > 0.0 && horiz_len > 1.0e-5 && advance < 0.5 * horiz_len && at_wall {
                let start_pose = to_rapier_pose(start_pos, input.pose.1);
                let stair_in = StairSweepInput {
                    horizontal,
                    blocked_advance: advance,
                    step_height,
                    min_width: input.settings.autostep_min_width,
                    offset,
                    slide: input.settings.slide,
                    max_slope_climb_angle: input.max_slope_climb_angle,
                    min_slope_slide_angle: input.settings.min_slope_slide_angle,
                    ground_up,
                    dt: controller_dt,
                    exclude_body: input.exclude_body,
                };
                if let Some(stair_translation) =
                    step_over_stair_inner(bw, &capsule, &start_pose, &stair_in, stair)
                {
                    outcome.translation = stair_translation;
                    outcome.grounded = true;
                    outcome.sliding = false;
                    collisions.append(stair);
                }
            }

            (probe, platform_velocity, lift, outcome)
        });

    // 4. Ground / ceiling report from the move's collisions.
    let mut ground_normal = Vec3::Y;
    let mut ground_entity = Entity::PLACEHOLDER;
    let mut ground_velocity = platform_velocity;
    let mut ground_yaw_rate = 0.0;
    let mut ceiling_hit = false;
    let mut best_up = -f32::MAX;
    let mut hits = Vec::new();
    for collision in collisions.iter() {
        let Some(entity) = world.entity_of_collider_raw(collision.handle) else {
            continue;
        };
        hits.push(entity);
        let up_dot = collision.normal.y;
        if up_dot > ground_up && up_dot > best_up {
            best_up = up_dot;
            ground_normal = collision.normal;
            ground_entity = entity;
            ground_velocity = ground_point_velocity(world, collision.handle, velocity_at);
            ground_yaw_rate = ground_yaw(world, collision.handle);
        }
        if up_dot < -0.3 {
            ceiling_hit = true;
        }
    }

    // 5. Standing still: keep the pre-probe's verdict so the character does not micro-fall.
    if !outcome.grounded
        && ground_entity == Entity::PLACEHOLDER
        && desired_translation.length_squared() < 1.0e-8
        && let Some(hit) = probe
        && hit.normal.y > ground_up
    {
        outcome.grounded = true;
        ground_entity = world
            .entity_of_collider_raw(hit.handle)
            .unwrap_or(Entity::PLACEHOLDER);
        ground_normal = hit.normal;
        ground_velocity = ground_point_velocity(world, hit.handle, velocity_at);
        ground_yaw_rate = ground_yaw(world, hit.handle);
    }

    // 5b. Grounded without an up-facing hit in `collisions`: report the probe's ground.
    if outcome.grounded
        && ground_entity == Entity::PLACEHOLDER
        && let Some(hit) = probe
        && hit.normal.y > ground_up
    {
        ground_entity = world
            .entity_of_collider_raw(hit.handle)
            .unwrap_or(Entity::PLACEHOLDER);
        ground_normal = hit.normal;
        ground_velocity = ground_point_velocity(world, hit.handle, velocity_at);
        ground_yaw_rate = ground_yaw(world, hit.handle);
    }

    // 6. Push dynamic bodies directly through core impulses (zero rapier query-pipeline use).
    if input.settings.mass > 0.0 && !collisions.is_empty() {
        apply_character_push_impulses(world, input.settings.mass, input.dt, collisions, input.unpushed);
    }

    CharacterMove {
        translation: outcome.translation + Vec3::Y * lift,
        grounded: outcome.grounded,
        ground_normal,
        ground_entity,
        ground_velocity,
        ground_yaw_rate,
        ceiling_hit,
        sliding: outcome.sliding,
        hits,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use regia_app::{App, FixedTime, TimeUpdateStrategy};
    use regia_core::math::{Quat, Vec3};
    use regia_scene::Transform;

    use rapier3d::parry::shape::{Capsule, Cuboid};

    use super::{
        SolidCastOpts, SolidFilter, Walked, advance_to_contact, cast_against_collider,
        round_shape_cuboid_gap, segment_box_nearest_param,
    };
    use crate::backend::{QueryOps, QueryScope};
    use crate::character::{capsule_has_headroom, move_anchored_character, move_character};
    use crate::components::{CharacterBody, Collider, ColliderShape, RigidBody, Velocity};
    use crate::convert::{to_rapier_pose, to_rapier_vec3};
    use crate::world::PhysicsWorld;

    fn cast_opts(dir: Vec3, max_toi: f32, target_distance: f32) -> SolidCastOpts<'static> {
        SolidCastOpts {
            dir,
            max_toi,
            target_distance,
            stop_at_penetration: false,
            filter: SolidFilter {
                exclude_body: None,
                allow: None,
            },
        }
    }

    /// A capsule 21 mm above the middle of a 16 m deck, cast straight down with a 20 mm target
    /// distance, at the poses of one step of a ride on a rising deck. The deck's top is 1 mm of
    /// travel away. At these poses the library's shape cast answers 5.9 mm with a normal 65
    /// degrees off vertical; at that pose the closed-form gap is 15 mm, and the walk answers.
    #[test]
    fn a_cast_onto_the_middle_of_a_wide_deck_stops_at_the_target_distance() {
        let deck = Cuboid::new(to_rapier_vec3(Vec3::new(8.0, 0.5, 8.0)));
        let deck_pose = to_rapier_pose(Vec3::new(1.3333328, 2.833334, 0.0), Quat::IDENTITY);
        let capsule = Capsule::new_y(0.6, 0.3);
        let pose = to_rapier_pose(Vec3::new(1.333333, 4.254334, 0.0), Quat::IDENTITY);
        let opts = cast_opts(Vec3::NEG_Y, 0.2, 0.02);
        let Some((toi, normal, witness)) =
            cast_against_collider(&deck_pose, &deck, &pose, &capsule, &opts, opts.max_toi)
        else {
            panic!("the deck is within reach of the cast");
        };
        assert!((toi - 0.001).abs() < 2.0e-4, "time of impact {toi}");
        assert!(normal.y > 0.999, "normal {normal:?}");
        assert!((witness.y - 3.333334).abs() < 1.0e-3, "witness {witness:?}");
    }

    /// Two target-zero ground probes over the middle of a 16 m deck, at poses of a ride on a
    /// moving deck. The library's shape cast ends the first without a hit, 20 mm above the deck,
    /// and the walk answers. It answers the second correctly, and its answer is kept.
    #[test]
    fn a_ground_probe_over_the_middle_of_a_wide_deck_finds_the_gap() {
        let deck = Cuboid::new(to_rapier_vec3(Vec3::new(8.0, 0.5, 8.0)));
        let capsule = Capsule::new_y(0.6, 0.3);
        let opts = cast_opts(Vec3::NEG_Y, 0.2201, 0.0);
        let probe = |deck_at: Vec3, capsule_at: Vec3| {
            let deck_pose = to_rapier_pose(deck_at, Quat::IDENTITY);
            let pose = to_rapier_pose(capsule_at, Quat::IDENTITY);
            let gap = (capsule_at.y - 0.9) - (deck_at.y + 0.5);
            let Some((toi, normal, witness)) =
                cast_against_collider(&deck_pose, &deck, &pose, &capsule, &opts, opts.max_toi)
            else {
                panic!("the deck is {gap} m under the capsule");
            };
            assert!((toi - gap).abs() < 5.0e-5, "time of impact {toi}, gap {gap}");
            assert!(normal.y > 0.999, "normal {normal:?}");
            assert!(
                (witness.y - (deck_at.y + 0.5)).abs() < 1.0e-3,
                "witness {witness:?}"
            );
            assert!((witness.x - capsule_at.x).abs() < 1.0e-2, "witness {witness:?}");
        };
        probe(
            Vec3::new(2.6999989, 0.85, 0.0),
            Vec3::new(2.6999986, 2.2699845, 0.0),
        );
        probe(
            Vec3::new(0.16666667, -0.4166666, 0.0),
            Vec3::new(0.33333337, 0.98666674, 0.0),
        );
    }

    /// The nearest point of a segment to a box is no farther from it than any sampled point of
    /// the segment, for segments that pass over faces and edges, run along a face, and end
    /// nearest at either end.
    #[test]
    fn the_nearest_point_of_a_segment_to_a_box_beats_every_sample() {
        let h = Vec3::new(1.0, 0.5, 2.0);
        let dist = |p: Vec3| (p - p.clamp(-h, h)).length();
        let segments = [
            (Vec3::new(-3.0, 2.0, 0.5), Vec3::new(3.0, 1.0, -0.5)),
            (Vec3::new(2.0, -2.0, 3.0), Vec3::new(1.5, 2.0, 2.5)),
            (Vec3::new(-2.0, 0.0, -3.0), Vec3::new(2.0, 0.2, -2.5)),
            (Vec3::new(3.0, 3.0, 3.0), Vec3::new(1.2, 0.7, 2.2)),
            (Vec3::new(1.5, 0.6, 0.0), Vec3::new(4.0, 5.0, 1.0)),
            (Vec3::new(-4.0, 0.9, -4.0), Vec3::new(4.0, 0.7, 4.5)),
            (Vec3::new(-3.0, 1.5, 0.0), Vec3::new(3.0, 1.5, 0.0)),
        ];
        for (a, b) in segments {
            let t = segment_box_nearest_param(to_rapier_vec3(a), to_rapier_vec3(b), to_rapier_vec3(h));
            assert!((0.0..=1.0).contains(&t), "parameter {t} for {a:?} to {b:?}");
            let nearest = dist(a + (b - a) * t);
            let mut s = 0.0_f32;
            while s <= 1.0 {
                let sample = dist(a + (b - a) * s);
                assert!(
                    nearest <= sample + 1.0e-5,
                    "{a:?} to {b:?}: {nearest} at {t}, but {sample} at {s}"
                );
                s += 0.0005;
            }
        }
    }

    /// The closed-form gap between a capsule and a cuboid is the distance to the cuboid's
    /// nearest face, edge or corner, with the direction and the nearest point in world space.
    #[test]
    fn the_closed_form_gap_measures_a_face_an_edge_and_a_corner() {
        let capsule = Capsule::new_y(0.6, 0.3);
        let measure = |cuboid: &Cuboid, cuboid_pose, pose| {
            let Some(gap) = round_shape_cuboid_gap(&cuboid_pose, cuboid, &pose, &capsule) else {
                panic!("a capsule and a cuboid have a closed-form gap");
            };
            gap
        };
        // A face of a slab 120 m wide, at a pose off the grid.
        let slab = Cuboid::new(to_rapier_vec3(Vec3::new(60.0, 0.5, 60.0)));
        let slab_pose = to_rapier_pose(Vec3::new(0.0, -0.5, 0.0), Quat::IDENTITY);
        let over = Vec3::new(11.205065, 0.9199714, 0.0);
        let gap = measure(&slab, slab_pose, to_rapier_pose(over, Quat::IDENTITY));
        assert!((gap.dist - 0.0199714).abs() < 1.0e-6, "{gap:?}");
        assert!(gap.normal.y > 0.999_999, "{gap:?}");
        assert!(
            (gap.point - Vec3::new(over.x, 0.0, over.z)).length() < 1.0e-5,
            "{gap:?}"
        );
        // An edge of a cube: the lower cap's center is 1 m out and 0.9 m up from it.
        let cube = Cuboid::new(to_rapier_vec3(Vec3::ONE));
        let cube_pose = to_rapier_pose(Vec3::ZERO, Quat::IDENTITY);
        let gap = measure(
            &cube,
            cube_pose,
            to_rapier_pose(Vec3::new(2.0, 2.5, 0.0), Quat::IDENTITY),
        );
        let offset = Vec3::new(1.0, 0.9, 0.0);
        assert!((gap.dist - (offset.length() - 0.3)).abs() < 1.0e-5, "{gap:?}");
        assert!(gap.normal.dot(offset.normalize()) > 0.999_99, "{gap:?}");
        assert!(
            (gap.point - Vec3::new(1.0, 1.0, 0.0)).length() < 1.0e-5,
            "{gap:?}"
        );
        // A corner, from a capsule lying along x: its near cap's center is (0.6, 0.5, 0.4) out.
        let lying = Quat::from_rotation_z(core::f32::consts::FRAC_PI_2);
        let gap = measure(&cube, cube_pose, to_rapier_pose(Vec3::new(2.2, 1.5, 1.4), lying));
        let offset = Vec3::new(0.6, 0.5, 0.4);
        assert!((gap.dist - (offset.length() - 0.3)).abs() < 1.0e-5, "{gap:?}");
        assert!(gap.normal.dot(offset.normalize()) > 0.999_99, "{gap:?}");
        assert!((gap.point - Vec3::ONE).length() < 1.0e-5, "{gap:?}");
        // A turned cube away from the origin: the direction and the point are in world space.
        let tilt = Quat::from_rotation_z(core::f32::consts::FRAC_PI_6);
        let center = Vec3::new(5.0, 3.0, -2.0);
        let up = tilt * Vec3::Y;
        let low = center + up * 1.8 + tilt * Vec3::new(0.2, 0.0, -0.4);
        let gap = measure(
            &cube,
            to_rapier_pose(center, tilt),
            to_rapier_pose(low + Vec3::new(0.0, 0.6, 0.0), Quat::IDENTITY),
        );
        assert!((gap.dist - 0.5).abs() < 1.0e-5, "{gap:?}");
        assert!(gap.normal.dot(up) > 0.999_99, "{gap:?}");
        assert!((gap.point - (low - up * 0.8)).length() < 1.0e-5, "{gap:?}");
        // An axis inside the cuboid has no direction.
        let gap = measure(&cube, cube_pose, to_rapier_pose(Vec3::ZERO, Quat::IDENTITY));
        assert_eq!(gap.normal, Vec3::ZERO, "{gap:?}");
        assert!(gap.dist <= -0.3, "{gap:?}");
    }

    /// A ground probe over a slab 120 m wide that starts 0.03 mm inside its 20 mm target
    /// distance. At this pose the library's shape cast answers 0.24 mm of travel with a
    /// horizontal normal; the gap is the target distance already, over flat ground.
    #[test]
    fn a_ground_probe_over_a_very_wide_slab_keeps_the_ground_normal() {
        let slab = Cuboid::new(to_rapier_vec3(Vec3::new(60.0, 0.5, 60.0)));
        let slab_pose = to_rapier_pose(Vec3::new(0.0, -0.5, 0.0), Quat::IDENTITY);
        let capsule = Capsule::new_y(0.6, 0.3);
        let at = Vec3::new(11.205065, 0.9199714, 0.0);
        let pose = to_rapier_pose(at, Quat::IDENTITY);
        let opts = cast_opts(Vec3::NEG_Y, 0.2, 0.02);
        let Some((toi, normal, witness)) =
            cast_against_collider(&slab_pose, &slab, &pose, &capsule, &opts, opts.max_toi)
        else {
            panic!("the slab is within the target distance of the capsule");
        };
        assert!(toi.abs() < 1.0e-6, "time of impact {toi}");
        assert!(normal.y > 0.9999, "normal {normal:?}");
        assert!(
            (witness - Vec3::new(at.x, 0.0, at.z)).length() < 1.0e-4,
            "witness {witness:?}"
        );
    }

    /// A horizontal cast of a capsule close over a wide floor, inside the target distance or just
    /// outside it, is never stopped by that floor. At many of these poses the library's shape cast
    /// answers a hit with a normal tilted against the cast by more than the grazing bound.
    #[test]
    fn a_walk_close_over_a_wide_floor_is_not_blocked() {
        let floor = Cuboid::new(to_rapier_vec3(Vec3::new(30.0, 0.5, 30.0)));
        let floor_pose = to_rapier_pose(Vec3::new(0.0, -0.5, 0.0), Quat::IDENTITY);
        let opts = cast_opts(Vec3::X, 0.05, 0.02);
        let mut blocked = Vec::new();
        for (half_height, radius) in [(0.4, 0.4), (0.5, 0.3), (0.8, 0.4), (0.6, 0.3)] {
            let capsule = Capsule::new_y(half_height, radius);
            for step in 0..400_u16 {
                let x = f32::from(step) * 0.031_25 + 0.017_3;
                for gap_mm in 0..25_u8 {
                    let gap = f32::from(gap_mm) * 1.0e-3 + 1.57e-5;
                    let at = Vec3::new(x, half_height + radius + gap, 0.0);
                    let pose = to_rapier_pose(at, Quat::IDENTITY);
                    let hit =
                        cast_against_collider(&floor_pose, &floor, &pose, &capsule, &opts, opts.max_toi);
                    if let Some((toi, normal, _)) = hit {
                        blocked.push((at, toi, normal));
                    }
                }
            }
        }
        assert!(
            blocked.is_empty(),
            "{} casts stopped, the first {:?}",
            blocked.len(),
            blocked.first()
        );
    }

    /// A walked cast ends where the gap is the target distance, and stays a miss when the travel
    /// is too short, runs along the collider or leads away from it.
    #[test]
    fn a_walked_cast_ends_at_the_target_distance_and_keeps_its_misses() {
        let cube = Cuboid::new(to_rapier_vec3(Vec3::ONE));
        let cube_pose = to_rapier_pose(Vec3::ZERO, Quat::IDENTITY);
        let capsule = Capsule::new_y(0.6, 0.3);
        // The capsule's lower end is 0.5 m above the cube's top.
        let pose = to_rapier_pose(Vec3::new(0.2, 2.4, -0.1), Quat::IDENTITY);
        let walk = |dir: Vec3, max_toi: f32, target: f32| {
            let opts = cast_opts(dir, max_toi, target);
            advance_to_contact(&cube_pose, &cube, &pose, &capsule, &opts, max_toi, false)
        };
        let Walked::Hit(toi, normal, witness) = walk(Vec3::NEG_Y, 1.0, 0.02) else {
            panic!("the cube is within reach of the cast");
        };
        assert!((toi - 0.48).abs() < 1.0e-4, "time of impact {toi}");
        assert!(normal.y > 0.999, "normal {normal:?}");
        assert!(
            (witness - Vec3::new(0.2, 1.0, -0.1)).length() < 1.0e-3,
            "witness {witness:?}"
        );
        // A target of zero ends at the touch.
        let Walked::Hit(toi, _, _) = walk(Vec3::NEG_Y, 1.0, 0.0) else {
            panic!("the cube is within reach of the cast to the touch");
        };
        assert!((toi - 0.5).abs() < 1.0e-4, "time of impact {toi}");
        // A direction of another length: the time of impact is in units of that length.
        let Walked::Hit(toi, _, _) = walk(Vec3::new(0.0, -2.0, 0.0), 1.0, 0.02) else {
            panic!("the cube is within reach of the longer cast");
        };
        assert!((toi - 0.24).abs() < 1.0e-4, "time of impact {toi}");
        assert_eq!(
            walk(Vec3::NEG_Y, 0.4, 0.02),
            Walked::Miss,
            "0.4 m of travel does not reach"
        );
        assert_eq!(
            walk(Vec3::NEG_Y, 0.4999, 0.0),
            Walked::Miss,
            "the touch is past the travel"
        );
        assert_eq!(
            walk(Vec3::X, 1.0, 0.02),
            Walked::Miss,
            "travel along the top never arrives"
        );
        assert_eq!(
            walk(Vec3::Y, 1.0, 0.02),
            Walked::Miss,
            "travel away never arrives"
        );
    }

    /// A cast onto a collider that is turned and away from the origin answers in world space,
    /// from the walk and from the checked library cast alike.
    #[test]
    fn a_cast_onto_a_turned_collider_answers_in_world_space() {
        let cube = Cuboid::new(to_rapier_vec3(Vec3::ONE));
        let tilt = Quat::from_rotation_z(core::f32::consts::FRAC_PI_6);
        let center = Vec3::new(5.0, 3.0, -2.0);
        let cube_pose = to_rapier_pose(center, tilt);
        let up = tilt * Vec3::Y;
        let capsule = Capsule::new_y(0.6, 0.3);
        // The center of the capsule's lower cap, over the cube's tilted top face.
        let low = center + Vec3::new(-0.3, 2.0, 0.0);
        let pose = to_rapier_pose(low + Vec3::new(0.0, 0.6, 0.0), Quat::IDENTITY);
        for target in [0.0, 0.02] {
            let opts = cast_opts(Vec3::NEG_Y, 2.0, target);
            let expected = (up.dot(low - center) - 1.3 - target) / up.y;
            let touch = low - Vec3::new(0.0, expected, 0.0) - up * (0.3 + target);
            let walked = advance_to_contact(&cube_pose, &cube, &pose, &capsule, &opts, opts.max_toi, false);
            let Walked::Hit(toi, normal, witness) = walked else {
                panic!("the walk reaches the tilted face, got {walked:?}");
            };
            assert!(
                (toi - expected).abs() < 1.0e-4,
                "walked time of impact {toi}, expected {expected}"
            );
            assert!(normal.dot(up) > 0.9999, "walked normal {normal:?}");
            assert!(
                (witness - touch).length() < 1.0e-4,
                "walked witness {witness:?}, expected {touch:?}"
            );
            let Some((toi, normal, witness)) =
                cast_against_collider(&cube_pose, &cube, &pose, &capsule, &opts, opts.max_toi)
            else {
                panic!("the cast reaches the tilted face");
            };
            assert!(
                (toi - expected).abs() < 1.0e-4,
                "time of impact {toi}, expected {expected}"
            );
            assert!(normal.dot(up) > 0.9999, "normal {normal:?}");
            // The library's cast places its witness on the face, to a few millimeters along it.
            assert!(
                (up.dot(witness - center) - 1.0).abs() < 1.0e-3,
                "witness {witness:?} is off the face"
            );
            assert!(
                (witness - touch).length() < 1.0e-2,
                "witness {witness:?}, expected {touch:?}"
            );
        }
    }

    fn test_app() -> App {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed).add_plugins(crate::PhysicsPlugin);
        app
    }

    /// A capsule sunk 5 mm into the top face of a slab tilted 30 degrees is pushed out along the
    /// face's world-space normal.
    #[test]
    fn a_capsule_sunk_into_a_tilted_slab_is_pushed_out_along_the_face_normal() {
        let mut app = test_app();
        let tilt = Quat::from_rotation_z(core::f32::consts::FRAC_PI_6);
        let center = Vec3::new(4.0, 2.0, 0.0);
        app.world_mut().spawn((
            Transform {
                translation: center,
                rotation: tilt,
                scale: Vec3::ONE,
            },
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(3.0, 0.5, 3.0),
                },
                ..Collider::default()
            },
        ));
        for _ in 0..5 {
            app.update();
        }
        let up = tilt * Vec3::Y;
        // The center of the capsule's lower cap, 5 mm nearer the face than the cap's radius.
        let low = center + up * (0.5 + 0.3 - 0.005);
        let dt = 1.0 / 60.0;
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        let moved = move_character(
            &mut physics,
            &CharacterBody::default(),
            0.3,
            0.6,
            (low + Vec3::new(0.0, 0.6, 0.0), Quat::IDENTITY),
            Vec3::ZERO,
            50.0_f32.to_radians(),
            0.0,
            0.0,
            None,
            dt,
            dt,
        );
        let push = moved.translation;
        assert!(push.length() > 4.0e-3 && push.length() < 3.0e-2, "push {push:?}");
        assert!(
            push.normalize_or_zero().dot(up) > 0.999,
            "push {push:?}, face normal {up:?}"
        );
    }

    /// Queries, `move_character` (stair climb + dynamic push + kinematic carry),
    /// `move_anchored_character`, and `capsule_has_headroom` use `CoreQueryIndex` exclusively
    /// and trigger zero rapier compatibility materializations (`bodies`, `colliders`,
    /// `islands`, `broad_phase`), while ordinary steps sync the index incrementally.
    #[test]
    fn queries_and_character_moves_never_materialize_rapier_views_and_sync_incrementally() {
        let mut app = test_app();
        // Ground plate + stair + dynamic box + moving kinematic deck.
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(20.0, 0.5, 20.0),
                },
                ..Collider::default()
            },
        ));
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(1.5, 0.08, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(1.0, 0.08, 2.0),
                },
                ..Collider::default()
            },
        ));
        let crate_e = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.9, 0.5, 3.0)),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::splat(0.5),
                    },
                    friction: 0.0,
                    ..Collider::default()
                },
                Velocity::default(),
            ))
            .id();
        // Extra static grid so the step sync has unmoved colliders to skip.
        for i in 0..24 {
            app.world_mut().spawn((
                Transform::from_translation(Vec3::new(-10.0 - i as f32 * 2.0, 0.5, -10.0)),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::splat(0.4),
                    },
                    ..Collider::default()
                },
            ));
        }

        for _ in 0..5 {
            app.update();
        }

        let dt = 1.0 / 60.0;
        let rest_y = 0.6 + 0.3 + 0.02;

        // The first query syncs the whole index; the next step + query must sync incrementally.
        {
            let physics = app.world().resource::<PhysicsWorld>();
            let scope = QueryScope {
                layers: None,
                from_layer: None,
                layer_mask: Some(u32::MAX),
                exclude_sensors: true,
                complex: false,
                allow: &|_| true,
            };
            assert!(
                physics
                    .ray_closest(&scope, Vec3::new(0.9, 5.0, 3.0), Vec3::NEG_Y, 10.0)
                    .is_some()
            );
            assert!(
                !physics
                    .ray_all(&scope, Vec3::new(0.9, 5.0, 3.0), Vec3::NEG_Y, 10.0)
                    .is_empty()
            );
            assert!(
                physics
                    .overlap_box(&scope, Vec3::new(0.0, 0.0, 2.0), Vec3::new(2.0, 2.0, 4.0))
                    .iter()
                    .any(|&(_, e)| e == crate_e)
            );
            assert!(
                physics
                    .closest_point(&scope, Vec3::new(0.9, 3.0, 3.0), 10.0)
                    .is_some()
            );
            assert!(capsule_has_headroom(
                physics,
                0.3,
                0.6,
                Vec3::new(0.0, rest_y, 0.0),
                0.5,
                0.02,
                None,
            ));
        }

        // Character push into the dynamic box + anchored move + walk over stair.
        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            let push = move_character(
                &mut physics,
                &CharacterBody::default(),
                0.3,
                0.6,
                (Vec3::new(0.0, rest_y, 3.0), Quat::IDENTITY),
                Vec3::new(0.3, 0.0, 0.0),
                50.0_f32.to_radians(),
                0.0,
                0.0,
                None,
                dt,
                dt,
            );
            assert!(push.hits.contains(&crate_e));

            let anchored = move_anchored_character(
                &mut physics,
                &CharacterBody::default(),
                0.3,
                0.6,
                (Vec3::new(0.0, rest_y, 0.0), Quat::IDENTITY),
                Vec3::new(0.05, -0.05, 0.0),
                50.0_f32.to_radians(),
                0.25,
                0.2,
                None,
                dt,
                dt,
            );
            assert!(anchored.grounded);
        }

        // Step once (the pushed crate moves, static grid stays still) and query again -> incremental sync.
        app.update();
        let vel = app.world().get::<Velocity>(crate_e).cloned().unwrap_or_default();
        assert!(vel.linear.x > 0.0, "push impulse moved dynamic crate: {vel:?}");

        {
            let physics = app.world().resource::<PhysicsWorld>();
            let scope = QueryScope {
                layers: None,
                from_layer: None,
                layer_mask: Some(u32::MAX),
                exclude_sensors: true,
                complex: false,
                allow: &|_| true,
            };
            let hit = physics.ray_closest(&scope, Vec3::new(0.9, 5.0, 3.0), Vec3::NEG_Y, 10.0);
            assert!(hit.is_some());

            let state = physics.backend.v2.read();
            let idx = state.lock_query_index();
            assert!(
                idx.incremental_syncs >= 1,
                "expected incremental step sync after single step, got inc={} full={}",
                idx.incremental_syncs,
                idx.full_syncs
            );
            assert!(
                idx.incremental_updated_colliders < 10,
                "incremental sync touched {} colliders (expected only awake moving bodies)",
                idx.incremental_updated_colliders
            );
            drop(idx);
            drop(state);

            assert_eq!(physics.bodies.compat_materializations(), 0, "bodies materialized");
            assert_eq!(
                physics.colliders.compat_materializations(),
                0,
                "colliders materialized"
            );
            assert_eq!(
                physics.islands.compat_materializations(),
                0,
                "islands materialized"
            );
            assert_eq!(
                physics.broad_phase.compat_materializations(),
                0,
                "broad_phase materialized"
            );
        }
    }

    /// Asking for a rise that is not a number asks for nothing, as the 2D query answers. It must
    /// not turn into an unlimited cast that meets a ceiling far above.
    #[test]
    fn a_nan_rise_does_not_cast_without_a_limit() {
        let mut physics = PhysicsWorld::default();
        let body = physics
            .spawn_body(&crate::BodyDescriptor::static_body().with_translation(Vec3::new(0.0, 50.0, 0.0)));
        physics.spawn_collider(&crate::ColliderDescriptor::cuboid(5.0, 0.5, 5.0), Some(body));
        physics.step_simulation(Vec3::ZERO, 1.0 / 60.0);
        let room = |rise: f32| capsule_has_headroom(&physics, 0.3, 0.5, Vec3::Y, rise, 0.02, None);
        assert!(room(1.0));
        assert!(!room(100.0));
        assert!(!room(f32::INFINITY));
        assert!(room(f32::NAN));
    }
}
