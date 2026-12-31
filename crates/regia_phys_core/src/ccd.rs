// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/solver.c (b3ContinuousQueryCallback, b3IsShapeFast, b3SolveContinuous, b3FinalizeBodiesTask fast
// body selection), src/body.h (b3MakeRelativeSweep), src/shape.c (b3ShapeTimeOfImpact,
// b3ComputeShapeMinExtent, b3GetShapeCentroid, b3MakeShapeProxy), and src/aabb.h
// (b3FarthestPointOnAABB), MIT licence.
//! Continuous collision detection: speculative margins, fast-body sweeps and time of impact.
//!
//! Two mechanisms work together to stop fast bodies from tunneling through thin obstacles:
//!
//! 1. **Speculative contacts.** Narrowphase manifolds keep contact points out to
//!    [`SPECULATIVE_DISTANCE`], and the contact solver applies positive speculative velocity bias
//!    `s / h` (`mass_scale = 1`, `impulse_scale = 0`) to separated points in push and relax (zero
//!    bias in relax when penetrating). When the continuous pass rewinds a body to its time of
//!    impact, the contact is flagged with `had_time_of_impact` and held rigid at
//!    [`TOI_RIGID_SEPARATION`] on the next step.
//! 2. **Time-of-impact sweeps.** At the end of a step, dynamic bodies whose motion exceeds
//!    `safety_factor * min_extent` are swept over `[0, 1]` using [`time_of_impact`] and rewound to
//!    their earliest solid hit pose.
//!
//! ## Sweep rules (Box3D `b3SolveContinuous` and `b3ContinuousQueryCallback`)
//!
//! The stage order follows pinned upstream `solver.c`. Adaptations and additions are recorded in
//! ADR-14297 and ADR-14361; this is not a bit-for-bit upstream implementation.
//!
//! - **Non-bullet fast bodies sweep static shapes only.** A non-bullet body enters the continuous
//!   pass when `max(max_delta_position, max_velocity * dt) > safety_factor * min_extent`, and a
//!   shape on that body is swept only when its own motion over the step (centroid travel plus
//!   `rotation_chord * radius`) exceeds `safety_factor * shape_min_extent`.
//! - **Bullets sweep static, kinematic and non-bullet dynamic bodies.** A dynamic body with
//!   [`BodyDef::is_bullet`](crate::BodyDef::is_bullet) set runs in the bullet pass after all
//!   non-bullet bodies have finalized their end-of-step poses and bounding boxes, sweeping against
//!   static shapes, kinematic bodies and non-bullet dynamic bodies via `make_relative_sweep`.
//!   Because non-bullet bodies advance `center0`/`rotation0` during finalize (matching upstream
//!   `solver.c`), their target sweep sits at their end-of-step pose.
//! - **Bullet against bullet has no time of impact.** Two bodies that both have `is_bullet` set
//!   skip each other in the continuous pass and may pass through each other at high closing speed.
//!   Likewise, two fast dynamic bodies without `is_bullet` never sweep against each other and may
//!   pass through each other. **Remedy:** mark **one** of the two bodies as a bullet.
//! - **Non-convex moving shapes have no time of impact.** Only convex shapes (sphere, capsule,
//!   hull) sweep as moving shapes, including eligible compound children with their local transforms.
//!   Meshes, height fields and half-spaces do not move through CCD. Static mesh/height-field targets
//!   use front-facing triangle TOI through their BVH/grid queries; non-static triangle targets skip.
//! - **Sensors never stop a body.** A sensor shape never reduces the sweep hit fraction. When both
//!   the sensor and the fast shape have `enable_sensor_events` set, every sensor crossed strictly
//!   before the first solid hit can emit a [`ContinuousSensorHit`]. The first eight real crossings
//!   per moving child in candidate order fit the buffer; misses and equal-fraction hits consume no
//!   slot. Later candidates overflow. Crossings at or after the final solid hit are discarded.
//! - **Filters and pre-solve vetoes match discrete contacts.** Shape [`Filter`] masks and groups,
//!   the world's custom pair filter callback, and the pre-solve callback are honored by the sweep
//!   in the same way as by discrete contact generation and update.
//! - **Only the fast body is rewound.** On a hit (`0 < fraction < 1`), the fast body is placed at
//!   its time-of-impact pose, its velocity is corrected for the lost gravity interval
//!   `(1 - fraction) * dt`, its `had_time_of_impact` flag is set, and the **other** body keeps its
//!   end-of-step pose.
//! - **Speed cap.** [`WorldDef::max_linear_speed`](crate::WorldDef::max_linear_speed) defaults to
//!   `400.0` m/s (upstream `types.c`). Scenes with projectiles faster than 400 m/s must raise
//!   `max_linear_speed` or the solver clamps them to the cap before the continuous pass runs.
//! - **Order independence.** Each fast body's pass writes only that body. Sensor and hit events
//!   emitted by the continuous pass are sorted by fraction first, then body/child ids, so the
//!   world state and [`StateHash`] do not depend on the order in which fast bodies are processed.

use core::slice;

use crate::body::{Body, BodyType, Filter, NULL};
use crate::constants::{HUGE, LINEAR_SLOP, SPECULATIVE_DISTANCE, TOI_RIGID_SEPARATION};
use crate::contact::Contact;
use crate::float::det_max;
use crate::geom::shape::Shape;
use crate::geom::tri_source::TriangleSource;
use crate::hash::{Mix, StateHash};
use crate::island::DISABLED_SET;
use crate::linalg::{Aabb, Transform, Vec3, mul_sub};
use crate::narrow::distance::{
    ShapeProxy, Sweep, ToiInput, ToiOutput, ToiState, get_point_support, get_proxy_support,
    get_sweep_transform, time_of_impact,
};
use crate::narrow::hull::{Hull, transform_aabb};
use crate::narrow::vec_math::{
    Plane, abs_f, dot, inv_mul_quat, inv_rotate_vector, invert_transform, lerp, mul_transforms, nlerp,
    rotate_vector, transform_point,
};
use crate::state::{DetReader, DetStateError, DetWriter};
use crate::world::{BodyId, World};

/// Maximum sensor crossings recorded per fast shape during one continuous sweep
/// (`B2_MAX_CONTINUOUS_SENSOR_HITS`).
pub const MAX_CONTINUOUS_SENSOR_HITS: usize = 8;

/// Shape classes checked by [`SweepShapeKind::supports_continuous_sweep`].
///
/// Mirrors Box3D's shape-type skip in `b3SolveContinuous` for individual shape children.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepShapeKind {
    /// Convex sphere.
    Sphere,
    /// Convex capsule.
    Capsule,
    /// Convex hull (including boxes).
    Hull,
    /// Unbounded half-space.
    HalfSpace,
    /// Static triangle mesh.
    Mesh,
    /// Static height field.
    HeightField,
}

impl SweepShapeKind {
    /// Whether this shape kind may sweep as the moving shape in the continuous pass.
    ///
    /// Convex shapes (`Sphere`, `Capsule`, `Hull`) return `true`; `Mesh`, `HeightField` and
    /// `HalfSpace` return `false`.
    pub const fn supports_continuous_sweep(self) -> bool {
        matches!(self, Self::Sphere | Self::Capsule | Self::Hull)
    }
}

/// Whether `shape` contains a convex part eligible to move in a continuous sweep.
pub fn shape_supports_continuous_sweep(shape: &Shape) -> bool {
    if let Shape::Compound(compound) = shape {
        return compound
            .children()
            .iter()
            .any(|child| shape_supports_continuous_sweep(&child.shape));
    }
    let kind = match shape {
        Shape::Sphere(_) => SweepShapeKind::Sphere,
        Shape::Capsule(_) => SweepShapeKind::Capsule,
        Shape::Hull(_) => SweepShapeKind::Hull,
        Shape::HalfSpace(_) => SweepShapeKind::HalfSpace,
        Shape::Mesh(_) | Shape::Compound(_) => SweepShapeKind::Mesh,
        Shape::HeightField(_) => SweepShapeKind::HeightField,
    };
    kind.supports_continuous_sweep()
}

/// A sensor crossed by a fast body during continuous collision strictly before its first solid hit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContinuousSensorHit {
    /// Body owning the sensor shape.
    pub sensor_body: BodyId,
    /// Stored compound child index on `sensor_body`, or zero for a non-compound shape.
    pub sensor_shape: usize,
    /// Fast body that crossed the sensor.
    pub visitor_body: BodyId,
    /// Stored compound child index on `visitor_body`, or zero for a non-compound shape.
    pub visitor_shape: usize,
    /// Sweep fraction in `[0, 1)` where the crossing occurred.
    pub fraction: f32,
}

impl ContinuousSensorHit {
    // Nonnegative finite fractions have monotonic IEEE bits; both zero signs share a key.
    pub(crate) fn sort_key(&self) -> (u32, BodyId, usize, BodyId, usize) {
        (
            if self.fraction == 0.0 {
                0
            } else {
                self.fraction.to_bits()
            },
            self.sensor_body,
            self.sensor_shape,
            self.visitor_body,
            self.visitor_shape,
        )
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.i32(self.sensor_body.raw());
        w.u32(self.sensor_shape as u32);
        w.i32(self.visitor_body.raw());
        w.u32(self.visitor_shape as u32);
        w.f32(self.fraction);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            sensor_body: BodyId::from_raw(r.i32()?),
            sensor_shape: r.u32()? as usize,
            visitor_body: BodyId::from_raw(r.i32()?),
            visitor_shape: r.u32()? as usize,
            fraction: r.f32()?,
        })
    }
}

impl StateHash for ContinuousSensorHit {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(i64::from(self.sensor_body.raw()) as u64);
        mix.u64(self.sensor_shape as u64);
        mix.u64(i64::from(self.visitor_body.raw()) as u64);
        mix.u64(self.visitor_shape as u64);
        mix.f32(self.fraction);
    }
}

/// A solid time-of-impact hit produced by the continuous pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContinuousHitEvent {
    /// Fast body that was rewound to the impact pose.
    pub fast_body: BodyId,
    /// Stored compound child index on `fast_body`, or zero for a non-compound shape.
    pub fast_shape: usize,
    /// Target body that stopped `fast_body`.
    pub target_body: BodyId,
    /// Stored compound child index on `target_body`, or zero for a non-compound shape.
    pub target_shape: usize,
    /// World-space contact point at the time of impact.
    pub point: Vec3,
    /// Unit surface normal pointing from `target_body` toward `fast_body`.
    pub normal: Vec3,
    /// Sweep fraction in `(0, 1)` where `fast_body` stopped.
    pub fraction: f32,
}

impl ContinuousHitEvent {
    // Nonnegative finite fractions have monotonic IEEE bits; both zero signs share a key.
    pub(crate) fn sort_key(&self) -> (u32, BodyId, usize, BodyId, usize) {
        (
            if self.fraction == 0.0 {
                0
            } else {
                self.fraction.to_bits()
            },
            self.fast_body,
            self.fast_shape,
            self.target_body,
            self.target_shape,
        )
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.i32(self.fast_body.raw());
        w.u32(self.fast_shape as u32);
        w.i32(self.target_body.raw());
        w.u32(self.target_shape as u32);
        self.point.save(w);
        self.normal.save(w);
        w.f32(self.fraction);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            fast_body: BodyId::from_raw(r.i32()?),
            fast_shape: r.u32()? as usize,
            target_body: BodyId::from_raw(r.i32()?),
            target_shape: r.u32()? as usize,
            point: Vec3::load(r)?,
            normal: Vec3::load(r)?,
            fraction: r.f32()?,
        })
    }
}

impl StateHash for ContinuousHitEvent {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(i64::from(self.fast_body.raw()) as u64);
        mix.u64(self.fast_shape as u64);
        mix.u64(i64::from(self.target_body.raw()) as u64);
        mix.u64(self.target_shape as u64);
        self.point.hash_into(mix);
        self.normal.hash_into(mix);
        mix.f32(self.fraction);
    }
}

/// Diagnostic counters from the last step's continuous collision pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContinuousStats {
    /// Non-bullet fast bodies handed to continuous collision against static shapes.
    pub fast_non_bullet_bodies: usize,
    /// Fast bullet bodies handed to the bullet pass.
    pub bullet_bodies: usize,
    /// Fast bodies rewound to a solid time-of-impact pose (`fraction < 1.0`).
    pub toi_hits: usize,
    /// Peak outer GJK distance iterations in a single TOI query this step.
    pub max_distance_iterations: i32,
    /// Peak push-back iterations in a single TOI query this step.
    pub max_push_back_iterations: i32,
    /// Peak root-finder iterations in a single TOI query this step.
    pub max_root_iterations: i32,
}

/// Candidate body index lists grouped by body type for a step's continuous passes.
#[derive(Clone, Debug, Default)]
pub(crate) struct ContinuousTargets {
    pub static_ids: Vec<i32>,
    /// Fat box of each entry of `static_ids`, packed: every fast body tests every static box, and
    /// continuous collision never moves a static body.
    pub static_boxes: Vec<Aabb>,
    pub kinematic_ids: Vec<i32>,
    pub dynamic_ids: Vec<i32>,
}

impl ContinuousTargets {
    /// Partition live, enabled, non-query-only bodies in ascending body-id order into these lists,
    /// keeping their capacity so a steady step does not allocate.
    pub fn rebuild(&mut self, bodies: &[Body]) {
        self.static_ids.clear();
        self.static_boxes.clear();
        self.kinematic_ids.clear();
        self.dynamic_ids.clear();
        for (idx, body) in bodies.iter().enumerate() {
            // Query-only shapes are seen by scene queries only, never by continuous collision.
            if !body.alive || body.set_index == DISABLED_SET || body.shape.query_only {
                continue;
            }
            let id = idx as i32;
            match body.body_type {
                BodyType::Static => {
                    self.static_ids.push(id);
                    self.static_boxes.push(body.shape.fat_aabb);
                }
                BodyType::Kinematic => self.kinematic_ids.push(id),
                BodyType::Dynamic => self.dynamic_ids.push(id),
            }
        }
    }
}

/// The deepest separation the contact solver pushes against. After a time-of-impact rewind the pair
/// starts at [`TOI_RIGID_SEPARATION`], and the solver must not push it any deeper; without one the
/// floor is unbounded.
pub(crate) fn separation_floor(had_time_of_impact: bool) -> f32 {
    if had_time_of_impact {
        TOI_RIGID_SEPARATION
    } else {
        -f32::MAX
    }
}

/// Box3D's fast-body test (`b3FinalizeBodiesTask`): the step's largest point motion exceeds
/// `safety_factor * min_extent`.
pub fn is_fast(
    max_delta_position: f32,
    max_velocity: f32,
    dt: f32,
    min_extent: f32,
    safety_factor: f32,
) -> bool {
    det_max(max_delta_position, max_velocity * dt) > safety_factor * min_extent
}

/// Box3D's `b3FarthestPointOnAABB`: the corner of `b` farthest from `p`.
#[inline]
fn farthest_point_on_aabb(b: Aabb, p: Vec3) -> Vec3 {
    Vec3::new(
        if (p.x - b.lower.x) > (b.upper.x - p.x) {
            b.lower.x
        } else {
            b.upper.x
        },
        if (p.y - b.lower.y) > (b.upper.y - p.y) {
            b.lower.y
        } else {
            b.upper.y
        },
        if (p.z - b.lower.z) > (b.upper.z - p.z) {
            b.lower.z
        } else {
            b.upper.z
        },
    )
}

/// Box3D's `b3GetShapeCentroid`: local centroid of `shape`.
pub(crate) fn shape_local_centroid(shape: &Shape) -> Vec3 {
    match shape {
        Shape::Sphere(s) => s.center,
        Shape::Capsule(c) => Vec3::lerp(c.center1, c.center2, 0.5),
        Shape::Hull(h) => h.center,
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => Vec3::ZERO,
    }
}

/// Box3D's `b3ComputeShapeMinExtent`: smallest extent of `shape`.
pub(crate) fn shape_min_extent(shape: &Shape) -> f32 {
    match shape {
        Shape::Sphere(s) => s.radius,
        Shape::Capsule(c) => c.radius,
        Shape::Hull(h) => h.inner_radius,
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => HUGE,
    }
}

/// Radius from `shape`'s local centroid used by [`is_shape_fast`] and rotational AABB inflation.
fn shape_sweep_radius(shape: &Shape) -> f32 {
    match shape {
        Shape::Sphere(s) => s.radius,
        Shape::Capsule(c) => 0.5 * c.center1.distance(c.center2) + c.radius,
        Shape::Hull(h) => {
            let local_centroid = h.center;
            let farthest = farthest_point_on_aabb(h.aabb, local_centroid);
            farthest.distance(local_centroid)
        }
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => 0.0,
    }
}

/// Box3D's `b3IsShapeFast`: whether a shape's step motion (centroid travel plus rotational arc
/// `rotation_chord * radius`) exceeds `safety_factor * min_extent`.
pub fn is_shape_fast(
    shape: &Shape,
    centroid1: Vec3,
    centroid2: Vec3,
    rotation_chord: f32,
    safety_factor: f32,
) -> bool {
    if matches!(shape, Shape::HalfSpace(_)) {
        return true;
    }
    let radius = shape_sweep_radius(shape);
    let min_extent = shape_min_extent(shape);
    let max_motion = centroid1.distance(centroid2) + rotation_chord * radius;
    max_motion > safety_factor * min_extent
}

/// Box3D's `b3MakeRelativeSweep`: build a sweep of `body` re-centered at `base`.
pub(crate) fn make_relative_sweep(body: &Body, base: Vec3) -> Sweep {
    Sweep {
        local_center: body.local_center,
        c1: body.center0 - base,
        c2: body.center - base,
        q1: body.rotation0,
        q2: body.transform.q,
    }
}

/// Union of two axis-aligned bounding boxes.
#[inline]
fn aabb_union(a: Aabb, b: Aabb) -> Aabb {
    Aabb {
        lower: a.lower.min(b.lower),
        upper: a.upper.max(b.upper),
    }
}

/// Time of impact between a half-space `plane` on body A and a convex proxy `proxy_b` on body B.
///
/// Mirrors `time_of_impact`'s `FaceA` separation branch so fast spheres, capsules and hulls stop
/// cleanly against static or kinematic half-space walls and floors.
fn half_space_time_of_impact(
    plane: &Plane,
    proxy_b: ShapeProxy<'_>,
    sweep_a: &Sweep,
    sweep_b: &Sweep,
    max_fraction: f32,
) -> ToiOutput {
    let mut output = ToiOutput {
        state: ToiState::Unknown,
        fraction: -1.0,
        ..ToiOutput::default()
    };

    let target = det_max(LINEAR_SLOP, proxy_b.radius);
    let tolerance = 0.25 * LINEAR_SLOP;

    let find_min = |t: f32| -> (f32, usize, Vec3, Vec3) {
        let xf_a = get_sweep_transform(sweep_a, t);
        let xf_b = get_sweep_transform(sweep_b, t);
        let normal = rotate_vector(xf_a.q, plane.normal);
        let p_a = transform_point(xf_a, plane.normal.scale(plane.offset));
        let axis_b = inv_rotate_vector(xf_b.q, -normal);
        let index_b = get_proxy_support(&proxy_b, axis_b);
        let p_b = transform_point(xf_b, proxy_b.points[index_b]);
        (dot(p_b - p_a, normal), index_b, normal, p_b)
    };

    let evaluate = |index_b: usize, t: f32| -> f32 {
        let xf_a = get_sweep_transform(sweep_a, t);
        let xf_b = get_sweep_transform(sweep_b, t);
        let normal = rotate_vector(xf_a.q, plane.normal);
        let p_a = transform_point(xf_a, plane.normal.scale(plane.offset));
        let p_b = transform_point(xf_b, proxy_b.points[index_b]);
        dot(p_b - p_a, normal)
    };

    let set_hit_point = |out: &mut ToiOutput, sep: f32, normal: Vec3, p_b: Vec3| {
        let on_plane = mul_sub(p_b, sep, normal);
        let on_b = mul_sub(p_b, proxy_b.radius, normal);
        out.point = lerp(on_plane, on_b, 0.5);
        out.normal = normal;
    };

    let mut t1 = 0.0f32;
    let max_iterations = 25;
    let max_push_back_iterations = proxy_b.points.len().max(1) as i32;
    let mut distance_iterations = 0;

    loop {
        let (s0, _, normal0, p_b0) = find_min(t1);
        output.distance = s0;
        output.distance_iterations += 1;
        distance_iterations += 1;

        if s0 <= 0.0 {
            output.state = ToiState::Overlapped;
            output.fraction = 0.0;
            set_hit_point(&mut output, s0, normal0, p_b0);
            break;
        }

        if s0 <= target + tolerance {
            output.state = ToiState::Hit;
            output.fraction = t1;
            set_hit_point(&mut output, s0, normal0, p_b0);
            break;
        }

        if distance_iterations == max_iterations {
            output.state = ToiState::Failed;
            output.fraction = t1;
            set_hit_point(&mut output, s0, normal0, p_b0);
            break;
        }

        let mut done = false;
        let mut t2 = max_fraction;
        let mut push_back_iterations = 0;

        loop {
            let (mut s2, index_b, normal2, p_b2) = find_min(t2);
            if s2 - target > tolerance {
                output.state = ToiState::Separated;
                output.fraction = max_fraction;
                done = true;
                break;
            }
            if s2 >= target - tolerance {
                t1 = t2;
                break;
            }

            let mut s1 = evaluate(index_b, t1);
            if s1 < target - tolerance {
                output.state = ToiState::Failed;
                output.fraction = t1;
                set_hit_point(&mut output, s0, normal0, p_b0);
                done = true;
                break;
            }
            if s1 <= target + tolerance {
                output.state = ToiState::Hit;
                output.fraction = t1;
                set_hit_point(&mut output, s0, normal0, p_b0);
                done = true;
                break;
            }

            let mut root_iterations = 0;
            let max_root_iterations = 50;
            let mut a1 = t1;
            let mut a2 = t2;
            loop {
                let t = if root_iterations & 1 != 0 {
                    a1 + (target - s1) * (a2 - a1) / (s2 - s1)
                } else {
                    0.5 * (a1 + a2)
                };
                output.root_iterations += 1;
                root_iterations += 1;

                let s = evaluate(index_b, t);
                if abs_f(s - target) <= tolerance {
                    t2 = t;
                    break;
                }
                if s > target {
                    a1 = t;
                    s1 = s;
                } else {
                    a2 = t;
                    s2 = s;
                }
                if root_iterations == max_root_iterations {
                    t2 = 0.5 * (a1 + a2);
                    break;
                }
            }

            let _ = (normal2, p_b2);
            output.push_back_iterations += 1;
            push_back_iterations += 1;
            if push_back_iterations == max_push_back_iterations {
                t1 = t2;
                break;
            }
        }

        if done {
            break;
        }
    }

    output
}

fn separated(max_fraction: f32) -> ToiOutput {
    ToiOutput {
        state: ToiState::Separated,
        fraction: max_fraction,
        ..ToiOutput::default()
    }
}

/// Express a body sweep in a child's local coordinates; its center still follows the body arc.
fn child_sweep(sweep: &Sweep, local: Transform) -> Sweep {
    Sweep {
        local_center: local.q.inv_rotate(sweep.local_center - local.p),
        q1: sweep.q1.mul_quat(local.q),
        q2: sweep.q2.mul_quat(local.q),
        ..*sweep
    }
}

/// Box3D's `b3ShapeTimeOfImpact` over [`Shape`]: sweep convex parts of `shape_b` against `shape_a`.
///
/// Compounds apply each child's local transform. Mesh and height-field targets must have a static
/// sweep and use front-facing triangle TOI; mesh, height-field and half-space moving parts skip.
/// The result is the earliest part hit. World event accessors additionally identify the child ids.
pub fn shape_time_of_impact(
    shape_a: &Shape,
    shape_b: &Shape,
    sweep_a: &Sweep,
    sweep_b: &Sweep,
    max_fraction: f32,
) -> ToiOutput {
    shape_toi(
        shape_a,
        shape_b,
        sweep_a,
        sweep_b,
        max_fraction,
        TriangleCull::SweptBounds,
    )
}

/// Which triangles of a mesh or height field a sweep leaves out before the time-of-impact query.
/// Every rule leaves out a triangle the moving centroid starts behind.
#[derive(Clone, Copy)]
enum TriangleCull {
    /// Triangles whose plane the bounds of the whole swept shape do not reach.
    SweptBounds,
    /// Planar worlds: triangles the centroid approaches by less than `max(factor * min_extent,
    /// LINEAR_SLOP)` over the step and ends farther than that from. The contacts of the next step
    /// take over.
    CentroidTravel(f32),
    /// Planar sensors: no other triangle.
    StartSide,
}

impl TriangleCull {
    fn of(world: &World, is_sensor: bool, safety_factor: f32) -> Self {
        if world.def().planar.is_none() {
            Self::SweptBounds
        } else if is_sensor {
            Self::StartSide
        } else {
            Self::CentroidTravel(safety_factor)
        }
    }
}

fn shape_toi(
    shape_a: &Shape,
    shape_b: &Shape,
    sweep_a: &Sweep,
    sweep_b: &Sweep,
    max_fraction: f32,
    cull: TriangleCull,
) -> ToiOutput {
    if let Shape::Compound(compound) = shape_b {
        let mut best = separated(max_fraction);
        for child in compound.children() {
            if !shape_supports_continuous_sweep(&child.shape) {
                continue;
            }
            let output = shape_toi(
                shape_a,
                &child.shape,
                sweep_a,
                &child_sweep(sweep_b, child.transform),
                best.fraction,
                cull,
            );
            if output.state != ToiState::Separated && output.fraction < best.fraction {
                best = output;
            }
        }
        return best;
    }
    if let Shape::Compound(compound) = shape_a {
        let mut best = separated(max_fraction);
        for child in compound.children() {
            let output = shape_toi(
                &child.shape,
                shape_b,
                &child_sweep(sweep_a, child.transform),
                sweep_b,
                best.fraction,
                cull,
            );
            if output.state != ToiState::Separated && output.fraction < best.fraction {
                best = output;
            }
        }
        return best;
    }
    let cap_b;
    let proxy_b = match shape_b {
        Shape::Sphere(s) => ShapeProxy::new(slice::from_ref(&s.center), s.radius),
        Shape::Capsule(c) => {
            cap_b = [c.center1, c.center2];
            ShapeProxy::new(&cap_b, c.radius)
        }
        Shape::Hull(h) => ShapeProxy::new(&h.points, 0.0),
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => {
            return ToiOutput {
                state: ToiState::Separated,
                fraction: max_fraction,
                ..ToiOutput::default()
            };
        }
    };

    let cap_a;
    let proxy_a = match shape_a {
        Shape::Sphere(s) => ShapeProxy::new(slice::from_ref(&s.center), s.radius),
        Shape::Capsule(c) => {
            cap_a = [c.center1, c.center2];
            ShapeProxy::new(&cap_a, c.radius)
        }
        Shape::Hull(h) => ShapeProxy::new(&h.points, 0.0),
        Shape::Mesh(mesh) => {
            return triangle_source_toi(mesh, shape_b, proxy_b, [sweep_a, sweep_b], max_fraction, cull);
        }
        Shape::HeightField(field) => {
            return triangle_source_toi(field, shape_b, proxy_b, [sweep_a, sweep_b], max_fraction, cull);
        }
        Shape::Compound(_) => unreachable!("compounds dispatched before proxy construction"),
        Shape::HalfSpace(plane) => {
            return half_space_time_of_impact(plane, proxy_b, sweep_a, sweep_b, max_fraction);
        }
    };

    let input = ToiInput {
        proxy_a,
        proxy_b,
        sweep_a: *sweep_a,
        sweep_b: *sweep_b,
        max_fraction,
    };
    time_of_impact(&input)
}

/// Conservative bounds include the arc about the sweep center, including an offset child.
fn sweep_bounds(shape: &Shape, sweep: &Sweep) -> Aabb {
    let xf1 = get_sweep_transform(sweep, 0.0);
    let xf2 = get_sweep_transform(sweep, 1.0);
    let bounds = aabb_union(shape.compute_aabb(xf1), shape.compute_aabb(xf2));
    let chord = 2.0 * inv_mul_quat(sweep.q1, sweep.q2).v.length();
    let radius = shape_sweep_radius(shape) + shape_local_centroid(shape).distance(sweep.local_center);
    bounds.inflate(SPECULATIVE_DISTANCE + 0.25 * chord * chord * radius)
}

/// Box3D's mesh TOI callback over the shared BVH/grid triangle source, including centroid fallback.
///
/// The one-sided test uses the starting centroid. [`TriangleCull::SweptBounds`] projects the bounds
/// of the whole swept shape onto the face normal so a rotating tip can hit with a stationary centroid.
fn triangle_source_toi(
    source: &dyn TriangleSource,
    shape_b: &Shape,
    proxy_b: ShapeProxy<'_>,
    [sweep_a, sweep_b]: [&Sweep; 2],
    max_fraction: f32,
    cull: TriangleCull,
) -> ToiOutput {
    // Triangle sources are static targets; a moving source has no supported relative sweep.
    if sweep_a.c1 != sweep_a.c2 || sweep_a.q1 != sweep_a.q2 {
        return separated(max_fraction);
    }
    let inverse_a = invert_transform(get_sweep_transform(sweep_a, 0.0));
    let centroid = shape_local_centroid(shape_b);
    let c1 = inverse_a.apply(get_sweep_transform(sweep_b, 0.0).apply(centroid));
    let c2 = inverse_a.apply(get_sweep_transform(sweep_b, 1.0).apply(centroid));
    let fallback_radius = det_max(0.5 * shape_min_extent(shape_b), LINEAR_SLOP);
    let bounds = transform_aabb(inverse_a, sweep_bounds(shape_b, sweep_b));
    let half_extents = (bounds.upper - bounds.lower).scale(0.5);
    let center = bounds.lower + half_extents;
    let mut best = separated(max_fraction);
    source.visit_overlaps(bounds, &mut |triangle| {
        let [a, b, c] = triangle.vertices;
        let normal = (b - a).cross(c - a).normalize();
        let offset1 = normal.dot(c1 - a);
        let out_of_reach = match cull {
            TriangleCull::SweptBounds => normal.dot(center - a) > normal.abs().dot(half_extents),
            TriangleCull::CentroidTravel(factor) => {
                let skip_radius = det_max(factor * shape_min_extent(shape_b), LINEAR_SLOP);
                let offset2 = normal.dot(c2 - a);
                offset1 - offset2 < skip_radius && offset2 > skip_radius
            }
            TriangleCull::StartSide => false,
        };
        if offset1 < 0.0 || out_of_reach {
            return true;
        }
        let mut input = ToiInput {
            proxy_a: ShapeProxy::new(&triangle.vertices, 0.0),
            proxy_b,
            sweep_a: *sweep_a,
            sweep_b: *sweep_b,
            max_fraction: best.fraction,
        };
        let mut output = time_of_impact(&input);
        if output.fraction == 0.0 {
            input.proxy_b = ShapeProxy::new(slice::from_ref(&centroid), fallback_radius + LINEAR_SLOP);
            output = time_of_impact(&input);
            output.used_fallback = true;
        }
        if 0.0 < output.fraction && output.fraction < best.fraction {
            best = output;
        }
        true
    });
    best
}

/// Child ids are stored indices; a non-compound shape has index zero.
fn shape_part(shape: &Shape, index: usize) -> (&Shape, Option<Transform>) {
    match shape {
        Shape::Compound(compound) => {
            let child = &compound.children()[index];
            (&child.shape, Some(child.transform))
        }
        _ => (shape, None),
    }
}

/// A corner of a moving hull that ends the step through a static face, in the static hull's frame.
struct FaceCrossing {
    /// Outward face normal.
    normal: Vec3,
    /// Where the corner meets the face plane.
    point: Vec3,
    /// How far the corner ends behind the face.
    depth: f32,
    /// The corner at the start of the step.
    start_corner: Vec3,
    /// How far the corner starts behind the face; negative in front of it.
    start_depth: f32,
}

/// The shallowest crossing of a hull that began outside a static face and ends through that face.
/// Both poses are in the static hull's frame. A support point beyond the polygon boundary
/// may pass its edge freely. Existing deep overlaps retain the solver's soft recovery.
fn crossed_face(fixed: &Hull, moving: &Hull, start: Transform, end: Transform) -> Option<FaceCrossing> {
    if moving.points.is_empty() {
        return None;
    }
    let mut best: Option<FaceCrossing> = None;
    let start_center = start.apply(moving.center);
    for (i, plane) in fixed.planes.iter().enumerate() {
        let n = plane.normal;
        if n.dot(start_center) < plane.offset - LINEAR_SLOP {
            continue;
        }
        let support_vertex =
            |pose: Transform| moving.points[get_point_support(&moving.points, pose.q.inv_rotate(-n))];
        let local_point = support_vertex(end);
        let point = end.apply(local_point);
        let depth = plane.offset - n.dot(point);
        if depth <= LINEAR_SLOP || n.dot(start.apply(support_vertex(start))) < plane.offset - LINEAR_SLOP {
            continue;
        }
        let witness = point + n.scale(depth);
        let previous = start.apply(local_point);
        let height = n.dot(previous) - plane.offset;
        let crossing = if height > 0.0 {
            Vec3::lerp(previous, point, height / (height + depth))
        } else {
            previous - n.scale(height)
        };
        if fixed.planes.iter().enumerate().any(|(j, side)| {
            j != i && (side.normal.dot(witness) > side.offset || side.normal.dot(crossing) > side.offset)
        }) {
            continue;
        }
        if best.as_ref().is_none_or(|b| depth < b.depth) {
            best = Some(FaceCrossing {
                normal: n,
                point: crossing,
                depth,
                start_corner: previous,
                start_depth: -height,
            });
        }
    }
    best
}

/// Whether the contact solver already holds `corner` at rest inside a static face.
///
/// `corner` (world, start of the step) rests when it starts at least half the slop deep and a
/// manifold point within the slop of it, measured along the face, carried a normal impulse this
/// step. Under a heavy load such a corner settles past the slop while the soft contact pushes it
/// back. Lifting it at once would drive its body into the one it carries.
fn corner_is_held(
    contact: &Contact,
    edge: usize,
    center: Vec3,
    corner: Vec3,
    normal: Vec3,
    start_depth: f32,
) -> bool {
    start_depth >= 0.5 * LINEAR_SLOP
        && contact.sim.manifolds().iter().any(|manifold| {
            manifold.points().iter().any(|point| {
                let anchor = if edge == 0 { point.anchor_a } else { point.anchor_b };
                let offset = center + anchor - corner;
                let along = offset - normal.scale(normal.dot(offset));
                point.total_normal_impulse > 0.0 && along.length_squared() <= LINEAR_SLOP * LINEAR_SLOP
            })
        })
}

/// Enforce newly crossed finite support faces after the solver and TOI have chosen the pose.
/// A collision with another body can turn an unrepresented corner into the lowest point
/// during the step, even when the old manifold already supported the resting face. A corner
/// the solver already holds at rest stays with the solver ([`corner_is_held`]).
pub(crate) fn recover_crossed_static_faces(world: &mut World, id: i32, start: Transform) {
    let body = &world.bodies[id as usize];
    let mut end = body.transform;
    if start == end {
        return;
    }
    let mut key = body.head_contact_key;
    while key != NULL {
        let contact = &world.contacts[(key >> 1) as usize];
        let edge = (key & 1) as usize;
        key = contact.edges[edge].next_key;
        let other = &world.bodies[contact.edges[1 - edge].body_id as usize];
        if other.body_type != BodyType::Static
            || other.set_index == DISABLED_SET
            || other.shape.is_sensor
            || other.shape.query_only
        {
            continue;
        }
        let parts = [contact.child_a, contact.child_b];
        let (moving_shape, local) = shape_part(&body.shape.geometry, parts[edge].max(0) as usize);
        let (fixed_shape, fixed_local) = shape_part(&other.shape.geometry, parts[1 - edge].max(0) as usize);
        let (Shape::Hull(moving), Shape::Hull(fixed)) = (moving_shape, fixed_shape) else {
            continue;
        };
        let fixed_pose = fixed_local.map_or(other.transform, |xf| mul_transforms(other.transform, xf));
        let relative = |pose| fixed_pose.inv_mul(local.map_or(pose, |xf| mul_transforms(pose, xf)));
        if let Some(crossing) = crossed_face(fixed, moving, relative(start), relative(end)) {
            let normal = fixed_pose.q.rotate(crossing.normal);
            let start_corner = fixed_pose.apply(crossing.start_corner);
            let start_center = start.apply(body.local_center);
            if corner_is_held(
                contact,
                edge,
                start_center,
                start_corner,
                normal,
                crossing.start_depth,
            ) {
                continue;
            }
            if (body.shape.enable_pre_solve_events || other.shape.enable_pre_solve_events)
                && !world.allow_pre_solve(
                    BodyId::from_raw(contact.edges[1 - edge].body_id),
                    BodyId::from_raw(id),
                    fixed_pose.apply(crossing.point),
                    normal,
                )
            {
                continue;
            }
            let allowed = body.motion_locks.mask_linear(normal);
            let weight = normal.dot(allowed);
            if weight > 0.0 {
                end.p += allowed.scale(crossing.depth / weight);
            }
        }
    }
    if end.p == body.transform.p {
        return;
    }
    let body = &mut world.bodies[id as usize];
    body.center += end.p - body.transform.p;
    body.center0 = body.center;
    body.transform = end;
    body.shape.aabb = body
        .shape
        .geometry
        .compute_aabb(end)
        .inflate(SPECULATIVE_DISTANCE);
    world.events.body_move[body.body_move_index as usize].transform = end;
    if !body.shape.fat_aabb.contains(body.shape.aabb) {
        body.shape.fat_aabb = body.shape.aabb.inflate(body.shape.aabb_margin);
        world.mark_proxy_dirty(id);
    }
}

fn part_count(shape: &Shape) -> usize {
    match shape {
        Shape::Compound(compound) => compound.children().len(),
        _ => 1,
    }
}

struct ContinuousContext {
    fast_id: i32,
    fast_shape: usize,
    sweep: Sweep,
    base: Vec3,
    fraction: f32,
    hit_target: Option<(i32, usize, usize, Vec3, Vec3)>,
    sensor_hits: [Option<ContinuousSensorHit>; MAX_CONTINUOUS_SENSOR_HITS],
    sensor_count: usize,
    distance_iterations: i32,
    push_back_iterations: i32,
    root_iterations: i32,
}

/// Keep the first eight real crossings in candidate order; misses and boundary hits consume no slot.
fn collect_sensor_hit(ctx: &mut ContinuousContext, output: &ToiOutput, other_id: i32, target_index: usize) {
    if output.state != ToiState::Separated
        && output.fraction < ctx.fraction
        && ctx.sensor_count < MAX_CONTINUOUS_SENSOR_HITS
    {
        ctx.sensor_hits[ctx.sensor_count] = Some(ContinuousSensorHit {
            sensor_body: BodyId::from_raw(other_id),
            sensor_shape: target_index,
            visitor_body: BodyId::from_raw(ctx.fast_id),
            visitor_shape: ctx.fast_shape,
            fraction: output.fraction,
        });
        ctx.sensor_count += 1;
    }
}

/// Box3D's `b3ContinuousQueryCallback` for one candidate target body.
fn continuous_query_callback(world: &World, other_id: i32, ctx: &mut ContinuousContext) {
    if other_id == ctx.fast_id {
        return;
    }

    let fast_body = &world.bodies[ctx.fast_id as usize];
    let other_body = &world.bodies[other_id as usize];
    debug_assert!(!fast_body.shape.is_sensor);
    debug_assert!(other_body.body_type == BodyType::Static || fast_body.is_bullet);

    // Skip sensors unless both shapes opt into sensor events.
    let is_sensor = other_body.shape.is_sensor;
    if is_sensor && (!other_body.shape.enable_sensor_events || !fast_body.shape.enable_sensor_events) {
        return;
    }

    // Skip filtered shapes.
    if !Filter::should_collide(fast_body.shape.filter, other_body.shape.filter) {
        return;
    }

    // Skip bullets (bullet vs bullet has no TOI).
    if other_body.is_bullet {
        return;
    }

    // Custom user filtering.
    if (other_body.shape.enable_custom_filtering || fast_body.shape.enable_custom_filtering)
        && !world.allow_custom_pair(BodyId::from_raw(other_id), BodyId::from_raw(ctx.fast_id))
    {
        return;
    }

    let body_sweep = make_relative_sweep(other_body, ctx.base);
    let (fast_shape, _) = shape_part(&fast_body.shape.geometry, ctx.fast_shape);
    for target_index in 0..part_count(&other_body.shape.geometry) {
        let (target_shape, local) = shape_part(&other_body.shape.geometry, target_index);
        if other_body.body_type != BodyType::Static
            && matches!(target_shape, Shape::Mesh(_) | Shape::HeightField(_))
        {
            continue;
        }
        let sweep_a = local.map_or(body_sweep, |xf| child_sweep(&body_sweep, xf));
        let output = shape_toi(
            target_shape,
            fast_shape,
            &sweep_a,
            &ctx.sweep,
            ctx.fraction,
            TriangleCull::of(world, is_sensor, fast_body.safety_factor),
        );

        if is_sensor {
            collect_sensor_hit(ctx, &output, other_id, target_index);
        } else if 0.0 < output.fraction && output.fraction < ctx.fraction {
            let mut did_hit = true;
            if other_body.shape.enable_pre_solve_events || fast_body.shape.enable_pre_solve_events {
                let world_point = ctx.base + output.point;
                did_hit = world.allow_pre_solve(
                    BodyId::from_raw(other_id),
                    BodyId::from_raw(ctx.fast_id),
                    world_point,
                    output.normal,
                );
            }

            if did_hit {
                ctx.fraction = output.fraction;
                ctx.hit_target = Some((
                    other_id,
                    target_index,
                    ctx.fast_shape,
                    ctx.base + output.point,
                    output.normal,
                ));
                ctx.distance_iterations = ctx.distance_iterations.max(output.distance_iterations);
                ctx.push_back_iterations = ctx.push_back_iterations.max(output.push_back_iterations);
                ctx.root_iterations = ctx.root_iterations.max(output.root_iterations);
            }
        }
    }
}

/// Box3D's `b3SolveContinuous`: sweep one fast body and rewind it to its earliest solid hit.
///
/// Writes only `world.bodies[fast_id]`, so the outcome is independent of the order fast bodies are
/// visited.
pub(crate) fn solve_continuous(
    world: &mut World,
    fast_id: i32,
    dt: f32,
    targets: &ContinuousTargets,
    sensor_hits: &mut Vec<ContinuousSensorHit>,
    hit_events: &mut Vec<ContinuousHitEvent>,
    stats: &mut ContinuousStats,
) {
    let _span = tracing::trace_span!("phys_core.ccd").entered();

    let fast_body = &world.bodies[fast_id as usize];
    debug_assert!(fast_body.is_fast);
    let base = fast_body.center0;
    let sweep = make_relative_sweep(fast_body, base);
    // The end-of-step box is tight (no speculative margin): without a time of impact it becomes the
    // shape's AABB as is, as in Box3D's `b3SolveContinuous` no-hit branch. Only the impact branch
    // recomputes a speculative (fat) box at the rewound pose.
    let box2 = fast_body.shape.geometry.compute_aabb(fast_body.transform);
    let mut ctx = ContinuousContext {
        fast_id,
        fast_shape: 0,
        sweep,
        base,
        fraction: 1.0,
        hit_target: None,
        sensor_hits: [None; MAX_CONTINUOUS_SENSOR_HITS],
        sensor_count: 0,
        distance_iterations: 0,
        push_back_iterations: 0,
        root_iterations: 0,
    };
    let mut collected_sensors = Vec::new();
    if !fast_body.shape.is_sensor {
        for fast_index in 0..part_count(&fast_body.shape.geometry) {
            let (shape, local) = shape_part(&fast_body.shape.geometry, fast_index);
            if !shape_supports_continuous_sweep(shape) {
                continue;
            }
            let part_sweep = local.map_or(sweep, |xf| child_sweep(&sweep, xf));
            let chord = 2.0 * inv_mul_quat(part_sweep.q1, part_sweep.q2).v.length();
            let centroid = shape_local_centroid(shape);
            if !fast_body.is_bullet
                && !is_shape_fast(
                    shape,
                    get_sweep_transform(&part_sweep, 0.0).apply(centroid),
                    get_sweep_transform(&part_sweep, 1.0).apply(centroid),
                    chord,
                    fast_body.safety_factor,
                )
            {
                continue;
            }
            let relative_box = sweep_bounds(shape, &part_sweep);
            let swept_box = Aabb {
                lower: relative_box.lower + base,
                upper: relative_box.upper + base,
            };
            ctx.fast_shape = fast_index;
            ctx.sweep = part_sweep;
            ctx.sensor_count = 0;
            ctx.sensor_hits.fill(None);
            // Static candidates precede kinematic and dynamic candidates, each in body-id order.
            for (&other_id, fat_box) in targets.static_ids.iter().zip(&targets.static_boxes) {
                if fat_box.overlaps(swept_box) {
                    continuous_query_callback(world, other_id, &mut ctx);
                }
            }
            if fast_body.is_bullet {
                for &other_id in targets.kinematic_ids.iter().chain(&targets.dynamic_ids) {
                    if world.bodies[other_id as usize].shape.fat_aabb.overlaps(swept_box) {
                        continuous_query_callback(world, other_id, &mut ctx);
                    }
                }
            }
            collected_sensors.extend(ctx.sensor_hits.iter().take(ctx.sensor_count).flatten().copied());
        }
    }

    let gravity = world.def.gravity;
    let fast_body = &mut world.bodies[fast_id as usize];
    let mut fat_changed = false;

    if ctx.fraction < 1.0 {
        let q = nlerp(sweep.q1, sweep.q2, ctx.fraction);
        let c = Vec3::lerp(sweep.c1, sweep.c2, ctx.fraction);
        let origin = c - q.rotate(sweep.local_center);
        let transform = Transform::new(base + origin, q);
        let center = base + c;

        fast_body.transform = transform;
        fast_body.center = center;
        fast_body.rotation0 = q;
        fast_body.center0 = center;
        fast_body.had_time_of_impact = true;
        // The move event was written with the pose at the end of the step.
        if let Some(event) = world.events.body_move.get_mut(fast_body.body_move_index as usize) {
            event.transform = transform;
        }

        // Time loss removes the gravity impulse integrated after the impact instant.
        let time_loss = (1.0 - ctx.fraction) * dt;
        // A locked linear axis never integrated gravity, so it has none to give back.
        let dv = fast_body
            .motion_locks
            .mask_linear(gravity.scale(-time_loss * fast_body.gravity_scale));
        fast_body.linear_velocity += dv;

        fast_body.inv_inertia_world = fast_body.world_inv_inertia_at(q);

        let aabb = fast_body
            .shape
            .geometry
            .compute_aabb(transform)
            .inflate(SPECULATIVE_DISTANCE);
        fast_body.shape.aabb = aabb;
        if !fast_body.shape.fat_aabb.contains(aabb) {
            fast_body.shape.fat_aabb = aabb.inflate(fast_body.shape.aabb_margin);
            fat_changed = true;
        }

        if let Some((target_id, target_shape, fast_shape, point, normal)) = ctx.hit_target {
            hit_events.push(ContinuousHitEvent {
                fast_body: BodyId::from_raw(fast_id),
                fast_shape,
                target_body: BodyId::from_raw(target_id),
                target_shape,
                point,
                normal,
                fraction: ctx.fraction,
            });
        }
        stats.toi_hits += 1;
    } else {
        fast_body.rotation0 = fast_body.transform.q;
        fast_body.center0 = fast_body.center;
        fast_body.shape.aabb = box2;
        if !fast_body.shape.fat_aabb.contains(box2) {
            fast_body.shape.fat_aabb = box2.inflate(fast_body.shape.aabb_margin);
            fat_changed = true;
        }
    }
    if fat_changed {
        world.mark_proxy_dirty(fast_id);
    }

    // Keep only sensor crossings strictly before the final solid hit.
    for hit in &collected_sensors {
        if hit.fraction < ctx.fraction {
            sensor_hits.push(*hit);
        }
    }

    stats.max_distance_iterations = stats.max_distance_iterations.max(ctx.distance_iterations);
    stats.max_push_back_iterations = stats.max_push_back_iterations.max(ctx.push_back_iterations);
    stats.max_root_iterations = stats.max_root_iterations.max(ctx.root_iterations);
}

/// Earliest solid time of impact of `body_id` along the sweep from its post-step pose
/// (`center0`, `rotation0`) to its current pose.
///
/// The query is the same one [`solve_continuous`] uses: non-bullets sweep static shapes, bullets
/// also sweep kinematic and non-bullet dynamic shapes, and a shape moves only when
/// [`is_shape_fast`] says so (a bullet shape always sweeps). Sensors do not reduce the fraction.
/// An enabled joint partner is skipped before the query. The body is not written.
///
/// Returns `Some(fraction)` when `0 <= fraction < 1`. A fraction of 0 means the sweep already
/// touches a solid and the correction moves deeper into it, so the pose is put back at the sweep
/// start. A miss, or a contact the correction does not deepen, stays `None`.
pub(crate) fn projection_toi_fraction(
    world: &World,
    body_id: i32,
    targets: &ContinuousTargets,
) -> Option<f32> {
    let fast_body = world.bodies.get(body_id as usize)?;
    if !fast_body.alive
        || fast_body.body_type != BodyType::Dynamic
        || !fast_body.continuous
        || fast_body.shape.query_only
        || fast_body.shape.is_sensor
    {
        return None;
    }
    let base = fast_body.center0;
    let sweep = make_relative_sweep(fast_body, base);
    let mut ctx = ContinuousContext {
        fast_id: body_id,
        fast_shape: 0,
        sweep,
        base,
        fraction: 1.0,
        hit_target: None,
        sensor_hits: [None; MAX_CONTINUOUS_SENSOR_HITS],
        sensor_count: 0,
        distance_iterations: 0,
        push_back_iterations: 0,
        root_iterations: 0,
    };
    for fast_index in 0..part_count(&fast_body.shape.geometry) {
        let (shape, local) = shape_part(&fast_body.shape.geometry, fast_index);
        if !shape_supports_continuous_sweep(shape) {
            continue;
        }
        let part_sweep = local.map_or(sweep, |xf| child_sweep(&sweep, xf));
        let chord = 2.0 * inv_mul_quat(part_sweep.q1, part_sweep.q2).v.length();
        let centroid = shape_local_centroid(shape);
        if !fast_body.is_bullet
            && !is_shape_fast(
                shape,
                get_sweep_transform(&part_sweep, 0.0).apply(centroid),
                get_sweep_transform(&part_sweep, 1.0).apply(centroid),
                chord,
                fast_body.safety_factor,
            )
        {
            continue;
        }
        let relative_box = sweep_bounds(shape, &part_sweep);
        let swept_box = Aabb {
            lower: relative_box.lower + base,
            upper: relative_box.upper + base,
        };
        ctx.fast_shape = fast_index;
        ctx.sweep = part_sweep;
        ctx.sensor_count = 0;
        ctx.sensor_hits.fill(None);
        for ids in [&targets.static_ids, &targets.kinematic_ids, &targets.dynamic_ids]
            .into_iter()
            .take(if fast_body.is_bullet { 3 } else { 1 })
        {
            for &other_id in ids {
                if world.shares_enabled_joint(body_id, other_id) {
                    continue;
                }
                if world.bodies[other_id as usize].shape.fat_aabb.overlaps(swept_box) {
                    continuous_query_callback(world, other_id, &mut ctx);
                }
            }
        }
    }
    if ctx.fraction < 1.0 {
        return Some(ctx.fraction);
    }
    // The callback ignores a fraction of 0. A correction that starts in contact and moves deeper
    // would otherwise be kept in full.
    if initial_contact_deepens(world, body_id, targets) {
        Some(0.0)
    } else {
        None
    }
}

/// True when `body_id` already touches a non-partner solid at the sweep start and its corrected
/// pose moves the near surface more than [`LINEAR_SLOP`] further into that solid.
fn initial_contact_deepens(world: &World, body_id: i32, targets: &ContinuousTargets) -> bool {
    let fast_body = &world.bodies[body_id as usize];
    let base = fast_body.center0;
    let sweep = make_relative_sweep(fast_body, base);
    for fast_index in 0..part_count(&fast_body.shape.geometry) {
        let (shape, local) = shape_part(&fast_body.shape.geometry, fast_index);
        if !shape_supports_continuous_sweep(shape) {
            continue;
        }
        let part_sweep = local.map_or(sweep, |xf| child_sweep(&sweep, xf));
        let chord = 2.0 * inv_mul_quat(part_sweep.q1, part_sweep.q2).v.length();
        let centroid = shape_local_centroid(shape);
        if !fast_body.is_bullet
            && !is_shape_fast(
                shape,
                get_sweep_transform(&part_sweep, 0.0).apply(centroid),
                get_sweep_transform(&part_sweep, 1.0).apply(centroid),
                chord,
                fast_body.safety_factor,
            )
        {
            continue;
        }
        let relative_box = sweep_bounds(shape, &part_sweep);
        let swept_box = Aabb {
            lower: relative_box.lower + base,
            upper: relative_box.upper + base,
        };
        for ids in [&targets.static_ids, &targets.kinematic_ids, &targets.dynamic_ids]
            .into_iter()
            .take(if fast_body.is_bullet { 3 } else { 1 })
        {
            for &other_id in ids {
                let other_body = &world.bodies[other_id as usize];
                if other_id == body_id
                    || other_body.is_bullet
                    || world.shares_enabled_joint(body_id, other_id)
                    || other_body.shape.is_sensor
                    || !other_body.shape.fat_aabb.overlaps(swept_box)
                {
                    continue;
                }
                // The same pair filters the sweep applies.
                if !Filter::should_collide(fast_body.shape.filter, other_body.shape.filter) {
                    continue;
                }
                if (other_body.shape.enable_custom_filtering || fast_body.shape.enable_custom_filtering)
                    && !world.allow_custom_pair(BodyId::from_raw(other_id), BodyId::from_raw(body_id))
                {
                    continue;
                }
                let body_sweep = make_relative_sweep(other_body, base);
                for target_index in 0..part_count(&other_body.shape.geometry) {
                    let (target_shape, target_local) = shape_part(&other_body.shape.geometry, target_index);
                    if other_body.body_type != BodyType::Static
                        && matches!(target_shape, Shape::Mesh(_) | Shape::HeightField(_))
                    {
                        continue;
                    }
                    let sweep_a = target_local.map_or(body_sweep, |xf| child_sweep(&body_sweep, xf));
                    let output = shape_toi(
                        target_shape,
                        shape,
                        &sweep_a,
                        &part_sweep,
                        1.0,
                        TriangleCull::of(world, false, fast_body.safety_factor),
                    );
                    if output.fraction != 0.0
                        || !matches!(
                            output.state,
                            ToiState::Hit | ToiState::Overlapped | ToiState::Failed
                        )
                    {
                        continue;
                    }
                    if support_moves_into(shape, &part_sweep, output.normal) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Whether the near surface of `shape` moves more than [`LINEAR_SLOP`] against `outward_normal`
/// between the sweep endpoints. `outward_normal` points from the solid toward the body.
///
/// The caller has already seen an overlapping time of impact (`fraction == 0` in a `Hit`,
/// `Overlapped` or `Failed` state). A degenerate normal still means a contact that the correction
/// moves through, so it is treated as deepening (drop the correction) rather than kept, so a deep
/// overlap cannot be pushed through a wall the query could not measure (ADR-15123).
fn support_moves_into(shape: &Shape, sweep: &Sweep, outward_normal: Vec3) -> bool {
    if !outward_normal.is_finite() || outward_normal.length_squared() <= 0.0 {
        return true;
    }
    let into = -outward_normal;
    let Some(start) = surface_support(shape, sweep, 0.0, into) else {
        return false;
    };
    let Some(end) = surface_support(shape, sweep, 1.0, into) else {
        return false;
    };
    dot(end - start, outward_normal) < -LINEAR_SLOP
}

/// World-space surface point of `shape` furthest along `direction` at sweep fraction `t`.
fn surface_support(shape: &Shape, sweep: &Sweep, t: f32, direction: Vec3) -> Option<Vec3> {
    let unit = direction.normalize();
    if unit == Vec3::ZERO {
        return None;
    }
    let xf = get_sweep_transform(sweep, t);
    let local = inv_rotate_vector(xf.q, unit);
    let (point, radius) = match shape {
        Shape::Sphere(sphere) => (sphere.center, sphere.radius),
        Shape::Capsule(capsule) => {
            let points = [capsule.center1, capsule.center2];
            let index = get_point_support(&points, local);
            (points[index], capsule.radius)
        }
        Shape::Hull(hull) => {
            if hull.points.is_empty() {
                return None;
            }
            let index = get_point_support(&hull.points, local);
            (hull.points[index], 0.0)
        }
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => return None,
    };
    Some(transform_point(xf, point) + unit.scale(radius))
}

/// Place `body` at `fraction` along its sweep from the post-step pose to the current pose.
///
/// The velocity and the sweep start (`center0`, `rotation0`) stay, so a later pass still sweeps
/// from the pose the step left. `had_time_of_impact` is set so the next step's contact floor
/// matches a continuous hit. A fraction of 0 restores that sweep start, because the shapes
/// already touch and the correction would move the body deeper. `fraction` must lie in `[0, 1)`.
pub(crate) fn rewind_projected_body(body: &mut Body, fraction: f32) {
    debug_assert!((0.0..1.0).contains(&fraction));
    let (transform, center, q) = if fraction == 0.0 {
        let q = body.rotation0;
        let center = body.center0;
        (Transform::new(center - q.rotate(body.local_center), q), center, q)
    } else {
        let base = body.center0;
        let sweep = make_relative_sweep(body, base);
        let q = nlerp(sweep.q1, sweep.q2, fraction);
        let c = Vec3::lerp(sweep.c1, sweep.c2, fraction);
        let origin = c - q.rotate(sweep.local_center);
        (Transform::new(base + origin, q), base + c, q)
    };
    body.transform = transform;
    body.center = center;
    body.had_time_of_impact = true;
    body.inv_inertia_world = body.world_inv_inertia_at(q);
    let aabb = body
        .shape
        .geometry
        .compute_aabb(transform)
        .inflate(SPECULATIVE_DISTANCE);
    body.shape.aabb = aabb;
    if !body.shape.fat_aabb.contains(aabb) {
        body.shape.fat_aabb = aabb.inflate(body.shape.aabb_margin);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linalg::Quaternion;

    #[test]
    fn sensor_overflow_keeps_first_eight_real_strict_crossings() {
        let mut ctx = ContinuousContext {
            fast_id: 50,
            fast_shape: 2,
            sweep: Sweep {
                local_center: Vec3::ZERO,
                c1: Vec3::ZERO,
                c2: Vec3::ZERO,
                q1: Quaternion::IDENTITY,
                q2: Quaternion::IDENTITY,
            },
            base: Vec3::ZERO,
            fraction: 1.0,
            hit_target: None,
            sensor_hits: [None; MAX_CONTINUOUS_SENSOR_HITS],
            sensor_count: 0,
            distance_iterations: 0,
            push_back_iterations: 0,
            root_iterations: 0,
        };
        for id in 0..8 {
            collect_sensor_hit(
                &mut ctx,
                &ToiOutput {
                    state: ToiState::Separated,
                    fraction: 0.5,
                    ..ToiOutput::default()
                },
                id,
                0,
            );
            collect_sensor_hit(
                &mut ctx,
                &ToiOutput {
                    state: ToiState::Hit,
                    fraction: 1.0,
                    ..ToiOutput::default()
                },
                id,
                0,
            );
        }
        assert_eq!(
            ctx.sensor_count, 0,
            "misses and boundary hits must not consume capacity"
        );
        for id in 8..18 {
            collect_sensor_hit(
                &mut ctx,
                &ToiOutput {
                    state: ToiState::Hit,
                    fraction: (18 - id) as f32 / 20.0,
                    ..ToiOutput::default()
                },
                id,
                3,
            );
        }
        assert_eq!(ctx.sensor_count, 8);
        let hits: Vec<_> = ctx
            .sensor_hits
            .iter()
            .flatten()
            .map(|h| (h.sensor_body.raw(), h.sensor_shape, h.visitor_shape))
            .collect();
        assert_eq!(hits, (8..16).map(|id| (id, 3, 2)).collect::<Vec<_>>());
    }

    fn target_lists(targets: &ContinuousTargets) -> (Vec<i32>, Vec<Aabb>, Vec<i32>, Vec<i32>) {
        (
            targets.static_ids.clone(),
            targets.static_boxes.clone(),
            targets.kinematic_ids.clone(),
            targets.dynamic_ids.clone(),
        )
    }

    /// Reused candidate lists hold exactly what a fresh build holds: destroyed, disabled and
    /// query-only bodies drop out, a moved static body brings its new box, and a body created in a
    /// freed slot appears once, all in ascending body-id order.
    #[test]
    fn rebuild_in_place_matches_a_fresh_build_after_world_changes() {
        use crate::body::{BodyDef, ShapeDef, ShapeRole};
        use crate::world::WorldDef;
        let mut world = World::new(WorldDef::default());
        let make = |world: &mut World, body_type: BodyType, x: f32, query_only: bool| {
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            if query_only {
                shape.role = ShapeRole::QueryOnly;
            }
            world
                .create_body(&BodyDef::new(body_type, Vec3::new(x, 0.0, 0.0), shape))
                .expect("body")
        };
        let static_a = make(&mut world, BodyType::Static, 0.0, false);
        let static_b = make(&mut world, BodyType::Static, 4.0, false);
        let kinematic = make(&mut world, BodyType::Kinematic, 8.0, false);
        let dynamic_a = make(&mut world, BodyType::Dynamic, 12.0, false);
        let dynamic_b = make(&mut world, BodyType::Dynamic, 16.0, false);
        let _query_only = make(&mut world, BodyType::Dynamic, 20.0, true);

        let mut reused = ContinuousTargets::default();
        reused.rebuild(&world.bodies);
        assert_eq!(reused.static_ids.len(), 2);
        assert_eq!(reused.kinematic_ids.len(), 1);
        assert_eq!(reused.dynamic_ids.len(), 2, "the query-only body is not a target");

        assert!(world.destroy_body(dynamic_a));
        assert!(world.disable_body(static_a));
        assert!(world.disable_body(kinematic));
        world.set_transform(
            static_b,
            Transform::new(Vec3::new(-50.0, 3.0, 0.0), Quaternion::IDENTITY),
        );
        let _late = make(&mut world, BodyType::Dynamic, 24.0, false);

        reused.rebuild(&world.bodies);
        let mut fresh = ContinuousTargets::default();
        fresh.rebuild(&world.bodies);
        assert_eq!(target_lists(&reused), target_lists(&fresh));
        assert_eq!(reused.static_ids, [static_b.raw()]);
        assert!(reused.kinematic_ids.is_empty());
        assert!(reused.dynamic_ids.contains(&dynamic_b.raw()));
        assert_eq!(reused.dynamic_ids.len(), 2);
        assert!(reused.dynamic_ids.is_sorted());
        assert_eq!(
            reused.static_boxes[0],
            world.bodies[static_b.index()].shape.fat_aabb
        );
    }

    #[test]
    fn separation_floor_switches_on_toi() {
        assert_eq!(separation_floor(true), TOI_RIGID_SEPARATION);
        assert_eq!(separation_floor(false), -f32::MAX);
    }

    #[test]
    fn non_convex_and_unbounded_shapes_have_no_continuous_sweep() {
        assert!(SweepShapeKind::Sphere.supports_continuous_sweep());
        assert!(SweepShapeKind::Capsule.supports_continuous_sweep());
        assert!(SweepShapeKind::Hull.supports_continuous_sweep());
        assert!(!SweepShapeKind::HalfSpace.supports_continuous_sweep());
        assert!(!SweepShapeKind::Mesh.supports_continuous_sweep());
        assert!(!SweepShapeKind::HeightField.supports_continuous_sweep());

        assert!(shape_supports_continuous_sweep(&Shape::sphere(Vec3::ZERO, 0.2)));
        assert!(shape_supports_continuous_sweep(&Shape::capsule(
            Vec3::new(0.0, -0.2, 0.0),
            Vec3::new(0.0, 0.2, 0.0),
            0.1,
        )));
        assert!(shape_supports_continuous_sweep(&Shape::cuboid(0.1, 0.1, 0.1)));
        assert!(!shape_supports_continuous_sweep(&Shape::half_space(Vec3::Y, 0.0)));
    }

    #[test]
    fn shape_fast_test_uses_centroid_travel_and_rotation_arc() {
        let plank = Shape::cuboid(0.5, 0.025, 0.1);
        // Min extent is 0.025; safety factor 0.5 -> threshold 0.0125 m.
        assert!(!is_shape_fast(
            &plank,
            Vec3::ZERO,
            Vec3::new(0.01, 0.0, 0.0),
            0.0,
            0.5,
        ));
        assert!(is_shape_fast(
            &plank,
            Vec3::ZERO,
            Vec3::new(0.02, 0.0, 0.0),
            0.0,
            0.5,
        ));
        // Pure rotation with zero centroid travel triggers the shape fast test.
        assert!(is_shape_fast(&plank, Vec3::ZERO, Vec3::ZERO, 0.1, 0.5));
        // Raising safety factor disables the fast flag until motion exceeds the new threshold.
        assert!(!is_shape_fast(
            &plank,
            Vec3::ZERO,
            Vec3::new(0.02, 0.0, 0.0),
            0.0,
            1.0,
        ));
    }

    #[test]
    fn half_space_toi_stops_sphere_at_linear_slop() {
        let floor = Shape::half_space(Vec3::Y, 0.0);
        let ball = Shape::sphere(Vec3::ZERO, 0.2);
        let sweep_a = Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::ZERO,
            c2: Vec3::ZERO,
            q1: Quaternion::IDENTITY,
            q2: Quaternion::IDENTITY,
        };
        let sweep_b = Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::new(0.0, 2.2, 0.0),
            c2: Vec3::new(0.0, -2.8, 0.0),
            q1: Quaternion::IDENTITY,
            q2: Quaternion::IDENTITY,
        };
        let out = shape_time_of_impact(&floor, &ball, &sweep_a, &sweep_b, 1.0);
        assert_eq!(out.state, ToiState::Hit);
        // Distance from y=2.2 to y=0.2 is 2.0 m out of 5.0 m total travel -> fraction 0.4.
        assert!((out.fraction - 0.4).abs() < 1e-3, "fraction {}", out.fraction);
        assert_eq!(out.normal, Vec3::Y);
    }

    #[test]
    fn half_space_toi_reports_separated_when_moving_away() {
        let floor = Shape::half_space(Vec3::Y, 0.0);
        let ball = Shape::sphere(Vec3::ZERO, 0.2);
        let sweep_a = Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::ZERO,
            c2: Vec3::ZERO,
            q1: Quaternion::IDENTITY,
            q2: Quaternion::IDENTITY,
        };
        let sweep_b = Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::new(0.0, 1.0, 0.0),
            c2: Vec3::new(0.0, 5.0, 0.0),
            q1: Quaternion::IDENTITY,
            q2: Quaternion::IDENTITY,
        };
        let out = shape_time_of_impact(&floor, &ball, &sweep_a, &sweep_b, 1.0);
        assert_eq!(out.state, ToiState::Separated);
        assert_eq!(out.fraction, 1.0);
    }
}

#[cfg(test)]
mod projection_candidate_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::{BodyDef, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

    #[test]
    fn projection_toi_does_not_self_collide_bullet_body() {
        let mut world = World::new(WorldDef::default());
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 2.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25)),
        );
        def.is_bullet = true;
        let id = world.create_body(&def).expect("bullet body");
        // Simulate a joint projection moving the bullet in empty space from y=2 to y=3.
        let body = &mut world.bodies[id.index()];
        body.center0 = Vec3::new(0.0, 2.0, 0.0);
        body.center = Vec3::new(0.0, 3.0, 0.0);
        body.transform.p = Vec3::new(0.0, 3.0, 0.0);
        let mut targets = ContinuousTargets::default();
        targets.rebuild(&world.bodies);
        assert_eq!(projection_toi_fraction(&world, id.raw(), &targets), None);
    }
}
