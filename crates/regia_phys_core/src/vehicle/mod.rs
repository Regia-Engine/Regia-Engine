// SPDX-License-Identifier: MPL-2.0
//! Wheeled and tracked vehicles as solver-substepped constraints (ADR-14303).
//!
//! One wheel-and-suspension model powers every vehicle: Box3D's [`tire::TireJoint`] (suspension
//! spring with separate rebound and bump damping, bump stop, friction ellipse, rolling resistance,
//! braking, and tire-force height), fed by Jolt-style wheel collision testers
//! ([`collision_tester::VehicleCollisionTester`]: ray, sphere, and cylinder casts in ascending
//! wheel index order).

pub mod brush;
pub mod collision_tester;
pub mod drivetrain;
pub mod tire;
pub mod tracked;
pub mod wagon;
pub mod wheeled;

pub use brush::{BrushCurveFn, BrushCurveSample, BrushTireParams, default_brush_curve, evaluate_brush_curve};
pub use collision_tester::{
    VehicleCollisionTester, WHEEL_RING_COUNT, WheelCastFilter, WheelCastHit, WheelCastQuery, WheelCastSpec,
    WorldWheelQuery,
};
pub use drivetrain::{
    ANGULAR_VELOCITY_TO_RPM, LinearCurve, TrackSide, TransmissionMode, VehicleAntiRollBar,
    VehicleDifferentialSettings, VehicleEngine, VehicleEngineSettings, VehicleTrack, VehicleTrackSettings,
    VehicleTransmission, VehicleTransmissionSettings, gaussian_elimination,
};
pub use tire::{
    AxisAlignJoint, MotionLockJoint, TIRE_MIN_COSINE, TireDriveModulation, TireJoint, TireJointDef,
};
pub use tracked::{
    TrackedVehicle, TrackedVehicleDef, TrackedVehicleInput, spawn_sample_tracked, step_tracked_vehicles,
};
pub use wagon::{
    WAGON_WHEEL_COUNT, Wagon, WagonDef, WagonGait, WagonHull, WagonInput, WagonTuning, WagonWheel,
    build_wagon_hull, make_cylinder_hull, make_wheel_frame, quat_between_unit_vectors, quat_from_axis_angle,
};
pub use wheeled::{
    WheelDef, WheelState, WheeledVehicle, WheeledVehicleDef, WheeledVehicleInput, spawn_sample_car,
    step_wheeled_vehicles,
};

mod dials;

/// Seeds the engine, gearbox and belt dials when their first id is absent.
pub use dials::seed as seed_drivetrain;

use crate::solver::{BodyState, StepContext, SubstepConstraintHook};
use crate::world::World;

/// Convenience wrapper to step a [`World`] together with standalone [`TireJoint`]s and
/// [`AxisAlignJoint`]s inside the Soft Step substeps.
pub fn step_world_with_tire_and_roll_joints(
    world: &mut World,
    tire_joints: &mut [TireJoint],
    roll_joints: &mut [AxisAlignJoint],
    dt: f32,
) {
    struct SliceHook<'a>(&'a mut [TireJoint], &'a mut [AxisAlignJoint]);
    impl SubstepConstraintHook for SliceHook<'_> {
        fn prepare(&mut self, world: &World, ctx: &StepContext) {
            for j in self.0.iter_mut() {
                j.prepare(world, ctx);
            }
            for rj in self.1.iter_mut() {
                rj.prepare(world, ctx);
            }
        }
        fn warm_start(&mut self, _world: &World, states: &mut [BodyState]) {
            for j in self.0.iter() {
                j.warm_start(states);
            }
            for rj in self.1.iter() {
                rj.warm_start(states);
            }
        }
        fn pre_solve_substep(&mut self, _world: &World, _states: &mut [BodyState], _ctx: &StepContext) {}
        fn solve(&mut self, _world: &World, states: &mut [BodyState], ctx: &StepContext, use_bias: bool) {
            let no_mod = TireDriveModulation::default();
            for j in self.0.iter_mut() {
                let _ = j.solve(states, ctx, use_bias, no_mod);
            }
            for rj in self.1.iter_mut() {
                rj.solve(states, ctx, use_bias);
            }
        }
    }
    let mut hook = SliceHook(tire_joints, roll_joints);
    world.step_with_hook(dt, &mut hook);
}

/// Convenience wrapper to step a [`World`] together with a slice of standalone [`TireJoint`]s
/// inside the Soft Step substeps (without a drivetrain).
pub fn step_world_with_tire_joints(world: &mut World, joints: &mut [TireJoint], dt: f32) {
    step_world_with_tire_and_roll_joints(world, joints, &mut [], dt);
}

/// Propagate wakeup through externally owned wheel contacts before collecting solver states.
/// Stable repeated passes reach shared supports even when their awake vehicle is visited last.
pub(crate) fn wake_connected_contacts(
    world: &mut World,
    pairs: &[(crate::world::BodyId, crate::world::BodyId)],
) {
    loop {
        let mut changed = false;
        for &(chassis, ground) in pairs {
            let chassis_awake = world.is_awake(chassis);
            let ground_awake = world.is_awake(ground);
            if chassis_awake || ground_awake {
                world.wake_body(chassis);
                world.wake_body(ground);
                changed |=
                    (!chassis_awake && world.is_awake(chassis)) || (!ground_awake && world.is_awake(ground));
                if world.is_awake(chassis) && world.is_awake(ground) {
                    // Connected bodies accumulate rest time together instead of alternating wakeups.
                    let shared_time =
                        crate::float::det_min(world.sleep_time(chassis), world.sleep_time(ground));
                    changed |= world.sleep_time(chassis).to_bits() != shared_time.to_bits()
                        || world.sleep_time(ground).to_bits() != shared_time.to_bits();
                    world.bodies[chassis.index()].sleep_time = shared_time;
                    world.bodies[ground.index()].sleep_time = shared_time;
                }
            }
        }
        if !changed {
            break;
        }
    }
}
