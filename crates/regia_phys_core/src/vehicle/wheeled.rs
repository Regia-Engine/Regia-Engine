// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Vehicle/WheeledVehicleController.{h,cpp} and VehicleConstraint.{h,cpp} (drivetrain,
// anti-roll bar, and pitch/roll stabilizer only; wheel suspension and friction ellipse are Box3D's
// TireJoint), MIT licence.
//! Wheeled vehicle controller uniting Box3D's [`TireJoint`] suspension/friction ellipse, Jolt's
//! substepped drivetrain and collision testers, and the optional parameterized brush tire curve.

use crate::BodyError;
use crate::body::{BodyDef, BodyType, Filter, ShapeDef};
use crate::constants::{FLT_MAX, PI};
use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::geom::shape::Shape;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::solver::{BodyState, StepContext, SubstepConstraintHook};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::{BodyId, World};

use super::brush::{BrushCurveFn, BrushTireParams, evaluate_brush_curve};
use super::collision_tester::{VehicleCollisionTester, WheelCastSpec, WorldWheelQuery};
use super::drivetrain::{
    ANGULAR_VELOCITY_TO_RPM, AntiRollBarGeometry, PreparedAntiRollRow, VehicleAntiRollBar,
    VehicleDifferentialSettings, VehicleEngine, VehicleEngineSettings, VehicleTransmission,
    VehicleTransmissionSettings, gaussian_elimination,
};
use super::tire::{AxisAlignJoint, TireDriveModulation, TireJoint, TireJointDef};
use super::wagon::{make_wheel_frame, quat_between_unit_vectors, quat_from_axis_angle};

/// Static configuration of one wheel on a [`WheeledVehicle`] or [`super::TrackedVehicle`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelDef {
    /// Suspension mount point in chassis local space (m).
    pub mount: Vec3,
    /// Maximum suspension travel below the mount (m).
    pub suspension_travel: f32,
    /// Unloaded suspension rest length (m).
    pub rest_length: f32,
    /// Wheel outer radius (m).
    pub radius: f32,
    /// Half of the tire contact width (m).
    pub half_width: f32,
    /// Suspension natural frequency (Hz).
    pub hertz: f32,
    /// Rebound (extension) damping ratio.
    pub rebound_damping: f32,
    /// Bump (compression) damping ratio.
    pub bump_damping: f32,
    /// Bump-stop spring frequency (Hz; `0.0` = hard stop).
    pub stop_hertz: f32,
    /// Bump-stop damping ratio.
    pub stop_damping: f32,
    /// Maximum upward suspension force (N).
    pub max_suspension_force: f32,
    /// Lateral friction coefficient (hard friction ellipse semi-axis).
    pub lateral_friction: f32,
    /// Longitudinal friction coefficient (hard friction ellipse semi-axis).
    pub rolling_friction: f32,
    /// Surface friction coefficient at which the configured tire coefficients apply unchanged.
    /// Effective grip is `tire_coefficient * (surface_friction / surface_friction_reference)`.
    /// The default reference is the default material coefficient, `0.6`.
    pub surface_friction_reference: f32,
    /// Rolling resistance coefficient.
    pub rolling_resistance: f32,
    /// Height above the ground contact where horizontal tire forces are applied (m).
    pub force_height: f32,
    /// Wheel rotational moment of inertia about its axle (kg*m^2).
    pub inertia: f32,
    /// Wheel free-spin angular damping factor (1/s).
    pub angular_damping: f32,
    /// Maximum steering angle (rad; `0.0` for non-steered wheels).
    pub max_steer_angle: f32,
    /// Maximum service brake torque on this wheel (N*m).
    pub max_brake_torque: f32,
    /// Maximum handbrake torque on this wheel (N*m).
    pub max_hand_brake_torque: f32,
    /// Collision tester shape used for wheel-ground queries.
    pub tester: VehicleCollisionTester,
}

impl Default for WheelDef {
    fn default() -> Self {
        Self {
            mount: Vec3::ZERO,
            suspension_travel: 0.25,
            rest_length: 0.30,
            radius: 0.35,
            half_width: 0.11,
            hertz: 2.2,
            rebound_damping: 0.85,
            bump_damping: 0.55,
            stop_hertz: 0.0,
            stop_damping: 0.0,
            max_suspension_force: 40_000.0,
            lateral_friction: 1.0,
            rolling_friction: 1.0,
            surface_friction_reference: 0.6,
            rolling_resistance: 0.015,
            force_height: 0.14,
            inertia: 0.9,
            angular_damping: 0.2,
            max_steer_angle: 0.0,
            max_brake_torque: 1500.0,
            max_hand_brake_torque: 0.0,
            tester: VehicleCollisionTester::default(),
        }
    }
}

impl DetState for WheelDef {
    const STATE_TAG: [u8; 8] = *b"WHEELDEF";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        save_vec3(w, self.mount);
        w.f32(self.suspension_travel);
        w.f32(self.rest_length);
        w.f32(self.radius);
        w.f32(self.half_width);
        w.f32(self.hertz);
        w.f32(self.rebound_damping);
        w.f32(self.bump_damping);
        w.f32(self.stop_hertz);
        w.f32(self.stop_damping);
        w.f32(self.max_suspension_force);
        w.f32(self.lateral_friction);
        w.f32(self.rolling_friction);
        w.f32(self.surface_friction_reference);
        w.f32(self.rolling_resistance);
        w.f32(self.force_height);
        w.f32(self.inertia);
        w.f32(self.angular_damping);
        w.f32(self.max_steer_angle);
        w.f32(self.max_brake_torque);
        w.f32(self.max_hand_brake_torque);
        self.tester.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            mount: load_vec3(r)?,
            suspension_travel: r.f32()?,
            rest_length: r.f32()?,
            radius: r.f32()?,
            half_width: r.f32()?,
            hertz: r.f32()?,
            rebound_damping: r.f32()?,
            bump_damping: r.f32()?,
            stop_hertz: r.f32()?,
            stop_damping: r.f32()?,
            max_suspension_force: r.f32()?,
            lateral_friction: r.f32()?,
            rolling_friction: r.f32()?,
            surface_friction_reference: r.f32()?,
            rolling_resistance: r.f32()?,
            force_height: r.f32()?,
            inertia: r.f32()?,
            angular_damping: r.f32()?,
            max_steer_angle: r.f32()?,
            max_brake_torque: r.f32()?,
            max_hand_brake_torque: r.f32()?,
            tester: VehicleCollisionTester::load(r)?,
        })
    }
}

impl StateHash for WheelDef {
    fn hash_into(&self, m: &mut Mix) {
        self.mount.hash_into(m);
        m.f32(self.suspension_travel);
        m.f32(self.rest_length);
        m.f32(self.radius);
        m.f32(self.half_width);
        m.f32(self.hertz);
        m.f32(self.rebound_damping);
        m.f32(self.bump_damping);
        m.f32(self.stop_hertz);
        m.f32(self.stop_damping);
        m.f32(self.max_suspension_force);
        m.f32(self.lateral_friction);
        m.f32(self.rolling_friction);
        m.f32(self.surface_friction_reference);
        m.f32(self.rolling_resistance);
        m.f32(self.force_height);
        m.f32(self.inertia);
        m.f32(self.angular_damping);
        m.f32(self.max_steer_angle);
        m.f32(self.max_brake_torque);
        m.f32(self.max_hand_brake_torque);
        self.tester.hash_into(m);
    }
}

/// Complete deterministic runtime state of one wheel (settings, contact, suspension, spin, forces).
#[derive(Clone, Debug, PartialEq)]
pub struct WheelState {
    /// Static wheel configuration.
    pub def: WheelDef,
    /// Active Box3D tire joint when the wheel is grounded.
    pub tire_joint: Option<TireJoint>,
    /// Ground body currently supporting the wheel.
    pub ground_id: Option<BodyId>,
    /// Whether the wheel currently has ground contact.
    pub grounded: bool,
    /// World-space contact point.
    pub contact_point: Vec3,
    /// World-space contact normal.
    pub contact_normal: Vec3,
    /// Current suspension length clamped to `[0, suspension_travel]` (m).
    pub suspension_length: f32,
    /// Current steering angle (rad; positive turns left).
    pub steer_angle: f32,
    /// Current wheel spin angular velocity (rad/s; positive rolls forward).
    pub angular_velocity: f32,
    /// Visual cumulative rotation angle wrapped to `[0, 2*pi)` (rad).
    pub rotation_angle: f32,
    /// Dimensionless longitudinal slip ratio from the last substep.
    pub longitudinal_slip: f32,
    /// Dimensionless lateral slip `tan(alpha)` from the last substep.
    pub lateral_slip: f32,
    /// Last normal reaction force (N).
    pub normal_force: f32,
    /// Last lateral tire force (N).
    pub lateral_force: f32,
    /// Last longitudinal tire force (N).
    pub rolling_force: f32,
    /// Whether the tire friction ellipse saturated on the last substep.
    pub saturated: bool,
    /// Remaining caliper brake force (N) when the wheel is locked by the brake.
    pub locked_brake_force: f32,
    /// Whether the brake caliper locked the wheel on the last substep.
    pub locked_by_brake: bool,
    /// Last substep longitudinal impulse delivered by the tire joint (N*s).
    pub last_rolling_impulse: f32,
    /// Scratch pre-ground angular velocity used inside a single substep.
    pub(crate) substep_omega_pre: f32,
    /// Scratch per-substep modulation passed to [`TireJoint::solve`].
    pub(crate) substep_modulation: TireDriveModulation,
}

impl WheelState {
    /// Create an airborne wheel at rest from `def`.
    #[must_use]
    pub fn new(def: WheelDef) -> Self {
        Self {
            suspension_length: def.suspension_travel,
            def,
            tire_joint: None,
            ground_id: None,
            grounded: false,
            contact_point: Vec3::ZERO,
            contact_normal: Vec3::Y,
            steer_angle: 0.0,
            angular_velocity: 0.0,
            rotation_angle: 0.0,
            longitudinal_slip: 0.0,
            lateral_slip: 0.0,
            normal_force: 0.0,
            lateral_force: 0.0,
            rolling_force: 0.0,
            saturated: false,
            locked_brake_force: 0.0,
            locked_by_brake: false,
            last_rolling_impulse: 0.0,
            substep_omega_pre: 0.0,
            substep_modulation: TireDriveModulation::default(),
        }
    }

    /// Perform the collision-tester wheel cast against `world` and update/create/remove the
    /// [`TireJoint`].
    pub(crate) fn update_contact(
        &mut self,
        world: &World,
        chassis_id: BodyId,
        category_bits: u64,
        math: &dyn DetMath,
    ) {
        let filter = Filter {
            category_bits,
            mask_bits: !category_bits,
            group_index: 0,
        };
        let chassis_xf = world.transform(chassis_id);
        let wheel_frame_q = make_wheel_frame(self.steer_angle, math);
        let world_wheel_q = chassis_xf.q.mul_quat(wheel_frame_q);
        let up_dir = world_wheel_q.rotate(Vec3::X);
        let axle_dir = world_wheel_q.rotate(Vec3::Z);
        let fwd_dir = up_dir.cross(axle_dir).normalize();
        let spec = WheelCastSpec {
            origin: chassis_xf.apply(self.def.mount),
            direction: -up_dir,
            forward: fwd_dir,
            axle: axle_dir,
            radius: self.def.radius,
            half_width: self.def.half_width,
            max_suspension_length: self.def.suspension_travel,
            filter,
            ignore_body: chassis_id,
        };
        let query = WorldWheelQuery::new(world);
        let hit = self.def.tester.collide(&query, &spec, math);

        let Some(hit) = hit else {
            self.tire_joint = None;
            self.ground_id = None;
            self.grounded = false;
            self.suspension_length = self.def.suspension_travel;
            self.normal_force = 0.0;
            self.lateral_force = 0.0;
            self.rolling_force = 0.0;
            self.saturated = false;
            self.last_rolling_impulse = 0.0;
            return;
        };

        let ground_id = hit.body_id;
        let local_point_a = world.local_point(ground_id, hit.point);
        let rot_a = world.rotation(ground_id);
        self.contact_point = hit.point;
        self.contact_normal = hit.normal;
        self.grounded = true;

        if self.ground_id != Some(ground_id) {
            self.tire_joint = None;
            self.ground_id = Some(ground_id);
        }

        let surface_scale = det_max(hit.friction, 0.0) / det_max(self.def.surface_friction_reference, 1.0e-6);
        let frame_b = Transform::new(self.def.mount, wheel_frame_q);
        let joint = self.tire_joint.get_or_insert_with(|| {
            let mut def = TireJointDef::new(ground_id, chassis_id);
            def.normal = hit.normal;
            TireJoint::from_def(&def, rot_a)
        });
        joint.set_contact(local_point_a, hit.normal, rot_a);
        joint.set_local_frame_b(frame_b);
        joint.radius = self.def.radius;
        joint.half_width = self.def.half_width;
        joint.convex_radius_fraction = match self.def.tester {
            VehicleCollisionTester::Cylinder {
                convex_radius_fraction,
                ..
            } => convex_radius_fraction,
            _ => 1.0,
        };
        joint.rest_length = self.def.rest_length;
        joint.max_length = self.def.suspension_travel;
        joint.hertz = self.def.hertz;
        joint.damping_ratio = self.def.rebound_damping;
        joint.bump_damping_ratio = self.def.bump_damping;
        joint.stop_hertz = self.def.stop_hertz;
        joint.stop_damping_ratio = self.def.stop_damping;
        joint.max_suspension_force = self.def.max_suspension_force;
        joint.lateral_friction = self.def.lateral_friction * surface_scale;
        joint.rolling_friction = self.def.rolling_friction * surface_scale;
        joint.rolling_resistance = self.def.rolling_resistance;
        joint.force_height = self.def.force_height;
    }

    /// Read back suspension length and constraint forces from the solved [`TireJoint`].
    pub(crate) fn read_back_telemetry(&mut self, world: &World) {
        if let Some(j) = self.tire_joint.as_ref() {
            let len = j.suspension_length(world);
            self.suspension_length = det_clamp(len, 0.0, self.def.suspension_travel);
            self.normal_force = j.normal_force();
            self.lateral_force = j.lateral_force();
            self.rolling_force = j.rolling_force();
            self.saturated = j.saturated;
        } else {
            self.suspension_length = self.def.suspension_travel;
            self.normal_force = 0.0;
            self.lateral_force = 0.0;
            self.rolling_force = 0.0;
            self.saturated = false;
        }
    }
}

impl DetState for WheelState {
    const STATE_TAG: [u8; 8] = *b"WHEELSTA";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        self.def.save(w);
        w.bool(self.tire_joint.is_some());
        if let Some(j) = &self.tire_joint {
            j.save(w);
        }
        w.bool(self.ground_id.is_some());
        if let Some(id) = self.ground_id {
            w.i32(id.raw());
        }
        w.bool(self.grounded);
        save_vec3(w, self.contact_point);
        save_vec3(w, self.contact_normal);
        w.f32(self.suspension_length);
        w.f32(self.steer_angle);
        w.f32(self.angular_velocity);
        w.f32(self.rotation_angle);
        w.f32(self.longitudinal_slip);
        w.f32(self.lateral_slip);
        w.f32(self.normal_force);
        w.f32(self.lateral_force);
        w.f32(self.rolling_force);
        w.bool(self.saturated);
        w.f32(self.locked_brake_force);
        w.bool(self.locked_by_brake);
        w.f32(self.last_rolling_impulse);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let def = WheelDef::load(r)?;
        let tire_joint = if r.bool()? {
            Some(TireJoint::load(r)?)
        } else {
            None
        };
        let ground_id = if r.bool()? {
            Some(BodyId::from_raw(r.i32()?))
        } else {
            None
        };
        Ok(Self {
            def,
            tire_joint,
            ground_id,
            grounded: r.bool()?,
            contact_point: load_vec3(r)?,
            contact_normal: load_vec3(r)?,
            suspension_length: r.f32()?,
            steer_angle: r.f32()?,
            angular_velocity: r.f32()?,
            rotation_angle: r.f32()?,
            longitudinal_slip: r.f32()?,
            lateral_slip: r.f32()?,
            normal_force: r.f32()?,
            lateral_force: r.f32()?,
            rolling_force: r.f32()?,
            saturated: r.bool()?,
            locked_brake_force: r.f32()?,
            locked_by_brake: r.bool()?,
            last_rolling_impulse: r.f32()?,
            substep_omega_pre: 0.0,
            substep_modulation: TireDriveModulation::default(),
        })
    }
}

impl StateHash for WheelState {
    fn hash_into(&self, m: &mut Mix) {
        self.def.hash_into(m);
        match &self.tire_joint {
            Some(j) => {
                m.u64(1);
                j.hash_into(m);
            }
            None => m.u64(0),
        }
        match self.ground_id {
            Some(id) => {
                m.u64(1);
                m.u64(i64::from(id.raw()) as u64);
            }
            None => m.u64(0),
        }
        m.u64(u64::from(self.grounded));
        self.contact_point.hash_into(m);
        self.contact_normal.hash_into(m);
        m.f32(self.suspension_length);
        m.f32(self.steer_angle);
        m.f32(self.angular_velocity);
        m.f32(self.rotation_angle);
        m.f32(self.longitudinal_slip);
        m.f32(self.lateral_slip);
        m.f32(self.normal_force);
        m.f32(self.lateral_force);
        m.f32(self.rolling_force);
        m.u64(u64::from(self.saturated));
        m.f32(self.locked_brake_force);
        m.u64(u64::from(self.locked_by_brake));
        m.f32(self.last_rolling_impulse);
    }
}

/// Configuration for creating a [`WheeledVehicle`].
#[derive(Clone, Debug, PartialEq)]
pub struct WheeledVehicleDef {
    /// Dynamic rigid body acting as the vehicle chassis.
    pub chassis_id: BodyId,
    /// Category bits belonging to this vehicle's shapes (excluded from its own wheel casts).
    pub category_bits: u64,
    /// Wheel definitions (cast and solved in ascending index order).
    pub wheels: Vec<WheelDef>,
    /// Engine configuration.
    pub engine: VehicleEngineSettings,
    /// Transmission and clutch configuration.
    pub transmission: VehicleTransmissionSettings,
    /// Differentials linking driven wheel pairs.
    pub differentials: Vec<VehicleDifferentialSettings>,
    /// Center limited-slip ratio between multiple differentials (`f32::MAX` for open center diff).
    pub differential_limited_slip_ratio: f32,
    /// Anti-roll bars coupling left/right suspension travel as S5a soft constraint rows.
    pub anti_roll_bars: Vec<VehicleAntiRollBar>,
    /// Optional brush tire curve layered inside the tire joint's friction ellipse.
    pub brush: BrushTireParams,
    /// Optional soft upright stabilizer torque cap (N*m; `0.0` disables the parallel roll joint).
    pub roll_stabilizer_max_torque: f32,
    /// Soft upright stabilizer frequency (Hz).
    pub roll_stabilizer_hertz: f32,
    /// Soft upright stabilizer damping ratio.
    pub roll_stabilizer_damping: f32,
    /// Whether the substepped drivetrain drives the wheels (`false` leaves pure passive TireJoints
    /// for bit-equality comparisons with standalone tire constraints).
    pub drivetrain_enabled: bool,
}

/// Per-step driver inputs for a [`WheeledVehicle`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WheeledVehicleInput {
    /// Throttle / direction input in `[-1, 1]` (`> 0` forward, `< 0` reverse).
    pub forward: f32,
    /// Steering input in `[-1, 1]` (`> 0` turns right, `< 0` turns left, matching Jolt's `mRightInput`).
    pub right: f32,
    /// Service brake pedal in `[0, 1]`.
    pub brake: f32,
    /// Handbrake input in `[0, 1]`.
    pub hand_brake: f32,
}

/// Complete runtime state of a wheeled vehicle solved inside Soft Step substeps.
#[derive(Clone, Debug)]
pub struct WheeledVehicle {
    /// Chassis rigid body ID.
    pub chassis_id: BodyId,
    /// Category bits skipped by this vehicle's wheel casts.
    pub category_bits: u64,
    /// Whether the substepped drivetrain is active.
    pub drivetrain_enabled: bool,
    /// Per-wheel runtime state (in ascending wheel index order).
    pub wheels: Vec<WheelState>,
    /// Substepped engine state.
    pub engine: VehicleEngine,
    /// Substepped transmission & clutch state.
    pub transmission: VehicleTransmission,
    /// Driven differentials.
    pub differentials: Vec<VehicleDifferentialSettings>,
    /// Center limited-slip ratio across multiple differentials.
    pub differential_limited_slip_ratio: f32,
    /// Anti-roll bars solved as S5a soft constraint rows.
    pub anti_roll_bars: Vec<VehicleAntiRollBar>,
    /// Parameterized brush tire curve settings.
    pub brush: BrushTireParams,
    /// Optional game-supplied deterministic tire curve hook (not serialized; re-attach after load).
    brush_hook: Option<BrushCurveFn>,
    /// Optional soft upright stabilizer torque cap (N*m).
    pub roll_stabilizer_max_torque: f32,
    /// Soft upright stabilizer frequency (Hz).
    pub roll_stabilizer_hertz: f32,
    /// Soft upright stabilizer damping ratio.
    pub roll_stabilizer_damping: f32,
    /// Optional static anchor for the soft parallel roll stabilizer.
    pub roll_anchor_id: Option<BodyId>,
    /// Optional soft parallel roll stabilizer joint.
    pub roll_joint: Option<AxisAlignJoint>,
    /// Previous substep duration `h` (s) used for Jolt's clutch impulse estimate scaling.
    pub previous_substep_h: f32,
}

impl WheeledVehicle {
    /// Construct a wheeled vehicle from `def`.
    #[must_use]
    pub fn new(def: WheeledVehicleDef) -> Self {
        let wheels = def.wheels.into_iter().map(WheelState::new).collect();
        Self {
            chassis_id: def.chassis_id,
            category_bits: def.category_bits,
            drivetrain_enabled: def.drivetrain_enabled,
            wheels,
            engine: VehicleEngine::new(def.engine),
            transmission: VehicleTransmission::new(def.transmission),
            differentials: def.differentials,
            differential_limited_slip_ratio: def.differential_limited_slip_ratio,
            anti_roll_bars: def.anti_roll_bars,
            brush: def.brush,
            brush_hook: None,
            roll_stabilizer_max_torque: def.roll_stabilizer_max_torque,
            roll_stabilizer_hertz: def.roll_stabilizer_hertz,
            roll_stabilizer_damping: def.roll_stabilizer_damping,
            roll_anchor_id: None,
            roll_joint: None,
            previous_substep_h: 0.0,
        }
    }

    /// Attach or clear a custom deterministic tire-curve hook evaluated when `brush.enabled` is `true`.
    pub fn set_brush_hook(&mut self, hook: Option<BrushCurveFn>) {
        self.brush_hook = hook;
    }

    /// Advance the physics world and this vehicle by `dt` seconds.
    pub fn step(&mut self, world: &mut World, input: WheeledVehicleInput, dt: f32, math: &dyn DetMath) {
        step_wheeled_vehicles(world, core::slice::from_mut(self), &[input], dt, math);
    }

    /// Forward speed of the chassis along its local `+X` axis (m/s).
    #[must_use]
    pub fn forward_speed(&self, world: &World) -> f32 {
        let fwd = world.rotation(self.chassis_id).rotate(Vec3::X);
        world.linear_velocity(self.chassis_id).dot(fwd)
    }

    /// Lateral speed of the chassis along its local `+Z` axis (m/s).
    #[must_use]
    pub fn lateral_speed(&self, world: &World) -> f32 {
        let right = world.rotation(self.chassis_id).rotate(Vec3::Z);
        world.linear_velocity(self.chassis_id).dot(right)
    }

    /// Pre-step wheel casts (in ascending wheel index order), steering update, and optional soft
    /// roll stabilizer target update.
    pub(crate) fn pre_step(&mut self, world: &mut World, input: WheeledVehicleInput, math: &dyn DetMath) {
        if input.forward.abs() > 0.0
            || input.brake > 0.0
            || input.hand_brake > 0.0
            || !self.transmission.allow_sleep()
            || !self.engine.allow_sleep()
        {
            world.wake_body(self.chassis_id);
        }

        // Apply steering and run wheel casts strictly in ascending wheel index order.
        let right = det_clamp(input.right, -1.0, 1.0);
        for w in &mut self.wheels {
            w.steer_angle = -right * w.def.max_steer_angle;
            w.update_contact(world, self.chassis_id, self.category_bits, math);
            if !self.drivetrain_enabled {
                let brake_force = (det_clamp(input.brake, 0.0, 1.0) * w.def.max_brake_torque
                    + det_clamp(input.hand_brake, 0.0, 1.0) * w.def.max_hand_brake_torque)
                    / det_max(w.def.radius, 1.0e-3);
                if let Some(j) = w.tire_joint.as_mut() {
                    j.set_brake_force(brake_force);
                }
            }
        }

        let connected_awake = world.is_awake(self.chassis_id)
            || self
                .wheels
                .iter()
                .filter_map(|wheel| wheel.ground_id)
                .any(|id| world.is_awake(id));
        if connected_awake {
            world.wake_body(self.chassis_id);
            for wheel in &self.wheels {
                if let Some(ground) = wheel.ground_id {
                    world.wake_body(ground);
                }
            }
        }

        // A disabled stabilizer must release its cached constraint as well as its torque cap.
        if self.roll_stabilizer_max_torque <= 0.0 {
            self.roll_joint = None;
        }
        if self.roll_stabilizer_max_torque > 0.0 {
            let mut sum_normal = Vec3::ZERO;
            let mut grounded_count = 0usize;
            for w in &self.wheels {
                if w.grounded {
                    sum_normal += w.contact_normal;
                    grounded_count += 1;
                }
            }
            if grounded_count >= 2 {
                let target_up = if sum_normal.length_squared() > 1.0e-8 {
                    sum_normal.normalize()
                } else {
                    Vec3::Y
                };
                let anchor_id = match self.roll_anchor_id {
                    Some(id) => id,
                    None => {
                        let mut sdef = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1));
                        sdef.is_sensor = true;
                        sdef.filter = Filter {
                            category_bits: 0,
                            mask_bits: 0,
                            group_index: 0,
                        };
                        let id = world
                            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, sdef))
                            .unwrap_or(self.chassis_id);
                        self.roll_anchor_id = Some(id);
                        id
                    }
                };
                if anchor_id != self.chassis_id {
                    match self.roll_joint.as_mut() {
                        Some(j) => {
                            j.hertz = self.roll_stabilizer_hertz;
                            j.damping_ratio = self.roll_stabilizer_damping;
                            j.max_torque = self.roll_stabilizer_max_torque;
                            j.local_frame_a =
                                Transform::new(Vec3::ZERO, quat_between_unit_vectors(Vec3::Z, target_up));
                        }
                        None => {
                            self.roll_joint = Some(AxisAlignJoint::new(
                                anchor_id,
                                self.chassis_id,
                                Transform::new(Vec3::ZERO, quat_between_unit_vectors(Vec3::Z, target_up)),
                                Transform::new(
                                    world.local_center(self.chassis_id),
                                    quat_from_axis_angle(Vec3::X, -0.5 * PI, math),
                                ),
                                self.roll_stabilizer_hertz,
                                self.roll_stabilizer_damping,
                                self.roll_stabilizer_max_torque,
                            ));
                        }
                    }
                }
            } else {
                self.roll_joint = None;
            }
        }
    }

    /// Substep-rate Jolt drivetrain update + brush curve evaluation.
    pub(crate) fn substep_drivetrain(
        &mut self,
        states: &[BodyState],
        input: WheeledVehicleInput,
        h: f32,
        math: &dyn DetMath,
    ) {
        if !self.drivetrain_enabled {
            for w in &mut self.wheels {
                if self.brush.enabled {
                    let (v_long, v_lat) = w
                        .tire_joint
                        .as_ref()
                        .map_or((0.0, 0.0), |j| j.contact_velocity(states));
                    let sample = evaluate_brush_curve(
                        &self.brush,
                        v_long,
                        v_lat,
                        w.angular_velocity * w.def.radius,
                        self.brush_hook,
                        math,
                    );
                    w.longitudinal_slip = sample.longitudinal_slip;
                    w.lateral_slip = sample.lateral_slip;
                    w.substep_modulation = TireDriveModulation {
                        drive_active: false,
                        brush_active: true,
                        lateral_scale: sample.lateral_scale,
                        rolling_scale: sample.rolling_scale,
                        ..TireDriveModulation::default()
                    };
                } else {
                    w.substep_modulation = TireDriveModulation::default();
                }
            }
            return;
        }

        let forward_raw = det_clamp(input.forward, -1.0, 1.0);
        let brake_input = det_clamp(input.brake, 0.0, 1.0);
        let hand_brake_input = det_clamp(input.hand_brake, 0.0, 1.0);
        let old_engine_rpm = self.engine.current_rpm;

        // Wheel angular damping and live contact slip measurement.
        for w in &mut self.wheels {
            w.angular_velocity *= det_max(0.0, 1.0 - w.def.angular_damping * h);
            if let Some(j) = w.tire_joint.as_ref() {
                let (v_long, v_lat) = j.contact_velocity(states);
                let v_ref = det_max(v_long.abs(), det_max(self.brush.min_speed, 0.5));
                w.longitudinal_slip = (w.angular_velocity * w.def.radius - v_long) / v_ref;
                w.lateral_slip = -v_lat / v_ref;
            } else {
                w.longitudinal_slip = 0.0;
                w.lateral_slip = 0.0;
            }
        }

        let mut forward_input = forward_raw.abs();
        if self.transmission.settings.mode == super::drivetrain::TransmissionMode::Auto {
            forward_input *= self.transmission.clutch_friction;
        }
        self.engine.apply_damping(h);
        let engine_torque = self.engine.get_torque(forward_input);

        // Collect driven differentials (Jolt WheeledVehicleController::PostCollide).
        struct DrivenDiff {
            diff_idx: usize,
            avg_omega: f32,
            torque_ratio: f32,
            temp_factor: f32,
        }
        let mut driven_diffs: Vec<DrivenDiff> = Vec::with_capacity(self.differentials.len());
        let mut diff_omega_min = FLT_MAX;
        let mut diff_omega_max = 0.0f32;
        for (di, d) in self.differentials.iter().enumerate() {
            let mut avg_omega = 0.0f32;
            let mut denom = 0usize;
            for opt in [d.left_wheel, d.right_wheel] {
                if let Some(idx) = opt
                    && idx < self.wheels.len()
                {
                    avg_omega += self.wheels[idx].angular_velocity;
                    denom += 1;
                }
            }
            if denom > 0 {
                avg_omega = (avg_omega * d.differential_ratio / denom as f32).abs();
                driven_diffs.push(DrivenDiff {
                    diff_idx: di,
                    avg_omega,
                    torque_ratio: d.engine_torque_ratio,
                    temp_factor: 0.0,
                });
                diff_omega_min = det_min(diff_omega_min, avg_omega);
                diff_omega_max = det_max(diff_omega_max, avg_omega);
            }
        }

        if self.differential_limited_slip_ratio < FLT_MAX
            && self.differential_limited_slip_ratio > 1.0
            && diff_omega_max > diff_omega_min
        {
            let mut sum_factor = 0.0f32;
            let span = diff_omega_max - diff_omega_min;
            for dd in &mut driven_diffs {
                dd.temp_factor = (diff_omega_max - dd.avg_omega) / span;
                sum_factor += dd.temp_factor;
            }
            if sum_factor > 0.0 {
                for dd in &mut driven_diffs {
                    dd.temp_factor /= sum_factor;
                }
            }
            let min_o = det_max(1.0e-3, diff_omega_min);
            let max_o = det_max(1.0e-3, diff_omega_max);
            let alpha = det_min(
                (max_o / min_o - 1.0) / (self.differential_limited_slip_ratio - 1.0),
                1.0,
            );
            let one_min = 1.0 - alpha;
            for dd in &mut driven_diffs {
                dd.torque_ratio = one_min * dd.torque_ratio + alpha * dd.temp_factor;
            }
        }

        struct DrivenWheel {
            wheel_idx: usize,
            clutch_to_wheel_ratio: f32,
            clutch_to_wheel_torque_ratio: f32,
            estimated_angular_impulse: f32,
        }
        let mut driven_wheels: Vec<DrivenWheel> = Vec::with_capacity(self.wheels.len());
        let transmission_ratio = self.transmission.current_ratio();
        for dd in &driven_diffs {
            let d = self.differentials[dd.diff_idx];
            let ctw_ratio = transmission_ratio * d.differential_ratio;
            match (d.left_wheel, d.right_wheel) {
                (Some(li), Some(ri)) if li < self.wheels.len() && ri < self.wheels.len() => {
                    let (rl, rr) = d.calculate_torque_ratio(
                        self.wheels[li].angular_velocity,
                        self.wheels[ri].angular_velocity,
                    );
                    driven_wheels.push(DrivenWheel {
                        wheel_idx: li,
                        clutch_to_wheel_ratio: ctw_ratio,
                        clutch_to_wheel_torque_ratio: dd.torque_ratio * rl,
                        estimated_angular_impulse: 0.0,
                    });
                    driven_wheels.push(DrivenWheel {
                        wheel_idx: ri,
                        clutch_to_wheel_ratio: ctw_ratio,
                        clutch_to_wheel_torque_ratio: dd.torque_ratio * rr,
                        estimated_angular_impulse: 0.0,
                    });
                }
                (Some(li), _) if li < self.wheels.len() => {
                    driven_wheels.push(DrivenWheel {
                        wheel_idx: li,
                        clutch_to_wheel_ratio: ctw_ratio,
                        clutch_to_wheel_torque_ratio: dd.torque_ratio,
                        estimated_angular_impulse: 0.0,
                    });
                }
                (_, Some(ri)) if ri < self.wheels.len() => {
                    driven_wheels.push(DrivenWheel {
                        wheel_idx: ri,
                        clutch_to_wheel_ratio: ctw_ratio,
                        clutch_to_wheel_torque_ratio: dd.torque_ratio,
                        estimated_angular_impulse: 0.0,
                    });
                }
                _ => {}
            }
        }

        let mut solved = false;
        if !driven_wheels.is_empty() {
            let nw = driven_wheels.len();
            let n = nw + 1;
            let engine_row = nw;
            let mut mat_a = vec![0.0f32; n * n];
            let mut vec_b = vec![0.0f32; n];
            let nw_f = nw as f32;
            let w_engine = self.engine.angular_velocity();
            let clutch_strength = if transmission_ratio != 0.0 {
                self.transmission.clutch_friction * self.transmission.settings.clutch_strength
            } else {
                0.0
            };
            let h_div_ie = h / det_max(self.engine.settings.inertia, 1.0e-4);
            let impulse_scale = if self.previous_substep_h > 0.0 {
                h / self.previous_substep_h
            } else {
                0.0
            };

            for i in 0..nw {
                let wi = driven_wheels[i].wheel_idx;
                let inertia = det_max(self.wheels[wi].def.inertia, 1.0e-4);
                let s_r = clutch_strength * driven_wheels[i].clutch_to_wheel_ratio;
                let h_s_r_f_div_iw = h * s_r * driven_wheels[i].clutch_to_wheel_torque_ratio / inertia;

                for j in 0..nw {
                    mat_a[i * n + j] = h_s_r_f_div_iw * driven_wheels[j].clutch_to_wheel_ratio / nw_f;
                }
                mat_a[i * n + i] += 1.0;
                mat_a[i * n + engine_row] = -h_s_r_f_div_iw;

                let mut h_tw = 0.0f32;
                let brake_torque = brake_input * self.wheels[wi].def.max_brake_torque
                    + hand_brake_input * self.wheels[wi].def.max_hand_brake_torque;
                if brake_torque > 0.0 {
                    let sign = if self.wheels[wi].angular_velocity != 0.0 {
                        sign_nonzero(self.wheels[wi].angular_velocity)
                    } else {
                        sign_nonzero(transmission_ratio)
                    };
                    h_tw = sign * h * brake_torque;
                }
                if self.wheels[wi].grounded {
                    h_tw += impulse_scale * self.wheels[wi].last_rolling_impulse * self.wheels[wi].def.radius;
                }
                driven_wheels[i].estimated_angular_impulse = h_tw;
                vec_b[i] = self.wheels[wi].angular_velocity - h_tw / inertia;
                mat_a[engine_row * n + i] = -h_div_ie * s_r / nw_f;
            }

            mat_a[engine_row * n + engine_row] = 1.0 + h_div_ie * clutch_strength;
            vec_b[engine_row] = w_engine + h_div_ie * engine_torque;

            if gaussian_elimination(n, &mut mat_a, &mut vec_b) {
                for (i, dw) in driven_wheels.iter().enumerate() {
                    let wi = dw.wheel_idx;
                    let inertia = det_max(self.wheels[wi].def.inertia, 1.0e-4);
                    self.wheels[wi].angular_velocity = vec_b[i] + dw.estimated_angular_impulse / inertia;
                }
                self.engine
                    .set_current_rpm(vec_b[engine_row] * ANGULAR_VELOCITY_TO_RPM);
                solved = true;
            }
        }

        if !solved {
            self.engine.apply_torque(engine_torque, h);
        }

        let mut wheels_slipping = false;
        for dw in &driven_wheels {
            let w = &self.wheels[dw.wheel_idx];
            if dw.clutch_to_wheel_torque_ratio > 0.0 && (!w.grounded || w.longitudinal_slip.abs() > 0.15) {
                wheels_slipping = true;
            }
        }
        let can_shift_up = !wheels_slipping && self.engine.current_rpm >= old_engine_rpm;
        self.transmission
            .update(h, self.engine.current_rpm, forward_raw, can_shift_up);

        // Apply service brake, handbrake, rolling resistance torque, and brush curve per wheel.
        for w in &mut self.wheels {
            let radius = det_max(w.def.radius, 1.0e-3);
            let inertia = det_max(w.def.inertia, 1.0e-4);

            // Rolling resistance acts as a gentle braking torque opposing wheel spin when grounded.
            let rr_torque = if let Some(j) = w.tire_joint.as_ref() {
                w.def.rolling_resistance * det_max(j.normal_force(), 0.0) * radius
            } else {
                0.0
            };
            let caliper_torque =
                brake_input * w.def.max_brake_torque + hand_brake_input * w.def.max_hand_brake_torque;
            let total_brake_torque = caliper_torque + rr_torque;

            if total_brake_torque > 0.0 {
                let lock_torque = w.angular_velocity.abs() * inertia / h;
                if total_brake_torque >= lock_torque {
                    w.angular_velocity = 0.0;
                    w.locked_by_brake = caliper_torque > 0.0 || w.angular_velocity == 0.0;
                    let remaining_caliper = det_max(caliper_torque - lock_torque, 0.0);
                    w.locked_brake_force = remaining_caliper / radius;
                    // When stationary with brake applied, give TireJoint the full caliper brake
                    // force so parked cars hold slopes cleanly without creep.
                    if caliper_torque > 0.0 && lock_torque < 1.0e-2 * caliper_torque {
                        w.locked_brake_force = caliper_torque / radius;
                    }
                } else {
                    w.angular_velocity -= sign_nonzero(w.angular_velocity) * total_brake_torque * h / inertia;
                    w.locked_by_brake = false;
                    w.locked_brake_force = 0.0;
                }
            } else {
                w.locked_by_brake = false;
                w.locked_brake_force = 0.0;
            }

            // If a driven wheel is under positive throttle while service brake is off, never lock it.
            if brake_input == 0.0 && hand_brake_input == 0.0 {
                w.locked_by_brake = false;
                w.locked_brake_force = 0.0;
            }

            w.substep_omega_pre = w.angular_velocity;
            if let Some(j) = w.tire_joint.as_mut() {
                j.set_brake_force(w.locked_brake_force);
            }

            let (brush_active, lateral_scale, rolling_scale) = if self.brush.enabled {
                let (v_long, v_lat) = w
                    .tire_joint
                    .as_ref()
                    .map_or((0.0, 0.0), |j| j.contact_velocity(states));
                let sample = evaluate_brush_curve(
                    &self.brush,
                    v_long,
                    v_lat,
                    w.angular_velocity * radius,
                    self.brush_hook,
                    math,
                );
                w.longitudinal_slip = sample.longitudinal_slip;
                w.lateral_slip = sample.lateral_slip;
                (true, sample.lateral_scale, sample.rolling_scale)
            } else {
                (false, 1.0, 1.0)
            };

            w.substep_modulation = TireDriveModulation {
                drive_active: true,
                locked_brake: w.locked_by_brake,
                target_rolling_velocity: w.angular_velocity * radius,
                inv_wheel_inertia_term: if w.locked_by_brake {
                    0.0
                } else {
                    (radius * radius) / inertia
                },
                max_drive_impulse: FLT_MAX,
                brush_active,
                lateral_scale,
                rolling_scale,
            };
        }
        self.previous_substep_h = h;
    }

    /// Apply Newton's 3rd law wheel-spin reaction after the substep relax pass and advance visual
    /// rotation angles.
    pub(crate) fn post_substep_wheel_reaction(&mut self, h: f32) {
        let two_pi = 2.0 * PI;
        for w in &mut self.wheels {
            if let Some(j) = w.tire_joint.as_ref() {
                let imp = j.rolling_impulse();
                w.last_rolling_impulse = imp;
                if self.drivetrain_enabled {
                    if w.locked_by_brake {
                        w.angular_velocity = 0.0;
                    } else {
                        let inertia = det_max(w.def.inertia, 1.0e-4);
                        w.angular_velocity = w.substep_omega_pre - (imp * w.def.radius) / inertia;
                    }
                }
            } else {
                w.last_rolling_impulse = 0.0;
            }
            let mut a = w.rotation_angle + w.angular_velocity * h;
            if a.is_finite() {
                a -= two_pi * (a / two_pi).trunc();
                if a < 0.0 {
                    a += two_pi;
                }
                w.rotation_angle = a;
            }
        }
    }
}

impl DetState for WheeledVehicle {
    const STATE_TAG: [u8; 8] = *b"WHLVEHIC";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        w.i32(self.chassis_id.raw());
        w.u64(self.category_bits);
        w.bool(self.drivetrain_enabled);
        w.u32(self.wheels.len() as u32);
        for wh in &self.wheels {
            wh.save(w);
        }
        self.engine.save(w);
        self.transmission.save(w);
        w.u32(self.differentials.len() as u32);
        for d in &self.differentials {
            d.save(w);
        }
        w.f32(self.differential_limited_slip_ratio);
        w.u32(self.anti_roll_bars.len() as u32);
        for arb in &self.anti_roll_bars {
            arb.save(w);
        }
        self.brush.save(w);
        w.f32(self.roll_stabilizer_max_torque);
        w.f32(self.roll_stabilizer_hertz);
        w.f32(self.roll_stabilizer_damping);
        w.bool(self.roll_anchor_id.is_some());
        if let Some(id) = self.roll_anchor_id {
            w.i32(id.raw());
        }
        w.bool(self.roll_joint.is_some());
        if let Some(j) = &self.roll_joint {
            j.save(w);
        }
        w.f32(self.previous_substep_h);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let chassis_id = BodyId::from_raw(r.i32()?);
        let category_bits = r.u64()?;
        let drivetrain_enabled = r.bool()?;
        let wlen = r.u32()? as usize;
        let mut wheels = Vec::with_capacity(wlen.min(64));
        for _ in 0..wlen {
            wheels.push(WheelState::load(r)?);
        }
        let engine = VehicleEngine::load(r)?;
        let transmission = VehicleTransmission::load(r)?;
        let dlen = r.u32()? as usize;
        let mut differentials = Vec::with_capacity(dlen.min(16));
        for _ in 0..dlen {
            differentials.push(VehicleDifferentialSettings::load(r)?);
        }
        let differential_limited_slip_ratio = r.f32()?;
        let alen = r.u32()? as usize;
        let mut anti_roll_bars = Vec::with_capacity(alen.min(16));
        for _ in 0..alen {
            anti_roll_bars.push(VehicleAntiRollBar::load(r)?);
        }
        let brush = BrushTireParams::load(r)?;
        let roll_stabilizer_max_torque = r.f32()?;
        let roll_stabilizer_hertz = r.f32()?;
        let roll_stabilizer_damping = r.f32()?;
        let roll_anchor_id = if r.bool()? {
            Some(BodyId::from_raw(r.i32()?))
        } else {
            None
        };
        let roll_joint = if r.bool()? {
            Some(AxisAlignJoint::load(r)?)
        } else {
            None
        };
        let previous_substep_h = r.f32()?;
        Ok(Self {
            chassis_id,
            category_bits,
            drivetrain_enabled,
            wheels,
            engine,
            transmission,
            differentials,
            differential_limited_slip_ratio,
            anti_roll_bars,
            brush,
            brush_hook: None,
            roll_stabilizer_max_torque,
            roll_stabilizer_hertz,
            roll_stabilizer_damping,
            roll_anchor_id,
            roll_joint,
            previous_substep_h,
        })
    }
}

impl StateHash for WheeledVehicle {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.chassis_id.raw()) as u64);
        m.u64(self.category_bits);
        m.u64(u64::from(self.drivetrain_enabled));
        m.u64(self.wheels.len() as u64);
        for wh in &self.wheels {
            wh.hash_into(m);
        }
        self.engine.hash_into(m);
        self.transmission.hash_into(m);
        m.u64(self.differentials.len() as u64);
        for d in &self.differentials {
            d.hash_into(m);
        }
        m.f32(self.differential_limited_slip_ratio);
        m.u64(self.anti_roll_bars.len() as u64);
        for arb in &self.anti_roll_bars {
            arb.hash_into(m);
        }
        self.brush.hash_into(m);
        m.f32(self.roll_stabilizer_max_torque);
        m.f32(self.roll_stabilizer_hertz);
        m.f32(self.roll_stabilizer_damping);
        match self.roll_anchor_id {
            Some(id) => {
                m.u64(1);
                m.u64(i64::from(id.raw()) as u64);
            }
            None => m.u64(0),
        }
        match &self.roll_joint {
            Some(j) => {
                m.u64(1);
                j.hash_into(m);
            }
            None => m.u64(0),
        }
        m.f32(self.previous_substep_h);
    }
}

struct WheeledBatchHook<'a> {
    vehicles: &'a mut [WheeledVehicle],
    inputs: &'a [WheeledVehicleInput],
    prepared_arbs: Vec<Vec<PreparedAntiRollRow>>,
    math: &'a dyn DetMath,
}

impl SubstepConstraintHook for WheeledBatchHook<'_> {
    fn prepare(&mut self, world: &World, ctx: &StepContext) {
        self.prepared_arbs.clear();
        self.prepared_arbs.reserve(self.vehicles.len());
        for v in self.vehicles.iter_mut() {
            for w in &mut v.wheels {
                if let Some(j) = w.tire_joint.as_mut() {
                    j.prepare(world, ctx);
                }
            }
            let mut rows = Vec::with_capacity(v.anti_roll_bars.len());
            for bar in &mut v.anti_roll_bars {
                let valid = bar.left_wheel < v.wheels.len() && bar.right_wheel < v.wheels.len();
                let row = if valid {
                    let wl = &v.wheels[bar.left_wheel];
                    let wr = &v.wheels[bar.right_wheel];
                    let both = wl.grounded && wr.grounded;
                    let ml = world.world_point(v.chassis_id, wl.def.mount);
                    let mr = world.world_point(v.chassis_id, wr.def.mount);
                    let sl = wl
                        .tire_joint
                        .as_ref()
                        .map_or(wl.def.suspension_travel, |j| j.suspension_length(world));
                    let sr = wr
                        .tire_joint
                        .as_ref()
                        .map_or(wr.def.suspension_travel, |j| j.suspension_length(world));
                    PreparedAntiRollRow::prepare(
                        bar,
                        world,
                        AntiRollBarGeometry {
                            chassis_id: v.chassis_id,
                            mount_left_world: ml,
                            mount_right_world: mr,
                            susp_left: sl,
                            susp_right: sr,
                            both_grounded: both,
                            left_ground: wl.ground_id,
                            right_ground: wr.ground_id,
                        },
                        ctx,
                    )
                } else {
                    bar.impulse = 0.0;
                    PreparedAntiRollRow::default()
                };
                rows.push(row);
            }
            self.prepared_arbs.push(rows);
            if let Some(r) = v.roll_joint.as_mut() {
                r.prepare(world, ctx);
            }
        }
    }

    fn warm_start(&mut self, _world: &World, states: &mut [BodyState]) {
        for (vi, v) in self.vehicles.iter().enumerate() {
            for w in &v.wheels {
                if let Some(j) = w.tire_joint.as_ref() {
                    j.warm_start(states);
                }
            }
            if let Some(rows) = self.prepared_arbs.get(vi) {
                for (bar, row) in v.anti_roll_bars.iter().zip(rows.iter()) {
                    row.warm_start(bar, states);
                }
            }
            if let Some(r) = v.roll_joint.as_ref() {
                r.warm_start(states);
            }
        }
    }

    fn pre_solve_substep(&mut self, _world: &World, states: &mut [BodyState], ctx: &StepContext) {
        for (vi, v) in self.vehicles.iter_mut().enumerate() {
            let input = self.inputs.get(vi).copied().unwrap_or_default();
            v.substep_drivetrain(states, input, ctx.h, self.math);
        }
    }

    fn solve(&mut self, _world: &World, states: &mut [BodyState], ctx: &StepContext, use_bias: bool) {
        for (vi, v) in self.vehicles.iter_mut().enumerate() {
            for w in &mut v.wheels {
                let modulation = w.substep_modulation;
                if let Some(j) = w.tire_joint.as_mut() {
                    j.solve(states, ctx, use_bias, modulation);
                }
            }
            if let Some(rows) = self.prepared_arbs.get(vi) {
                for (bar, row) in v.anti_roll_bars.iter_mut().zip(rows.iter()) {
                    row.solve(bar, states, use_bias);
                }
            }
            if let Some(r) = v.roll_joint.as_mut() {
                r.solve(states, ctx, use_bias);
            }
        }
    }

    fn post_solve_substep(&mut self, _world: &World, _states: &mut [BodyState], ctx: &StepContext) {
        for v in self.vehicles.iter_mut() {
            v.post_substep_wheel_reaction(ctx.h);
        }
    }
}

/// Step `world` together with a slice of [`WheeledVehicle`]s inside the Soft Step substeps.
///
/// Wheel casts execute strictly in ascending vehicle and wheel index order.
pub fn step_wheeled_vehicles(
    world: &mut World,
    vehicles: &mut [WheeledVehicle],
    inputs: &[WheeledVehicleInput],
    dt: f32,
    math: &dyn DetMath,
) {
    let _span = tracing::trace_span!("phys_core.step_wheeled_vehicles", count = vehicles.len()).entered();
    for (vi, v) in vehicles.iter_mut().enumerate() {
        let input = inputs.get(vi).copied().unwrap_or_default();
        v.pre_step(world, input, math);
    }
    let contact_pairs: Vec<_> = vehicles
        .iter()
        .flat_map(|vehicle| {
            vehicle
                .wheels
                .iter()
                .filter_map(|wheel| wheel.ground_id.map(|ground| (vehicle.chassis_id, ground)))
        })
        .collect();
    super::wake_connected_contacts(world, &contact_pairs);
    let mut hook = WheeledBatchHook {
        vehicles,
        inputs,
        prepared_arbs: Vec::new(),
        math,
    };
    world.step_with_hook(dt, &mut hook);
    for v in hook.vehicles.iter_mut() {
        for w in &mut v.wheels {
            w.read_back_telemetry(world);
        }
    }
}

/// Spawn Regia's default four-wheel sample passenger car into `world` at `(position, rotation)`.
///
/// All feel parameters live on the returned [`WheeledVehicle`] (and its [`WheelDef`], engine,
/// transmission, differential, anti-roll bar, and [`BrushTireParams`] structs) so games can tune
/// them freely.
pub fn spawn_sample_car(
    world: &mut World,
    position: Vec3,
    rotation: Quaternion,
    category_bits: u64,
    brush_enabled: bool,
) -> Result<WheeledVehicle, BodyError> {
    let half_extents = Vec3::new(2.15, 0.36, 0.90);
    let volume = 8.0 * half_extents.x * half_extents.y * half_extents.z;
    let target_mass = 1350.0f32;
    let mut sdef = ShapeDef::new(Shape::cuboid(half_extents.x, half_extents.y, half_extents.z));
    sdef.density = target_mass / volume;
    sdef.filter = Filter {
        category_bits,
        mask_bits: u64::MAX,
        group_index: 0,
    };
    let mut bdef = BodyDef::new(BodyType::Dynamic, position, sdef);
    bdef.rotation = rotation.normalize();
    let chassis_id = world.create_body(&bdef)?;

    // Lower the center of mass slightly below geometric center for realistic passenger-car roll
    // stability.
    let mut md =
        Shape::cuboid(half_extents.x, half_extents.y, half_extents.z).mass_data(target_mass / volume);
    md.center = Vec3::new(0.0, -0.14, 0.0);
    world.set_mass_data(chassis_id, md);

    let make_wheel = |mount: Vec3, steered: bool, hand_braked: bool| WheelDef {
        mount,
        suspension_travel: 0.26,
        rest_length: 0.31,
        radius: 0.35,
        half_width: 0.11,
        hertz: 2.2,
        rebound_damping: 0.85,
        bump_damping: 0.55,
        stop_hertz: 0.0,
        stop_damping: 0.0,
        max_suspension_force: 45_000.0,
        lateral_friction: 1.05,
        rolling_friction: 1.05,
        surface_friction_reference: 0.6,
        rolling_resistance: 0.015,
        force_height: 0.14,
        inertia: 0.9,
        angular_damping: 0.15,
        max_steer_angle: if steered { 0.52 } else { 0.0 },
        max_brake_torque: if steered { 2200.0 } else { 1500.0 },
        max_hand_brake_torque: if hand_braked { 4500.0 } else { 0.0 },
        tester: VehicleCollisionTester::default(),
    };

    // Wheel order: 0 = front-left, 1 = front-right, 2 = rear-left, 3 = rear-right.
    let wheels = vec![
        make_wheel(Vec3::new(1.38, -0.08, -0.82), true, false),
        make_wheel(Vec3::new(1.38, -0.08, 0.82), true, false),
        make_wheel(Vec3::new(-1.38, -0.08, -0.82), false, true),
        make_wheel(Vec3::new(-1.38, -0.08, 0.82), false, true),
    ];

    let engine = VehicleEngineSettings {
        max_torque: 420.0,
        min_rpm: 900.0,
        max_rpm: 6500.0,
        inertia: 0.45,
        angular_damping: 0.25,
        ..VehicleEngineSettings::default()
    };
    let transmission = VehicleTransmissionSettings {
        gear_ratios: vec![3.10, 2.05, 1.45, 1.08, 0.82],
        reverse_gear_ratios: vec![-3.10],
        switch_time: 0.18,
        clutch_release_time: 0.15,
        switch_latency: 0.35,
        shift_up_rpm: 5600.0,
        shift_down_rpm: 2100.0,
        clutch_strength: 16.0,
        ..VehicleTransmissionSettings::default()
    };
    // Rear-wheel drive with limited-slip differential by default.
    let differentials = vec![VehicleDifferentialSettings {
        left_wheel: Some(2),
        right_wheel: Some(3),
        differential_ratio: 3.42,
        left_right_split: 0.5,
        limited_slip_ratio: 1.4,
        engine_torque_ratio: 1.0,
    }];
    let anti_roll_bars = vec![
        VehicleAntiRollBar::new(0, 1, 14_000.0),
        VehicleAntiRollBar::new(2, 3, 12_000.0),
    ];
    let brush = if brush_enabled {
        BrushTireParams::passenger_road()
    } else {
        BrushTireParams::default()
    };

    Ok(WheeledVehicle::new(WheeledVehicleDef {
        chassis_id,
        category_bits,
        wheels,
        engine,
        transmission,
        differentials,
        differential_limited_slip_ratio: 1.4,
        anti_roll_bars,
        brush,
        roll_stabilizer_max_torque: 0.0,
        roll_stabilizer_hertz: 2.0,
        roll_stabilizer_damping: 1.0,
        drivetrain_enabled: true,
    }))
}

#[inline]
fn sign_nonzero(x: f32) -> f32 {
    if x < 0.0 { -1.0 } else { 1.0 }
}

fn save_vec3(w: &mut DetWriter, v: Vec3) {
    w.f32(v.x);
    w.f32(v.y);
    w.f32(v.z);
}

fn load_vec3(r: &mut DetReader<'_>) -> Result<Vec3, DetStateError> {
    Ok(Vec3::new(r.f32()?, r.f32()?, r.f32()?))
}
