// SPDX-License-Identifier: MPL-2.0
//! The lockstep dynamic ground vehicle (ADR-10567): brush tires, drivetrain, suspension, and
//! (in [`contact`]) vehicle-vehicle and vehicle-obstacle contact.
//!
//! The same API as the kinematic models: [`step`]`(params, world, floor, state, input, dt) ->
//! GroundReport`, with the wheeled model's [`WheeledInput`] (throttle −1..=1, brake, steer,
//! handbrake). The heading convention is the module's (nose `(-sin(yaw), -cos(yaw))` at yaw 0
//! along −Z, positive yaw turns left, positive steer turns right).
//!
//! # The model
//!
//! - **Chassis.** A rigid body: the center of mass `pos`, world velocity `vel`, yaw and yaw rate,
//!   and the body's pitch (positive nose up) and roll (positive right side up) with their rates.
//!   Pitch and roll use the small-angle form (hardpoint heights `y + lz·sin(pitch) + lx·sin(roll)`)
//!   and stop at ±[`MAX_TILT_RAD`]: the model has no rollover. Semi-implicit Euler over
//!   [`DynamicParams::substeps`] sub-steps per call (velocities, then the pose).
//! - **Suspension.** Four vertical spring-dampers at the hardpoints (front left, front right, rear
//!   left, rear right; `front_axle_m` ahead of and `rear_axle_m` behind the center of mass, ±half
//!   the track). Compression `c = rest_length + wheel_radius − (hardpoint_y − floor_y)`; force
//!   `spring·c + damper·ċ`, plus `bump_stiffness·(c − travel)` past the travel, never pulling. The
//!   load acts along the floor's normal at the wheel (central differences, [`NORMAL_EPS_M`]), so a
//!   slope pushes the car downhill and a near-vertical floor is a wall.
//! - **World contact.** A wheel whose compression would pass `rest_length` (its center at the
//!   hardpoint) puts the chassis on the floor: Y is raised to that limit and a downward speed
//!   removed. Static obstacles and other vehicles: [`contact`].
//! - **Tires.** [`tire::transient`] per wheel with its load: the brush curve fed by a tread
//!   deflection that relaxes over the rolling distance, so a braked car holds on a slope; the
//!   wheel's spin is integrated implicitly in the tire's slope, so the stiff tire never rings at the
//!   sub-step rate. Brake, handbrake,
//!   rolling-resistance and engine-braking torques are Coulomb: they never reverse a wheel.
//! - **Drivetrain.** An engine torque curve ([`CURVE_POINTS`] (rpm, N·m) points, linear between,
//!   0 at and past the redline), [`GEARS`] forward gears, reverse, a final drive and an efficiency.
//!   The engine runs at `max(idle, |driven wheels' mean ω| · ratio)` (clutch slip below idle). A
//!   fixed front/rear torque split (`drive_front`) feeds open differentials (equal torque left and
//!   right). The gearbox shifts automatically once per call on the signed road-speed engine speed
//!   (forward speed over the wheel radius through the gear, not its absolute value) at the start of
//!   it, so wheelspin never shifts it. A negative throttle brakes a car rolling forward faster than
//!   [`DIRECTION_SWITCH_M_S`] and leaves the gear alone, and otherwise selects reverse; a positive
//!   throttle does the mirror.
//! - **Air.** Drag `−0.5 ρ CdA |v| v`, the density from the [`WorldPhysics`] (0 in a vacuum).
//!
//! # Bad input
//!
//! As the kinematic models (ADR-8638): the step never panics; a `dt` that is not finite and above
//! 0 changes nothing; a NaN or infinite input axis reads 0; a non-finite floor sample leaves that
//! wheel off the ground for the sub-step (a non-finite normal sample reads as flat). A state with a
//! non-finite word, or a step whose result would hold one, comes to rest at its pose before the
//! step on the same tick, and the report says `recovered`.
//!
//! # Determinism
//!
//! Lockstep code (ADR-8012 A-4): `f32` IEEE `+ - * /` in source order, `sqrt`, `sin`, `cos` and
//! `asin` through [`crate::math`], sign-sensitive `min`/`max`/`clamp` through [`crate::float`],
//! fixed loop counts, no allocation, no threads. The `ground_vehicle_dynamic_mix` golden scenario
//! ([`GroundVehicleDynamicMix`]) pins the model, its contacts and the gearbox on four worlds.
//!
//! ```
//! use regia_detsim::ground_vehicle::dynamic::{self, DynamicParams, DynamicState};
//! use regia_detsim::ground_vehicle::wheeled::WheeledInput;
//! use regia_detsim::ground_vehicle::WorldPhysics;
//! use regia_detsim::hover::host::FlatFloor;
//! use regia_detsim::tick::tick_dt;
//!
//! let params = DynamicParams::DEFAULT;
//! assert!(params.validate().is_ok());
//! let world = WorldPhysics::EARTH;
//! let mut car = DynamicState::settled(&params, &world, &FlatFloor(0.0), 0.0, 0.0, 0.0);
//! let input = WheeledInput { throttle: 1.0, ..WheeledInput::default() };
//! for _ in 0..240 {
//!     let report = dynamic::step(&params, &world, &FlatFloor(0.0), &mut car, &input, tick_dt());
//!     assert!(!report.recovered);
//! }
//! assert!(car.vel[2] < -15.0 && car.gear >= 2, "four seconds of throttle along -Z");
//! ```

use crate::float::{canonical, det_clamp, det_max, det_min};
use crate::hover::host::FloorSampler;
use crate::math;

use super::wheeled::WheeledInput;
use super::{
    FieldRange, GroundParamsError, GroundParamsErrorKind, GroundReport, MIN_LENGTH_M, WorldPhysics,
    finite_or_zero, step_gravity, toward_zero,
};

pub mod contact;
mod scenario;
pub mod tire;

#[cfg(test)]
mod tests;

pub use contact::{
    FleetContactConfig, FleetError, FleetSetup, FleetStats, StaticBox, VehicleContact, VehicleContactOther,
    step_fleet,
};
pub use scenario::GroundVehicleDynamicMix;
pub use tire::{TireForce, TireParams, TransientTire};

/// Wheels per vehicle, in the order front left, front right, rear left, rear right.
pub const WHEELS: usize = 4;
/// Forward gears.
pub const GEARS: usize = 5;
/// Points of the engine torque curve.
pub const CURVE_POINTS: usize = 6;
/// The body's pitch and roll stop at ± this, radians (the model has no rollover).
pub const MAX_TILT_RAD: f32 = 0.7;
/// The half step of the central differences that give the floor's normal under a wheel, meters.
pub const NORMAL_EPS_M: f32 = 0.1;
/// Below this forward speed (m/s) a negative throttle selects reverse instead of braking (and a
/// positive throttle selects first gear instead of braking a reversing car).
pub const DIRECTION_SWITCH_M_S: f32 = 0.5;
/// Most sub-steps per call.
pub const MAX_SUBSTEPS: u32 = 16;

/// Radians per second to revolutions per minute.
const RAD_S_TO_RPM: f32 = 60.0 / (2.0 * core::f32::consts::PI);

/// The tuning numbers of a dynamic vehicle. Every peer of a match must step the same ones.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DynamicParams {
    /// Mass, kg. Valid: 1e-6 to 100 000 (the contacts divide by it).
    pub mass_kg: f32,
    /// Moment of inertia about the vertical axis, kg·m². Valid: 1e-9 to 1e7 (the contacts divide by
    /// it).
    pub yaw_inertia_kg_m2: f32,
    /// Moment of inertia about the right (pitch) axis, kg·m². Valid: above 0, at most 1e7.
    pub pitch_inertia_kg_m2: f32,
    /// Moment of inertia about the forward (roll) axis, kg·m². Valid: above 0, at most 1e7.
    pub roll_inertia_kg_m2: f32,
    /// Distance from the center of mass forward to the front axle, meters. Valid: 0.01
    /// ([`MIN_LENGTH_M`]) to 20.
    pub front_axle_m: f32,
    /// Distance from the center of mass back to the rear axle, meters. Valid: 0.01 to 20.
    pub rear_axle_m: f32,
    /// Distance between the left and right wheels, meters. Valid: 0.01 to 20.
    pub track_width_m: f32,
    /// Half the collision box's length (along the nose), meters. Valid: 0.01 to 20.
    pub half_length_m: f32,
    /// Half the collision box's width, meters. Valid: 0.01 to 20.
    pub half_width_m: f32,
    /// The collision box's height, centered on the center of mass, meters. Valid: 0.01 to 20.
    pub body_height_m: f32,
    /// Wheel radius, meters. Valid: 0.01 to 5.
    pub wheel_radius_m: f32,
    /// Moment of inertia of one wheel about its axle, kg·m². Valid: above 0, at most 1000.
    pub wheel_inertia_kg_m2: f32,
    /// Suspension length from the hardpoint to the wheel center at zero compression, meters.
    /// Valid: 0.01 to 5.
    pub rest_length_m: f32,
    /// Compression at which the bump stop starts, meters. Valid: above 0, at most `rest_length_m`.
    pub travel_m: f32,
    /// Spring rate of one wheel, N/m. Valid: above 0, at most 1e8.
    pub spring_n_m: f32,
    /// Damper rate of one wheel, N·s/m. Valid: 0 to 1e7.
    pub damper_n_s_m: f32,
    /// Bump-stop rate past the travel, N/m. Valid: 0 to 1e9.
    pub bump_stiffness_n_m: f32,
    /// Largest front steer angle, radians. Valid: above 0, at most 1.2.
    pub max_steer_rad: f32,
    /// How fast the steer angle moves, rad/s. Valid: above 0, at most 100.
    pub steer_rate_rad_s: f32,
    /// The tires.
    pub tire: TireParams,
    /// Rolling-resistance coefficient (torque `coefficient · load · radius`). Valid: 0 to 0.5.
    pub rolling_resistance: f32,
    /// Drag area `Cd · A`, m². Valid: 0 to 100.
    pub drag_area_m2: f32,
    /// Engine torque curve: `[rpm, N·m]` points with rising rpm, torque linear between them and
    /// held flat before the first point. Valid: rpm strictly rising within 0..=30 000, torque 0 to
    /// 100 000.
    pub torque_curve: [[f32; 2]; CURVE_POINTS],
    /// The engine's lowest speed in gear (the clutch slips below it), rpm. Valid: above 0, below
    /// `redline_rpm`.
    pub idle_rpm: f32,
    /// The rev limiter: no drive torque at or past it, rpm. Valid: above `idle_rpm`, at most
    /// 30 000.
    pub redline_rpm: f32,
    /// Engine-braking torque at the redline with the throttle closed (scales with rpm), N·m. Valid:
    /// 0 to 10 000.
    pub engine_brake_nm: f32,
    /// Forward gear ratios, first to top. Valid: each above 0 and at most 20, strictly falling.
    pub gears: [f32; GEARS],
    /// Reverse gear ratio (a positive number). Valid: above 0, at most 20.
    pub reverse_ratio: f32,
    /// Final-drive ratio. Valid: above 0, at most 50.
    pub final_drive: f32,
    /// Drivetrain efficiency. Valid: above 0, at most 1.
    pub efficiency: f32,
    /// Shift up at or past this engine speed, rpm. Valid: above `downshift_rpm`, at most
    /// `redline_rpm`, and high enough that every upshift lands above `downshift_rpm`.
    pub upshift_rpm: f32,
    /// Shift down below this engine speed, rpm. Valid: above `idle_rpm`.
    pub downshift_rpm: f32,
    /// The front axle's share of the drive torque: 0 rear-wheel drive, 1 front-wheel drive,
    /// between them a fixed all-wheel split. Valid: 0 to 1.
    pub drive_front: f32,
    /// Service-brake torque of all four wheels together at full pedal, N·m. Valid: 0 to 1e6.
    pub brake_torque_nm: f32,
    /// The front axle's share of the service brake. Valid: 0 to 1.
    pub brake_front: f32,
    /// Handbrake torque on each rear wheel, N·m. Valid: 0 to 1e6.
    pub handbrake_torque_nm: f32,
    /// Sub-steps per call. Valid: 1 to [`MAX_SUBSTEPS`].
    pub substeps: u32,
}

impl DynamicParams {
    /// A rear-wheel-drive road car: 1400 kg, 2.7 m wheelbase (1.2 m front, 1.5 m rear), 1.55 m
    /// track, 0.32 m wheels, 32 kN/m springs, a 280 N·m engine to 6800 rpm, five gears, 7 kN·m
    /// of brakes, four sub-steps.
    pub const DEFAULT: DynamicParams = DynamicParams {
        mass_kg: 1400.0,
        yaw_inertia_kg_m2: 2200.0,
        pitch_inertia_kg_m2: 2000.0,
        roll_inertia_kg_m2: 550.0,
        front_axle_m: 1.2,
        rear_axle_m: 1.5,
        track_width_m: 1.55,
        half_length_m: 2.2,
        half_width_m: 0.9,
        body_height_m: 1.3,
        wheel_radius_m: 0.32,
        wheel_inertia_kg_m2: 1.1,
        rest_length_m: 0.4,
        travel_m: 0.22,
        spring_n_m: 32_000.0,
        damper_n_s_m: 3_200.0,
        bump_stiffness_n_m: 320_000.0,
        max_steer_rad: 0.6,
        steer_rate_rad_s: 2.5,
        tire: TireParams::DEFAULT,
        rolling_resistance: 0.012,
        drag_area_m2: 0.65,
        torque_curve: [
            [1000.0, 180.0],
            [2000.0, 240.0],
            [3500.0, 280.0],
            [5000.0, 270.0],
            [6000.0, 240.0],
            [6800.0, 200.0],
        ],
        idle_rpm: 900.0,
        redline_rpm: 6800.0,
        engine_brake_nm: 40.0,
        gears: [3.4, 2.1, 1.45, 1.1, 0.87],
        reverse_ratio: 3.2,
        final_drive: 3.9,
        efficiency: 0.9,
        upshift_rpm: 6200.0,
        downshift_rpm: 2800.0,
        drive_front: 0.0,
        brake_torque_nm: 7_000.0,
        brake_front: 0.65,
        handbrake_torque_nm: 3_000.0,
        substeps: 4,
    };

    /// The scalar fields and their valid ranges, in field order (the tire, the curve, the gears,
    /// the cross-field rules and `substeps` are checked by [`DynamicParams::validate`] after these).
    pub const RANGES: [FieldRange; 33] = [
        FieldRange::closed("mass_kg", 1.0e-6, 100_000.0),
        FieldRange::closed("yaw_inertia_kg_m2", 1.0e-9, 1.0e7),
        FieldRange::open("pitch_inertia_kg_m2", 0.0, 1.0e7),
        FieldRange::open("roll_inertia_kg_m2", 0.0, 1.0e7),
        FieldRange::closed("front_axle_m", MIN_LENGTH_M, 20.0),
        FieldRange::closed("rear_axle_m", MIN_LENGTH_M, 20.0),
        FieldRange::closed("track_width_m", MIN_LENGTH_M, 20.0),
        FieldRange::closed("half_length_m", MIN_LENGTH_M, 20.0),
        FieldRange::closed("half_width_m", MIN_LENGTH_M, 20.0),
        FieldRange::closed("body_height_m", MIN_LENGTH_M, 20.0),
        FieldRange::closed("wheel_radius_m", MIN_LENGTH_M, 5.0),
        FieldRange::open("wheel_inertia_kg_m2", 0.0, 1000.0),
        FieldRange::closed("rest_length_m", MIN_LENGTH_M, 5.0),
        FieldRange::open("travel_m", 0.0, 5.0),
        FieldRange::open("spring_n_m", 0.0, 1.0e8),
        FieldRange::closed("damper_n_s_m", 0.0, 1.0e7),
        FieldRange::closed("bump_stiffness_n_m", 0.0, 1.0e9),
        FieldRange::open("max_steer_rad", 0.0, 1.2),
        FieldRange::open("steer_rate_rad_s", 0.0, 100.0),
        FieldRange::closed("rolling_resistance", 0.0, 0.5),
        FieldRange::closed("drag_area_m2", 0.0, 100.0),
        FieldRange::open("idle_rpm", 0.0, 30_000.0),
        FieldRange::open("redline_rpm", 0.0, 30_000.0),
        FieldRange::closed("engine_brake_nm", 0.0, 10_000.0),
        FieldRange::open("reverse_ratio", 0.0, 20.0),
        FieldRange::open("final_drive", 0.0, 50.0),
        FieldRange::open("efficiency", 0.0, 1.0),
        FieldRange::open("upshift_rpm", 0.0, 30_000.0),
        FieldRange::open("downshift_rpm", 0.0, 30_000.0),
        FieldRange::closed("drive_front", 0.0, 1.0),
        FieldRange::closed("brake_torque_nm", 0.0, 1.0e6),
        FieldRange::closed("brake_front", 0.0, 1.0),
        FieldRange::closed("handbrake_torque_nm", 0.0, 1.0e6),
    ];

    fn numbers(&self) -> [f32; 33] {
        [
            self.mass_kg,
            self.yaw_inertia_kg_m2,
            self.pitch_inertia_kg_m2,
            self.roll_inertia_kg_m2,
            self.front_axle_m,
            self.rear_axle_m,
            self.track_width_m,
            self.half_length_m,
            self.half_width_m,
            self.body_height_m,
            self.wheel_radius_m,
            self.wheel_inertia_kg_m2,
            self.rest_length_m,
            self.travel_m,
            self.spring_n_m,
            self.damper_n_s_m,
            self.bump_stiffness_n_m,
            self.max_steer_rad,
            self.steer_rate_rad_s,
            self.rolling_resistance,
            self.drag_area_m2,
            self.idle_rpm,
            self.redline_rpm,
            self.engine_brake_nm,
            self.reverse_ratio,
            self.final_drive,
            self.efficiency,
            self.upshift_rpm,
            self.downshift_rpm,
            self.drive_front,
            self.brake_torque_nm,
            self.brake_front,
            self.handbrake_torque_nm,
        ]
    }

    /// `Ok` when every field is finite and valid (see each field); otherwise the first bad field.
    /// Call it when parameters are loaded, never per tick.
    pub fn validate(&self) -> Result<(), GroundParamsError> {
        let bad = |field: &'static str, value: f32| GroundParamsError {
            field,
            kind: if value.is_finite() {
                GroundParamsErrorKind::OutOfRange
            } else {
                GroundParamsErrorKind::NotFinite
            },
            value,
        };
        for (range, value) in Self::RANGES.iter().zip(self.numbers()) {
            range.check(value)?;
        }
        self.tire.validate()?;
        if self.travel_m > self.rest_length_m {
            return Err(bad("travel_m", self.travel_m));
        }
        let mut last_rpm = -1.0;
        for [rpm, torque] in self.torque_curve {
            if !(rpm.is_finite() && torque.is_finite()) {
                return Err(bad("torque_curve", if rpm.is_finite() { torque } else { rpm }));
            }
            if !(rpm > last_rpm && rpm <= 30_000.0 && (0.0..=100_000.0).contains(&torque)) {
                return Err(bad("torque_curve", rpm));
            }
            last_rpm = rpm;
        }
        let mut last_ratio = f32::INFINITY;
        for ratio in self.gears {
            if !ratio.is_finite() || !(ratio > 0.0 && ratio <= 20.0 && ratio < last_ratio) {
                return Err(bad("gears", ratio));
            }
            last_ratio = ratio;
        }
        if self.redline_rpm <= self.idle_rpm {
            return Err(bad("redline_rpm", self.redline_rpm));
        }
        if self.downshift_rpm <= self.idle_rpm {
            return Err(bad("downshift_rpm", self.downshift_rpm));
        }
        if self.upshift_rpm <= self.downshift_rpm || self.upshift_rpm > self.redline_rpm {
            return Err(bad("upshift_rpm", self.upshift_rpm));
        }
        // Hysteresis: an upshift lands above the downshift speed, so the gearbox never hunts.
        for pair in self.gears.windows(2) {
            if self.upshift_rpm * pair[1] / pair[0] <= self.downshift_rpm {
                return Err(bad("downshift_rpm", self.downshift_rpm));
            }
        }
        if self.substeps == 0 || self.substeps > MAX_SUBSTEPS {
            return Err(GroundParamsError {
                field: "substeps",
                kind: GroundParamsErrorKind::OutOfRange,
                value: self.substeps as f32,
            });
        }
        Ok(())
    }

    /// The static load on each wheel under gravity `g`, newtons, in wheel order: the axle loads
    /// from the lever rule, split evenly left and right.
    pub fn static_loads(&self, g: f32) -> [f32; WHEELS] {
        let weight = self.mass_kg * g;
        let wheelbase = self.front_axle_m + self.rear_axle_m;
        let front = 0.5 * weight * self.rear_axle_m / wheelbase;
        let rear = 0.5 * weight * self.front_axle_m / wheelbase;
        [front, front, rear, rear]
    }

    /// The wheel's body-frame offset `(forward, right)` from the center of mass, meters.
    pub fn wheel_offset(&self, wheel: usize) -> (f32, f32) {
        let lz = if wheel < 2 {
            self.front_axle_m
        } else {
            -self.rear_axle_m
        };
        let half = 0.5 * self.track_width_m;
        let lx = if wheel.is_multiple_of(2) { -half } else { half };
        (lz, lx)
    }
}

impl Default for DynamicParams {
    fn default() -> Self {
        DynamicParams::DEFAULT
    }
}

/// One wheel's state.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DynamicWheel {
    /// Spin about the axle, rad/s (positive rolls forward).
    pub spin: f32,
    /// Suspension compression at the last sub-step, meters (0 off the ground).
    pub compression: f32,
    /// Normal load at the last sub-step, newtons (0 off the ground).
    pub load: f32,
    /// Theoretical longitudinal slip `σx` at the last sub-step ([`TireForce::slip_x`]).
    pub slip_x: f32,
    /// Theoretical lateral slip `σy` at the last sub-step ([`TireForce::slip_y`]).
    pub slip_y: f32,
    /// The tread's deflection along the wheel's heading, meters (the transient tire's state,
    /// [`tire::transient`]).
    pub deflection_x: f32,
    /// The tread's deflection to the wheel's right, meters.
    pub deflection_y: f32,
}

/// Pose, motion, drivetrain and wheels of one dynamic vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DynamicState {
    /// World position of the center of mass `[x, y, z]`, meters.
    pub pos: [f32; 3],
    /// World velocity of the center of mass, m/s.
    pub vel: [f32; 3],
    /// Heading about +Y, radians, wrapped to (-PI, PI] after every step. The nose is
    /// `(-sin(yaw), -cos(yaw))`.
    pub yaw: f32,
    /// Yaw rate, rad/s (positive turns left).
    pub yaw_rate: f32,
    /// Body pitch, radians (positive nose up), within ±[`MAX_TILT_RAD`].
    pub pitch: f32,
    /// Pitch rate, rad/s.
    pub pitch_rate: f32,
    /// Body roll, radians (positive right side up), within ±[`MAX_TILT_RAD`].
    pub roll: f32,
    /// Roll rate, rad/s.
    pub roll_rate: f32,
    /// Front steer angle, radians (positive right).
    pub steer: f32,
    /// Engine speed at the last sub-step, rpm.
    pub engine_rpm: f32,
    /// Gear: −1 reverse, 0 neutral, 1..=[`GEARS`] forward.
    pub gear: i8,
    /// The wheels, front left, front right, rear left, rear right.
    pub wheels: [DynamicWheel; WHEELS],
}

/// Words per wheel in [`DynamicState::words`].
const WHEEL_WORDS: usize = 7;

/// Length of [`DynamicState::words`].
pub const STATE_WORDS: usize = 14 + WHEEL_WORDS * WHEELS;

/// The names of [`DynamicState::words`], in order (the golden's field names).
pub const STATE_WORD_NAMES: [&str; STATE_WORDS] = [
    "pos_x",
    "pos_y",
    "pos_z",
    "vel_x",
    "vel_y",
    "vel_z",
    "yaw",
    "yaw_rate",
    "pitch",
    "pitch_rate",
    "roll",
    "roll_rate",
    "steer",
    "engine_rpm",
    "fl_spin",
    "fl_compression",
    "fl_load",
    "fl_slip_x",
    "fl_slip_y",
    "fl_deflection_x",
    "fl_deflection_y",
    "fr_spin",
    "fr_compression",
    "fr_load",
    "fr_slip_x",
    "fr_slip_y",
    "fr_deflection_x",
    "fr_deflection_y",
    "rl_spin",
    "rl_compression",
    "rl_load",
    "rl_slip_x",
    "rl_slip_y",
    "rl_deflection_x",
    "rl_deflection_y",
    "rr_spin",
    "rr_compression",
    "rr_load",
    "rr_slip_x",
    "rr_slip_y",
    "rr_deflection_x",
    "rr_deflection_y",
];

impl DynamicState {
    /// A vehicle at rest on its springs over `floor` at `(x, z)`, facing `yaw`: each wheel at its
    /// static compression and load under `world`'s gravity, the body pitched to match the axle
    /// loads, in neutral.
    pub fn settled<S: FloorSampler + ?Sized>(
        params: &DynamicParams,
        world: &WorldPhysics,
        floor: &S,
        x: f32,
        z: f32,
        yaw: f32,
    ) -> Self {
        let loads = params.static_loads(step_gravity(world));
        let mut wheels = [DynamicWheel::default(); WHEELS];
        for (wheel, load) in wheels.iter_mut().zip(loads) {
            wheel.load = load;
            wheel.compression = load / params.spring_n_m;
        }
        let c_front = wheels[0].compression;
        let c_rear = wheels[2].compression;
        let wheelbase = params.front_axle_m + params.rear_axle_m;
        let pitch = math::asin(det_clamp((c_rear - c_front) / wheelbase, -0.5, 0.5));
        let ground = finite_or_zero(floor.floor(x, z));
        let y = ground + params.rest_length_m + params.wheel_radius_m
            - c_front
            - params.front_axle_m * math::sin(pitch);
        DynamicState {
            pos: [x, y, z],
            yaw,
            pitch,
            engine_rpm: params.idle_rpm,
            wheels,
            ..DynamicState::default()
        }
    }

    /// Every `f32` word in a fixed order: position, velocity, yaw, yaw rate, pitch, pitch rate,
    /// roll, roll rate, steer, engine rpm, then per wheel spin, compression, load, slip x, slip y,
    /// deflection x, deflection y.
    pub fn words(&self) -> [f32; STATE_WORDS] {
        let mut out = [0.0; STATE_WORDS];
        let head = [
            self.pos[0],
            self.pos[1],
            self.pos[2],
            self.vel[0],
            self.vel[1],
            self.vel[2],
            self.yaw,
            self.yaw_rate,
            self.pitch,
            self.pitch_rate,
            self.roll,
            self.roll_rate,
            self.steer,
            self.engine_rpm,
        ];
        out[..14].copy_from_slice(&head);
        for (i, w) in self.wheels.iter().enumerate() {
            let base = 14 + WHEEL_WORDS * i;
            out[base..base + WHEEL_WORDS].copy_from_slice(&[
                w.spin,
                w.compression,
                w.load,
                w.slip_x,
                w.slip_y,
                w.deflection_x,
                w.deflection_y,
            ]);
        }
        out
    }

    /// Speed along the nose, m/s (negative reversing).
    pub fn forward_speed(&self) -> f32 {
        let (fx, fz) = super::nose(self.yaw);
        self.vel[0] * fx + self.vel[2] * fz
    }

    fn is_finite(&self) -> bool {
        self.words().iter().all(|w| w.is_finite())
    }
}

/// The signed overall ratio (wheel to crank) of `gear`: forward gears positive, reverse negative,
/// neutral (or a gear out of range) 0.
pub fn overall_ratio(params: &DynamicParams, gear: i8) -> f32 {
    if gear == -1 {
        -(params.reverse_ratio * params.final_drive)
    } else if gear >= 1 && (gear as usize) <= GEARS {
        params.gears[gear as usize - 1] * params.final_drive
    } else {
        0.0
    }
}

/// The engine torque at `rpm` from the curve, N·m (the throttle is not applied): flat before the
/// first point, linear between points, the last point's value up to the redline, 0 at and past it.
pub fn curve_torque(params: &DynamicParams, rpm: f32) -> f32 {
    if rpm.is_nan() || rpm >= params.redline_rpm {
        return 0.0;
    }
    let curve = &params.torque_curve;
    if rpm <= curve[0][0] {
        return curve[0][1];
    }
    for pair in curve.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if rpm <= b[0] {
            let t = (rpm - a[0]) / (b[0] - a[0]);
            return a[1] + (b[1] - a[1]) * t;
        }
    }
    curve[CURVE_POINTS - 1][1]
}

/// The per-call drive request, fixed over the sub-steps.
#[derive(Debug, Clone, Copy)]
struct Request {
    /// Throttle magnitude feeding the engine, 0..=1.
    drive: f32,
    /// Service-brake pedal, 0..=1.
    pedal: f32,
    handbrake: bool,
    /// Signed overall ratio of the selected gear.
    ratio: f32,
    gravity: f32,
    air_density: f32,
    h: f32,
}

/// One step of `dt` seconds on the floor `floor` (see the module docs). Never panics.
pub fn step<S: FloorSampler + ?Sized>(
    params: &DynamicParams,
    world: &WorldPhysics,
    floor: &S,
    state: &mut DynamicState,
    input: &WheeledInput,
    dt: f32,
) -> GroundReport {
    if !(dt.is_finite() && dt > 0.0) {
        return GroundReport::default();
    }
    if !state.is_finite() {
        recover(params, world, floor, state);
        return GroundReport {
            recovered: true,
            ..GroundReport::default()
        };
    }
    let throttle = det_clamp(finite_or_zero(input.throttle), -1.0, 1.0);
    let brake = det_clamp(finite_or_zero(input.brake), 0.0, 1.0);
    let steer_in = det_clamp(finite_or_zero(input.steer), -1.0, 1.0);

    let mut next = *state;
    // Steering, once per call.
    let steer_target = steer_in * params.max_steer_rad;
    let steer_step = params.steer_rate_rad_s * dt;
    next.steer = state.steer + det_clamp(steer_target - state.steer, -steer_step, steer_step);

    // Direction and gear, once per call. Throttle against a roll faster than
    // `DIRECTION_SWITCH_M_S` is the service brake at `|throttle|` and leaves the gear alone.
    // The kinematic model brakes from the velocity sign the same way.
    let u = state.forward_speed();
    let mut pedal = brake;
    let mut drive = 0.0;
    if throttle > 0.0 {
        if u < -DIRECTION_SWITCH_M_S {
            pedal = det_max(pedal, throttle);
        } else {
            if next.gear <= 0 {
                next.gear = 1;
            }
            drive = throttle;
        }
    } else if throttle < 0.0 {
        if u > DIRECTION_SWITCH_M_S {
            pedal = det_max(pedal, -throttle);
        } else {
            next.gear = -1;
            drive = -throttle;
        }
    }
    if next.gear >= 1 {
        // The shift speed is the signed road speed through the current gear (forward speed over
        // the wheel radius). A backward roll is below `downshift_rpm`, so a forward gear steps
        // down. Wheel spin is not read, so wheelspin never shifts the box up.
        let g = next.gear as usize;
        let shift_rpm = u / params.wheel_radius_m * overall_ratio(params, next.gear) * RAD_S_TO_RPM;
        if shift_rpm >= params.upshift_rpm && g < GEARS {
            next.gear += 1;
        } else if shift_rpm < params.downshift_rpm && g > 1 {
            next.gear -= 1;
        }
    } else if next.gear < -1 {
        next.gear = 0;
    }
    if next.gear > GEARS as i8 {
        next.gear = GEARS as i8;
    }
    let substeps = params.substeps.clamp(1, MAX_SUBSTEPS);
    let air = if world.vacuum || !world.air_density_kg_m3.is_finite() {
        0.0
    } else {
        det_max(world.air_density_kg_m3, 0.0)
    };
    let request = Request {
        drive,
        pedal,
        handbrake: input.handbrake,
        ratio: overall_ratio(params, next.gear),
        gravity: step_gravity(world),
        air_density: air,
        h: dt / substeps as f32,
    };
    for _ in 0..substeps {
        substep(params, floor, &mut next, &request);
    }
    next.yaw = crate::hover::wrap_pi(next.yaw);
    if !next.is_finite() {
        // An overflow: rest at the pose before the step on this tick (ADR-8638's rule).
        recover(params, world, floor, state);
        return GroundReport {
            recovered: true,
            ..GroundReport::default()
        };
    }
    let u_after = next.forward_speed();
    let grade = if u_after > 0.0 {
        next.pitch
    } else if u_after < 0.0 {
        canonical(-next.pitch)
    } else {
        0.0
    };
    *state = next;
    GroundReport {
        recovered: false,
        grade_limited: false,
        grade,
    }
}

/// The floor under `(x, z)` and its unit normal (central differences); `None` when the center
/// sample is not finite. A non-finite neighbor sample reads as flat.
fn floor_and_normal<S: FloorSampler + ?Sized>(floor: &S, x: f32, z: f32) -> Option<(f32, [f32; 3])> {
    let y = floor.floor(x, z);
    if !y.is_finite() {
        return None;
    }
    let e = NORMAL_EPS_M;
    let xp = floor.floor(x + e, z);
    let xm = floor.floor(x - e, z);
    let zp = floor.floor(x, z + e);
    let zm = floor.floor(x, z - e);
    let gx = if xp.is_finite() && xm.is_finite() {
        (xp - xm) / (2.0 * e)
    } else {
        0.0
    };
    let gz = if zp.is_finite() && zm.is_finite() {
        (zp - zm) / (2.0 * e)
    } else {
        0.0
    };
    let len = math::sqrt(gx * gx + 1.0 + gz * gz);
    if !len.is_finite() {
        return Some((y, [0.0, 1.0, 0.0]));
    }
    Some((y, [-gx / len, 1.0 / len, -gz / len]))
}

fn substep<S: FloorSampler + ?Sized>(p: &DynamicParams, floor: &S, s: &mut DynamicState, r: &Request) {
    let h = r.h;
    let (sin_yaw, cos_yaw) = (math::sin(s.yaw), math::cos(s.yaw));
    let fwd = [-sin_yaw, -cos_yaw];
    let right = [cos_yaw, -sin_yaw];
    let wheel_yaw = s.yaw - s.steer;
    let (sin_w, cos_w) = (math::sin(wheel_yaw), math::cos(wheel_yaw));
    let front_fwd = [-sin_w, -cos_w];
    let front_right = [cos_w, -sin_w];
    let sin_pitch = math::sin(s.pitch);
    let sin_roll = math::sin(s.roll);
    let radius = p.wheel_radius_m;

    // Engine and the torque split.
    let driven = if p.drive_front <= 0.0 {
        0.5 * (s.wheels[2].spin + s.wheels[3].spin)
    } else if p.drive_front >= 1.0 {
        0.5 * (s.wheels[0].spin + s.wheels[1].spin)
    } else {
        0.25 * (s.wheels[0].spin + s.wheels[1].spin + s.wheels[2].spin + s.wheels[3].spin)
    };
    let rpm = if r.ratio == 0.0 {
        p.idle_rpm
    } else {
        det_max(p.idle_rpm, (driven * r.ratio).abs() * RAD_S_TO_RPM)
    };
    s.engine_rpm = det_min(rpm, 2.0 * p.redline_rpm);
    let (wheel_drive, wheel_engine_drag) = if r.ratio == 0.0 {
        (0.0, 0.0)
    } else if r.drive > 0.0 {
        (r.drive * curve_torque(p, rpm) * r.ratio * p.efficiency, 0.0)
    } else {
        (
            0.0,
            p.engine_brake_nm * (rpm / p.redline_rpm) * r.ratio.abs() * p.efficiency,
        )
    };
    let front_share = 0.5 * p.drive_front;
    let rear_share = 0.5 * (1.0 - p.drive_front);
    let service = r.pedal * p.brake_torque_nm;
    let brake_front_each = 0.5 * service * p.brake_front;
    let brake_rear_each = 0.5 * service * (1.0 - p.brake_front);

    let mut force = [0.0_f32; 3];
    let mut yaw_torque = 0.0_f32;
    let mut pitch_torque = 0.0_f32;
    let mut roll_torque = 0.0_f32;
    let mut ground_y = [f32::NAN; WHEELS];

    for (i, (wheel, ground_out)) in s.wheels.iter_mut().zip(ground_y.iter_mut()).enumerate() {
        let (lz, lx) = p.wheel_offset(i);
        let front = i < 2;
        let ox = fwd[0] * lz + right[0] * lx;
        let oz = fwd[1] * lz + right[1] * lx;
        let wx = s.pos[0] + ox;
        let wz = s.pos[2] + oz;
        let hardpoint_y = s.pos[1] + lz * sin_pitch + lx * sin_roll;
        let share = if front { front_share } else { rear_share };
        let t_drive = wheel_drive * share;
        let mut t_resist = wheel_engine_drag * share + if front { brake_front_each } else { brake_rear_each };
        if r.handbrake && !front {
            t_resist += p.handbrake_torque_nm;
        }
        let contact = floor_and_normal(floor, wx, wz);
        let compression = match contact {
            Some((y, _)) => p.rest_length_m + radius - (hardpoint_y - y),
            None => 0.0,
        };
        let (gy, normal) = match contact {
            Some((y, n)) if compression > 0.0 => (y, n),
            _ => {
                // Off the ground: the wheel spins free under its torques.
                wheel.spin += h * t_drive / p.wheel_inertia_kg_m2;
                wheel.spin = toward_zero(wheel.spin, h * t_resist / p.wheel_inertia_kg_m2);
                wheel.compression = 0.0;
                wheel.load = 0.0;
                wheel.slip_x = 0.0;
                wheel.slip_y = 0.0;
                wheel.deflection_x = 0.0;
                wheel.deflection_y = 0.0;
                continue;
            }
        };
        *ground_out = gy;
        let c_rate = (compression - wheel.compression) / h;
        let mut load = p.spring_n_m * compression + p.damper_n_s_m * c_rate;
        if compression > p.travel_m {
            load += p.bump_stiffness_n_m * (compression - p.travel_m);
        }
        let load = det_max(load, 0.0);
        let (wf, wr) = if front {
            (front_fwd, front_right)
        } else {
            (fwd, right)
        };
        // Patch velocity: the body's plus the yaw rate about the center of mass.
        let vx = s.vel[0] + s.yaw_rate * oz;
        let vz = s.vel[2] - s.yaw_rate * ox;
        let u = vx * wf[0] + vz * wf[1];
        let v = vx * wr[0] + vz * wr[1];
        t_resist += p.rolling_resistance * load * radius;
        // Implicit spin in the tire's slope: I dω = (T − R (Fx0 + k R dω)) h.
        let deflection = [wheel.deflection_x, wheel.deflection_y];
        let first = tire::transient(&p.tire, load, deflection, u, v, wheel.spin * radius, h).force;
        let inertia = p.wheel_inertia_kg_m2 + h * radius * radius * first.stiffness_x;
        let free = wheel.spin + h * (t_drive - radius * first.fx) / inertia;
        wheel.spin = toward_zero(free, h * t_resist / inertia);
        let stepped = tire::transient(&p.tire, load, deflection, u, v, wheel.spin * radius, h);
        let tire = stepped.force;
        wheel.compression = compression;
        wheel.load = load;
        wheel.slip_x = tire.slip_x;
        wheel.slip_y = tire.slip_y;
        wheel.deflection_x = stepped.deflection[0];
        wheel.deflection_y = stepped.deflection[1];
        // Horizontal force at the patch: tire plus the normal load's horizontal part.
        let hx = tire.fx * wf[0] + tire.fy * wr[0] + load * normal[0];
        let hz = tire.fx * wf[1] + tire.fy * wr[1] + load * normal[2];
        let vertical = load * normal[1];
        force[0] += hx;
        force[1] += vertical;
        force[2] += hz;
        let arm = det_clamp(s.pos[1] - gy, 0.0, 5.0);
        yaw_torque += oz * hx - ox * hz;
        pitch_torque += lz * vertical + arm * (hx * fwd[0] + hz * fwd[1]);
        roll_torque += lx * vertical + arm * (hx * right[0] + hz * right[1]);
    }

    // Gravity and drag.
    force[1] -= p.mass_kg * r.gravity;
    if r.air_density > 0.0 && p.drag_area_m2 > 0.0 {
        let speed = math::sqrt(s.vel[0] * s.vel[0] + s.vel[1] * s.vel[1] + s.vel[2] * s.vel[2]);
        let k = 0.5 * r.air_density * p.drag_area_m2 * speed;
        force[0] -= k * s.vel[0];
        force[1] -= k * s.vel[1];
        force[2] -= k * s.vel[2];
    }

    // Semi-implicit Euler: velocities, then the pose.
    let inv_mass = 1.0 / p.mass_kg;
    s.vel[0] += force[0] * inv_mass * h;
    s.vel[1] += force[1] * inv_mass * h;
    s.vel[2] += force[2] * inv_mass * h;
    s.yaw_rate += yaw_torque / p.yaw_inertia_kg_m2 * h;
    s.pitch_rate += pitch_torque / p.pitch_inertia_kg_m2 * h;
    s.roll_rate += roll_torque / p.roll_inertia_kg_m2 * h;
    s.pos[0] += s.vel[0] * h;
    s.pos[1] += s.vel[1] * h;
    s.pos[2] += s.vel[2] * h;
    s.yaw += s.yaw_rate * h;
    s.pitch += s.pitch_rate * h;
    s.roll += s.roll_rate * h;
    (s.pitch, s.pitch_rate) = tilt_stop(s.pitch, s.pitch_rate);
    (s.roll, s.roll_rate) = tilt_stop(s.roll, s.roll_rate);

    // Chassis on the floor: no hardpoint below its wheel's fully compressed height.
    let sin_pitch = math::sin(s.pitch);
    let sin_roll = math::sin(s.roll);
    let mut lift = 0.0_f32;
    for (i, gy) in ground_y.iter().enumerate() {
        if !gy.is_finite() {
            continue;
        }
        let (lz, lx) = p.wheel_offset(i);
        let hardpoint_y = s.pos[1] + lz * sin_pitch + lx * sin_roll;
        let lowest = gy + radius;
        lift = det_max(lift, lowest - hardpoint_y);
    }
    if lift > 0.0 {
        s.pos[1] += lift;
        s.vel[1] = det_max(s.vel[1], 0.0);
    }
}

/// Hold a tilt angle within ±[`MAX_TILT_RAD`], zeroing a rate that pushes past the stop.
#[inline]
fn tilt_stop(angle: f32, rate: f32) -> (f32, f32) {
    if angle > MAX_TILT_RAD {
        (MAX_TILT_RAD, det_min(rate, 0.0))
    } else if angle < -MAX_TILT_RAD {
        (-MAX_TILT_RAD, det_max(rate, 0.0))
    } else {
        (angle, rate)
    }
}

/// Rest a poisoned state in place: finite X, Z and yaw kept, the vehicle settled on its springs
/// there, its gear kept when valid (otherwise neutral).
fn recover<S: FloorSampler + ?Sized>(
    params: &DynamicParams,
    world: &WorldPhysics,
    floor: &S,
    state: &mut DynamicState,
) {
    let x = finite_or_zero(state.pos[0]);
    let z = finite_or_zero(state.pos[2]);
    let yaw = finite_or_zero(state.yaw);
    let gear = if (-1..=GEARS as i8).contains(&state.gear) {
        state.gear
    } else {
        0
    };
    let mut rest = DynamicState::settled(params, world, floor, x, z, yaw);
    if !rest.is_finite() {
        rest = DynamicState {
            pos: [x, 0.0, z],
            yaw,
            ..DynamicState::default()
        };
    }
    rest.gear = gear;
    *state = rest;
}
