// SPDX-License-Identifier: MPL-2.0
//! 2D joints backed by `regia_phys_core::joint` (ADR-15739): revolute (about Z), prismatic (in
//! XY), distance, weld, and mouse/target drag joints.

use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use regia_phys_core::float::{det_clamp, det_max, det_min};
use regia_phys_core::joint::{
    DistanceJointDef, JointDef, JointId, MotorJointDef, PrismaticJointDef, RevoluteJointDef, WeldJointDef,
};
use regia_phys_core::linalg::{
    Quaternion as CoreQuat, Transform as CoreTransform, Vec3 as CoreVec3, sqrt as core_sqrt,
};
use regia_phys_core::{BodyId, World as CoreWorld};

/// Generational raw handle for a 2D joint inside [`super::PhysicsWorld2d`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RawJoint2dHandle {
    index: u32,
    generation: u32,
}

impl RawJoint2dHandle {
    /// Constructs a handle from raw `(index, generation)` parts.
    #[must_use]
    pub const fn from_raw_parts(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    /// Splits the handle into `(index, generation)`.
    #[must_use]
    pub const fn into_raw_parts(self) -> (u32, u32) {
        (self.index, self.generation)
    }
}

/// ECS handle component inserted by [`super::Physics2dPlugin`] while a [`Joint2d`] is live in the
/// simulation.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Joint2dHandle(pub RawJoint2dHandle);

/// Spring stiffness and damping ratio for a 2D joint.
#[derive(Reflect, Clone, Copy, Debug, PartialEq)]
pub struct Joint2dSpring {
    /// Natural frequency in hertz (non-negative).
    pub hertz: f32,
    /// Non-dimensional damping ratio (non-negative; `1.0` is critical damping).
    pub damping_ratio: f32,
}

impl Default for Joint2dSpring {
    fn default() -> Self {
        Self {
            hertz: 4.0,
            damping_ratio: 0.7,
        }
    }
}

/// Motor speed and maximum effort (torque in N·m or force in N) for a 2D joint.
#[derive(Reflect, Clone, Copy, Debug, PartialEq)]
pub struct Joint2dMotor {
    /// Target speed (rad/s for revolute, m/s for prismatic).
    pub target_velocity: f32,
    /// Maximum motor torque or force (non-negative).
    pub max_effort: f32,
}

impl Default for Joint2dMotor {
    fn default() -> Self {
        Self {
            target_velocity: 0.0,
            max_effort: 0.0,
        }
    }
}

/// Specific 2D constraint kind for a [`Joint2d`].
#[derive(Reflect, Clone, Copy, Debug, PartialEq)]
pub enum Joint2dKind {
    /// Pin hinge rotating about the Z axis in the XY plane.
    Revolute {
        /// Optional `(lower, upper)` angle limits in radians.
        limits: Option<(f32, f32)>,
        /// Optional angular motor.
        motor: Option<Joint2dMotor>,
        /// Optional angular spring toward `0` radians.
        spring: Option<Joint2dSpring>,
    },
    /// Slider translating along `axis` in the XY plane with locked relative rotation.
    Prismatic {
        /// Local axis on `connected` body (normalized deterministically; defaults to `+X` if zero).
        axis: Vec2,
        /// Optional `(lower, upper)` translation limits along `axis`.
        limits: Option<(f32, f32)>,
        /// Optional linear motor along `axis`.
        motor: Option<Joint2dMotor>,
        /// Optional linear spring toward `0` translation.
        spring: Option<Joint2dSpring>,
    },
    /// Keeps the two anchor points at `length` (rigid when `spring` is `None`).
    Distance {
        /// Rest distance between the anchors.
        length: f32,
        /// Optional minimum distance (active when `spring` is `Some`).
        min_length: Option<f32>,
        /// Optional maximum distance (active when `spring` is `Some`).
        max_length: Option<f32>,
        /// Optional spring softness.
        spring: Option<Joint2dSpring>,
    },
    /// Rigid or spring-softened weld fixing both translation and relative Z angle.
    Weld {
        /// Relative target Z rotation angle in radians.
        reference_angle: f32,
        /// Optional linear spring softness.
        linear_spring: Option<Joint2dSpring>,
        /// Optional angular spring softness.
        angular_spring: Option<Joint2dSpring>,
    },
    /// Pulls the entity's body toward world-space `target` through a force-limited spring.
    /// Does not require `connected` to name a second body.
    Mouse {
        /// World-space target point in XY.
        target: Vec2,
        /// Maximum linear spring force (N).
        max_force: f32,
        /// Spring stiffness (Hz).
        hertz: f32,
        /// Spring damping ratio.
        damping_ratio: f32,
    },
}

impl Default for Joint2dKind {
    fn default() -> Self {
        Self::Revolute {
            limits: None,
            motor: None,
            spring: None,
        }
    }
}

/// A 2D joint connecting its entity's [`super::RigidBody2d`] to `connected`'s [`super::RigidBody2d`]
/// (or to a world target for [`Joint2dKind::Mouse`]).
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq)]
#[reflect(Component, Default)]
pub struct Joint2d {
    /// The other body's entity (ignored for [`Joint2dKind::Mouse`]).
    pub connected: Entity,
    /// Constraint kind and parameters.
    pub kind: Joint2dKind,
    /// Anchor point in this entity's local XY space.
    pub anchor: Vec2,
    /// Anchor point in `connected`'s local XY space.
    pub connected_anchor: Vec2,
    /// Whether the two joined bodies still collide with each other.
    pub collide_connected: bool,
}

impl Default for Joint2d {
    fn default() -> Self {
        Self {
            connected: Entity::PLACEHOLDER,
            kind: Joint2dKind::default(),
            anchor: Vec2::ZERO,
            connected_anchor: Vec2::ZERO,
            collide_connected: false,
        }
    }
}

#[inline]
fn clean_vec2(v: Vec2) -> Vec2 {
    if v.is_finite() { v } else { Vec2::ZERO }
}

#[inline]
fn clean_nonneg(v: f32) -> f32 {
    if v.is_finite() { det_max(v, 0.0) } else { 0.0 }
}

#[inline]
fn core_z_quat(angle: f32) -> CoreQuat {
    let a = if angle.is_finite() { angle } else { 0.0 };
    let (s, c) = regia_core::math::det_sin_cos(a * 0.5);
    CoreQuat::new(CoreVec3::new(0.0, 0.0, s), c)
}

#[inline]
fn axis_angle_z(axis: Vec2) -> f32 {
    if !axis.is_finite() {
        return 0.0;
    }
    let len_sq = axis.x * axis.x + axis.y * axis.y;
    if len_sq <= 1.0e-12 {
        return 0.0;
    }
    let inv = 1.0 / core_sqrt(len_sq);
    regia_core::math::det_atan2(axis.y * inv, axis.x * inv)
}

/// Builds a `regia_phys_core` joint for `body_a` (the connected / reference body, or mouse anchor)
/// and `body_b` (the entity owning `Joint2d`).
pub(crate) fn create_core_joint(
    core: &mut CoreWorld,
    body_a: BodyId,
    body_b: BodyId,
    joint: &Joint2d,
) -> Option<JointId> {
    let anchor_a = clean_vec2(joint.connected_anchor);
    let anchor_b = clean_vec2(joint.anchor);

    match joint.kind {
        Joint2dKind::Revolute {
            limits,
            motor,
            spring,
        } => {
            let mut def = RevoluteJointDef {
                base: JointDef {
                    local_frame_a: CoreTransform::new(
                        CoreVec3::new(anchor_a.x, anchor_a.y, 0.0),
                        CoreQuat::IDENTITY,
                    ),
                    local_frame_b: CoreTransform::new(
                        CoreVec3::new(anchor_b.x, anchor_b.y, 0.0),
                        CoreQuat::IDENTITY,
                    ),
                    collide_connected: joint.collide_connected,
                    ..JointDef::default()
                },
                ..RevoluteJointDef::default()
            };
            if let Some((lo, hi)) = limits
                && lo.is_finite()
                && hi.is_finite()
            {
                let max_lim = 0.99 * core::f32::consts::PI;
                let a = det_clamp(det_min(lo, hi), -max_lim, max_lim);
                let b = det_clamp(det_max(lo, hi), -max_lim, max_lim);
                def.enable_limit = true;
                def.lower_angle = a;
                def.upper_angle = b;
            }
            if let Some(m) = motor {
                def.enable_motor = true;
                def.motor_speed = if m.target_velocity.is_finite() {
                    m.target_velocity
                } else {
                    0.0
                };
                def.max_motor_torque = clean_nonneg(m.max_effort);
            }
            if let Some(s) = spring {
                def.enable_spring = true;
                def.hertz = clean_nonneg(s.hertz);
                def.damping_ratio = clean_nonneg(s.damping_ratio);
            }
            core.create_revolute_joint(body_a, body_b, &def).ok()
        }
        Joint2dKind::Prismatic {
            axis,
            limits,
            motor,
            spring,
        } => {
            let axis_q = core_z_quat(axis_angle_z(axis));
            let mut def = PrismaticJointDef {
                base: JointDef {
                    local_frame_a: CoreTransform::new(CoreVec3::new(anchor_a.x, anchor_a.y, 0.0), axis_q),
                    local_frame_b: CoreTransform::new(CoreVec3::new(anchor_b.x, anchor_b.y, 0.0), axis_q),
                    collide_connected: joint.collide_connected,
                    ..JointDef::default()
                },
                ..PrismaticJointDef::default()
            };
            if let Some((lo, hi)) = limits
                && lo.is_finite()
                && hi.is_finite()
            {
                def.enable_limit = true;
                def.lower_translation = det_min(lo, hi);
                def.upper_translation = det_max(lo, hi);
            }
            if let Some(m) = motor {
                def.enable_motor = true;
                def.motor_speed = if m.target_velocity.is_finite() {
                    m.target_velocity
                } else {
                    0.0
                };
                def.max_motor_force = clean_nonneg(m.max_effort);
            }
            if let Some(s) = spring {
                def.enable_spring = true;
                def.hertz = clean_nonneg(s.hertz);
                def.damping_ratio = clean_nonneg(s.damping_ratio);
            }
            core.create_prismatic_joint(body_a, body_b, &def).ok()
        }
        Joint2dKind::Distance {
            length,
            min_length,
            max_length,
            spring,
        } => {
            let rest = det_max(clean_nonneg(length), 1.0e-2);
            let mut def = DistanceJointDef {
                base: JointDef {
                    local_frame_a: CoreTransform::new(
                        CoreVec3::new(anchor_a.x, anchor_a.y, 0.0),
                        CoreQuat::IDENTITY,
                    ),
                    local_frame_b: CoreTransform::new(
                        CoreVec3::new(anchor_b.x, anchor_b.y, 0.0),
                        CoreQuat::IDENTITY,
                    ),
                    collide_connected: joint.collide_connected,
                    ..JointDef::default()
                },
                length: rest,
                ..DistanceJointDef::default()
            };
            if let Some(s) = spring {
                def.enable_spring = true;
                def.hertz = clean_nonneg(s.hertz);
                def.damping_ratio = clean_nonneg(s.damping_ratio);
            }
            if min_length.is_some() || max_length.is_some() {
                if !def.enable_spring {
                    def.enable_spring = true;
                    def.hertz = 0.0;
                    def.damping_ratio = 0.0;
                }
                let lo = min_length.map_or(1.0e-2, |v| det_max(clean_nonneg(v), 1.0e-2));
                let hi = max_length.map_or(1.0e6, |v| det_max(clean_nonneg(v), lo));
                def.enable_limit = true;
                def.min_length = lo;
                def.max_length = hi;
            }
            core.create_distance_joint(body_a, body_b, &def).ok()
        }
        Joint2dKind::Weld {
            reference_angle,
            linear_spring,
            angular_spring,
        } => {
            let mut def = WeldJointDef {
                base: JointDef {
                    local_frame_a: CoreTransform::new(
                        CoreVec3::new(anchor_a.x, anchor_a.y, 0.0),
                        core_z_quat(reference_angle),
                    ),
                    local_frame_b: CoreTransform::new(
                        CoreVec3::new(anchor_b.x, anchor_b.y, 0.0),
                        CoreQuat::IDENTITY,
                    ),
                    collide_connected: joint.collide_connected,
                    ..JointDef::default()
                },
                ..WeldJointDef::default()
            };
            if let Some(ls) = linear_spring {
                def.linear_hertz = clean_nonneg(ls.hertz);
                def.linear_damping_ratio = clean_nonneg(ls.damping_ratio);
            }
            if let Some(aspr) = angular_spring {
                def.angular_hertz = clean_nonneg(aspr.hertz);
                def.angular_damping_ratio = clean_nonneg(aspr.damping_ratio);
            }
            core.create_weld_joint(body_a, body_b, &def).ok()
        }
        Joint2dKind::Mouse {
            max_force,
            hertz,
            damping_ratio,
            ..
        } => {
            let def = MotorJointDef {
                base: JointDef {
                    local_frame_a: CoreTransform::IDENTITY,
                    local_frame_b: CoreTransform::new(
                        CoreVec3::new(anchor_b.x, anchor_b.y, 0.0),
                        CoreQuat::IDENTITY,
                    ),
                    collide_connected: false,
                    ..JointDef::default()
                },
                linear_hertz: det_max(clean_nonneg(hertz), 0.1),
                linear_damping_ratio: clean_nonneg(damping_ratio),
                max_spring_force: clean_nonneg(max_force),
                ..MotorJointDef::default()
            };
            core.create_motor_joint(body_a, body_b, &def).ok()
        }
    }
}
