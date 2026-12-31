// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/solver.c (stage order and body integration), MIT licence.
//! A standalone joint stepper: bodies, gravity and joints, no shapes or contacts.
//!
//! It runs the Soft Step stages the world solver runs, in the same order: prepare the joints, then per
//! substep integrate velocities, warm start, solve with bias, integrate positions and relax, then
//! finalize the bodies. Joints are staged overflow color first, then colors in index order, each color
//! in joint id order; every stage runs on one thread.

use super::{
    ConeJointDef, DistanceJointDef, GearJointDef, JointBody, JointContext, JointDef, JointError, JointEvent,
    JointId, JointKind, JointSet, JointType, MotorJointDef, MotorSettings, MotorState, PathJointDef,
    PrismaticJointDef, PulleyJointDef, RackAndPinionJointDef, RevoluteJointDef, SixDofAxis, SixDofJointDef,
    SphericalJointDef, SwingTwistJointDef, WeldJointDef, WheelJointDef,
    cone::ConeJoint,
    distance::DistanceJoint,
    gear::GearJoint,
    joint_type_of,
    motor::MotorJoint,
    part::{swing_twist_x, twist_angle_x},
    path::PathJoint,
    prismatic::PrismaticJoint,
    pulley::PulleyJoint,
    rack_and_pinion::RackAndPinionJoint,
    revolute::RevoluteJoint,
    six_dof::SixDofJoint,
    spherical::SphericalJoint,
    swing_angle,
    swing_twist::SwingTwistJoint,
    twist_angle, valid_unit_quaternion,
    weld::WeldJoint,
    wheel::WheelJoint,
};
use crate::body::NULL;
use crate::constants::MAX_ROTATION;
use crate::det_math::{DetMath, Mode};
use crate::graph::ConstraintGraph;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Mat3, Quaternion, Transform, Vec3, mul_add};
use crate::solver::{BodyState, clamp_speed};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Largest body speed, in meters per second (the world default).
const MAX_LINEAR_SPEED: f32 = 400.0;

/// A body in a [`JointHarness`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HarnessBodyDef {
    /// A dynamic body moves; a static body never does.
    pub dynamic: bool,
    /// Body origin in world space.
    pub position: Vec3,
    /// Body rotation.
    pub rotation: Quaternion,
    /// Mass in kilograms (dynamic bodies only; must be positive).
    pub mass: f32,
    /// Center of mass in body space.
    pub local_center: Vec3,
    /// Rotational inertia about the center of mass, in body space.
    pub inertia: Mat3,
    /// Initial linear velocity of the center of mass.
    pub linear_velocity: Vec3,
    /// Initial angular velocity.
    pub angular_velocity: Vec3,
    /// Linear damping, per second.
    pub linear_damping: f32,
    /// Angular damping, per second.
    pub angular_damping: f32,
    /// Scale on the harness gravity.
    pub gravity_scale: f32,
}

impl Default for HarnessBodyDef {
    fn default() -> Self {
        Self {
            dynamic: true,
            position: Vec3::ZERO,
            rotation: Quaternion::IDENTITY,
            mass: 1.0,
            local_center: Vec3::ZERO,
            inertia: Mat3::diagonal(1.0 / 6.0, 1.0 / 6.0, 1.0 / 6.0),
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            linear_damping: 0.0,
            angular_damping: 0.0,
            gravity_scale: 1.0,
        }
    }
}

impl HarnessBodyDef {
    /// A dynamic solid box of half extents `h` and mass `mass` at `position`.
    #[must_use]
    pub fn solid_box(position: Vec3, h: Vec3, mass: f32) -> Self {
        let (x2, y2, z2) = (4.0 * h.x * h.x, 4.0 * h.y * h.y, 4.0 * h.z * h.z);
        let k = mass / 12.0;
        Self {
            position,
            mass,
            inertia: Mat3::diagonal(k * (y2 + z2), k * (x2 + z2), k * (x2 + y2)),
            ..Self::default()
        }
    }

    /// A static body at `position`.
    #[must_use]
    pub fn fixed(position: Vec3) -> Self {
        Self {
            dynamic: false,
            position,
            ..Self::default()
        }
    }
}

/// A body handle in a [`JointHarness`]: its index in creation order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HarnessBodyId(pub i32);

/// One body's step state.
#[derive(Clone, Copy, Debug)]
struct Body {
    dynamic: bool,
    transform: Transform,
    center: Vec3,
    local_center: Vec3,
    linear_velocity: Vec3,
    angular_velocity: Vec3,
    inv_mass: f32,
    inv_inertia_local: Mat3,
    inv_inertia_world: Mat3,
    linear_damping: f32,
    angular_damping: f32,
    gravity_scale: f32,
}

impl Body {
    fn save(&self, w: &mut DetWriter) {
        w.bool(self.dynamic);
        self.transform.p.save(w);
        self.transform.q.save(w);
        self.center.save(w);
        self.local_center.save(w);
        self.linear_velocity.save(w);
        self.angular_velocity.save(w);
        w.f32(self.inv_mass);
        self.inv_inertia_local.save(w);
        self.inv_inertia_world.save(w);
        w.f32(self.linear_damping);
        w.f32(self.angular_damping);
        w.f32(self.gravity_scale);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            dynamic: r.bool()?,
            transform: Transform::new(Vec3::load(r)?, Quaternion::load(r)?),
            center: Vec3::load(r)?,
            local_center: Vec3::load(r)?,
            linear_velocity: Vec3::load(r)?,
            angular_velocity: Vec3::load(r)?,
            inv_mass: r.f32()?,
            inv_inertia_local: Mat3::load(r)?,
            inv_inertia_world: Mat3::load(r)?,
            linear_damping: r.f32()?,
            angular_damping: r.f32()?,
            gravity_scale: r.f32()?,
        })
    }

    fn hash_into(&self, m: &mut Mix) {
        m.u64(u64::from(self.dynamic));
        self.transform.hash_into(m);
        self.center.hash_into(m);
        self.local_center.hash_into(m);
        self.linear_velocity.hash_into(m);
        self.angular_velocity.hash_into(m);
        m.f32(self.inv_mass);
        self.inv_inertia_local.hash_into(m);
        self.inv_inertia_world.hash_into(m);
        m.f32(self.linear_damping);
        m.f32(self.angular_damping);
        m.f32(self.gravity_scale);
    }
}

/// A standalone joint stepper: bodies under gravity linked by joints, with no contacts.
///
/// It holds no transcendental provider of its own: [`JointHarness::step`] takes the [`DetMath`] so the
/// saved state stays plain data. Bodies and joints run in id order on one thread.
#[derive(Clone, Debug)]
pub struct JointHarness {
    gravity: Vec3,
    substeps: u32,
    mode: Mode,
    enable_warm_starting: bool,
    bodies: Vec<Body>,
    graph: ConstraintGraph,
    pub(super) joints: JointSet,
}

impl JointHarness {
    /// An empty harness with `substeps` substeps per step (at least one).
    #[must_use]
    pub fn new(gravity: Vec3, substeps: u32, mode: Mode) -> Self {
        Self {
            gravity,
            substeps: substeps.max(1),
            mode,
            enable_warm_starting: true,
            bodies: Vec::new(),
            graph: ConstraintGraph::new(false),
            joints: JointSet::default(),
        }
    }

    /// Turn warm starting off or on (on by default).
    pub fn set_warm_starting(&mut self, enabled: bool) {
        self.enable_warm_starting = enabled;
    }

    /// Add a body.
    ///
    /// # Errors
    /// [`JointError::InvalidDef`] for a non-finite value or a dynamic body without positive mass.
    pub fn create_body(&mut self, def: &HarnessBodyDef) -> Result<HarnessBodyId, JointError> {
        let finite = def.position.is_finite()
            && def.rotation.v.is_finite()
            && def.rotation.s.is_finite()
            && def.local_center.is_finite()
            && def.linear_velocity.is_finite()
            && def.angular_velocity.is_finite()
            && def.mass.is_finite()
            && def.linear_damping.is_finite()
            && def.angular_damping.is_finite()
            && def.gravity_scale.is_finite()
            && def.inertia.cx.is_finite()
            && def.inertia.cy.is_finite()
            && def.inertia.cz.is_finite();
        // The inverse of a subnormal mass is not finite.
        if !finite || (def.dynamic && !(def.mass > 0.0 && (1.0 / def.mass).is_finite())) {
            return Err(JointError::InvalidDef);
        }
        let q = def.rotation.normalize();
        let (inv_mass, inv_inertia_local) = if def.dynamic {
            (1.0 / def.mass, def.inertia.inverse())
        } else {
            (0.0, Mat3::ZERO)
        };
        let center = def.position + q.rotate(def.local_center);
        let (v, w) = if def.dynamic {
            (def.linear_velocity, def.angular_velocity)
        } else {
            (Vec3::ZERO, Vec3::ZERO)
        };
        self.bodies.push(Body {
            dynamic: def.dynamic,
            transform: Transform::new(def.position, q),
            center,
            local_center: def.local_center,
            linear_velocity: v,
            angular_velocity: w,
            inv_mass,
            inv_inertia_local,
            inv_inertia_world: inv_inertia_local.rotate_tensor(q.to_matrix()),
            linear_damping: def.linear_damping,
            angular_damping: def.angular_damping,
            gravity_scale: def.gravity_scale,
        });
        Ok(HarnessBodyId((self.bodies.len() - 1) as i32))
    }

    fn body(&self, id: HarnessBodyId) -> Result<&Body, JointError> {
        usize::try_from(id.0)
            .ok()
            .and_then(|i| self.bodies.get(i))
            .ok_or(JointError::InvalidBody)
    }

    fn add_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        base: &JointDef,
        kind: Result<JointKind, JointError>,
    ) -> Result<JointId, JointError> {
        let dynamic_a = self.body(a)?.dynamic;
        let dynamic_b = self.body(b)?.dynamic;
        if a == b {
            return Err(JointError::SameBody);
        }
        if !base.is_valid() {
            return Err(JointError::InvalidDef);
        }
        let kind = kind?;
        Ok(self
            .joints
            .create(&mut self.graph, a.0, b.0, (dynamic_a, dynamic_b), base, kind))
    }

    /// Add a distance joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_distance_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &DistanceJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(
            a,
            b,
            &def.base,
            DistanceJoint::from_def(def).map(JointKind::Distance),
        )
    }

    /// Add a filter joint: no impulse, only a collision filter for the pair.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_filter_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &JointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(a, b, def, Ok(JointKind::Filter))
    }

    /// Add a motor joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_motor_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &MotorJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(a, b, &def.base, MotorJoint::from_def(def).map(JointKind::Motor))
    }

    /// Add a prismatic joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_prismatic_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &PrismaticJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(
            a,
            b,
            &def.base,
            PrismaticJoint::from_def(def).map(JointKind::Prismatic),
        )
    }

    /// Add a revolute joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_revolute_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &RevoluteJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(
            a,
            b,
            &def.base,
            RevoluteJoint::from_def(def).map(JointKind::Revolute),
        )
    }

    /// Add a spherical joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_spherical_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &SphericalJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(
            a,
            b,
            &def.base,
            SphericalJoint::from_def(def).map(JointKind::Spherical),
        )
    }

    /// Add a weld joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_weld_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &WeldJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(a, b, &def.base, WeldJoint::from_def(def).map(JointKind::Weld))
    }

    /// Add a wheel joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_wheel_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &WheelJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(a, b, &def.base, WheelJoint::from_def(def).map(JointKind::Wheel))
    }

    /// Add a cone joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_cone_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &ConeJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(a, b, &def.base, ConeJoint::from_def(def).map(JointKind::Cone))
    }

    /// Add a swing-twist joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_swing_twist_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &SwingTwistJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(
            a,
            b,
            &def.base,
            SwingTwistJoint::from_def(def).map(|j| JointKind::SwingTwist(Box::new(j))),
        )
    }

    /// Add a D6 (six degree-of-freedom) joint.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_six_dof_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &SixDofJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(
            a,
            b,
            &def.base,
            SixDofJoint::from_def(def).map(|j| JointKind::SixDof(Box::new(j))),
        )
    }

    /// Add a gear joint coupling body A and body B angular velocities.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_gear_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &GearJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(a, b, &def.base, GearJoint::from_def(def).map(JointKind::Gear))
    }

    /// Add a rack-and-pinion joint coupling body A rotation with body B translation.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_rack_and_pinion_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &RackAndPinionJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(
            a,
            b,
            &def.base,
            RackAndPinionJoint::from_def(def).map(JointKind::RackAndPinion),
        )
    }

    /// Add a pulley joint linking body A and body B over two fixed world points.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_pulley_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &PulleyJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(a, b, &def.base, PulleyJoint::from_def(def).map(JointKind::Pulley))
    }

    /// Add a path joint constraining body B along a cubic Hermite spline on body A.
    ///
    /// # Errors
    /// An unknown body, the same body twice, or an invalid def.
    pub fn create_path_joint(
        &mut self,
        a: HarnessBodyId,
        b: HarnessBodyId,
        def: &PathJointDef,
    ) -> Result<JointId, JointError> {
        self.add_joint(
            a,
            b,
            &def.base,
            PathJoint::from_def(def).map(|j| JointKind::Path(Box::new(j))),
        )
    }

    /// Read the current path fraction of a live path joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] if `id` is not a live path joint.
    pub fn path_joint_fraction(&self, id: JointId) -> Result<f32, JointError> {
        match &self.joints.get(id)?.kind {
            JointKind::Path(j) => Ok(j.path_fraction),
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the motor settings and targets of a live path joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] or [`JointError::InvalidDef`].
    pub fn update_path_joint_motor(
        &mut self,
        id: JointId,
        state: MotorState,
        settings: MotorSettings,
        target_velocity: f32,
        target_path_fraction: f32,
        max_friction_force: f32,
    ) -> Result<(), JointError> {
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::Path(j) => j.update_motor(
                state,
                settings,
                target_velocity,
                target_path_fraction,
                max_friction_force,
            ),
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the swing and twist motor operating states on a swing-twist joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] if `id` is not a live swing-twist joint.
    pub fn set_swing_twist_motor_state(
        &mut self,
        id: JointId,
        swing_state: MotorState,
        twist_state: MotorState,
    ) -> Result<(), JointError> {
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::SwingTwist(j) => {
                j.set_motor_states(swing_state, twist_state);
                Ok(())
            }
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the target angular velocity (body B constraint space) on a swing-twist joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] or [`JointError::InvalidDef`] for non-finite values.
    pub fn set_swing_twist_target_angular_velocity(
        &mut self,
        id: JointId,
        velocity: Vec3,
    ) -> Result<(), JointError> {
        if !velocity.is_finite() {
            return Err(JointError::InvalidDef);
        }
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::SwingTwist(j) => {
                j.target_angular_velocity = velocity;
                Ok(())
            }
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the constraint-space target orientation on a swing-twist joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] or [`JointError::InvalidDef`] for a non-unit quaternion.
    pub fn set_swing_twist_target_orientation(
        &mut self,
        id: JointId,
        orientation: Quaternion,
    ) -> Result<(), JointError> {
        if !valid_unit_quaternion(orientation) {
            return Err(JointError::InvalidDef);
        }
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::SwingTwist(j) => {
                j.target_orientation = orientation;
                Ok(())
            }
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the motor operating state for one axis on a D6 joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] if `id` is not a live D6 joint.
    pub fn set_six_dof_motor_state(
        &mut self,
        id: JointId,
        axis: SixDofAxis,
        state: MotorState,
    ) -> Result<(), JointError> {
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::SixDof(j) => {
                j.set_motor_state(axis, state);
                Ok(())
            }
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the target position (frame A constraint space) on a D6 joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] or [`JointError::InvalidDef`] for non-finite values.
    pub fn set_six_dof_target_position(&mut self, id: JointId, position: Vec3) -> Result<(), JointError> {
        if !position.is_finite() {
            return Err(JointError::InvalidDef);
        }
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::SixDof(j) => {
                j.target_position = position;
                Ok(())
            }
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the target linear velocity (frame A constraint space) on a D6 joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] or [`JointError::InvalidDef`] for non-finite values.
    pub fn set_six_dof_target_velocity(&mut self, id: JointId, velocity: Vec3) -> Result<(), JointError> {
        if !velocity.is_finite() {
            return Err(JointError::InvalidDef);
        }
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::SixDof(j) => {
                j.target_velocity = velocity;
                Ok(())
            }
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the target angular velocity (body B constraint space) on a D6 joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] or [`JointError::InvalidDef`] for non-finite values.
    pub fn set_six_dof_target_angular_velocity(
        &mut self,
        id: JointId,
        velocity: Vec3,
    ) -> Result<(), JointError> {
        if !velocity.is_finite() {
            return Err(JointError::InvalidDef);
        }
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::SixDof(j) => {
                j.target_angular_velocity = velocity;
                Ok(())
            }
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update the constraint-space target orientation on a D6 joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] or [`JointError::InvalidDef`] for a non-unit quaternion.
    pub fn set_six_dof_target_orientation(
        &mut self,
        id: JointId,
        orientation: Quaternion,
    ) -> Result<(), JointError> {
        if !valid_unit_quaternion(orientation) {
            return Err(JointError::InvalidDef);
        }
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::SixDof(j) => {
                j.target_orientation = orientation;
                Ok(())
            }
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Set a dynamic body's angular velocity.
    ///
    /// # Errors
    /// [`JointError::InvalidBody`] for an unknown id or a static body.
    pub fn set_angular_velocity(&mut self, id: HarnessBodyId, w: Vec3) -> Result<(), JointError> {
        let b = usize::try_from(id.0)
            .ok()
            .and_then(|i| self.bodies.get_mut(i))
            .filter(|b| b.dynamic)
            .ok_or(JointError::InvalidBody)?;
        b.angular_velocity = w;
        Ok(())
    }

    /// Remove a joint; its id is reused by the next joint created.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn destroy_joint(&mut self, id: JointId) -> Result<(), JointError> {
        self.joints.destroy(&mut self.graph, id)
    }

    /// Enable or disable a joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn set_joint_enabled(&mut self, id: JointId, enabled: bool) -> Result<(), JointError> {
        let j = self.joints.get(id)?;
        let dynamic_a = self.bodies[j.body_a as usize].dynamic;
        let dynamic_b = self.bodies[j.body_b as usize].dynamic;
        self.joints
            .set_enabled(&mut self.graph, id, enabled, dynamic_a, dynamic_b)
    }

    /// The type of a live joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_type(&self, id: JointId) -> Result<JointType, JointError> {
        self.joints.get(id).map(joint_type_of)
    }

    /// The graph color a joint is solved in (23 is the overflow color), or `None` outside the graph.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_color(&self, id: JointId) -> Result<Option<usize>, JointError> {
        self.joints.get(id).map(|j| usize::try_from(j.color).ok())
    }

    /// Advance by `dt` seconds with `math` for the transcendentals.
    pub fn step(&mut self, dt: f32, math: &dyn DetMath) {
        self.step_observed(dt, math, |_, _| {});
    }

    /// Observe integrated substep states before the bias-free relax pass.
    pub(super) fn step_observed(
        &mut self,
        dt: f32,
        math: &dyn DetMath,
        mut observe: impl FnMut(&JointSet, &[BodyState]),
    ) {
        let _span = tracing::trace_span!("joint_harness_step").entered();
        if !(dt > 0.0 && dt.is_finite()) {
            return;
        }
        let _fp = self.mode.enter_step();
        let inv_dt = 1.0 / dt;
        let h = dt / self.substeps as f32;
        let inv_h = self.substeps as f32 * inv_dt;
        let ctx = JointContext {
            h,
            inv_h,
            enable_warm_starting: self.enable_warm_starting,
            math,
        };

        // Solver states for the dynamic bodies, in body id order.
        let mut awake: Vec<usize> = Vec::new();
        let mut joint_bodies = Vec::with_capacity(self.bodies.len());
        for (i, b) in self.bodies.iter().enumerate() {
            let state_index = if b.dynamic {
                awake.push(i);
                (awake.len() - 1) as i32
            } else {
                NULL
            };
            joint_bodies.push(JointBody {
                transform: b.transform,
                center: b.center,
                local_center: b.local_center,
                inv_mass: b.inv_mass,
                inv_inertia_world: b.inv_inertia_world,
                state_index,
            });
        }
        let mut states: Vec<BodyState> = awake
            .iter()
            .map(|&i| BodyState {
                v: self.bodies[i].linear_velocity,
                w: self.bodies[i].angular_velocity,
                ..BodyState::IDENTITY
            })
            .collect();

        let lists = self.joints.color_lists();
        let order = JointSet::stage_order(&lists);
        self.joints.prepare(&order, &joint_bodies, &ctx);

        let max_angular_speed = MAX_ROTATION * inv_dt;
        for _ in 0..self.substeps {
            for (state, &i) in states.iter_mut().zip(&awake) {
                let b = &self.bodies[i];
                let linear_damping = 1.0 / (1.0 + h * b.linear_damping);
                let angular_damping = 1.0 / (1.0 + h * b.angular_damping);
                let dv = Vec3::blend2(h * b.inv_mass, Vec3::ZERO, h * b.gravity_scale, self.gravity);
                state.v = mul_add(dv, linear_damping, state.v);
                state.w = mul_add(Vec3::ZERO, angular_damping, state.w);
            }

            self.joints.warm_start(&order, &mut states);
            self.joints.solve(&order, &mut states, &ctx, true);

            for state in &mut states {
                let v2 = state.v.length_squared();
                if v2 > MAX_LINEAR_SPEED * MAX_LINEAR_SPEED {
                    state.v = clamp_speed(state.v, v2, MAX_LINEAR_SPEED);
                }
                let w2 = state.w.length_squared();
                if w2 > max_angular_speed * max_angular_speed {
                    state.w = clamp_speed(state.w, w2, max_angular_speed);
                }
                state.dp = mul_add(state.dp, h, state.v);
                state.dq = state.dq.integrate(state.w.scale(h));
            }

            observe(&self.joints, &states);
            self.joints.solve(&order, &mut states, &ctx, false);
        }

        for (state, &i) in states.iter().zip(&awake) {
            let b = &mut self.bodies[i];
            b.linear_velocity = state.v;
            b.angular_velocity = state.w;
            b.center += state.dp;
            let q = state.dq.mul_quat(b.transform.q).normalize();
            b.transform.q = q;
            b.transform.p = b.center - q.rotate(b.local_center);
            b.inv_inertia_world = b.inv_inertia_local.rotate_tensor(q.to_matrix());
        }

        self.joints.finish_step();
    }

    /// Threshold events from the last step, in joint id order.
    #[must_use]
    pub fn joint_events(&self) -> &[JointEvent] {
        &self.joints.events
    }

    /// A body's origin and rotation.
    ///
    /// # Errors
    /// [`JointError::InvalidBody`] for an unknown id.
    pub fn transform(&self, id: HarnessBodyId) -> Result<Transform, JointError> {
        self.body(id).map(|b| b.transform)
    }

    /// A body's center-of-mass velocity.
    ///
    /// # Errors
    /// [`JointError::InvalidBody`] for an unknown id.
    pub fn linear_velocity(&self, id: HarnessBodyId) -> Result<Vec3, JointError> {
        self.body(id).map(|b| b.linear_velocity)
    }

    /// A body's angular velocity.
    ///
    /// # Errors
    /// [`JointError::InvalidBody`] for an unknown id.
    pub fn angular_velocity(&self, id: HarnessBodyId) -> Result<Vec3, JointError> {
        self.body(id).map(|b| b.angular_velocity)
    }

    /// Set a dynamic body's linear velocity.
    ///
    /// # Errors
    /// [`JointError::InvalidBody`] for an unknown id or a static body.
    pub fn set_linear_velocity(&mut self, id: HarnessBodyId, v: Vec3) -> Result<(), JointError> {
        let b = usize::try_from(id.0)
            .ok()
            .and_then(|i| self.bodies.get_mut(i))
            .filter(|b| b.dynamic)
            .ok_or(JointError::InvalidBody)?;
        b.linear_velocity = v;
        Ok(())
    }

    /// Both joint frames in world space.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_frames(&self, id: JointId) -> Result<(Transform, Transform), JointError> {
        let j = self.joints.get(id)?;
        let ta = self.bodies[j.body_a as usize].transform;
        let tb = self.bodies[j.body_b as usize].transform;
        let fa = Transform::new(ta.apply(j.local_frame_a.p), ta.q.mul_quat(j.local_frame_a.q));
        let fb = Transform::new(tb.apply(j.local_frame_b.p), tb.q.mul_quat(j.local_frame_b.q));
        Ok((fa, fb))
    }

    /// Frame B's origin minus frame A's origin, in world space.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_separation(&self, id: JointId) -> Result<Vec3, JointError> {
        self.joint_frames(id).map(|(a, b)| b.p - a.p)
    }

    /// Frame B's rotation relative to frame A, on the positive-scalar hemisphere.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_relative_rotation(&self, id: JointId) -> Result<Quaternion, JointError> {
        let (a, b) = self.joint_frames(id)?;
        let q = a.q.inv_mul(b.q);
        Ok(if q.s < 0.0 { super::negate_quat(q) } else { q })
    }

    /// The hinge angle of frame B about frame A's z axis, in `[-π, π]`.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_angle(&self, id: JointId, math: &dyn DetMath) -> Result<f32, JointError> {
        let (a, b) = self.joint_frames(id)?;
        Ok(RevoluteJoint::angle(a.q, b.q, math))
    }

    /// The swing angle (between the two frames' z axes) and the twist angle (about z) of a joint.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_swing_twist(&self, id: JointId, math: &dyn DetMath) -> Result<(f32, f32), JointError> {
        let q = self.joint_relative_rotation(id)?;
        Ok((swing_angle(q, math), twist_angle(q, math)))
    }

    /// The decomposed `(q_swing, q_twist)` about the X twist axis and the signed twist angle in
    /// `[-pi, pi]`, using [`super::part::swing_twist_x`].
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_swing_twist_x(
        &self,
        id: JointId,
        math: &dyn DetMath,
    ) -> Result<(Quaternion, Quaternion, f32), JointError> {
        let q = self.joint_relative_rotation(id)?;
        let (q_swing, q_twist) = swing_twist_x(q);
        Ok((q_swing, q_twist, twist_angle_x(q_twist, math)))
    }

    /// Frame B's origin minus frame A's origin, expressed in frame A's local axes.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_translation_in_frame_a(&self, id: JointId) -> Result<Vec3, JointError> {
        let (a, b) = self.joint_frames(id)?;
        Ok(a.q.inv_rotate(b.p - a.p))
    }

    /// The constraint force and torque magnitudes of a joint after the last step.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_reaction(&self, id: JointId, dt: f32) -> Result<(f32, f32), JointError> {
        let j = self.joints.get(id)?;
        let inv_h = self.substeps as f32 / dt;
        Ok(j.reaction(inv_h))
    }

    /// World-space linear and angular impulses of the last substep, with `axis` the distance
    /// joint direction.
    pub fn joint_reaction_impulses(&self, id: JointId, axis: Vec3) -> Result<(Vec3, Vec3), JointError> {
        Ok(self.joints.get(id)?.reaction_impulses(axis))
    }

    /// World-space angular-motor torque (`N·m`) after the last step. Joints that are not six-dof
    /// report zero. The vector is the three rotation-motor impulses divided by the substep
    /// duration. Limit and lock rows are not included.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_motor_torque(&self, id: JointId, dt: f32) -> Result<Vec3, JointError> {
        let j = self.joints.get(id)?;
        let inv_h = self.substeps as f32 / dt;
        Ok(j.motor_torque(inv_h))
    }
}

impl StateHash for JointHarness {
    /// Hashes the stepped harness state; `mode` is intentionally omitted (matching `World`) so
    /// `Mode::Fast` and `Mode::Strict` runs with identical stepped state hash the same.
    fn hash_into(&self, m: &mut Mix) {
        self.gravity.hash_into(m);
        m.u64(u64::from(self.substeps));
        m.u64(u64::from(self.enable_warm_starting));
        m.u64(self.bodies.len() as u64);
        for b in &self.bodies {
            b.hash_into(m);
        }
        self.graph.hash_into(m);
        self.joints.hash_into(m);
    }
}

impl DetState for JointHarness {
    const STATE_TAG: [u8; 8] = *b"RGJOINT1";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.gravity.save(w);
        w.u32(self.substeps);
        w.bool(self.mode.is_strict());
        w.bool(self.enable_warm_starting);
        w.seq(&self.bodies, |w, b| b.save(w));
        self.graph.save(w);
        self.joints.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let gravity = Vec3::load(r)?;
        let substeps = r.u32()?;
        if substeps == 0 {
            return Err(DetStateError::bad_value("harness substeps"));
        }
        let mode = if r.bool()? { Mode::Strict } else { Mode::Fast };
        let enable_warm_starting = r.bool()?;
        let bodies = r.seq(Body::load)?;
        let graph = ConstraintGraph::load(r)?;
        let joints = JointSet::load(r)?;
        for j in joints.joints.iter().flatten() {
            if j.body_a as usize >= bodies.len() || j.body_b as usize >= bodies.len() {
                return Err(DetStateError::bad_value("joint body out of range"));
            }
        }
        Ok(Self {
            gravity,
            substeps,
            mode,
            enable_warm_starting,
            bodies,
            graph,
            joints,
        })
    }
}
