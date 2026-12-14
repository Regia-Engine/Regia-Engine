// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Vehicle/TrackedVehicleController.{h,cpp} and VehicleTrack.h (drivetrain and track
// synchronization only; road-wheel suspension and friction ellipse are Box3D's TireJoint), MIT licence.
//! Tracked vehicle controller uniting Box3D's [`super::TireJoint`] road-wheel suspension/friction ellipse
//! with Jolt's substepped tracked drivetrain and continuous track synchronization.

use crate::BodyError;
use crate::body::{BodyDef, BodyType, Filter, ShapeDef};
use crate::constants::{FLT_MAX, PI};
use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::geom::shape::Shape;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Vec3};
use crate::solver::{BodyState, StepContext, SubstepConstraintHook};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::{BodyId, World};

use super::collision_tester::VehicleCollisionTester;
use super::drivetrain::{
    ANGULAR_VELOCITY_TO_RPM, AntiRollBarGeometry, PreparedAntiRollRow, TrackSide, VehicleAntiRollBar,
    VehicleEngine, VehicleEngineSettings, VehicleTrack, VehicleTrackSettings, VehicleTransmission,
    VehicleTransmissionSettings,
};
use super::tire::TireDriveModulation;
use super::wheeled::{WheelDef, WheelState};

/// Configuration for creating a [`TrackedVehicle`].
#[derive(Clone, Debug, PartialEq)]
pub struct TrackedVehicleDef {
    /// Dynamic rigid body acting as the hull/chassis.
    pub chassis_id: BodyId,
    /// Category bits belonging to this vehicle's shapes (skipped by its own wheel casts).
    pub category_bits: u64,
    /// Road wheel definitions (cast and solved in ascending index order).
    pub wheels: Vec<WheelDef>,
    /// Engine configuration.
    pub engine: VehicleEngineSettings,
    /// Transmission configuration.
    pub transmission: VehicleTransmissionSettings,
    /// Left (`[0]`) and right (`[1]`) continuous track definitions.
    pub tracks: [VehicleTrackSettings; 2],
    /// Optional anti-roll bars solved as S5a soft constraint rows.
    pub anti_roll_bars: Vec<VehicleAntiRollBar>,
}

/// Per-step driver inputs for a [`TrackedVehicle`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TrackedVehicleInput {
    /// Forward/reverse throttle in `[-1, 1]`.
    pub forward: f32,
    /// Left track speed ratio in `[-1, 1]` (e.g. `1.0` forward, `-1.0` reverse for pivot turn).
    pub left_ratio: f32,
    /// Right track speed ratio in `[-1, 1]`.
    pub right_ratio: f32,
    /// Service brake input in `[0, 1]`.
    pub brake: f32,
}

/// Runtime state of a tracked vehicle solved inside Soft Step substeps.
#[derive(Clone, Debug)]
pub struct TrackedVehicle {
    /// Hull/chassis rigid body ID.
    pub chassis_id: BodyId,
    /// Category bits skipped by this vehicle's wheel casts.
    pub category_bits: u64,
    /// Road wheel runtime state (ascending index order).
    pub wheels: Vec<WheelState>,
    /// Substepped engine state.
    pub engine: VehicleEngine,
    /// Substepped transmission state.
    pub transmission: VehicleTransmission,
    /// Left (`[0]`) and right (`[1]`) track runtime states.
    pub tracks: [VehicleTrack; 2],
    /// Optional anti-roll bars solved as S5a soft rows.
    pub anti_roll_bars: Vec<VehicleAntiRollBar>,
    /// Scratch pre-ground track angular velocities for the active substep.
    substep_track_omega_pre: [f32; 2],
    /// Scratch track locked-by-brake flags for the active substep.
    substep_track_locked: [bool; 2],
}

impl TrackedVehicle {
    /// Construct a tracked vehicle from `def`.
    #[must_use]
    pub fn new(def: TrackedVehicleDef) -> Self {
        let wheels = def.wheels.into_iter().map(WheelState::new).collect();
        let [left_cfg, right_cfg] = def.tracks;
        Self {
            chassis_id: def.chassis_id,
            category_bits: def.category_bits,
            wheels,
            engine: VehicleEngine::new(def.engine),
            transmission: VehicleTransmission::new(def.transmission),
            tracks: [VehicleTrack::new(left_cfg), VehicleTrack::new(right_cfg)],
            anti_roll_bars: def.anti_roll_bars,
            substep_track_omega_pre: [0.0; 2],
            substep_track_locked: [false; 2],
        }
    }

    /// Advance `world` and this tracked vehicle by `dt` seconds.
    pub fn step(&mut self, world: &mut World, input: TrackedVehicleInput, dt: f32, math: &dyn DetMath) {
        step_tracked_vehicles(world, core::slice::from_mut(self), &[input], dt, math);
    }

    /// Forward speed of the hull along its local `+X` axis (m/s).
    #[must_use]
    pub fn forward_speed(&self, world: &World) -> f32 {
        let fwd = world.rotation(self.chassis_id).rotate(Vec3::X);
        world.linear_velocity(self.chassis_id).dot(fwd)
    }

    /// Synchronize left and right track angular velocities to match `(left_ratio, right_ratio)`
    /// using inverse-inertia corrections to Jolt's track-speed constraint.
    ///
    /// Same-sign ratios preserve `I_left * omega_left + I_right * omega_right`;
    /// opposite-sign ratios preserve the corresponding difference. Steering motors can
    /// supply the change between those generalized momenta. With same-sign ratios, compute
    /// `d = left_ratio * I_left + right_ratio * I_right`, then
    /// `lambda = (left_ratio * omega_right - right_ratio * omega_left) / d`.
    /// Add `lambda * I_right` to the left speed and subtract `lambda * I_left` from
    /// the right speed, rounding each scalar operation to `f32`. For opposite signs use
    /// `d = right_ratio * I_right - left_ratio * I_left` and add both corrections.
    /// Equal inertias retain the upstream scalar operation order.
    pub fn sync_left_right_tracks(&mut self, left_ratio: f32, right_ratio: f32) {
        let l_inertia = det_max(self.tracks[TrackSide::Left as usize].settings.inertia, 1.0e-4);
        let r_inertia = det_max(self.tracks[TrackSide::Right as usize].settings.inertia, 1.0e-4);
        let l_omega = self.tracks[TrackSide::Left as usize].angular_velocity;
        let r_omega = self.tracks[TrackSide::Right as usize].angular_velocity;

        if left_ratio * right_ratio > 0.0 {
            let denom = left_ratio * l_inertia + right_ratio * r_inertia;
            if denom.abs() > 1.0e-6 {
                let impulse = (left_ratio * r_omega - right_ratio * l_omega) / denom;
                self.tracks[TrackSide::Left as usize].angular_velocity = l_omega + impulse * r_inertia;
                self.tracks[TrackSide::Right as usize].angular_velocity = r_omega - impulse * l_inertia;
            }
        } else if left_ratio != 0.0 || right_ratio != 0.0 {
            let denom = right_ratio * r_inertia - left_ratio * l_inertia;
            if denom.abs() > 1.0e-6 {
                let impulse = (left_ratio * r_omega - right_ratio * l_omega) / denom;
                self.tracks[TrackSide::Left as usize].angular_velocity = l_omega + impulse * r_inertia;
                self.tracks[TrackSide::Right as usize].angular_velocity = r_omega + impulse * l_inertia;
            }
        }
    }

    pub(crate) fn pre_step(&mut self, world: &mut World, input: TrackedVehicleInput, math: &dyn DetMath) {
        if input.forward.abs() > 0.0
            || input.brake > 0.0
            || !self.transmission.allow_sleep()
            || !self.engine.allow_sleep()
        {
            world.wake_body(self.chassis_id);
        }
        // Wheel casts run strictly in ascending wheel index order.
        for w in &mut self.wheels {
            w.steer_angle = 0.0;
            w.update_contact(world, self.chassis_id, self.category_bits, math);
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
    }

    pub(crate) fn substep_drivetrain(&mut self, input: TrackedVehicleInput, h: f32) {
        let forward_input = det_clamp(input.forward, -1.0, 1.0);
        let left_ratio = det_clamp(input.left_ratio, -1.0, 1.0);
        let right_ratio = det_clamp(input.right_ratio, -1.0, 1.0);
        let brake_input = det_clamp(input.brake, 0.0, 1.0);

        for t in &mut self.tracks {
            t.angular_velocity *= det_max(0.0, 1.0 - t.settings.angular_damping * h);
        }

        // Update engine RPM from track speed when engaged, or from flywheel torque when disengaged.
        let mut can_engine_apply_torque = false;
        if self.transmission.current_gear != 0 && self.transmission.clutch_friction > 1.0e-3 {
            let trans_ratio = self.transmission.current_ratio();
            let forward = trans_ratio >= 0.0;
            let mut fastest = if forward { -FLT_MAX } else { FLT_MAX };
            for t in &self.tracks {
                let speed = t.angular_velocity * t.settings.differential_ratio;
                if forward {
                    fastest = det_max(fastest, speed);
                } else {
                    fastest = det_min(fastest, speed);
                }
                for &wi in &t.settings.wheels {
                    if wi < self.wheels.len() && self.wheels[wi].grounded {
                        can_engine_apply_torque = true;
                        break;
                    }
                }
            }
            if fastest > -FLT_MAX && fastest < FLT_MAX {
                self.engine
                    .set_current_rpm(fastest * trans_ratio * ANGULAR_VELOCITY_TO_RPM);
            }
        } else {
            self.engine.apply_damping(h);
            let throttle = if self.transmission.settings.mode == super::drivetrain::TransmissionMode::Manual {
                forward_input.abs()
            } else {
                0.0
            };
            let torque = self.engine.get_torque(throttle);
            self.engine.apply_torque(torque, h);
        }

        // Only allow upshifts when both tracks run in the same direction.
        self.transmission.update(
            h,
            self.engine.current_rpm,
            forward_input,
            left_ratio * right_ratio > 0.0 && can_engine_apply_torque,
        );

        let trans_ratio = self.transmission.current_ratio();
        let trans_torque =
            self.transmission.clutch_friction * trans_ratio * self.engine.get_torque(forward_input.abs());
        let ratios = [left_ratio, right_ratio];
        if trans_torque != 0.0 {
            for (ti, t) in self.tracks.iter_mut().enumerate() {
                let ratio = ratios[ti];
                if ratio == 0.0 {
                    continue;
                }
                let max_omega = self.engine.current_rpm
                    / (trans_ratio * t.settings.differential_ratio * ratio * ANGULAR_VELOCITY_TO_RPM)
                    * 1.001;
                let diff_torque = t.settings.differential_ratio * ratio * trans_torque;
                if t.angular_velocity * max_omega < 0.0 || t.angular_velocity.abs() < max_omega.abs() {
                    let inertia = det_max(t.settings.inertia, 1.0e-4);
                    t.angular_velocity += diff_torque * h / inertia;
                }
            }
        }

        self.sync_left_right_tracks(left_ratio, right_ratio);

        // Apply per-track brake and build per-wheel TireDriveModulation.
        for (ti, t) in self.tracks.iter_mut().enumerate() {
            let driven_radius = self
                .wheels
                .get(t.settings.driven_wheel)
                .map_or(0.35, |w| det_max(w.def.radius, 1.0e-3));
            let inertia = det_max(t.settings.inertia, 1.0e-4);
            let mut grounded_count = 0usize;
            let mut total_radius = 0.0f32;
            for &wi in &t.settings.wheels {
                if let Some(w) = self.wheels.get(wi)
                    && w.grounded
                {
                    grounded_count += 1;
                    total_radius += det_max(w.def.radius, 1.0e-3);
                }
            }

            let mut brake_torque = brake_input * t.settings.max_brake_torque;
            let mut locked = false;
            let mut brake_force_per_wheel = 0.0f32;
            if brake_torque > 0.0 {
                let lock_torque = t.angular_velocity.abs() * inertia / h;
                if brake_torque >= lock_torque {
                    t.angular_velocity = 0.0;
                    locked = true;
                    let remaining = if lock_torque < 1.0e-2 * brake_torque {
                        brake_torque
                    } else {
                        det_max(brake_torque - lock_torque, 0.0)
                    };
                    brake_torque = remaining;
                    if total_radius > 0.0 {
                        brake_force_per_wheel = brake_torque / total_radius;
                    }
                } else {
                    t.angular_velocity -= sign_nonzero(t.angular_velocity) * brake_torque * h / inertia;
                }
            }

            self.substep_track_omega_pre[ti] = t.angular_velocity;
            self.substep_track_locked[ti] = locked;

            let tread_speed = t.angular_velocity * driven_radius;
            let inv_inertia_share = if locked || grounded_count == 0 {
                0.0
            } else {
                (grounded_count as f32) * (driven_radius * driven_radius) / inertia
            };

            for &wi in &t.settings.wheels {
                if let Some(w) = self.wheels.get_mut(wi) {
                    let r = det_max(w.def.radius, 1.0e-3);
                    w.angular_velocity = tread_speed / r;
                    w.locked_by_brake = locked;
                    w.locked_brake_force = brake_force_per_wheel;
                    if let Some(j) = w.tire_joint.as_mut() {
                        j.set_brake_force(brake_force_per_wheel);
                    }
                    w.substep_modulation = TireDriveModulation {
                        drive_active: true,
                        locked_brake: locked,
                        target_rolling_velocity: tread_speed,
                        inv_wheel_inertia_term: inv_inertia_share,
                        max_drive_impulse: FLT_MAX,
                        brush_active: false,
                        lateral_scale: 1.0,
                        rolling_scale: 1.0,
                    };
                }
            }
        }
    }

    pub(crate) fn post_substep_track_reaction(&mut self, h: f32) {
        let two_pi = 2.0 * PI;
        for ti in 0..2 {
            let driven_radius = self
                .wheels
                .get(self.tracks[ti].settings.driven_wheel)
                .map_or(0.35, |w| det_max(w.def.radius, 1.0e-3));
            let inertia = det_max(self.tracks[ti].settings.inertia, 1.0e-4);
            let mut sum_imp = 0.0f32;
            for &wi in &self.tracks[ti].settings.wheels {
                if let Some(w) = self.wheels.get_mut(wi) {
                    if let Some(j) = w.tire_joint.as_ref() {
                        let imp = j.rolling_impulse();
                        w.last_rolling_impulse = imp;
                        sum_imp += imp;
                    } else {
                        w.last_rolling_impulse = 0.0;
                    }
                }
            }
            if self.substep_track_locked[ti] {
                self.tracks[ti].angular_velocity = 0.0;
            } else {
                self.tracks[ti].angular_velocity =
                    self.substep_track_omega_pre[ti] - (sum_imp * driven_radius) / inertia;
            }
            let tread_speed = self.tracks[ti].angular_velocity * driven_radius;
            for &wi in &self.tracks[ti].settings.wheels {
                if let Some(w) = self.wheels.get_mut(wi) {
                    let r = det_max(w.def.radius, 1.0e-3);
                    w.angular_velocity = tread_speed / r;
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
    }
}

impl DetState for TrackedVehicle {
    const STATE_TAG: [u8; 8] = *b"TRKVEHIC";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        w.i32(self.chassis_id.raw());
        w.u64(self.category_bits);
        w.u32(self.wheels.len() as u32);
        for wh in &self.wheels {
            wh.save(w);
        }
        self.engine.save(w);
        self.transmission.save(w);
        self.tracks[0].save(w);
        self.tracks[1].save(w);
        w.u32(self.anti_roll_bars.len() as u32);
        for arb in &self.anti_roll_bars {
            arb.save(w);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let chassis_id = BodyId::from_raw(r.i32()?);
        let category_bits = r.u64()?;
        let wlen = r.u32()? as usize;
        let mut wheels = Vec::with_capacity(wlen.min(64));
        for _ in 0..wlen {
            wheels.push(WheelState::load(r)?);
        }
        let engine = VehicleEngine::load(r)?;
        let transmission = VehicleTransmission::load(r)?;
        let t0 = VehicleTrack::load(r)?;
        let t1 = VehicleTrack::load(r)?;
        let alen = r.u32()? as usize;
        let mut anti_roll_bars = Vec::with_capacity(alen.min(16));
        for _ in 0..alen {
            anti_roll_bars.push(VehicleAntiRollBar::load(r)?);
        }
        Ok(Self {
            chassis_id,
            category_bits,
            wheels,
            engine,
            transmission,
            tracks: [t0, t1],
            anti_roll_bars,
            substep_track_omega_pre: [0.0; 2],
            substep_track_locked: [false; 2],
        })
    }
}

impl StateHash for TrackedVehicle {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.chassis_id.raw()) as u64);
        m.u64(self.category_bits);
        m.u64(self.wheels.len() as u64);
        for wh in &self.wheels {
            wh.hash_into(m);
        }
        self.engine.hash_into(m);
        self.transmission.hash_into(m);
        self.tracks[0].hash_into(m);
        self.tracks[1].hash_into(m);
        m.u64(self.anti_roll_bars.len() as u64);
        for arb in &self.anti_roll_bars {
            arb.hash_into(m);
        }
    }
}

struct TrackedBatchHook<'a> {
    vehicles: &'a mut [TrackedVehicle],
    inputs: &'a [TrackedVehicleInput],
    prepared_arbs: Vec<Vec<PreparedAntiRollRow>>,
}

impl SubstepConstraintHook for TrackedBatchHook<'_> {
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
        }
    }

    fn pre_solve_substep(&mut self, _world: &World, _states: &mut [BodyState], ctx: &StepContext) {
        for (vi, v) in self.vehicles.iter_mut().enumerate() {
            let input = self.inputs.get(vi).copied().unwrap_or_default();
            v.substep_drivetrain(input, ctx.h);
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
        }
    }

    fn post_solve_substep(&mut self, _world: &World, _states: &mut [BodyState], ctx: &StepContext) {
        for v in self.vehicles.iter_mut() {
            v.post_substep_track_reaction(ctx.h);
        }
    }
}

/// Step `world` together with a slice of [`TrackedVehicle`]s inside the Soft Step substeps.
///
/// Road-wheel casts execute strictly in ascending vehicle and wheel index order.
pub fn step_tracked_vehicles(
    world: &mut World,
    vehicles: &mut [TrackedVehicle],
    inputs: &[TrackedVehicleInput],
    dt: f32,
    math: &dyn DetMath,
) {
    let _span = tracing::trace_span!("phys_core.step_tracked_vehicles", count = vehicles.len()).entered();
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
    let mut hook = TrackedBatchHook {
        vehicles,
        inputs,
        prepared_arbs: Vec::new(),
    };
    world.step_with_hook(dt, &mut hook);
    for v in hook.vehicles.iter_mut() {
        for w in &mut v.wheels {
            w.read_back_telemetry(world);
        }
    }
}

/// Spawn Regia's default 10-road-wheel sample tracked vehicle into `world` at `(position, rotation)`.
///
/// Five overlapping road wheels per track (`radius = 0.42 m`, spacing `0.78 m`) use
/// [`VehicleCollisionTester::Cylinder`] casts so tracks climb a `0.1 m` kerb cleanly without
/// tunneling, pivot in place, and climb a `30 deg` grade.
pub fn spawn_sample_tracked(
    world: &mut World,
    position: Vec3,
    rotation: Quaternion,
    category_bits: u64,
) -> Result<TrackedVehicle, BodyError> {
    let half_extents = Vec3::new(2.25, 0.45, 1.35);
    let volume = 8.0 * half_extents.x * half_extents.y * half_extents.z;
    let target_mass = 4000.0f32;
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

    let mut md =
        Shape::cuboid(half_extents.x, half_extents.y, half_extents.z).mass_data(target_mass / volume);
    md.center = Vec3::new(0.0, -0.15, 0.0);
    world.set_mass_data(chassis_id, md);

    let x_positions = [1.56f32, 0.78, 0.0, -0.78, -1.56];
    let z_track = 1.25f32;
    let mut wheels = Vec::with_capacity(10);
    let mut left_indices = Vec::with_capacity(5);
    let mut right_indices = Vec::with_capacity(5);

    for &x in &x_positions {
        let make_road_wheel = |z: f32| WheelDef {
            mount: Vec3::new(x, -0.18, z),
            suspension_travel: 0.34,
            rest_length: 0.38,
            radius: 0.42,
            half_width: 0.22,
            hertz: 2.4,
            rebound_damping: 0.90,
            bump_damping: 0.65,
            stop_hertz: 0.0,
            stop_damping: 0.0,
            max_suspension_force: 90_000.0,
            lateral_friction: 1.35,
            rolling_friction: 3.5,
            surface_friction_reference: 0.6,
            rolling_resistance: 0.025,
            force_height: 0.12,
            inertia: 1.5,
            angular_damping: 0.2,
            max_steer_angle: 0.0,
            max_brake_torque: 3000.0,
            max_hand_brake_torque: 0.0,
            tester: VehicleCollisionTester::default(),
        };
        left_indices.push(wheels.len());
        wheels.push(make_road_wheel(-z_track));
        right_indices.push(wheels.len());
        wheels.push(make_road_wheel(z_track));
    }

    let engine = VehicleEngineSettings {
        max_torque: 650.0,
        min_rpm: 500.0,
        max_rpm: 4000.0,
        inertia: 0.8,
        angular_damping: 0.3,
        ..VehicleEngineSettings::default()
    };
    let transmission = VehicleTransmissionSettings {
        gear_ratios: vec![4.2, 3.0, 2.0, 1.2],
        reverse_gear_ratios: vec![-4.2, -3.0],
        switch_time: 0.2,
        clutch_release_time: 0.15,
        switch_latency: 0.35,
        shift_up_rpm: 3500.0,
        shift_down_rpm: 1000.0,
        clutch_strength: 18.0,
        ..VehicleTransmissionSettings::default()
    };
    let left_track = VehicleTrackSettings {
        driven_wheel: left_indices[0],
        wheels: left_indices,
        inertia: 12.0,
        angular_damping: 0.5,
        max_brake_torque: 20_000.0,
        differential_ratio: 6.0,
    };
    let right_track = VehicleTrackSettings {
        driven_wheel: right_indices[0],
        wheels: right_indices,
        inertia: 12.0,
        angular_damping: 0.5,
        max_brake_torque: 20_000.0,
        differential_ratio: 6.0,
    };
    let anti_roll_bars = vec![
        VehicleAntiRollBar::new(0, 1, 20_000.0),
        VehicleAntiRollBar::new(8, 9, 20_000.0),
    ];

    Ok(TrackedVehicle::new(TrackedVehicleDef {
        chassis_id,
        category_bits,
        wheels,
        engine,
        transmission,
        tracks: [left_track, right_track],
        anti_roll_bars,
    }))
}

#[inline]
fn sign_nonzero(x: f32) -> f32 {
    if x < 0.0 { -1.0 } else { 1.0 }
}
