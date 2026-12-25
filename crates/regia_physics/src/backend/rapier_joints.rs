// SPDX-License-Identifier: MPL-2.0
//! Core joints on rapier: building rapier impulse joints from the `Joint` component and
//! reading their constraint loads back (the [`JointOps`] half of the backend seam).
//!
//! Break force uses rapier's per-joint impulse writeback: `ImpulseJoint::impulses`
//! (locked-axes dofs, linear first) plus the linear limit impulses of `GenericJoint`'s
//! `limits`.
//!
//! Provenance: rapier3d public API (Apache-2.0) — `JointAxesMask` dof order
//! (`LIN_X..LIN_Z` then `ANG_X..ANG_Z`), `ImpulseJoint::impulses`, typed joint builders.

use regia_core::math::det::{quat_mul, quat_rotate};
use regia_core::math::{Mat3, Quat, Vec3};
use regia_ecs::prelude::Entity;

use super::{BodyId, JointId, JointOps};
use crate::components::{Joint, JointKind, JointMotorConfig};
use crate::convert::{from_rapier_rotation, to_rapier_rotation, to_rapier_vec3};
use crate::world::PhysicsWorld;

/// Normalizes a joint axis; rapier needs a unit axis (glam asserts on it in debug builds).
/// A zero or non-finite axis falls back to +X with a warning.
pub(crate) fn unit_axis(axis: Vec3) -> Vec3 {
    match axis.try_normalize() {
        Some(unit) => unit,
        None => {
            tracing::warn!(target: "regia_physics", "joint axis {axis:?} is zero or not finite; using +X");
            Vec3::X
        }
    }
}

/// The joint frame of a [`JointKind::SwingTwist`]: X along the twist axis, Y along the bend
/// axis made perpendicular to it, Z = X × Y. A bend axis parallel to the twist axis (or zero)
/// falls back to any perpendicular.
pub(crate) fn swing_twist_basis(twist_axis: Vec3, bend_axis: Vec3) -> Quat {
    let x = unit_axis(twist_axis);
    let y = (bend_axis - x * bend_axis.dot(x))
        .try_normalize()
        .unwrap_or_else(|| x.any_orthonormal_vector());
    let z = x.cross(y);
    Quat::from_mat3(&Mat3::from_cols(x, y, z)).normalize()
}

/// Builds the rapier joint data for a [`JointKind`] with anchors applied. `relative` is the
/// bodies' current relative rotation (`connected⁻¹ · this`), when both exist.
/// `q` scaled to unit length, or `None` when its length is zero or not finite (glam 0.33's `Quat`
/// has no `try_normalize`). It is `Quat::normalize` itself, checked afterwards: `Vec4::try_normalize`
/// multiplies by the reciprocal length and rounds differently, which moved the determinism pins.
fn unit_quat(q: Quat) -> Option<Quat> {
    let unit = crate::ccd::unit_rotation(q);
    unit.is_finite().then_some(unit)
}

pub(crate) fn build_joint_data(
    joint: &Joint,
    relative: Option<Quat>,
) -> (rapier3d::dynamics::GenericJoint, u64) {
    // Non-finite joint fields are dropped at the rapier seam and counted, like every other
    // input seam in this crate (ADR-1507): a NaN motor stiffness or limit bound would otherwise
    // flow into the solver and spread NaN through the joint's bodies and their contacts.
    let mut non_finite = 0u64;
    let (anchor1, anchor2) = (finite_anchor(joint.anchor), finite_anchor(joint.connected_anchor));
    if !joint.anchor.is_finite() {
        tracing::warn!(target: "regia_physics", "joint anchor {:?} is not finite; clamping to origin", joint.anchor);
        non_finite += 1;
    }
    if !joint.connected_anchor.is_finite() {
        tracing::warn!(target: "regia_physics", "joint connected_anchor {:?} is not finite; clamping to origin", joint.connected_anchor);
        non_finite += 1;
    }
    let data = match &joint.kind {
        JointKind::Fixed => {
            let mut data: rapier3d::dynamics::GenericJoint = rapier3d::dynamics::FixedJoint::new().into();
            data.set_local_anchor1(anchor1);
            data.set_local_anchor2(anchor2);
            data
        }
        JointKind::Revolute { axis, limits, motor } => {
            let mut revolute = rapier3d::dynamics::RevoluteJoint::new(to_rapier_vec3(unit_axis(*axis)));
            revolute.set_local_anchor1(anchor1);
            revolute.set_local_anchor2(anchor2);
            if let Some((min, max)) = finite_limits(*limits) {
                revolute.set_limits([min, max]);
            } else if limits.is_some() {
                non_finite += 1;
            }
            if let Some(motor) = motor {
                if motor.is_finite() {
                    apply_motor(&mut revolute, motor);
                } else {
                    non_finite += 1;
                }
            }
            revolute.into()
        }
        JointKind::Prismatic { axis, limits, motor } => {
            let mut prismatic = rapier3d::dynamics::PrismaticJoint::new(to_rapier_vec3(unit_axis(*axis)));
            prismatic.set_local_anchor1(anchor1);
            prismatic.set_local_anchor2(anchor2);
            if let Some((min, max)) = finite_limits(*limits) {
                prismatic.set_limits([min, max]);
            } else if limits.is_some() {
                non_finite += 1;
            }
            if let Some(motor) = motor {
                if motor.is_finite() {
                    apply_motor(&mut prismatic, motor);
                } else {
                    non_finite += 1;
                }
            }
            prismatic.into()
        }
        JointKind::Spherical { cone_limit } => {
            let mut spherical = rapier3d::dynamics::SphericalJoint::new();
            spherical.set_local_anchor1(anchor1);
            spherical.set_local_anchor2(anchor2);
            if let Some(angle) = cone_limit {
                if angle.is_finite() {
                    // A cone around the first body's Y axis bounds the swing (rotation about X
                    // and Z) and leaves the twist about Y free. Rapier limits each angular axis
                    // on its own, so the cone becomes its bounding square of swing angles: exact
                    // along X and Z, up to about √2 × the half-angle on the diagonals.
                    let half = angle.abs();
                    spherical.set_limits(rapier3d::dynamics::JointAxis::AngX, [-half, half]);
                    spherical.set_limits(rapier3d::dynamics::JointAxis::AngZ, [-half, half]);
                } else {
                    // A non-finite cone limit is dropped; the swing stays free.
                    non_finite += 1;
                }
            }
            spherical.into()
        }
        JointKind::SwingTwist {
            twist_axis,
            bend_axis,
            bend,
            side,
            twist,
            rest,
        } => {
            let mut data: rapier3d::dynamics::GenericJoint = rapier3d::dynamics::SphericalJoint::new().into();
            // Frame 1 on this body: X = twist, Y = bend, Z = twist × bend. Frame 2 on the
            // connected body is the same frame at rest, so every angle is zero there.
            let basis = swing_twist_basis(*twist_axis, *bend_axis);
            // A zero (or non-finite) `rest` normalizes to NaN, which is finite on input and so
            // passed the guards: it counts as absent (audit v033b).
            let rest = rest
                .and_then(unit_quat)
                .or_else(|| relative.and_then(unit_quat))
                .unwrap_or(Quat::IDENTITY);
            // The clamped anchors: a non-finite one was counted above and sits at the origin.
            data.set_local_frame1(anchored_pose(anchor1, basis));
            data.set_local_frame2(anchored_pose(
                anchor2,
                unit_quat(quat_mul(rest, basis)).unwrap_or(basis),
            ));
            // Rapier measures frame 1 → frame 2, the inverse of this body's rotation relative
            // to the connected one, so a range [min, max] becomes [-max, -min]. A non-finite
            // bound is dropped (the axis stays free) and counted.
            for (axis, (min, max)) in [
                (rapier3d::dynamics::JointAxis::AngX, twist),
                (rapier3d::dynamics::JointAxis::AngY, bend),
                (rapier3d::dynamics::JointAxis::AngZ, side),
            ] {
                let Some((lo, hi)) = finite_limits(Some((*min, *max))) else {
                    non_finite += 1;
                    continue;
                };
                let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                data.set_limits(axis, [-hi, -lo]);
            }
            data
        }
        JointKind::Distance { min, max } => {
            // The rope pattern: coupled linear dofs limited on the coupled LinX axis.
            let mut data =
                rapier3d::dynamics::GenericJointBuilder::new(rapier3d::dynamics::JointAxesMask::empty())
                    .coupled_axes(rapier3d::dynamics::JointAxesMask::LIN_AXES)
                    .build();
            data.set_local_anchor1(anchor1);
            data.set_local_anchor2(anchor2);
            if let Some((min, max)) = finite_limits(Some((*min, *max))) {
                data.set_limits(rapier3d::dynamics::JointAxis::LinX, [min, max]);
            } else {
                non_finite += 1;
            }
            data
        }
    };
    (data, non_finite)
}

/// A motor config whose five fields are all finite; a NaN stiffness or damping would otherwise
/// flow into the solver and spread NaN through the joint's bodies.
impl JointMotorConfig {
    fn is_finite(&self) -> bool {
        self.target_position.is_finite()
            && self.target_velocity.is_finite()
            && self.stiffness.is_finite()
            && self.damping.is_finite()
            && self.max_force.is_finite()
    }
}

/// Returns the limits when both bounds are finite, else `None` (the axis stays free).
fn finite_limits(limits: Option<(f32, f32)>) -> Option<(f32, f32)> {
    limits.filter(|(min, max)| min.is_finite() && max.is_finite())
}

/// A finite anchor, else the origin (clamped before reaching rapier).
fn finite_anchor(a: Vec3) -> rapier3d::math::Vector {
    if a.is_finite() {
        to_rapier_vec3(a)
    } else {
        rapier3d::math::Vector::ZERO
    }
}

/// A joint frame at an anchor already passed through `finite_anchor`.
fn anchored_pose(anchor: rapier3d::math::Vector, rotation: Quat) -> rapier3d::math::Pose {
    rapier3d::math::Pose::from_parts(anchor, to_rapier_rotation(rotation))
}

/// Applies a motor config to a revolute/prismatic joint.
fn apply_motor(joint: &mut impl Motorized, motor: &JointMotorConfig) {
    joint.set_motor(
        motor.target_position,
        motor.target_velocity,
        motor.stiffness,
        motor.damping,
    );
    if motor.max_force > 0.0 {
        joint.set_motor_max_force(motor.max_force);
    }
}

/// The motor surface shared by rapier's revolute and prismatic joints.
trait Motorized {
    /// Spring-damper motor towards a position/velocity.
    fn set_motor(&mut self, target_pos: f32, target_vel: f32, stiffness: f32, damping: f32);
    /// Cap the motor force (0 = unlimited).
    fn set_motor_max_force(&mut self, max_force: f32);
}

impl Motorized for rapier3d::dynamics::RevoluteJoint {
    fn set_motor(&mut self, target_pos: f32, target_vel: f32, stiffness: f32, damping: f32) {
        rapier3d::dynamics::RevoluteJoint::set_motor(self, target_pos, target_vel, stiffness, damping);
    }
    fn set_motor_max_force(&mut self, max_force: f32) {
        rapier3d::dynamics::RevoluteJoint::set_motor_max_force(self, max_force);
    }
}

impl Motorized for rapier3d::dynamics::PrismaticJoint {
    fn set_motor(&mut self, target_pos: f32, target_vel: f32, stiffness: f32, damping: f32) {
        rapier3d::dynamics::PrismaticJoint::set_motor(self, target_pos, target_vel, stiffness, damping);
    }
    fn set_motor_max_force(&mut self, max_force: f32) {
        rapier3d::dynamics::PrismaticJoint::set_motor_max_force(self, max_force);
    }
}

/// The total linear constraint force a joint applied on the last substep (newtons).
/// `dt` must be the substep duration (`substep_dt`), matching rapier's writeback of the
/// last substep's impulses.
pub(crate) fn joint_linear_force(joint: &rapier3d::dynamics::ImpulseJoint, dt: f32) -> f32 {
    if dt <= 0.0 {
        return 0.0;
    }
    // Locked-axes linear dofs (0..3 in rapier's JointAxesMask order), then linear limits.
    let impulses = joint.impulses;
    let mut force = Vec3::new(impulses[0], impulses[1], impulses[2]).length();
    for axis in 0..3u8 {
        if joint.data.limit_axes.bits() & (1 << axis) != 0 {
            force += joint.data.limits[axis as usize].impulse.abs();
        }
    }
    force / dt
}

/// The torque (N·m) a joint carries, estimated from the last substep's impulses: the locked
/// angular rows (3..6 in rapier's `JointAxesMask` order, in the joint frame), plus the angular
/// limit impulses, plus the moment of the linear reaction about the joint point
/// (`(center of mass − anchor) × F` on the connected body). The last term matters: rapier solves
/// the linear rows with their lever-arm coupling projected off the angular rows, so a block
/// hanging off to the side of a joint reads zero in the angular rows and its load shows only as
/// the linear force. It is an upper bound when several constraints are active at once.
fn joint_torque(physics: &PhysicsWorld, joint: &rapier3d::dynamics::ImpulseJoint, dt: f32) -> f32 {
    if dt <= 0.0 {
        return 0.0;
    }
    let impulses = joint.impulses;
    let mut torque = Vec3::new(impulses[3], impulses[4], impulses[5]).length();
    for axis in 3..6u8 {
        if joint.data.limit_axes.bits() & (1 << axis) != 0 {
            torque += joint.data.limits[axis as usize].impulse.abs();
        }
    }
    if let (Some(first), Some(second)) = (
        physics.bodies.get(joint.body1()),
        physics.bodies.get(joint.body2()),
    ) {
        let (_, r1) = crate::convert::from_rapier_pose(first.position());
        let (t2, r2) = crate::convert::from_rapier_pose(second.position());
        let (_, frame) = crate::convert::from_rapier_pose(&joint.data.local_frame1);
        // The linear rows lie along the first body's joint frame (world axes = body · frame).
        let force = quat_rotate(
            quat_mul(r1, frame),
            Vec3::new(impulses[0], impulses[1], impulses[2]),
        );
        let anchor = t2 + quat_rotate(r2, crate::convert::from_rapier_vec3(joint.data.local_anchor2()));
        let com = crate::convert::from_rapier_vec3(second.center_of_mass());
        torque += (com - anchor).cross(force).length();
    }
    torque / dt
}

impl JointOps for PhysicsWorld {
    fn insert_joint(
        &mut self,
        entity: Entity,
        a: BodyId,
        b: BodyId,
        joint: &Joint,
        no_contacts: bool,
    ) -> Option<(JointId, u64)> {
        let (handle_a, handle_b) = (a.to_handle(), b.to_handle());
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        let (exists, relative) = {
            let v2 = self.backend.v2.read();
            let exists = self
                .bodies
                .with_untracked(|store| store.set.contains(handle_a) && store.set.contains(handle_b));
            let rot_of = |h: rapier3d::dynamics::RigidBodyHandle| -> Option<Quat> {
                if !self.bodies.has_pending_change_for(h)
                    && let Some(pose) = v2.authoritative_body_pose(h)
                {
                    return Some(from_rapier_rotation(pose.rotation));
                }
                self.bodies
                    .with_untracked(|store| store.set.get(h).map(|b| from_rapier_rotation(*b.rotation())))
            };
            let rel = match (rot_of(handle_a), rot_of(handle_b)) {
                (Some(ra), Some(rb)) => Some(crate::ccd::unit_rotation(quat_mul(rb.inverse(), ra))),
                _ => None,
            };
            (exists, rel)
        };
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        let (exists, relative) = {
            let exists = self.bodies.contains(handle_a) && self.bodies.contains(handle_b);
            let rotation_of = |h: rapier3d::dynamics::RigidBodyHandle| {
                self.bodies.get(h).map(|b| from_rapier_rotation(*b.rotation()))
            };
            let rel = match (rotation_of(handle_a), rotation_of(handle_b)) {
                (Some(ra), Some(rb)) => Some(crate::ccd::unit_rotation(quat_mul(rb.inverse(), ra))),
                _ => None,
            };
            (exists, rel)
        };
        if !exists {
            return None;
        }
        let (mut data, non_finite) = build_joint_data(joint, relative);
        if matches!(joint.kind, JointKind::Fixed)
            && let Some(relative) = relative
        {
            // A weld keeps the relative rotation the bodies have now instead of snapping both
            // frames to identity. The anchor is the clamped one `build_joint_data` counted.
            data.set_local_frame2(anchored_pose(finite_anchor(joint.connected_anchor), relative));
        }
        if no_contacts {
            data.set_contacts_enabled(false);
        }
        let jh = self.impulse_joints.insert(handle_a, handle_b, data, true);
        self.joint_handles.insert(entity, jh);
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        super::phys_v2::enqueue_insert_joint(self, jh);
        Some((JointId::from_rapier(jh), non_finite))
    }

    fn joint_is_live(&self, entity: Entity) -> bool {
        self.joint_handles
            .get(&entity)
            .is_some_and(|handle| self.impulse_joints.contains(*handle))
    }

    fn forget_joint(&mut self, entity: Entity) {
        self.joint_handles.remove(&entity);
    }

    fn set_joint_contacts_enabled(&mut self, joint: JointId, enabled: bool) {
        if let Some(j) = self.impulse_joints.get_mut(joint.to_handle(), true) {
            j.data.set_contacts_enabled(enabled);
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        super::phys_v2::enqueue_set_joint_contacts(self, joint.to_handle(), enabled);
    }

    fn joint_linear_force(&self, entity: Entity, substep_dt: f32) -> Option<f32> {
        let handle = self.joint_handles.get(&entity)?;
        if let Some((force, _)) = self.backend.joint_load(*handle) {
            return Some(force);
        }
        self.impulse_joints
            .get(*handle)
            .map(|joint| joint_linear_force(joint, substep_dt))
    }

    fn joint_torque(&self, entity: Entity, substep_dt: f32) -> Option<f32> {
        let handle = self.joint_handles.get(&entity)?;
        if let Some((_, torque)) = self.backend.joint_load(*handle) {
            return Some(torque);
        }
        self.impulse_joints
            .get(*handle)
            .map(|joint| joint_torque(self, joint, substep_dt))
    }

    fn joint_order(&self, entity: Entity) -> Option<(u32, u32)> {
        self.joint_handles.get(&entity).map(|h| h.into_raw_parts())
    }
}
