// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/contact_solver.c and src/contact_solver.h (the scalar overflow path), MIT licence.
// Portions ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Body/MotionProperties.inl (per-axis masked inverse mass in contact impulses), MIT licence.
//
// MIT License
//
// Copyright (c) 2026 Erin Catto
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//! Scalar-canonical contact rows, including per-axis inverse mass and hit-event sampling.
//!
//! The lane kernel reproduces these expressions without regrouping. Contacts sharing a dynamic
//! body retain their graph color order; multiple manifolds retain their manifold order.

use super::wide::contact::excess_impulse;
use super::wide::lanes::ScalarW4;
use super::{BodyState, Softness, StepContext};
use crate::body::{Body, BodyType, NULL};
use crate::constants::{
    LINEAR_SLOP, MAX_MANIFOLD_POINTS, MIN_FRICTION_WEIGHT, SPECULATIVE_DISTANCE, TOI_RIGID_SEPARATION_LIMIT,
};
use crate::contact::Contact;
use crate::contact::sim::SIM_ENABLE_HIT_EVENT;
use crate::float::{det_max, det_min};
use crate::island::AWAKE_SET;
use crate::linalg::sqrt;
use crate::linalg::{Mat3, Matrix2, Vec2, Vec3, clamp, mul_add, mul_sub};

/// One point of a contact constraint.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ConstraintPoint {
    pub anchor_a: Vec3,
    pub anchor_b: Vec3,
    pub base_separation: f32,
    pub relative_velocity: f32,
    /// Pre-solve normal velocity stored for hit-event reporting when `SIM_ENABLE_HIT_EVENT` is set.
    pub normal_velocity: f32,
    pub normal_impulse: f32,
    pub support_impulse: f32,
    pub total_normal_impulse: f32,
    pub restitution_impulse: f32,
    pub normal_mass: f32,
    /// Distance from the anchor to the friction centre: the twist friction limit's lever.
    pub lever_arm: f32,
}

impl ConstraintPoint {
    #[inline]
    fn excess_impulse(&self) -> f32 {
        excess_impulse::<ScalarW4>([self.normal_impulse; 4], [self.support_impulse; 4])[0]
    }

    #[inline]
    fn supported_overlap(&self, s: f32, h: f32) -> f32 {
        super::wide::contact::supported_overlap::<ScalarW4>(
            [s; 4],
            [self.support_impulse; 4],
            [self.normal_mass; 4],
            h,
        )[0]
    }
}

/// A contact row with one inverse mass per world axis and body (Box3D's `b3ContactConstraint` with
/// the mass vector of a linear motion lock).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ContactConstraint {
    pub contact_id: i32,
    pub manifold_index: usize,
    /// Awake-set index of body A, or `NULL` for a static body.
    pub index_a: i32,
    pub index_b: i32,
    /// Body A is dynamic. Only a dynamic body's state is ever stored: a kinematic body is read through
    /// its index but never written, so no constraint changes its velocity, not even the sign of a zero.
    pub dynamic_a: bool,
    pub dynamic_b: bool,
    pub linear_locked: bool,
    pub normal: Vec3,
    pub tangent1: Vec3,
    pub tangent2: Vec3,
    pub center_a: Vec3,
    pub center_b: Vec3,
    pub inv_mass_a: f32,
    pub inv_mass_vec_a: Vec3,
    pub inv_i_a: Mat3,
    pub inv_mass_b: f32,
    pub inv_mass_vec_b: Vec3,
    pub inv_i_b: Mat3,
    pub friction: f32,
    pub restitution: f32,
    pub rolling_resistance: f32,
    pub tangent_velocity1: f32,
    pub tangent_velocity2: f32,
    pub tangent_mass: Matrix2,
    pub twist_mass: f32,
    pub rolling_mass: Mat3,
    pub friction_impulse: Vec2,
    pub twist_impulse: f32,
    pub rolling_impulse: Vec3,
    pub softness: Softness,
    pub points: [ConstraintPoint; MAX_MANIFOLD_POINTS],
    pub point_count: usize,
    /// The immovable side is a static body whose shapes are finite convexes (sphere, capsule, hull,
    /// or a compound of those). A half-space, triangle mesh, or height field stays on the single
    /// push visit.
    pub finite_convex_static: bool,
}

const DUMMY: BodyState = BodyState::IDENTITY;

fn get(states: &[BodyState], index: i32) -> BodyState {
    if index == NULL {
        DUMMY
    } else {
        states[index as usize]
    }
}

/// Store a body's state back. The guard is the body type (Box3D's `b3_dynamicFlag`): a static or
/// kinematic body's state is never written.
fn put(states: &mut [BodyState], index: i32, dynamic: bool, state: BodyState) {
    if dynamic {
        debug_assert!(index != NULL, "a dynamic body in a solved contact is awake");
        states[index as usize] = state;
    }
}

/// Rank compared inside one contact. A static or kinematic body outranks every dynamic group,
/// so a platform still pushes a dynamic body. Two dynamic bodies use their stored groups.
fn contact_rank(body: &Body) -> i16 {
    if body.body_type == BodyType::Dynamic {
        i16::from(body.dominance)
    } else {
        i16::from(i8::MAX) + 1
    }
}

/// Mass a contact assigns to `body` against `other`.
///
/// A strictly higher rank is not moved by this contact: inverse mass and inverse inertia are
/// zero for this constraint only. Equal ranks keep the body's mass. A body that is not awake
/// contributes nothing. Joints do not use this helper.
pub(crate) fn contact_inverse_mass(body: &Body, other: &Body, awake: bool) -> (f32, Mat3) {
    if !awake || contact_rank(body) > contact_rank(other) {
        (0.0, Mat3::ZERO)
    } else {
        (body.inv_mass, body.inv_inertia_world)
    }
}

/// Whether `contact_inverse_mass(body, other, awake).0 == 0.0`, without copying `inv_inertia_world`.
#[inline(always)]
pub(crate) fn contact_is_immovable(body: &Body, other: &Body, awake: bool) -> bool {
    !awake || contact_rank(body) > contact_rank(other) || body.inv_mass == 0.0
}

/// Prepare one masked row from split world slices (Box3D's `b3PrepareOverflowContacts` for one
/// manifold).
pub(crate) fn prepare_from(
    bodies: &[Body],
    contacts: &[Contact],
    states: &[BodyState],
    contact_id: i32,
    manifold_index: usize,
    ctx: &StepContext,
) -> ContactConstraint {
    let contact = &contacts[contact_id as usize];
    let manifold = &contact.sim.manifolds()[manifold_index];
    let body_a = &bodies[contact.body_a() as usize];
    let body_b = &bodies[contact.body_b() as usize];
    let awake_a = body_a.set_index == AWAKE_SET;
    let awake_b = body_b.set_index == AWAKE_SET;
    let index_a = if awake_a { body_a.local_index } else { NULL };
    let index_b = if awake_b { body_b.local_index } else { NULL };
    let (m_a, i_a) = contact_inverse_mass(body_a, body_b, awake_a);
    let (m_b, i_b) = contact_inverse_mass(body_b, body_a, awake_b);
    let linear_locked =
        (awake_a && body_a.motion_locks.any_linear()) || (awake_b && body_b.motion_locks.any_linear());
    let inv_mass_vec_a = if awake_a {
        body_a.motion_locks.inv_mass_vec(m_a)
    } else {
        Vec3::ZERO
    };
    let inv_mass_vec_b = if awake_b {
        body_b.motion_locks.inv_mass_vec(m_b)
    } else {
        Vec3::ZERO
    };
    // Box3D's `b3_contactStaticFlag`: the stiffer static softness only against a static body.
    let against_static = body_a.body_type == BodyType::Static || body_b.body_type == BodyType::Static;
    let softness = if against_static {
        ctx.static_softness
    } else {
        ctx.contact_softness
    };
    let warm = if ctx.enable_warm_starting { 1.0 } else { 0.0 };

    let normal = manifold.normal;
    let tangent1 = normal.perp();
    let tangent2 = tangent1.cross(normal);
    let state_a = get(states, index_a);
    let state_b = get(states, index_b);

    let mut c = ContactConstraint {
        contact_id,
        manifold_index,
        index_a,
        index_b,
        dynamic_a: awake_a && body_a.is_dynamic(),
        dynamic_b: awake_b && body_b.is_dynamic(),
        linear_locked,
        normal,
        tangent1,
        tangent2,
        center_a: Vec3::ZERO,
        center_b: Vec3::ZERO,
        inv_mass_a: m_a,
        inv_mass_vec_a,
        inv_i_a: i_a,
        inv_mass_b: m_b,
        inv_mass_vec_b,
        inv_i_b: i_b,
        friction: contact.sim.friction,
        restitution: contact.sim.restitution,
        rolling_resistance: contact.sim.rolling_resistance,
        tangent_velocity1: contact.sim.tangent_velocity.dot(tangent1),
        tangent_velocity2: contact.sim.tangent_velocity.dot(tangent2),
        tangent_mass: Matrix2::default(),
        twist_mass: 0.0,
        rolling_mass: Mat3::ZERO,
        friction_impulse: Vec2::new(
            warm * manifold.friction_impulse.dot(tangent1),
            warm * manifold.friction_impulse.dot(tangent2),
        ),
        twist_impulse: warm * manifold.twist_impulse,
        // Inactive rolling resistance has no warm-start impulse.
        rolling_impulse: if contact.sim.rolling_resistance > 0.0 {
            manifold.rolling_impulse.scale(warm)
        } else {
            Vec3::ZERO
        },
        softness,
        points: [ConstraintPoint::default(); MAX_MANIFOLD_POINTS],
        point_count: manifold.point_count,
        finite_convex_static: static_side_is_finite_convex(body_a) || static_side_is_finite_convex(body_b),
    };

    let hit_events = contact.sim.flags & SIM_ENABLE_HIT_EVENT != 0;
    let sample_velocity = c.restitution > 0.0 || hit_events;

    // A contact the continuous stage advanced to its time of impact holds its points at a small rigid
    // separation.
    let had_toi = (awake_a && body_a.had_time_of_impact) || (awake_b && body_b.had_time_of_impact);
    let separation_floor = crate::ccd::separation_floor(had_toi);
    let mut total_weight = 0.0;
    for (j, mp) in manifold.points().iter().enumerate() {
        let r_a = mp.anchor_a;
        let r_b = mp.anchor_b;
        let mut s = super::support::resolved_gap(mp.separation, mp.support_impulse, m_a + m_b, ctx.h);
        if s > TOI_RIGID_SEPARATION_LIMIT {
            s = det_max(s, separation_floor);
        }
        let cp = &mut c.points[j];
        cp.anchor_a = r_a;
        cp.anchor_b = r_b;
        cp.base_separation = s - (r_b - r_a).dot(normal);
        cp.normal_impulse = warm * mp.normal_impulse;
        cp.support_impulse = warm * mp.support_impulse;
        cp.total_normal_impulse = 0.0;
        cp.restitution_impulse = 0.0;

        let rn_a = r_a.cross(normal);
        let rn_b = r_b.cross(normal);
        let k_lin = if linear_locked {
            let m_sum = inv_mass_vec_a + inv_mass_vec_b;
            normal.x * normal.x * m_sum.x + normal.y * normal.y * m_sum.y + normal.z * normal.z * m_sum.z
        } else {
            m_a + m_b
        };
        let k_normal = k_lin + rn_a.dot(i_a.mul_v(rn_a)) + rn_b.dot(i_b.mul_v(rn_b));
        cp.normal_mass = if k_normal > 0.0 { 1.0 / k_normal } else { 0.0 };

        if sample_velocity {
            let vr_a = state_a.v + state_a.w.cross(r_a);
            let vr_b = state_b.v + state_b.w.cross(r_b);
            let vn = normal.dot(vr_b - vr_a);
            cp.relative_velocity = vn;
            cp.normal_velocity = if hit_events { vn } else { 0.0 };
        } else {
            cp.relative_velocity = 0.0;
            cp.normal_velocity = 0.0;
        }

        let weight = clamp(2.0 - s * (1.0 / SPECULATIVE_DISTANCE), MIN_FRICTION_WEIGHT, 1.0);
        c.center_a = mul_add(c.center_a, weight, r_a);
        c.center_b = mul_add(c.center_b, weight, r_b);
        total_weight += weight;
    }
    if total_weight > 0.0 {
        let inv = 1.0 / total_weight;
        c.center_a = c.center_a.scale(inv);
        c.center_b = c.center_b.scale(inv);
    }
    for cp in c.points.iter_mut().take(c.point_count) {
        cp.lever_arm = cp.anchor_a.distance(c.center_a);
    }

    let rt_a1 = c.center_a.cross(tangent1);
    let rt_a2 = c.center_a.cross(tangent2);
    let rt_b1 = c.center_b.cross(tangent1);
    let rt_b2 = c.center_b.cross(tangent2);
    let (l11, l22, l12) = if linear_locked {
        let m_sum = inv_mass_vec_a + inv_mass_vec_b;
        (
            tangent1.x * tangent1.x * m_sum.x
                + tangent1.y * tangent1.y * m_sum.y
                + tangent1.z * tangent1.z * m_sum.z,
            tangent2.x * tangent2.x * m_sum.x
                + tangent2.y * tangent2.y * m_sum.y
                + tangent2.z * tangent2.z * m_sum.z,
            tangent1.x * tangent2.x * m_sum.x
                + tangent1.y * tangent2.y * m_sum.y
                + tangent1.z * tangent2.z * m_sum.z,
        )
    } else {
        (m_a + m_b, m_a + m_b, 0.0)
    };
    let k11 = l11 + rt_a1.dot(i_a.mul_v(rt_a1)) + rt_b1.dot(i_b.mul_v(rt_b1));
    let k22 = l22 + rt_a2.dot(i_a.mul_v(rt_a2)) + rt_b2.dot(i_b.mul_v(rt_b2));
    let k12 = l12 + rt_a1.dot(i_a.mul_v(rt_a2)) + rt_b1.dot(i_b.mul_v(rt_b2));
    c.tangent_mass = Matrix2 {
        cx: Vec2::new(k11, k12),
        cy: Vec2::new(k12, k22),
    }
    .inverse();

    let i_sum = i_a.add_m(i_b);
    let k_twist = normal.dot(i_sum.mul_v(normal));
    c.twist_mass = if k_twist > 0.0 { 1.0 / k_twist } else { 0.0 };
    c.rolling_mass = if c.rolling_resistance > 0.0 {
        i_sum.inverse()
    } else {
        Mat3::ZERO
    };
    c
}

/// Apply an impulse `p` at `r_a`/`r_b` (A receives `-p`).
fn apply(c: &ContactConstraint, a: &mut BodyState, b: &mut BodyState, p: Vec3, r_a: Vec3, r_b: Vec3) {
    if c.linear_locked {
        a.v -= Vec3::new(
            c.inv_mass_vec_a.x * p.x,
            c.inv_mass_vec_a.y * p.y,
            c.inv_mass_vec_a.z * p.z,
        );
        b.v += Vec3::new(
            c.inv_mass_vec_b.x * p.x,
            c.inv_mass_vec_b.y * p.y,
            c.inv_mass_vec_b.z * p.z,
        );
    } else {
        a.v = mul_sub(a.v, c.inv_mass_a, p);
        b.v = mul_add(b.v, c.inv_mass_b, p);
    }
    a.w -= c.inv_i_a.mul_v(r_a.cross(p));
    b.w += c.inv_i_b.mul_v(r_b.cross(p));
}

/// Box3D's `b3WarmStartOverflowContacts` for one constraint.
pub(crate) fn warm_start(c: &ContactConstraint, states: &mut [BodyState]) {
    let mut a = get(states, c.index_a);
    let mut b = get(states, c.index_b);
    let normal = c.normal;
    let mut total = 0.0;
    let mut moment_a = Vec3::ZERO;
    let mut moment_b = Vec3::ZERO;
    for cp in c.points.iter().take(c.point_count) {
        let residual = cp.normal_impulse - cp.support_impulse;
        total += residual;
        moment_a = mul_add(moment_a, residual, cp.anchor_a);
        moment_b = mul_add(moment_b, residual, cp.anchor_b);
    }
    let friction = mul_add(
        c.tangent1.scale(c.friction_impulse.x),
        c.friction_impulse.y,
        c.tangent2,
    );
    let linear = mul_add(friction, total, normal);
    let twist = normal.scale(c.twist_impulse);
    let angular_a = (moment_a.cross(normal) + c.center_a.cross(friction)) + twist + c.rolling_impulse;
    let angular_b = (moment_b.cross(normal) + c.center_b.cross(friction)) + twist + c.rolling_impulse;
    if c.dynamic_a {
        if c.linear_locked {
            a.v -= Vec3::new(
                c.inv_mass_vec_a.x * linear.x,
                c.inv_mass_vec_a.y * linear.y,
                c.inv_mass_vec_a.z * linear.z,
            );
        } else {
            a.v = mul_sub(a.v, c.inv_mass_a, linear);
        }
        a.w -= c.inv_i_a.mul_v(angular_a);
    }
    if c.dynamic_b {
        if c.linear_locked {
            b.v += Vec3::new(
                c.inv_mass_vec_b.x * linear.x,
                c.inv_mass_vec_b.y * linear.y,
                c.inv_mass_vec_b.z * linear.z,
            );
        } else {
            b.v = mul_add(b.v, c.inv_mass_b, linear);
        }
        b.w += c.inv_i_b.mul_v(angular_b);
    }
    put(states, c.index_a, c.dynamic_a, a);
    put(states, c.index_b, c.dynamic_b, b);
}

/// The current separation of a point from the substep's position deltas.
fn current_separation(cp: &ConstraintPoint, normal: Vec3, a: &BodyState, b: &BodyState) -> f32 {
    let d = (b.dp - a.dp) + (b.dq.rotate(cp.anchor_b) - a.dq.rotate(cp.anchor_a));
    d.dot(normal) + cp.base_separation
}

/// Box3D's push stage: the soft non-penetration solve with position bias.
pub(crate) fn push(c: &mut ContactConstraint, states: &mut [BodyState], ctx: &StepContext) {
    let mut a = get(states, c.index_a);
    let mut b = get(states, c.index_b);
    let normal = c.normal;
    let softness = c.softness;
    for j in 0..c.point_count {
        let cp = c.points[j];
        let s = current_separation(&cp, normal, &a, &b);
        let (bias, mass_scale, impulse_scale) = if s > 0.0 {
            (s * ctx.inv_h, 1.0, 0.0)
        } else {
            (
                det_max(
                    softness.mass_scale * softness.bias_rate * cp.supported_overlap(s, ctx.h),
                    -ctx.contact_speed,
                ),
                softness.mass_scale,
                softness.impulse_scale,
            )
        };
        let vr_a = a.v + a.w.cross(cp.anchor_a);
        let vr_b = b.v + b.w.cross(cp.anchor_b);
        let vn = (vr_b - vr_a).dot(normal);
        let impulse = -cp.normal_mass * (mass_scale * vn + bias) - impulse_scale * cp.excess_impulse();
        let new_impulse = det_max(cp.normal_impulse + impulse, 0.0);
        let impulse = new_impulse - cp.normal_impulse;
        c.points[j].normal_impulse = new_impulse;
        apply(c, &mut a, &mut b, normal.scale(impulse), cp.anchor_a, cp.anchor_b);
    }
    put(states, c.index_a, c.dynamic_a, a);
    put(states, c.index_b, c.dynamic_b, b);
}

/// How many static-slop passes one substep may run. Each pass is another soft Gauss-Seidel visit
/// of multi-point contacts against a finite convex static that this integrate would still leave
/// past `LINEAR_SLOP`. Passes stop early once every such point is on track to enter the slop.
pub(crate) const STATIC_SLOP_RECOVERY_PASSES: usize = 4;

/// The static side of a finite-convex pair. A sensor or a query-only shape is not a resting face.
#[inline]
pub(crate) fn static_side_is_finite_convex(body: &Body) -> bool {
    body.body_type == BodyType::Static
        && !body.shape.is_sensor
        && !body.shape.query_only
        && body.shape.is_finite_convex
}

/// One more soft push for a multi-point contact against a finite convex static that one push left
/// past slop.
///
/// One Gauss-Seidel visit solves each point with the velocity the previous point just wrote, so a
/// manifold of several points on a finite face finishes short of the soft target. The position
/// integrate then keeps that overlap. A one-point manifold has no earlier point to disturb it, and
/// the push already aims a saturated spring at `contact_speed`, so neither is visited again. A
/// half-space, triangle mesh, or height field keeps the single push visit: those manifolds are
/// built by a different routine. A point whose separation plus `h` times its normal speed already
/// reaches `-LINEAR_SLOP` is left alone: the integrate will bring it inside the slop. Returns
/// whether a velocity was written.
pub(crate) fn recover_static_slop(
    c: &mut ContactConstraint,
    states: &mut [BodyState],
    ctx: &StepContext,
) -> bool {
    // An awake-dynamic pair is corrected by the contacts on both sides. A one-point manifold is
    // settled by its own push: nothing earlier in the manifold changed the velocity it solved at.
    if !c.finite_convex_static || (c.index_a != NULL && c.index_b != NULL) || c.point_count < 2 {
        return false;
    }
    let mut a = get(states, c.index_a);
    let mut b = get(states, c.index_b);
    let normal = c.normal;
    let softness = c.softness;
    let mut changed = false;
    for j in 0..c.point_count {
        let cp = c.points[j];
        let s = current_separation(&cp, normal, &a, &b);
        if s >= -LINEAR_SLOP {
            continue;
        }
        // A saturated spring is already targeting `contact_speed`. Another visit would push a deep
        // start out faster than that cap allows.
        let raw_bias = softness.mass_scale * softness.bias_rate * cp.supported_overlap(s, ctx.h);
        if raw_bias <= -ctx.contact_speed {
            continue;
        }
        let vr_a = a.v + a.w.cross(cp.anchor_a);
        let vr_b = b.v + b.w.cross(cp.anchor_b);
        let vn = (vr_b - vr_a).dot(normal);
        // Separation after this substep's integrate, along the contact normal.
        if s + ctx.h * vn >= -LINEAR_SLOP {
            continue;
        }
        let impulse = -cp.normal_mass * (softness.mass_scale * vn + raw_bias)
            - softness.impulse_scale * cp.excess_impulse();
        let new_impulse = det_max(cp.normal_impulse + impulse, 0.0);
        let applied = new_impulse - cp.normal_impulse;
        if applied == 0.0 {
            continue;
        }
        c.points[j].normal_impulse = new_impulse;
        apply(c, &mut a, &mut b, normal.scale(applied), cp.anchor_a, cp.anchor_b);
        changed = true;
    }
    if changed {
        put(states, c.index_a, c.dynamic_a, a);
        put(states, c.index_b, c.dynamic_b, b);
    }
    changed
}

/// Box3D's relax stage: rigid non-penetration (no soft bias), then twist friction, rolling resistance
/// and friction at the friction centre.
pub(crate) fn relax(c: &mut ContactConstraint, states: &mut [BodyState], ctx: &StepContext) {
    let mut a = get(states, c.index_a);
    let mut b = get(states, c.index_b);
    let normal = c.normal;
    let mut total_normal_impulse = 0.0;
    let mut twist_limit = 0.0;
    for j in 0..c.point_count {
        let cp = c.points[j];
        let s = current_separation(&cp, normal, &a, &b);
        let bias = if s > 0.0 { s * ctx.inv_h } else { 0.0 };
        let vr_a = a.v + a.w.cross(cp.anchor_a);
        let vr_b = b.v + b.w.cross(cp.anchor_b);
        let vn = (vr_b - vr_a).dot(normal);
        let impulse = -cp.normal_mass * (vn + bias);
        let new_impulse = det_max(cp.normal_impulse + impulse, 0.0);
        let impulse = new_impulse - cp.normal_impulse;
        let point = &mut c.points[j];
        point.normal_impulse = new_impulse;
        point.total_normal_impulse += new_impulse;
        total_normal_impulse += new_impulse;
        twist_limit += cp.lever_arm * new_impulse;
        apply(c, &mut a, &mut b, normal.scale(impulse), cp.anchor_a, cp.anchor_b);
    }

    // Twist friction about the normal.
    {
        let speed = normal.dot(b.w - a.w);
        let impulse = -c.twist_mass * speed;
        let max_impulse = c.friction * twist_limit;
        let old = c.twist_impulse;
        c.twist_impulse = clamp(old + impulse, -max_impulse, max_impulse);
        let delta = normal.scale(c.twist_impulse - old);
        a.w -= c.inv_i_a.mul_v(delta);
        b.w += c.inv_i_b.mul_v(delta);
    }

    // Rolling resistance.
    if c.rolling_resistance > 0.0 {
        let delta = -c.rolling_mass.mul_v(b.w - a.w);
        let old = c.rolling_impulse;
        let mut acc = old + delta;
        let max_impulse = c.rolling_resistance * total_normal_impulse;
        let length_sq = acc.length_squared();
        if length_sq > max_impulse * max_impulse + f32::EPSILON {
            acc = acc.scale(max_impulse / sqrt(length_sq));
        }
        c.rolling_impulse = acc;
        let delta = acc - old;
        a.w -= c.inv_i_a.mul_v(delta);
        b.w += c.inv_i_b.mul_v(delta);
    }

    // Friction at the friction centre.
    {
        let r_a = c.center_a;
        let r_b = c.center_b;
        let vr_a = a.v + a.w.cross(r_a);
        let vr_b = b.v + b.w.cross(r_b);
        let dv = vr_b - vr_a;
        let vt = Vec2::new(
            dv.dot(c.tangent1) - c.tangent_velocity1,
            dv.dot(c.tangent2) - c.tangent_velocity2,
        );
        let delta = c.tangent_mass.mul_v(vt);
        let old = c.friction_impulse;
        let mut new_impulse = Vec2::new(old.x - delta.x, old.y - delta.y);
        let max_impulse = c.friction * total_normal_impulse;
        let length_sq = new_impulse.dot(new_impulse);
        if length_sq > max_impulse * max_impulse {
            let scale = max_impulse / sqrt(length_sq);
            new_impulse = Vec2::new(scale * new_impulse.x, scale * new_impulse.y);
        }
        c.friction_impulse = new_impulse;
        let p = Vec3::blend2(
            new_impulse.x - old.x,
            c.tangent1,
            new_impulse.y - old.y,
            c.tangent2,
        );
        apply(c, &mut a, &mut b, p, r_a, r_b);
    }
    put(states, c.index_a, c.dynamic_a, a);
    put(states, c.index_b, c.dynamic_b, b);
}

/// Box3D's restitution stage: after the substeps, bounce points that approached faster than the
/// threshold, limited so the bounce never returns more than `restitution` of the compression impulse.
pub(crate) fn restitution(c: &mut ContactConstraint, states: &mut [BodyState], ctx: &StepContext) {
    if c.restitution == 0.0 {
        return;
    }
    let mut a = get(states, c.index_a);
    let mut b = get(states, c.index_b);
    let normal = c.normal;
    let r = c.restitution;
    for j in 0..c.point_count {
        let cp = c.points[j];
        let compression = cp.total_normal_impulse - cp.restitution_impulse;
        let armed = r > 0.0 && cp.relative_velocity < -ctx.restitution_threshold && compression > 0.0;
        let bias = if armed {
            r * cp.relative_velocity
        } else {
            let s = current_separation(&cp, normal, &a, &b);
            if s > 0.0 { s * ctx.inv_h } else { 0.0 }
        };
        let vr_a = a.v + a.w.cross(cp.anchor_a);
        let vr_b = b.v + b.w.cross(cp.anchor_b);
        let vn = (vr_b - vr_a).dot(normal);
        let impulse = -cp.normal_mass * (vn + bias);
        let new_impulse = det_max(cp.normal_impulse + impulse, 0.0);
        let mut impulse = new_impulse - cp.normal_impulse;
        let approach = det_min(det_max(-cp.normal_mass * vn, 0.0), det_max(impulse, 0.0));
        if armed {
            let allowance = r * (compression + approach) - cp.restitution_impulse;
            impulse = det_min(impulse, approach + det_max(allowance, 0.0));
        }
        let point = &mut c.points[j];
        point.normal_impulse += impulse;
        point.restitution_impulse += impulse - approach;
        point.total_normal_impulse += impulse;
        apply(c, &mut a, &mut b, normal.scale(impulse), cp.anchor_a, cp.anchor_b);
    }
    put(states, c.index_a, c.dynamic_a, a);
    put(states, c.index_b, c.dynamic_b, b);
}

/// Box3D's `b3StoreOverflowImpulses` for one constraint. Returns `true` when this contact has
/// hit events enabled and at least one confirmed point exceeded `hit_event_threshold`.
pub(crate) fn store(c: &ContactConstraint, contacts: &mut [Contact], neg_hit_threshold: f32) -> bool {
    let contact = &mut contacts[c.contact_id as usize];
    let check_hit_events = contact.sim.flags & SIM_ENABLE_HIT_EVENT != 0;
    let manifold = contact.sim.manifold_mut(c.manifold_index);
    manifold.twist_impulse = c.twist_impulse;
    manifold.friction_impulse =
        Vec3::blend2(c.friction_impulse.x, c.tangent1, c.friction_impulse.y, c.tangent2);
    manifold.rolling_impulse = c.rolling_impulse;
    let mut hit = false;
    for (mp, cp) in manifold
        .points
        .iter_mut()
        .zip(c.points.iter())
        .take(c.point_count)
    {
        mp.normal_impulse = cp.normal_impulse;
        mp.support_impulse = cp.support_impulse;
        mp.total_normal_impulse = cp.total_normal_impulse;
        mp.normal_velocity = cp.normal_velocity;
        if check_hit_events && !hit && mp.normal_velocity < neg_hit_threshold && mp.total_normal_impulse > 0.0
        {
            hit = true;
        }
    }
    hit
}

impl ContactConstraint {
    /// Whether the restitution stage has work for this row.
    pub(crate) fn has_restitution(&self) -> bool {
        self.restitution > 0.0
    }
}
