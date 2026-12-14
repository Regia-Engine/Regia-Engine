// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/tire_joint.c, src/parallel_joint.c, src/motion_lock_joint.c, src/joint.c, src/joint.h, and
// include/box3d/types.h, MIT licence.
//! Solver-substepped tire joint, soft parallel-axis anti-roll joint, and motion-lock constraint.
//!
//! [`TireJoint`] is the single wheel-and-suspension constraint of the physics v2 vehicle pipeline:
//! a suspension spring with separate rebound and compression (bump) damping, an optional soft or
//! rigid bump stop, contact-radius lean compensation, lateral and longitudinal friction limited
//! to an ellipse, rolling resistance, braking, and a configurable tire-force height. It solves
//! inside the Soft Step substeps alongside rigid-body contacts.

use crate::body::NULL;
use crate::constants::{FLT_MAX, LINEAR_SLOP, PI};
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::island::AWAKE_SET;
use crate::joint::{blend3, dot_quat, negate_quat, solve2, valid_unit_quaternion};
use crate::linalg::{Mat3, Matrix2, Quaternion, TINY_SQ, Transform, Vec2, Vec3, mul_add, mul_sub, sqrt};
use crate::solver::{BodyState, Softness, StepContext, make_soft};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::{BodyId, World};

/// Lower clamp on `dot(suspension_axis, contact_normal)` to prevent extreme compression gain on
/// steep contacts (Box3D `B3_TIRE_MIN_COSINE`).
pub const TIRE_MIN_COSINE: f32 = 0.25;

/// Optional per-substep longitudinal drivetrain coupling and brush-curve modulation applied on top
/// of a [`TireJoint`]'s friction ellipse.
///
/// When both `drive_active` and `brush_active` are `false` (the default), [`TireJoint`] executes
/// the unmodified Box3D tire-joint arithmetic bit for bit. When `brush_active` is `true`, the
/// brush envelope scales the available force strictly inside the hard friction ellipse
/// (`lateral_scale`, `rolling_scale` in `[0, 1]`). When `drive_active` is `true`, the longitudinal
/// row couples the spinning wheel inertia (`inv_wheel_inertia_term = R^2 / I_w`) to the chassis
/// toward `target_rolling_velocity = wheel_omega * R`, or locks the wheel to the chassis caliper
/// when `locked_brake` is `true`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TireDriveModulation {
    /// Whether substepped drivetrain longitudinal coupling is active on this substep.
    pub drive_active: bool,
    /// When `drive_active` is `true` and `locked_brake` is `true`, the brake caliper locks the
    /// wheel to the chassis (`target_rolling_velocity = 0`, bounded by `brake_force + rr`).
    pub locked_brake: bool,
    /// Pre-ground tire tread surface speed `wheel_omega * radius` along `rolling_axis` (m/s).
    pub target_rolling_velocity: f32,
    /// Wheel rotational compliance `R^2 / I_w` (`1 / kg`) coupling wheel spin to the longitudinal
    /// constraint impulse. Zero when the wheel is locked by the brake caliper.
    pub inv_wheel_inertia_term: f32,
    /// Upper cap on longitudinal drive impulse magnitude for this substep (N*s).
    /// When `f32::MAX`, only the tire friction ellipse limits the longitudinal impulse.
    pub max_drive_impulse: f32,
    /// Whether the brush tire curve scales the friction ellipse on this substep.
    pub brush_active: bool,
    /// Fraction of `max_lateral` permitted by the tire curve inside the hard ellipse (`[0, 1]`).
    pub lateral_scale: f32,
    /// Fraction of `max_rolling` permitted by the tire curve inside the hard ellipse (`[0, 1]`).
    pub rolling_scale: f32,
}

impl Default for TireDriveModulation {
    fn default() -> Self {
        Self {
            drive_active: false,
            locked_brake: false,
            target_rolling_velocity: 0.0,
            inv_wheel_inertia_term: 0.0,
            max_drive_impulse: FLT_MAX,
            brush_active: false,
            lateral_scale: 1.0,
            rolling_scale: 1.0,
        }
    }
}

/// Definition of a [`TireJoint`] (Box3D's `b3TireJointDef`).
///
/// Body A is the ground body; body B is the chassis. `local_frame_a.p` is the contact point in
/// body A's local frame. `local_frame_b.p` is the suspension mount (where the wheel hub sits at
/// full compression) in body B's local frame, and `local_frame_b.q` aligns local `+X` with the
/// suspension axis (pointing up into the chassis) and local `+Z` with the wheel axle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TireJointDef {
    /// Ground body.
    pub body_a: BodyId,
    /// Chassis body.
    pub body_b: BodyId,
    /// Contact point in body A's local frame (rotation unused).
    pub local_frame_a: Transform,
    /// Wheel mount frame on body B (`+X` suspension axis up into chassis, `+Z` axle).
    pub local_frame_b: Transform,
    /// Contact normal in world space (must be unit length).
    pub normal: Vec3,
    /// Wheel radius (m).
    pub radius: f32,
    /// Wheel half-width (m), used for lean contact-radius adjustment.
    pub half_width: f32,
    /// Fraction of half-width used as the rounded-cylinder edge radius, in `[0, 1]`.
    /// One retains the fully rounded Box3D tire profile.
    pub convex_radius_fraction: f32,
    /// Maximum suspension travel from full compression to full extension (m).
    pub max_suspension_length: f32,
    /// Spring zero-force length (m); values greater than `max_suspension_length` preload the spring.
    pub rest_length: f32,
    /// Suspension spring natural frequency (Hz).
    pub suspension_hertz: f32,
    /// Rebound (extension) damping ratio (non-dimensional).
    pub suspension_damping_ratio: f32,
    /// Compression (bump) damping ratio (non-dimensional).
    pub bump_damping_ratio: f32,
    /// Maximum suspension force (N).
    pub max_suspension_force: f32,
    /// Bump-stop stiffness (Hz); zero selects a rigid/speculative stop.
    pub bump_stop_hertz: f32,
    /// Bump-stop damping ratio (non-dimensional).
    pub bump_stop_damping_ratio: f32,
    /// Lateral friction coefficient.
    pub lateral_friction: f32,
    /// Longitudinal (rolling-direction) friction coefficient.
    pub rolling_friction: f32,
    /// Free-rolling resistance as a fraction of normal load.
    pub rolling_resistance: f32,
    /// Applied brake force (N).
    pub brake_force: f32,
    /// Height above contact point where tire friction acts on the chassis (m).
    pub tire_force_height: f32,
    /// Carried-over suspension warm-start impulse (N*s).
    pub suspension_impulse: f32,
    /// Carried-over bump-stop warm-start impulse (N*s).
    pub stop_impulse: f32,
    /// Carried-over lateral friction warm-start impulse (N*s).
    pub lateral_impulse: f32,
    /// Carried-over longitudinal friction warm-start impulse (N*s).
    pub rolling_impulse: f32,
}

impl TireJointDef {
    /// Box3D's `b3DefaultTireJointDef` between `body_a` (ground) and `body_b` (chassis).
    #[must_use]
    pub fn new(body_a: BodyId, body_b: BodyId) -> Self {
        Self {
            body_a,
            body_b,
            local_frame_a: Transform::IDENTITY,
            local_frame_b: Transform::IDENTITY,
            normal: Vec3::Y,
            radius: 0.5,
            half_width: 0.0,
            convex_radius_fraction: 1.0,
            max_suspension_length: 0.1,
            rest_length: 0.1,
            suspension_hertz: 2.0,
            suspension_damping_ratio: 0.5,
            bump_damping_ratio: 0.5,
            max_suspension_force: FLT_MAX,
            bump_stop_hertz: 0.0,
            bump_stop_damping_ratio: 1.0,
            lateral_friction: 0.8,
            rolling_friction: 0.8,
            rolling_resistance: 0.02,
            brake_force: 0.0,
            tire_force_height: 0.0,
            suspension_impulse: 0.0,
            stop_impulse: 0.0,
            lateral_impulse: 0.0,
            rolling_impulse: 0.0,
        }
    }

    /// Validate all fields against Box3D's `b3CreateTireJoint` input checks.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let non_neg = |x: f32| x.is_finite() && x >= 0.0;
        let n2 = self.normal.length_squared();
        self.body_a != self.body_b
            && self.local_frame_a.p.is_finite()
            && valid_unit_quaternion(self.local_frame_a.q)
            && self.local_frame_b.p.is_finite()
            && valid_unit_quaternion(self.local_frame_b.q)
            && self.normal.is_finite()
            && (n2 - 1.0).abs() <= 1.0e-3
            && self.radius.is_finite()
            && self.radius > 0.0
            && non_neg(self.half_width)
            && self.half_width <= self.radius
            && non_neg(self.convex_radius_fraction)
            && self.convex_radius_fraction <= 1.0
            && non_neg(self.max_suspension_length)
            && non_neg(self.rest_length)
            && non_neg(self.suspension_hertz)
            && non_neg(self.suspension_damping_ratio)
            && non_neg(self.bump_damping_ratio)
            && non_neg(self.max_suspension_force)
            && non_neg(self.bump_stop_hertz)
            && non_neg(self.bump_stop_damping_ratio)
            && non_neg(self.lateral_friction)
            && non_neg(self.rolling_friction)
            && non_neg(self.rolling_resistance)
            && non_neg(self.brake_force)
            && self.tire_force_height.is_finite()
            && self.suspension_impulse.is_finite()
            && self.stop_impulse.is_finite()
            && self.lateral_impulse.is_finite()
            && self.rolling_impulse.is_finite()
    }
}

/// A solver-substepped tire and suspension constraint (Box3D's `b3TireJoint`).
#[derive(Clone, Debug, PartialEq)]
pub struct TireJoint {
    /// Ground body id.
    pub body_a: BodyId,
    /// Chassis body id.
    pub body_b: BodyId,
    /// Local contact frame on body A.
    pub local_frame_a: Transform,
    /// Local wheel mount frame on body B.
    pub local_frame_b: Transform,

    /// Contact normal in body A's local frame.
    pub local_normal: Vec3,
    /// Wheel radius (m).
    pub radius: f32,
    /// Wheel half-width (m).
    pub half_width: f32,
    /// Fraction of half-width used as the rounded-cylinder edge radius, in `[0, 1]`.
    /// One retains the fully rounded Box3D tire profile.
    pub convex_radius_fraction: f32,
    /// Maximum suspension travel (m).
    pub max_length: f32,
    /// Spring rest length (m).
    pub rest_length: f32,
    /// Suspension spring frequency (Hz).
    pub hertz: f32,
    /// Rebound damping ratio.
    pub damping_ratio: f32,
    /// Compression (bump) damping ratio.
    pub bump_damping_ratio: f32,
    /// Maximum suspension force (N).
    pub max_suspension_force: f32,
    /// Bump-stop stiffness (Hz).
    pub stop_hertz: f32,
    /// Bump-stop damping ratio.
    pub stop_damping_ratio: f32,
    /// Lateral friction coefficient.
    pub lateral_friction: f32,
    /// Longitudinal friction coefficient.
    pub rolling_friction: f32,
    /// Rolling resistance coefficient.
    pub rolling_resistance: f32,
    /// Brake force (N).
    pub brake_force: f32,
    /// Friction application height offset above contact (m).
    pub force_height: f32,

    /// Accumulated suspension impulse (N*s).
    pub suspension_impulse: f32,
    /// Accumulated bump-stop impulse (N*s).
    pub stop_impulse: f32,
    /// Accumulated lateral friction impulse (N*s).
    pub lateral_impulse: f32,
    /// Accumulated longitudinal friction impulse (N*s).
    pub rolling_impulse: f32,
    /// Whether the friction ellipse saturated on the last solve pass.
    pub saturated: bool,

    // Per-step prepared scratch (rebuilt in `prepare`, not saved).
    inv_mass_a: f32,
    inv_mass_b: f32,
    inv_i_a: Mat3,
    inv_i_b: Mat3,
    index_a: i32,
    index_b: i32,
    dynamic_a: bool,
    dynamic_b: bool,
    origin_a: Vec3,
    mount_b: Vec3,
    axis: Vec3,
    delta_center: Vec3,
    normal: Vec3,
    lateral_axis: Vec3,
    rolling_axis: Vec3,
    anchor_a: Vec3,
    anchor_b: Vec3,
    friction_anchor_b: Vec3,
    normal_mass: f32,
    lateral_mass: f32,
    rolling_mass: f32,
    cosine: f32,
    contact_radius: f32,
    spring_softness: Softness,
    bump_softness: Softness,
    stop_softness: Softness,
    last_inv_h: f32,
}

impl TireJoint {
    /// Construct a new [`TireJoint`] from `def` and the current rotation of `body_a`.
    #[must_use]
    pub fn from_def(def: &TireJointDef, rotation_a: Quaternion) -> Self {
        Self {
            body_a: def.body_a,
            body_b: def.body_b,
            local_frame_a: def.local_frame_a,
            local_frame_b: def.local_frame_b,
            local_normal: rotation_a.inv_rotate(def.normal),
            radius: def.radius,
            half_width: def.half_width,
            convex_radius_fraction: def.convex_radius_fraction,
            max_length: def.max_suspension_length,
            rest_length: def.rest_length,
            hertz: def.suspension_hertz,
            damping_ratio: def.suspension_damping_ratio,
            bump_damping_ratio: def.bump_damping_ratio,
            max_suspension_force: def.max_suspension_force,
            stop_hertz: def.bump_stop_hertz,
            stop_damping_ratio: def.bump_stop_damping_ratio,
            lateral_friction: def.lateral_friction,
            rolling_friction: def.rolling_friction,
            rolling_resistance: def.rolling_resistance,
            brake_force: def.brake_force,
            force_height: def.tire_force_height,
            suspension_impulse: def.suspension_impulse,
            stop_impulse: def.stop_impulse,
            lateral_impulse: def.lateral_impulse,
            rolling_impulse: def.rolling_impulse,
            saturated: false,
            inv_mass_a: 0.0,
            inv_mass_b: 0.0,
            inv_i_a: Mat3::ZERO,
            inv_i_b: Mat3::ZERO,
            index_a: NULL,
            index_b: NULL,
            dynamic_a: false,
            dynamic_b: false,
            origin_a: Vec3::ZERO,
            mount_b: Vec3::ZERO,
            axis: Vec3::Y,
            delta_center: Vec3::ZERO,
            normal: def.normal,
            lateral_axis: Vec3::Z,
            rolling_axis: Vec3::X,
            anchor_a: Vec3::ZERO,
            anchor_b: Vec3::ZERO,
            friction_anchor_b: Vec3::ZERO,
            normal_mass: 0.0,
            lateral_mass: 0.0,
            rolling_mass: 0.0,
            cosine: 1.0,
            contact_radius: def.radius,
            spring_softness: Softness::default(),
            bump_softness: Softness::default(),
            stop_softness: Softness::default(),
            last_inv_h: 0.0,
        }
    }

    /// Update the contact point (in body A's local space) and world-space unit normal
    /// (Box3D's `b3TireJoint_SetContact`).
    pub fn set_contact(&mut self, local_point_a: Vec3, world_normal: Vec3, rotation_a: Quaternion) {
        let local_normal = rotation_a.inv_rotate(world_normal);
        self.local_frame_a.p = local_point_a;
        self.local_normal = local_normal;
    }

    /// World-space contact normal (Box3D's `b3TireJoint_GetNormal`).
    #[must_use]
    pub fn world_normal(&self, rotation_a: Quaternion) -> Vec3 {
        rotation_a.rotate(self.local_normal)
    }

    /// Update the brake force in newtons (Box3D's `b3TireJoint_SetBrakeForce`).
    pub fn set_brake_force(&mut self, force: f32) {
        if force.is_finite() && force >= 0.0 {
            self.brake_force = force;
        }
    }

    /// Current brake force in newtons.
    #[must_use]
    pub fn brake_force(&self) -> f32 {
        self.brake_force
    }

    /// Update the wheel mount frame on body B (e.g. steering angle).
    pub fn set_local_frame_b(&mut self, frame_b: Transform) {
        self.local_frame_b = frame_b;
    }

    /// Distance from the contact point to the axle accounting for wheel lean
    /// (Box3D's `b3GetTireContactRadius` at full rounding). Equals `radius` when `lean == 0`.
    /// Partial rounding projects the radial disc, axle segment and rounding sphere onto the
    /// normal: first `(radius - rounding) * upright`, then add
    /// `(half_width - rounding) * abs(lean)`, then add `rounding`, with `f32` rounding
    /// after each scalar operation. The fully rounded branch retains the original two terms.
    #[must_use]
    pub fn contact_radius(&self, normal: Vec3, axle: Vec3) -> f32 {
        let lean = normal.dot(axle);
        let upright = sqrt(det_max(0.0, 1.0 - lean * lean));
        if self.convex_radius_fraction == 1.0 {
            return (self.radius - self.half_width) * upright + self.half_width;
        }
        let rounding = det_clamp(
            self.half_width * self.convex_radius_fraction,
            1.0e-3,
            self.radius * 0.99,
        );
        let axle_offset = det_max(self.half_width - rounding, 0.0);
        (self.radius - rounding) * upright + axle_offset * lean.abs() + rounding
    }

    /// Current suspension length from mount to hub (Box3D's `b3ComputeSuspensionLength`).
    #[must_use]
    pub fn compute_suspension_length(&self, transform_a: Transform, transform_b: Transform) -> f32 {
        let p_a = transform_a.apply(self.local_frame_a.p);
        let mount = transform_b.apply(self.local_frame_b.p);
        let normal = transform_a.q.rotate(self.local_normal);
        let frame_q_b = transform_b.q.mul_quat(self.local_frame_b.q);
        let axis = frame_q_b.rotate(Vec3::X);
        let axle = frame_q_b.rotate(Vec3::Z);
        let cosine = det_max(axis.dot(normal), TIRE_MIN_COSINE);
        let clearance = (mount - p_a).dot(normal) - self.contact_radius(normal, axle);
        clearance / cosine
    }

    /// Suspension length measured against `world`'s current body transforms.
    #[must_use]
    pub fn suspension_length(&self, world: &World) -> f32 {
        self.compute_suspension_length(world.transform(self.body_a), world.transform(self.body_b))
    }

    /// Normal reaction force in newtons from the last substep (`inv_h * (suspension + stop)`).
    #[must_use]
    pub fn normal_force(&self) -> f32 {
        self.last_inv_h * (self.suspension_impulse + self.stop_impulse)
    }

    /// Lateral tire force in newtons from the last substep.
    #[must_use]
    pub fn lateral_force(&self) -> f32 {
        self.last_inv_h * self.lateral_impulse
    }

    /// Longitudinal (rolling-direction) tire force in newtons from the last substep.
    #[must_use]
    pub fn rolling_force(&self) -> f32 {
        self.last_inv_h * self.rolling_impulse
    }

    /// Total 3D constraint force in world space (Box3D's `b3GetTireJointForce`).
    #[must_use]
    pub fn constraint_force(&self) -> Vec3 {
        let mut impulse = self.normal.scale(self.suspension_impulse + self.stop_impulse);
        impulse = mul_add(impulse, self.lateral_impulse, self.lateral_axis);
        impulse = mul_add(impulse, self.rolling_impulse, self.rolling_axis);
        impulse.scale(self.last_inv_h)
    }

    /// Prepared world-space lateral axis (projection of wheel axle onto contact plane).
    #[must_use]
    pub fn lateral_axis(&self) -> Vec3 {
        self.lateral_axis
    }

    /// Prepared world-space rolling axis (`normal x lateral_axis`).
    #[must_use]
    pub fn rolling_axis(&self) -> Vec3 {
        self.rolling_axis
    }

    /// Prepared world-space contact normal.
    #[must_use]
    pub fn prepared_normal(&self) -> Vec3 {
        self.normal
    }

    /// Prepared friction anchor on body B relative to body B's center of mass.
    #[must_use]
    pub fn friction_anchor_b(&self) -> Vec3 {
        self.friction_anchor_b
    }

    /// Prepared anchor on body A relative to body A's center of mass.
    #[must_use]
    pub fn anchor_a(&self) -> Vec3 {
        self.anchor_a
    }

    /// Effective axial mass along the rolling axis.
    #[must_use]
    pub fn rolling_mass(&self) -> f32 {
        self.rolling_mass
    }

    /// Effective axial mass along the normal axis.
    #[must_use]
    pub fn normal_mass(&self) -> f32 {
        self.normal_mass
    }

    /// Box3D's `b3PrepareTireJoint`: compute world anchors, axes, effective masses, and softness.
    pub(crate) fn prepare(&mut self, world: &World, ctx: &StepContext) {
        let body_a = &world.bodies[self.body_a.index()];
        let body_b = &world.bodies[self.body_b.index()];

        let m_a = body_a.inv_mass;
        let m_b = body_b.inv_mass;
        let i_a = body_a.inv_inertia_world;
        let i_b = body_b.inv_inertia_world;

        self.inv_mass_a = m_a;
        self.inv_mass_b = m_b;
        self.inv_i_a = i_a;
        self.inv_i_b = i_b;

        self.index_a = if body_a.set_index == AWAKE_SET {
            body_a.local_index
        } else {
            NULL
        };
        self.index_b = if body_b.set_index == AWAKE_SET {
            body_b.local_index
        } else {
            NULL
        };
        self.dynamic_a = body_a.is_dynamic() && body_a.set_index == AWAKE_SET;
        self.dynamic_b = body_b.is_dynamic() && body_b.set_index == AWAKE_SET;

        let q_a = body_a.transform.q;
        let q_b = body_b.transform.q;
        let frame_q_b = q_b.mul_quat(self.local_frame_b.q);

        self.origin_a = q_a.rotate(self.local_frame_a.p - body_a.local_center);
        self.mount_b = q_b.rotate(self.local_frame_b.p - body_b.local_center);
        self.axis = frame_q_b.rotate(Vec3::X);
        self.delta_center = body_b.center - body_a.center;

        let normal = q_a.rotate(self.local_normal);
        self.normal = normal;
        self.cosine = det_max(self.axis.dot(normal), TIRE_MIN_COSINE);

        let axle = frame_q_b.rotate(Vec3::Z);
        self.contact_radius = self.contact_radius(normal, axle);

        let separation = (self.delta_center + self.mount_b) - self.origin_a;
        let clearance = separation.dot(normal) - self.contact_radius;
        let length = det_clamp(clearance / self.cosine, 0.0, self.max_length);

        let wheel_contact = mul_sub(self.mount_b, length, self.axis) - normal.scale(self.contact_radius);
        self.anchor_b = wheel_contact;

        let contact_from_a = self.delta_center + wheel_contact;
        let height = (contact_from_a - self.origin_a).dot(normal);
        self.anchor_a = mul_sub(contact_from_a, height, normal);
        self.friction_anchor_b = mul_add(wheel_contact, self.force_height, normal);

        let lateral_raw = mul_sub(axle, axle.dot(normal), normal);
        let (lateral_length, mut lateral) = lateral_raw.length_and_normalize();
        if lateral_length < 0.1 {
            lateral = normal.perp();
        }
        self.lateral_axis = lateral;
        self.rolling_axis = normal.cross(lateral);

        self.normal_mass = compute_axial_mass(m_a, m_b, i_a, i_b, self.anchor_a, self.anchor_b, normal);
        self.lateral_mass =
            compute_axial_mass(m_a, m_b, i_a, i_b, self.anchor_a, self.friction_anchor_b, lateral);
        self.rolling_mass = compute_axial_mass(
            m_a,
            m_b,
            i_a,
            i_b,
            self.anchor_a,
            self.friction_anchor_b,
            self.rolling_axis,
        );

        self.spring_softness = make_soft(self.hertz, self.damping_ratio, ctx.h);
        self.bump_softness = make_soft(self.hertz, self.bump_damping_ratio, ctx.h);
        self.stop_softness = make_soft(self.stop_hertz, self.stop_damping_ratio, ctx.h);
        self.last_inv_h = ctx.inv_h;

        if !ctx.enable_warm_starting {
            self.suspension_impulse = 0.0;
            self.stop_impulse = 0.0;
            self.lateral_impulse = 0.0;
            self.rolling_impulse = 0.0;
        }
    }

    /// Current relative contact-patch velocity `(v_longitudinal, v_lateral)` along the prepared
    /// `(rolling_axis, lateral_axis)` from live substep body states.
    pub(crate) fn contact_velocity(&self, states: &[BodyState]) -> (f32, f32) {
        let (v_a, w_a) = if self.index_a != NULL {
            let s = &states[self.index_a as usize];
            (s.v, s.w)
        } else {
            (Vec3::ZERO, Vec3::ZERO)
        };
        let (v_b, w_b) = if self.index_b != NULL {
            let s = &states[self.index_b as usize];
            (s.v, s.w)
        } else {
            (Vec3::ZERO, Vec3::ZERO)
        };
        let dv = (v_b + w_b.cross(self.friction_anchor_b)) - (v_a + w_a.cross(self.anchor_a));
        (dv.dot(self.rolling_axis), dv.dot(self.lateral_axis))
    }

    /// Prepared rolling impulse from the last substep (N*s).
    #[must_use]
    pub fn rolling_impulse(&self) -> f32 {
        self.rolling_impulse
    }

    /// Prepared normal impulse (`suspension + stop`) from the last substep (N*s).
    #[must_use]
    pub fn normal_impulse(&self) -> f32 {
        self.suspension_impulse + self.stop_impulse
    }

    /// Box3D's `b3WarmStartTireJoint`.
    pub(crate) fn warm_start(&self, states: &mut [BodyState]) {
        if !self.dynamic_a && !self.dynamic_b {
            return;
        }
        let normal_impulse = self.normal.scale(self.suspension_impulse + self.stop_impulse);
        let mut friction_impulse = self.lateral_axis.scale(self.lateral_impulse);
        friction_impulse = mul_add(friction_impulse, self.rolling_impulse, self.rolling_axis);
        let linear_impulse = normal_impulse + friction_impulse;

        let angular_impulse_a = self.anchor_a.cross(linear_impulse);
        let angular_impulse_b =
            self.anchor_b.cross(normal_impulse) + self.friction_anchor_b.cross(friction_impulse);

        if self.dynamic_a {
            let s = &mut states[self.index_a as usize];
            s.v = mul_sub(s.v, self.inv_mass_a, linear_impulse);
            s.w -= self.inv_i_a.mul_v(angular_impulse_a);
        }
        if self.dynamic_b {
            let s = &mut states[self.index_b as usize];
            s.v = mul_add(s.v, self.inv_mass_b, linear_impulse);
            s.w += self.inv_i_b.mul_v(angular_impulse_b);
        }
    }

    /// Box3D's `b3SolveTireJoint` with optional [`TireDriveModulation`].
    ///
    /// Returns the delta longitudinal impulse applied during this call so a substepped drivetrain
    /// can react to ground traction on the wheel's spin inertia.
    pub(crate) fn solve(
        &mut self,
        states: &mut [BodyState],
        ctx: &StepContext,
        use_bias: bool,
        modulation: TireDriveModulation,
    ) -> f32 {
        if !self.dynamic_a && !self.dynamic_b {
            return 0.0;
        }
        let m_a = self.inv_mass_a;
        let m_b = self.inv_mass_b;
        let i_a = self.inv_i_a;
        let i_b = self.inv_i_b;

        let state_a = if self.index_a == NULL {
            BodyState::IDENTITY
        } else {
            states[self.index_a as usize]
        };
        let state_b = if self.index_b == NULL {
            BodyState::IDENTITY
        } else {
            states[self.index_b as usize]
        };

        let mut v_a = state_a.v;
        let mut w_a = state_a.w;
        let mut v_b = state_b.v;
        let mut w_b = state_b.w;

        let normal = self.normal;
        let anchor_a = self.anchor_a;
        let anchor_b = self.anchor_b;

        let origin_a = state_a.dq.rotate(self.origin_a);
        let mount_b = state_b.dq.rotate(self.mount_b);
        let dp = state_b.dp - state_a.dp;
        let separation = (dp + self.delta_center) + (mount_b - origin_a);
        let clearance = separation.dot(normal) - self.contact_radius;

        // Suspension spring (separate bump and rebound damping, plus speculative preload).
        {
            let old_impulse = self.suspension_impulse;
            let mut new_impulse = 0.0f32;
            let band = LINEAR_SLOP;
            let extension = clearance - self.max_length * self.cosine;

            if self.hertz > 0.0 && extension <= -band {
                let c = clearance - self.rest_length * self.cosine;
                let vn = ((v_b + w_b.cross(anchor_b)) - (v_a + w_a.cross(anchor_a))).dot(normal);

                let softness = if vn < 0.0 {
                    self.bump_softness
                } else {
                    self.spring_softness
                };
                let impulse = -softness.mass_scale * self.normal_mass * (vn + softness.bias_rate * c)
                    - softness.impulse_scale * old_impulse;
                let max_impulse = ctx.h * self.max_suspension_force;
                new_impulse = det_clamp(old_impulse + impulse, 0.0, max_impulse);
            } else if self.hertz > 0.0 {
                let omega = 2.0 * PI * self.hertz;
                let preload = self.normal_mass
                    * omega
                    * omega
                    * ((self.rest_length - self.max_length) * self.cosine + band);
                let max_impulse = ctx.h * det_min(preload, self.max_suspension_force);

                if max_impulse > 0.0 {
                    let mut bias = 0.0f32;
                    let mut mass_scale = 1.0f32;
                    let mut impulse_scale = 0.0f32;

                    if extension > 0.0 {
                        bias = extension * ctx.inv_h;
                    } else if use_bias {
                        let softness = if self.index_a == NULL {
                            ctx.static_softness
                        } else {
                            ctx.contact_softness
                        };
                        bias = det_max(
                            softness.mass_scale * softness.bias_rate * extension,
                            -ctx.contact_speed,
                        );
                        mass_scale = softness.mass_scale;
                        impulse_scale = softness.impulse_scale;
                    }

                    let vn = ((v_b + w_b.cross(anchor_b)) - (v_a + w_a.cross(anchor_a))).dot(normal);
                    let impulse = -self.normal_mass * (mass_scale * vn + bias) - impulse_scale * old_impulse;
                    new_impulse = det_clamp(old_impulse + impulse, 0.0, max_impulse);
                }
            }

            self.suspension_impulse = new_impulse;
            let delta = new_impulse - old_impulse;
            let p = normal.scale(delta);
            v_a = mul_sub(v_a, m_a, p);
            w_a -= i_a.mul_v(anchor_a.cross(p));
            v_b = mul_add(v_b, m_b, p);
            w_b += i_b.mul_v(anchor_b.cross(p));
        }

        // Bottom-out bump stop.
        {
            let mut bias = 0.0f32;
            let mut mass_scale = 1.0f32;
            let mut impulse_scale = 0.0f32;
            let mut active = true;

            if self.stop_hertz > 0.0 {
                active = clearance <= 0.0;
                bias = self.stop_softness.mass_scale * self.stop_softness.bias_rate * clearance;
                mass_scale = self.stop_softness.mass_scale;
                impulse_scale = self.stop_softness.impulse_scale;
            } else if clearance > 0.0 {
                bias = clearance * ctx.inv_h;
            } else if use_bias {
                let softness = if self.index_a == NULL {
                    ctx.static_softness
                } else {
                    ctx.contact_softness
                };
                bias = det_max(
                    softness.mass_scale * softness.bias_rate * clearance,
                    -ctx.contact_speed,
                );
                mass_scale = softness.mass_scale;
                impulse_scale = softness.impulse_scale;
            }

            let vn = ((v_b + w_b.cross(anchor_b)) - (v_a + w_a.cross(anchor_a))).dot(normal);
            let impulse = -self.normal_mass * (mass_scale * vn + bias) - impulse_scale * self.stop_impulse;
            let new_impulse = if active {
                det_max(self.stop_impulse + impulse, 0.0)
            } else {
                0.0
            };
            let delta = new_impulse - self.stop_impulse;
            self.stop_impulse = new_impulse;

            let p = normal.scale(delta);
            v_a = mul_sub(v_a, m_a, p);
            w_a -= i_a.mul_v(anchor_a.cross(p));
            v_b = mul_add(v_b, m_b, p);
            w_b += i_b.mul_v(anchor_b.cross(p));
        }

        // Friction ellipse (lateral + longitudinal, with braking and optional drivetrain/brush modulation).
        let delta_rolling;
        {
            let friction_anchor_b = self.friction_anchor_b;
            let lateral = self.lateral_axis;
            let rolling = self.rolling_axis;
            let normal_impulse = self.suspension_impulse + self.stop_impulse;

            let dv = (v_b + w_b.cross(friction_anchor_b)) - (v_a + w_a.cross(anchor_a));
            let mut lateral_impulse = self.lateral_impulse - self.lateral_mass * dv.dot(lateral);
            let mut rolling_impulse = if modulation.drive_active && !modulation.locked_brake {
                let inv_m_roll = if self.rolling_mass > 0.0 {
                    1.0 / self.rolling_mass
                } else {
                    0.0
                };
                let denom = inv_m_roll + modulation.inv_wheel_inertia_term;
                let m_coupled = if denom > 0.0 { 1.0 / denom } else { 0.0 };
                let v_tread = modulation.target_rolling_velocity
                    - self.rolling_impulse * modulation.inv_wheel_inertia_term;
                let mut imp = self.rolling_impulse + m_coupled * (v_tread - dv.dot(rolling));
                if modulation.max_drive_impulse < FLT_MAX {
                    imp = det_clamp(imp, -modulation.max_drive_impulse, modulation.max_drive_impulse);
                }
                imp
            } else {
                let imp = self.rolling_impulse - self.rolling_mass * dv.dot(rolling);
                let max_brake_impulse = ctx.h * self.brake_force + self.rolling_resistance * normal_impulse;
                det_clamp(imp, -max_brake_impulse, max_brake_impulse)
            };

            // Hard friction ellipse limit (always respected; optional brush curve scales inside it).
            let hard_max_lateral = self.lateral_friction * normal_impulse;
            let hard_max_rolling = self.rolling_friction * normal_impulse;
            let (max_lateral, max_rolling) = if modulation.brush_active {
                (
                    hard_max_lateral * det_clamp(modulation.lateral_scale, 0.0, 1.0),
                    hard_max_rolling * det_clamp(modulation.rolling_scale, 0.0, 1.0),
                )
            } else {
                (hard_max_lateral, hard_max_rolling)
            };

            let mut saturated = false;
            if max_lateral > 0.0 && max_rolling > 0.0 {
                let x = lateral_impulse / max_lateral;
                let y = rolling_impulse / max_rolling;
                let s2 = x * x + y * y;
                if s2 > 1.0 {
                    let s = 1.0 / sqrt(s2);
                    lateral_impulse *= s;
                    rolling_impulse *= s;
                    saturated = true;
                }
            } else {
                lateral_impulse = det_clamp(lateral_impulse, -max_lateral, max_lateral);
                rolling_impulse = det_clamp(rolling_impulse, -max_rolling, max_rolling);
            }

            self.saturated = saturated;
            let delta_lateral = lateral_impulse - self.lateral_impulse;
            delta_rolling = rolling_impulse - self.rolling_impulse;
            self.lateral_impulse = lateral_impulse;
            self.rolling_impulse = rolling_impulse;

            let p = mul_add(lateral.scale(delta_lateral), delta_rolling, rolling);
            v_a = mul_sub(v_a, m_a, p);
            w_a -= i_a.mul_v(anchor_a.cross(p));
            v_b = mul_add(v_b, m_b, p);
            w_b += i_b.mul_v(friction_anchor_b.cross(p));
        }

        if self.dynamic_a {
            let s = &mut states[self.index_a as usize];
            s.v = v_a;
            s.w = w_a;
        }
        if self.dynamic_b {
            let s = &mut states[self.index_b as usize];
            s.v = v_b;
            s.w = w_b;
        }
        delta_rolling
    }

    /// Save persistent state to `DetWriter`.
    pub fn save(&self, w: &mut DetWriter) {
        w.i32(self.body_a.raw());
        w.i32(self.body_b.raw());
        self.local_frame_a.p.save(w);
        self.local_frame_a.q.save(w);
        self.local_frame_b.p.save(w);
        self.local_frame_b.q.save(w);
        self.local_normal.save(w);
        w.f32(self.radius);
        w.f32(self.half_width);
        w.f32(self.convex_radius_fraction);
        w.f32(self.max_length);
        w.f32(self.rest_length);
        w.f32(self.hertz);
        w.f32(self.damping_ratio);
        w.f32(self.bump_damping_ratio);
        w.f32(self.max_suspension_force);
        w.f32(self.stop_hertz);
        w.f32(self.stop_damping_ratio);
        w.f32(self.lateral_friction);
        w.f32(self.rolling_friction);
        w.f32(self.rolling_resistance);
        w.f32(self.brake_force);
        w.f32(self.force_height);
        w.f32(self.suspension_impulse);
        w.f32(self.stop_impulse);
        w.f32(self.lateral_impulse);
        w.f32(self.rolling_impulse);
        w.bool(self.saturated);
        w.f32(self.last_inv_h);
    }

    /// Restore persistent state from `DetReader`.
    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let body_a = BodyId::from_raw(r.i32()?);
        let body_b = BodyId::from_raw(r.i32()?);
        let local_frame_a = Transform::new(Vec3::load(r)?, Quaternion::load(r)?);
        let local_frame_b = Transform::new(Vec3::load(r)?, Quaternion::load(r)?);
        let local_normal = Vec3::load(r)?;
        let radius = r.f32()?;
        let half_width = r.f32()?;
        let convex_radius_fraction = r.f32()?;
        let max_length = r.f32()?;
        let rest_length = r.f32()?;
        let hertz = r.f32()?;
        let damping_ratio = r.f32()?;
        let bump_damping_ratio = r.f32()?;
        let max_suspension_force = r.f32()?;
        let stop_hertz = r.f32()?;
        let stop_damping_ratio = r.f32()?;
        let lateral_friction = r.f32()?;
        let rolling_friction = r.f32()?;
        let rolling_resistance = r.f32()?;
        let brake_force = r.f32()?;
        let force_height = r.f32()?;
        let suspension_impulse = r.f32()?;
        let stop_impulse = r.f32()?;
        let lateral_impulse = r.f32()?;
        let rolling_impulse = r.f32()?;
        let saturated = r.bool()?;
        let last_inv_h = r.f32()?;
        Ok(Self {
            body_a,
            body_b,
            local_frame_a,
            local_frame_b,
            local_normal,
            radius,
            half_width,
            convex_radius_fraction,
            max_length,
            rest_length,
            hertz,
            damping_ratio,
            bump_damping_ratio,
            max_suspension_force,
            stop_hertz,
            stop_damping_ratio,
            lateral_friction,
            rolling_friction,
            rolling_resistance,
            brake_force,
            force_height,
            suspension_impulse,
            stop_impulse,
            lateral_impulse,
            rolling_impulse,
            saturated,
            inv_mass_a: 0.0,
            inv_mass_b: 0.0,
            inv_i_a: Mat3::ZERO,
            inv_i_b: Mat3::ZERO,
            index_a: NULL,
            index_b: NULL,
            dynamic_a: false,
            dynamic_b: false,
            origin_a: Vec3::ZERO,
            mount_b: Vec3::ZERO,
            axis: Vec3::Y,
            delta_center: Vec3::ZERO,
            normal: Vec3::Y,
            lateral_axis: Vec3::Z,
            rolling_axis: Vec3::X,
            anchor_a: Vec3::ZERO,
            anchor_b: Vec3::ZERO,
            friction_anchor_b: Vec3::ZERO,
            normal_mass: 0.0,
            lateral_mass: 0.0,
            rolling_mass: 0.0,
            cosine: 1.0,
            contact_radius: radius,
            spring_softness: Softness::default(),
            bump_softness: Softness::default(),
            stop_softness: Softness::default(),
            last_inv_h,
        })
    }
}

impl StateHash for TireJoint {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.body_a.raw()) as u64);
        m.u64(i64::from(self.body_b.raw()) as u64);
        self.local_frame_a.hash_into(m);
        self.local_frame_b.hash_into(m);
        self.local_normal.hash_into(m);
        m.f32(self.radius);
        m.f32(self.half_width);
        m.f32(self.convex_radius_fraction);
        m.f32(self.max_length);
        m.f32(self.rest_length);
        m.f32(self.hertz);
        m.f32(self.damping_ratio);
        m.f32(self.bump_damping_ratio);
        m.f32(self.max_suspension_force);
        m.f32(self.stop_hertz);
        m.f32(self.stop_damping_ratio);
        m.f32(self.lateral_friction);
        m.f32(self.rolling_friction);
        m.f32(self.rolling_resistance);
        m.f32(self.brake_force);
        m.f32(self.force_height);
        m.f32(self.suspension_impulse);
        m.f32(self.stop_impulse);
        m.f32(self.lateral_impulse);
        m.f32(self.rolling_impulse);
        m.u64(u64::from(self.saturated));
        m.f32(self.last_inv_h);
    }
}

/// Box3D's `b3ComputeAxialMass`.
#[inline]
pub(crate) fn compute_axial_mass(
    m_a: f32,
    m_b: f32,
    i_a: Mat3,
    i_b: Mat3,
    r_a: Vec3,
    r_b: Vec3,
    axis: Vec3,
) -> f32 {
    let rn_a = r_a.cross(axis);
    let rn_b = r_b.cross(axis);
    let k = m_a + m_b + rn_a.dot(i_a.mul_v(rn_a)) + rn_b.dot(i_b.mul_v(rn_b));
    if k > 0.0 { 1.0 / k } else { 0.0 }
}

// ---------------------------------------------------------------------------------------------------
// Soft parallel-axis constraint (Box3D's `b3ParallelJoint`, used by wagon anti-roll and uprightness).
// ---------------------------------------------------------------------------------------------------

/// Soft parallel-axis alignment constraint (Box3D's `b3ParallelJoint`).
///
/// Aligns frame A's local `+Z` axis with frame B's local `+Z` axis using a soft spring-damper
/// (`hertz`, `damping_ratio`) capped at `max_torque`, leaving rotation about `+Z` free.
#[derive(Clone, Debug, PartialEq)]
pub struct AxisAlignJoint {
    /// Body A (e.g. static world anchor).
    pub body_a: BodyId,
    /// Body B (e.g. chassis).
    pub body_b: BodyId,
    /// Local frame on body A (`+Z` is the target axis).
    pub local_frame_a: Transform,
    /// Local frame on body B (`+Z` is the aligned axis).
    pub local_frame_b: Transform,
    /// Spring frequency (Hz).
    pub hertz: f32,
    /// Damping ratio.
    pub damping_ratio: f32,
    /// Maximum corrective torque (N*m).
    pub max_torque: f32,
    /// Accumulated 2-axis perpendicular impulse (N*m*s).
    pub perp_impulse: Vec2,

    inv_i_a: Mat3,
    inv_i_b: Mat3,
    index_a: i32,
    index_b: i32,
    dynamic_a: bool,
    dynamic_b: bool,
    fixed_rotation: bool,
    quat_a: Quaternion,
    quat_b: Quaternion,
    perp_axis_x: Vec3,
    perp_axis_y: Vec3,
    softness: Softness,
    last_inv_h: f32,
}

impl AxisAlignJoint {
    /// Create a parallel-axis constraint between `body_a` and `body_b`.
    #[must_use]
    pub fn new(
        body_a: BodyId,
        body_b: BodyId,
        local_frame_a: Transform,
        local_frame_b: Transform,
        hertz: f32,
        damping_ratio: f32,
        max_torque: f32,
    ) -> Self {
        Self {
            body_a,
            body_b,
            local_frame_a,
            local_frame_b,
            hertz,
            damping_ratio,
            max_torque,
            perp_impulse: Vec2::new(0.0, 0.0),
            inv_i_a: Mat3::ZERO,
            inv_i_b: Mat3::ZERO,
            index_a: NULL,
            index_b: NULL,
            dynamic_a: false,
            dynamic_b: false,
            fixed_rotation: false,
            quat_a: Quaternion::IDENTITY,
            quat_b: Quaternion::IDENTITY,
            perp_axis_x: Vec3::X,
            perp_axis_y: Vec3::Y,
            softness: Softness::default(),
            last_inv_h: 0.0,
        }
    }

    /// Constraint torque vector from the last substep (N*m).
    #[must_use]
    pub fn constraint_torque(&self) -> Vec3 {
        let angular_impulse = Vec3::blend2(
            self.perp_impulse.x,
            self.perp_axis_x,
            self.perp_impulse.y,
            self.perp_axis_y,
        );
        angular_impulse.scale(self.last_inv_h)
    }

    /// Box3D's `b3PrepareParallelJoint`.
    pub(crate) fn prepare(&mut self, world: &World, ctx: &StepContext) {
        let body_a = &world.bodies[self.body_a.index()];
        let body_b = &world.bodies[self.body_b.index()];
        self.inv_i_a = body_a.inv_inertia_world;
        self.inv_i_b = body_b.inv_inertia_world;
        self.fixed_rotation = self.inv_i_a.add_m(self.inv_i_b).determinant() < TINY_SQ;
        self.index_a = if body_a.set_index == AWAKE_SET {
            body_a.local_index
        } else {
            NULL
        };
        self.index_b = if body_b.set_index == AWAKE_SET {
            body_b.local_index
        } else {
            NULL
        };
        self.dynamic_a = body_a.is_dynamic() && body_a.set_index == AWAKE_SET;
        self.dynamic_b = body_b.is_dynamic() && body_b.set_index == AWAKE_SET;

        self.quat_a = body_a.transform.q.mul_quat(self.local_frame_a.q);
        self.quat_b = body_b.transform.q.mul_quat(self.local_frame_b.q);

        let mut quat_b = self.quat_b;
        if dot_quat(self.quat_a, quat_b) < 0.0 {
            quat_b = negate_quat(quat_b);
        }
        let rel_q = self.quat_a.conjugate().mul_quat(quat_b);
        self.perp_axis_x = self
            .quat_a
            .rotate(Vec3::X.scale(rel_q.s) + rel_q.v.cross(Vec3::X))
            .scale(0.5);
        self.perp_axis_y = self
            .quat_a
            .rotate(Vec3::Y.scale(rel_q.s) + rel_q.v.cross(Vec3::Y))
            .scale(0.5);
        self.softness = make_soft(self.hertz, self.damping_ratio, ctx.h);
        self.last_inv_h = ctx.inv_h;

        if !ctx.enable_warm_starting || self.fixed_rotation || self.max_torque <= 0.0 {
            self.perp_impulse = Vec2::new(0.0, 0.0);
        }
    }

    /// Box3D's `b3WarmStartParallelJoint`.
    pub(crate) fn warm_start(&self, states: &mut [BodyState]) {
        if !self.dynamic_a && !self.dynamic_b {
            return;
        }
        let angular_impulse = Vec3::blend2(
            self.perp_impulse.x,
            self.perp_axis_x,
            self.perp_impulse.y,
            self.perp_axis_y,
        );
        if self.dynamic_a {
            let s = &mut states[self.index_a as usize];
            s.w -= self.inv_i_a.mul_v(angular_impulse);
        }
        if self.dynamic_b {
            let s = &mut states[self.index_b as usize];
            s.w += self.inv_i_b.mul_v(angular_impulse);
        }
    }

    /// Box3D's `b3SolveParallelJoint` (soft spring-damper row; zero bias in relax pass).
    pub(crate) fn solve(&mut self, states: &mut [BodyState], ctx: &StepContext, use_bias: bool) {
        if (!self.dynamic_a && !self.dynamic_b) || self.fixed_rotation || self.max_torque <= 0.0 {
            return;
        }
        let state_a = if self.index_a == NULL {
            BodyState::IDENTITY
        } else {
            states[self.index_a as usize]
        };
        let state_b = if self.index_b == NULL {
            BodyState::IDENTITY
        } else {
            states[self.index_b as usize]
        };

        let quat_a = state_a.dq.mul_quat(self.quat_a);
        let mut quat_b = state_b.dq.mul_quat(self.quat_b);
        if dot_quat(quat_a, quat_b) < 0.0 {
            quat_b = negate_quat(quat_b);
        }
        let rel_q = quat_a.conjugate().mul_quat(quat_b);

        let bias = if use_bias {
            Vec2::new(
                self.softness.bias_rate * rel_q.v.x,
                self.softness.bias_rate * rel_q.v.y,
            )
        } else {
            Vec2::new(0.0, 0.0)
        };
        let (mass_scale, impulse_scale) = if use_bias {
            (self.softness.mass_scale, self.softness.impulse_scale)
        } else {
            (1.0, 0.0)
        };

        let perp_axis_x = quat_a
            .rotate(Vec3::X.scale(rel_q.s) + rel_q.v.cross(Vec3::X))
            .scale(0.5);
        let perp_axis_y = quat_a
            .rotate(Vec3::Y.scale(rel_q.s) + rel_q.v.cross(Vec3::Y))
            .scale(0.5);
        self.perp_axis_x = perp_axis_x;
        self.perp_axis_y = perp_axis_y;

        let inv_sum = self.inv_i_a.add_m(self.inv_i_b);
        let kxx = perp_axis_x.dot(inv_sum.mul_v(perp_axis_x));
        let kyy = perp_axis_y.dot(inv_sum.mul_v(perp_axis_y));
        let kxy = perp_axis_x.dot(inv_sum.mul_v(perp_axis_y));
        let k = Matrix2 {
            cx: Vec2::new(kxx, kxy),
            cy: Vec2::new(kxy, kyy),
        };

        let w_rel = state_b.w - state_a.w;
        let cdot_plus_bias = Vec2::new(w_rel.dot(perp_axis_x) + bias.x, w_rel.dot(perp_axis_y) + bias.y);
        let sol = solve2(k, cdot_plus_bias);
        let old = self.perp_impulse;
        let mut next = Vec2::new(
            old.x + (-mass_scale * sol.x - impulse_scale * old.x),
            old.y + (-mass_scale * sol.y - impulse_scale * old.y),
        );
        let max_impulse = ctx.h * self.max_torque;
        let len2 = next.x * next.x + next.y * next.y;
        if len2 > max_impulse * max_impulse {
            let s = max_impulse / sqrt(len2);
            next = Vec2::new(s * next.x, s * next.y);
        }
        let delta = Vec2::new(next.x - old.x, next.y - old.y);
        self.perp_impulse = next;

        let angular_impulse = Vec3::blend2(delta.x, perp_axis_x, delta.y, perp_axis_y);
        if self.dynamic_a {
            let s = &mut states[self.index_a as usize];
            s.w -= self.inv_i_a.mul_v(angular_impulse);
        }
        if self.dynamic_b {
            let s = &mut states[self.index_b as usize];
            s.w += self.inv_i_b.mul_v(angular_impulse);
        }
    }

    /// Save to `DetWriter`.
    pub fn save(&self, w: &mut DetWriter) {
        w.i32(self.body_a.raw());
        w.i32(self.body_b.raw());
        self.local_frame_a.p.save(w);
        self.local_frame_a.q.save(w);
        self.local_frame_b.p.save(w);
        self.local_frame_b.q.save(w);
        w.f32(self.hertz);
        w.f32(self.damping_ratio);
        w.f32(self.max_torque);
        w.f32(self.perp_impulse.x);
        w.f32(self.perp_impulse.y);
    }

    /// Restore from `DetReader`.
    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let body_a = BodyId::from_raw(r.i32()?);
        let body_b = BodyId::from_raw(r.i32()?);
        let local_frame_a = Transform::new(Vec3::load(r)?, Quaternion::load(r)?);
        let local_frame_b = Transform::new(Vec3::load(r)?, Quaternion::load(r)?);
        let hertz = r.f32()?;
        let damping_ratio = r.f32()?;
        let max_torque = r.f32()?;
        let perp_impulse = Vec2::new(r.f32()?, r.f32()?);
        let mut j = Self::new(
            body_a,
            body_b,
            local_frame_a,
            local_frame_b,
            hertz,
            damping_ratio,
            max_torque,
        );
        j.perp_impulse = perp_impulse;
        Ok(j)
    }
}

impl StateHash for AxisAlignJoint {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.body_a.raw()) as u64);
        m.u64(i64::from(self.body_b.raw()) as u64);
        self.local_frame_a.hash_into(m);
        self.local_frame_b.hash_into(m);
        m.f32(self.hertz);
        m.f32(self.damping_ratio);
        m.f32(self.max_torque);
        self.perp_impulse.hash_into(m);
    }
}

// ---------------------------------------------------------------------------------------------------
// Motion-lock constraint (Box3D's `b3MotionLockJoint`, used by the ported wagon shafts/legs).
// ---------------------------------------------------------------------------------------------------

/// Selective linear-axis and XY-angular lock constraint (Box3D's `b3MotionLockJoint`).
#[derive(Clone, Debug, PartialEq)]
pub struct MotionLockJoint {
    /// Body A.
    pub body_a: BodyId,
    /// Body B.
    pub body_b: BodyId,
    /// Local frame on body A.
    pub local_frame_a: Transform,
    /// Local frame on body B.
    pub local_frame_b: Transform,
    /// Lock translation along frame A's `[X, Y, Z]` axes.
    pub lock_linear: [bool; 3],
    /// Lock rotation about frame A's X and Y axes (leaving Z rotation free).
    pub lock_angular_xy: bool,
    /// Hard-row constraint frequency (Hz).
    pub constraint_hertz: f32,
    /// Hard-row damping ratio.
    pub constraint_damping_ratio: f32,
    /// Accumulated linear impulse in frame A coordinates.
    pub linear_impulse: Vec3,
    /// Accumulated XY angular impulse.
    pub angular_impulse: Vec2,

    inv_mass_a: f32,
    inv_mass_b: f32,
    inv_i_a: Mat3,
    inv_i_b: Mat3,
    index_a: i32,
    index_b: i32,
    dynamic_a: bool,
    dynamic_b: bool,
    fixed_rotation: bool,
    diagonal: bool,
    frame_a: Transform,
    frame_b: Transform,
    separation: Vec3,
    perp_axis_x: Vec3,
    perp_axis_y: Vec3,
    softness: Softness,
    last_inv_h: f32,
}

impl MotionLockJoint {
    /// Create a motion-lock joint with Box3D's default constraint stiffness (60 Hz, zeta 2.0).
    #[must_use]
    pub fn new(
        body_a: BodyId,
        body_b: BodyId,
        local_frame_a: Transform,
        local_frame_b: Transform,
        lock_linear: [bool; 3],
        lock_angular_xy: bool,
    ) -> Self {
        Self {
            body_a,
            body_b,
            local_frame_a,
            local_frame_b,
            lock_linear,
            lock_angular_xy,
            constraint_hertz: 60.0,
            constraint_damping_ratio: 2.0,
            linear_impulse: Vec3::ZERO,
            angular_impulse: Vec2::new(0.0, 0.0),
            inv_mass_a: 0.0,
            inv_mass_b: 0.0,
            inv_i_a: Mat3::ZERO,
            inv_i_b: Mat3::ZERO,
            index_a: NULL,
            index_b: NULL,
            dynamic_a: false,
            dynamic_b: false,
            fixed_rotation: false,
            diagonal: false,
            frame_a: Transform::IDENTITY,
            frame_b: Transform::IDENTITY,
            separation: Vec3::ZERO,
            perp_axis_x: Vec3::X,
            perp_axis_y: Vec3::Y,
            softness: Softness::default(),
            last_inv_h: 0.0,
        }
    }

    /// World-space linear constraint force from the last substep (N).
    #[must_use]
    pub fn constraint_force(&self, world: &World) -> Vec3 {
        let q_a = world.rotation(self.body_a);
        let force = self.linear_impulse.scale(self.last_inv_h);
        q_a.rotate(self.local_frame_a.q.rotate(force))
    }

    /// Box3D's `b3PrepareMotionLockJoint`.
    pub(crate) fn prepare(&mut self, world: &World, ctx: &StepContext) {
        let body_a = &world.bodies[self.body_a.index()];
        let body_b = &world.bodies[self.body_b.index()];
        self.inv_mass_a = body_a.inv_mass;
        self.inv_mass_b = body_b.inv_mass;
        self.inv_i_a = body_a.inv_inertia_world;
        self.inv_i_b = body_b.inv_inertia_world;
        self.fixed_rotation = self.inv_i_a.add_m(self.inv_i_b).determinant() < TINY_SQ;
        self.index_a = if body_a.set_index == AWAKE_SET {
            body_a.local_index
        } else {
            NULL
        };
        self.index_b = if body_b.set_index == AWAKE_SET {
            body_b.local_index
        } else {
            NULL
        };
        self.dynamic_a = body_a.is_dynamic() && body_a.set_index == AWAKE_SET;
        self.dynamic_b = body_b.is_dynamic() && body_b.set_index == AWAKE_SET;

        self.frame_a = Transform::new(
            body_a
                .transform
                .q
                .rotate(self.local_frame_a.p - body_a.local_center),
            body_a.transform.q.mul_quat(self.local_frame_a.q),
        );
        self.frame_b = Transform::new(
            body_b
                .transform
                .q
                .rotate(self.local_frame_b.p - body_b.local_center),
            body_b.transform.q.mul_quat(self.local_frame_b.q),
        );
        let pos_a = body_a.center + self.frame_a.p;
        let pos_b = body_b.center + self.frame_b.p;
        self.separation = pos_b - pos_a;

        let zero_ia = self.inv_i_a.cx.x == 0.0 && self.inv_i_a.cy.y == 0.0 && self.inv_i_a.cz.z == 0.0;
        let zero_ib = self.inv_i_b.cx.x == 0.0 && self.inv_i_b.cy.y == 0.0 && self.inv_i_b.cz.z == 0.0;
        let anchor_at_center_b =
            self.frame_b.p.x == 0.0 && self.frame_b.p.y == 0.0 && self.frame_b.p.z == 0.0;
        self.diagonal = zero_ia && (zero_ib || anchor_at_center_b);

        let mut quat_b = self.frame_b.q;
        if dot_quat(self.frame_a.q, quat_b) < 0.0 {
            quat_b = negate_quat(quat_b);
        }
        let rel_q = self.frame_a.q.conjugate().mul_quat(quat_b);
        self.perp_axis_x = self
            .frame_a
            .q
            .rotate(Vec3::X.scale(rel_q.s) + rel_q.v.cross(Vec3::X))
            .scale(0.5);
        self.perp_axis_y = self
            .frame_a
            .q
            .rotate(Vec3::Y.scale(rel_q.s) + rel_q.v.cross(Vec3::Y))
            .scale(0.5);

        let hertz = det_min(self.constraint_hertz, 0.25 * ctx.inv_h);
        self.softness = make_soft(hertz, self.constraint_damping_ratio, ctx.h);
        self.last_inv_h = ctx.inv_h;

        if !ctx.enable_warm_starting {
            self.linear_impulse = Vec3::ZERO;
            self.angular_impulse = Vec2::new(0.0, 0.0);
        } else if self.fixed_rotation {
            self.angular_impulse = Vec2::new(0.0, 0.0);
        }
    }

    /// Box3D's `b3WarmStartMotionLockJoint`.
    pub(crate) fn warm_start(&self, states: &mut [BodyState]) {
        if !self.dynamic_a && !self.dynamic_b {
            return;
        }
        let state_a = if self.index_a == NULL {
            BodyState::IDENTITY
        } else {
            states[self.index_a as usize]
        };
        let state_b = if self.index_b == NULL {
            BodyState::IDENTITY
        } else {
            states[self.index_b as usize]
        };

        let r_a = state_a.dq.rotate(self.frame_a.p);
        let r_b = state_b.dq.rotate(self.frame_b.p);
        let dp_a = state_a.dp + (r_a - self.frame_a.p);
        let dp_b = state_b.dp + (r_b - self.frame_b.p);
        let d = self.separation + (dp_b - dp_a);

        let axes = state_a.dq.mul_quat(self.frame_a.q).to_matrix();
        let lam = self.linear_impulse;
        let p = blend3(lam.x, axes.cx, lam.y, axes.cy, lam.z, axes.cz);
        let angular_impulse = Vec3::blend2(
            self.angular_impulse.x,
            self.perp_axis_x,
            self.angular_impulse.y,
            self.perp_axis_y,
        );
        let l_a = (r_a + d).cross(p) + angular_impulse;
        let l_b = r_b.cross(p) + angular_impulse;

        if self.dynamic_a {
            let s = &mut states[self.index_a as usize];
            s.v = mul_sub(s.v, self.inv_mass_a, p);
            s.w -= self.inv_i_a.mul_v(l_a);
        }
        if self.dynamic_b {
            let s = &mut states[self.index_b as usize];
            s.v = mul_add(s.v, self.inv_mass_b, p);
            s.w += self.inv_i_b.mul_v(l_b);
        }
    }

    /// Box3D's `b3SolveMotionLockJoint`.
    pub(crate) fn solve(&mut self, states: &mut [BodyState], use_bias: bool) {
        if !self.dynamic_a && !self.dynamic_b {
            return;
        }
        let m_a = self.inv_mass_a;
        let m_b = self.inv_mass_b;
        let i_a = self.inv_i_a;
        let i_b = self.inv_i_b;

        let state_a = if self.index_a == NULL {
            BodyState::IDENTITY
        } else {
            states[self.index_a as usize]
        };
        let state_b = if self.index_b == NULL {
            BodyState::IDENTITY
        } else {
            states[self.index_b as usize]
        };

        let mut v_a = state_a.v;
        let mut w_a = state_a.w;
        let mut v_b = state_b.v;
        let mut w_b = state_b.w;

        let quat_a = state_a.dq.mul_quat(self.frame_a.q);
        let (mass_scale, impulse_scale) = if use_bias {
            (self.softness.mass_scale, self.softness.impulse_scale)
        } else {
            (1.0, 0.0)
        };

        if self.lock_angular_xy && !self.fixed_rotation {
            let mut quat_b = state_b.dq.mul_quat(self.frame_b.q);
            if dot_quat(quat_a, quat_b) < 0.0 {
                quat_b = negate_quat(quat_b);
            }
            let rel_q = quat_a.conjugate().mul_quat(quat_b);
            let perp_axis_x = quat_a
                .rotate(Vec3::X.scale(rel_q.s) + rel_q.v.cross(Vec3::X))
                .scale(0.5);
            let perp_axis_y = quat_a
                .rotate(Vec3::Y.scale(rel_q.s) + rel_q.v.cross(Vec3::Y))
                .scale(0.5);
            self.perp_axis_x = perp_axis_x;
            self.perp_axis_y = perp_axis_y;

            let bias = if use_bias {
                Vec2::new(
                    self.softness.bias_rate * rel_q.v.x,
                    self.softness.bias_rate * rel_q.v.y,
                )
            } else {
                Vec2::new(0.0, 0.0)
            };
            let inv_sum = i_a.add_m(i_b);
            let kx = inv_sum.mul_v(perp_axis_x);
            let ky = inv_sum.mul_v(perp_axis_y);
            let k = Matrix2 {
                cx: Vec2::new(perp_axis_x.dot(kx), perp_axis_y.dot(kx)),
                cy: Vec2::new(perp_axis_y.dot(kx), perp_axis_y.dot(ky)),
            };
            let w_rel = w_b - w_a;
            let cdot = Vec2::new(w_rel.dot(perp_axis_x) + bias.x, w_rel.dot(perp_axis_y) + bias.y);
            let sol = solve2(k, cdot);
            let old = self.angular_impulse;
            let imp = Vec2::new(
                -mass_scale * sol.x - impulse_scale * old.x,
                -mass_scale * sol.y - impulse_scale * old.y,
            );
            self.angular_impulse = Vec2::new(old.x + imp.x, old.y + imp.y);
            let angular_impulse = Vec3::blend2(imp.x, perp_axis_x, imp.y, perp_axis_y);
            w_a -= i_a.mul_v(angular_impulse);
            w_b += i_b.mul_v(angular_impulse);
        }

        let mut axis_indices = [0usize; 3];
        let mut count = 0usize;
        for (i, &locked) in self.lock_linear.iter().enumerate() {
            if locked {
                axis_indices[count] = i;
                count += 1;
            }
        }

        if count > 0 {
            let r_a = state_a.dq.rotate(self.frame_a.p);
            let r_b = state_b.dq.rotate(self.frame_b.p);
            let dp_a = state_a.dp + (r_a - self.frame_a.p);
            let dp_b = state_b.dp + (r_b - self.frame_b.p);
            let d = self.separation + (dp_b - dp_a);
            let r_ad = r_a + d;

            let frame_axes = quat_a.to_matrix();
            let all_axes = [frame_axes.cx, frame_axes.cy, frame_axes.cz];
            let v_rel = (v_b + w_b.cross(r_b)) - (v_a + w_a.cross(r_ad));
            let bias_rate = if use_bias { self.softness.bias_rate } else { 0.0 };

            let mut axes = [Vec3::ZERO; 3];
            let mut s_a = [Vec3::ZERO; 3];
            let mut s_b = [Vec3::ZERO; 3];
            let mut rhs = [0.0f32; 3];
            let mut old_impulses = [
                self.linear_impulse.x,
                self.linear_impulse.y,
                self.linear_impulse.z,
            ];
            let mut impulses = [0.0f32; 3];

            for i in 0..count {
                let axis = all_axes[axis_indices[i]];
                axes[i] = axis;
                s_a[i] = r_ad.cross(axis);
                s_b[i] = r_b.cross(axis);
                rhs[i] = v_rel.dot(axis) + bias_rate * d.dot(axis);
            }

            let m = m_a + m_b;
            if self.diagonal {
                let inv_m = if m > 0.0 { 1.0 / m } else { 0.0 };
                for i in 0..count {
                    impulses[i] =
                        -mass_scale * inv_m * rhs[i] - impulse_scale * old_impulses[axis_indices[i]];
                }
            } else {
                let mut kd = [[0.0f32; 3]; 3];
                for i in 0..count {
                    let ia_sa = i_a.mul_v(s_a[i]);
                    let ib_sb = i_b.mul_v(s_b[i]);
                    for j in i..count {
                        let mut k = s_a[j].dot(ia_sa) + s_b[j].dot(ib_sb);
                        if i == j {
                            k += m;
                        }
                        kd[i][j] = k;
                        kd[j][i] = k;
                    }
                }
                let solution = match count {
                    1 => [if kd[0][0] > 0.0 { rhs[0] / kd[0][0] } else { 0.0 }, 0.0, 0.0],
                    2 => {
                        let k = Matrix2 {
                            cx: Vec2::new(kd[0][0], kd[1][0]),
                            cy: Vec2::new(kd[0][1], kd[1][1]),
                        };
                        let s = solve2(k, Vec2::new(rhs[0], rhs[1]));
                        [s.x, s.y, 0.0]
                    }
                    _ => {
                        let k = Mat3 {
                            cx: Vec3::new(kd[0][0], kd[1][0], kd[2][0]),
                            cy: Vec3::new(kd[0][1], kd[1][1], kd[2][1]),
                            cz: Vec3::new(kd[0][2], kd[1][2], kd[2][2]),
                        };
                        let s = k.solve(Vec3::new(rhs[0], rhs[1], rhs[2]));
                        [s.x, s.y, s.z]
                    }
                };
                for i in 0..count {
                    impulses[i] = -mass_scale * solution[i] - impulse_scale * old_impulses[axis_indices[i]];
                }
            }

            let mut p = Vec3::ZERO;
            let mut l_a = Vec3::ZERO;
            let mut l_b = Vec3::ZERO;
            for i in 0..count {
                old_impulses[axis_indices[i]] += impulses[i];
                p = mul_add(p, impulses[i], axes[i]);
                l_a = mul_add(l_a, impulses[i], s_a[i]);
                l_b = mul_add(l_b, impulses[i], s_b[i]);
            }
            self.linear_impulse = Vec3::new(old_impulses[0], old_impulses[1], old_impulses[2]);
            v_a = mul_sub(v_a, m_a, p);
            v_b = mul_add(v_b, m_b, p);
            if !self.diagonal {
                w_a -= i_a.mul_v(l_a);
                w_b += i_b.mul_v(l_b);
            }
        }

        if self.dynamic_a {
            let s = &mut states[self.index_a as usize];
            s.v = v_a;
            s.w = w_a;
        }
        if self.dynamic_b {
            let s = &mut states[self.index_b as usize];
            s.v = v_b;
            s.w = w_b;
        }
    }

    /// Save to `DetWriter`.
    pub fn save(&self, w: &mut DetWriter) {
        w.i32(self.body_a.raw());
        w.i32(self.body_b.raw());
        self.local_frame_a.p.save(w);
        self.local_frame_a.q.save(w);
        self.local_frame_b.p.save(w);
        self.local_frame_b.q.save(w);
        for &l in &self.lock_linear {
            w.bool(l);
        }
        w.bool(self.lock_angular_xy);
        w.f32(self.constraint_hertz);
        w.f32(self.constraint_damping_ratio);
        self.linear_impulse.save(w);
        w.f32(self.angular_impulse.x);
        w.f32(self.angular_impulse.y);
    }

    /// Restore from `DetReader`.
    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let body_a = BodyId::from_raw(r.i32()?);
        let body_b = BodyId::from_raw(r.i32()?);
        let local_frame_a = Transform::new(Vec3::load(r)?, Quaternion::load(r)?);
        let local_frame_b = Transform::new(Vec3::load(r)?, Quaternion::load(r)?);
        let lock_linear = [r.bool()?, r.bool()?, r.bool()?];
        let lock_angular_xy = r.bool()?;
        let constraint_hertz = r.f32()?;
        let constraint_damping_ratio = r.f32()?;
        let linear_impulse = Vec3::load(r)?;
        let angular_impulse = Vec2::new(r.f32()?, r.f32()?);
        let mut j = Self::new(
            body_a,
            body_b,
            local_frame_a,
            local_frame_b,
            lock_linear,
            lock_angular_xy,
        );
        j.constraint_hertz = constraint_hertz;
        j.constraint_damping_ratio = constraint_damping_ratio;
        j.linear_impulse = linear_impulse;
        j.angular_impulse = angular_impulse;
        Ok(j)
    }
}

impl StateHash for MotionLockJoint {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.body_a.raw()) as u64);
        m.u64(i64::from(self.body_b.raw()) as u64);
        self.local_frame_a.hash_into(m);
        self.local_frame_b.hash_into(m);
        for &l in &self.lock_linear {
            m.u64(u64::from(l));
        }
        m.u64(u64::from(self.lock_angular_xy));
        m.f32(self.constraint_hertz);
        m.f32(self.constraint_damping_ratio);
        self.linear_impulse.hash_into(m);
        self.angular_impulse.hash_into(m);
    }
}

impl DetState for TireJoint {
    const STATE_TAG: [u8; 8] = *b"TIREJONT";
    const STATE_VERSION: u32 = 2;

    fn save(&self, writer: &mut DetWriter) {
        TireJoint::save(self, writer);
    }
    fn load(reader: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        TireJoint::load(reader)
    }
}

impl DetState for AxisAlignJoint {
    const STATE_TAG: [u8; 8] = *b"AXALIGN_";
    const STATE_VERSION: u32 = 1;

    fn save(&self, writer: &mut DetWriter) {
        AxisAlignJoint::save(self, writer);
    }
    fn load(reader: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        AxisAlignJoint::load(reader)
    }
}

impl DetState for MotionLockJoint {
    const STATE_TAG: [u8; 8] = *b"MOTNLOCK";
    const STATE_VERSION: u32 = 1;

    fn save(&self, writer: &mut DetWriter) {
        MotionLockJoint::save(self, writer);
    }
    fn load(reader: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        MotionLockJoint::load(reader)
    }
}
