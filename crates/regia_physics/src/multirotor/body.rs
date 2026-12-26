// SPDX-License-Identifier: MPL-2.0
//! Multirotor rigid-body simulation, motor lag, aerodynamics and ECS driver (ADR-15927).

use std::f32::consts::TAU;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_detsim::math as det_math;
use regia_scene::Transform;
use regia_scene::layers::LayerParked;
use tracing::debug_span;

use crate::aero::{AeroEnvironment, ISA_SEA_LEVEL_DENSITY, isa_density};
use crate::backend::{BodyDesc, BodyOps, ShapeOps};
use crate::components::{
    BodyKind, Collider, ColliderHandle, ColliderShape, ExternalForce, Mass, PhysicsPose, PreviousPhysicsPose,
    RigidBody, RigidBodyHandle, Velocity,
};
use crate::layers::PhysicsLayers;
use crate::vehicle::checked_pose;
use crate::world::{Gravity, PhysicsWorld};

use super::control::{
    ControlStepEnv, FlightControllerState, FlightMode, FlightPhase, MultirotorCommand, MultirotorTelemetry,
    RotorTelemetry, multirotor_attitude,
};
use super::seam::{MultirotorBodySeam, MultirotorImpulse, MultirotorWrench};
use super::{FORWARD, MAX_ROTORS, MultirotorConfig, MultirotorError, RotorMixer, UP, compute_mixer};

/// Live multirotor flight body coupled to a physics world via [`MultirotorBodySeam`].
#[derive(Debug, Clone)]
pub struct Multirotor {
    config: MultirotorConfig,
    mixer: RotorMixer,
    chassis: RigidBodyHandle,
    chassis_collider: Option<ColliderHandle>,
    controller: FlightControllerState,
    rotor_rpms: [f32; MAX_ROTORS],
    boost_throttle: f32,
    telemetry: MultirotorTelemetry,
    last_command: MultirotorCommand,
    steps: u64,
}

impl Multirotor {
    /// Creates a multirotor body in `physics` (using the narrow `BodyOps`/`ShapeOps` facade) with
    /// explicit mass and inertia.
    ///
    /// # Errors
    /// Returns [`MultirotorError`] on invalid config or non-finite pose/velocity.
    pub fn spawn(
        physics: &mut PhysicsWorld,
        config: MultirotorConfig,
        translation: Vec3,
        rotation: Quat,
        linear_velocity: Vec3,
    ) -> Result<Self, MultirotorError> {
        Self::spawn_for_entity(
            physics,
            Entity::PLACEHOLDER,
            config,
            translation,
            rotation,
            linear_velocity,
        )
    }

    /// Creates a multirotor body bound to a specific ECS `entity` in `physics`.
    ///
    /// # Errors
    /// Returns [`MultirotorError`] on invalid config or non-finite pose/velocity.
    pub(crate) fn spawn_for_entity(
        physics: &mut PhysicsWorld,
        entity: Entity,
        config: MultirotorConfig,
        translation: Vec3,
        rotation: Quat,
        linear_velocity: Vec3,
    ) -> Result<Self, MultirotorError> {
        config.validate()?;
        let mixer = compute_mixer(&config.rotors, config.center_of_mass)?;
        let pose = checked_pose(translation, rotation).map_err(|_| MultirotorError::InvalidPose)?;
        if !linear_velocity.is_finite() {
            return Err(MultirotorError::InvalidPose);
        }

        let body_comp = RigidBody {
            kind: BodyKind::Dynamic,
            linear_damping: 0.0,
            angular_damping: 0.0,
            gravity_scale: 1.0,
            ccd: true,
            can_sleep: false,
            ..RigidBody::default()
        };
        let mass_comp = Mass::Explicit {
            mass: config.mass,
            center_of_mass: config.center_of_mass,
            principal_inertia: config.inertia,
        };
        let (chassis, _) = BodyOps::insert_body(
            physics,
            entity,
            BodyDesc::Full {
                body: &body_comp,
                mass: Some(&mass_comp),
            },
            pose,
        );
        // Zero density so explicit `Mass` defines exact mass and principal inertia.
        let collider_comp = Collider {
            shape: ColliderShape::Box {
                half_extents: config.chassis_half_extents,
            },
            density: 0.0,
            ..Collider::default()
        };
        let layers = PhysicsLayers::default();
        let chassis_collider =
            ShapeOps::insert_collider_for(physics, entity, chassis, &collider_comp, &layers)
                .map(|(id, _)| id);
        // Materialize explicit mass properties onto the staged body immediately so step-0 readback
        // and step-0 impulses see exact mass and inertia before the first solver step.
        {
            let handle = chassis.to_handle();
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            {
                let PhysicsWorld {
                    bodies, colliders, ..
                } = physics;
                let store = bodies.store_mut_untracked();
                let colliders_set = colliders.untracked_mut();
                if let Some(rb) = store.set.get_mut(handle) {
                    rb.recompute_mass_properties_from_colliders(colliders_set);
                }
            }
            #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
            {
                let PhysicsWorld {
                    bodies, colliders, ..
                } = physics;
                if let Some(rb) = bodies.get_mut(handle) {
                    rb.recompute_mass_properties_from_colliders(colliders);
                }
            }
        }
        if linear_velocity != Vec3::ZERO {
            BodyOps::set_body_velocity(physics, chassis, linear_velocity, Vec3::ZERO);
        }

        Self::from_existing_body(config, mixer, chassis, chassis_collider, pose, linear_velocity)
    }

    /// Attaches a multirotor flight controller to an already-created dynamic body handle (for
    /// custom or standalone [`MultirotorBodySeam`] backends).
    ///
    /// # Errors
    /// Returns [`MultirotorError`] on invalid config or singular rotor layout.
    pub fn attach(
        config: MultirotorConfig,
        chassis: RigidBodyHandle,
        translation: Vec3,
        rotation: Quat,
        linear_velocity: Vec3,
    ) -> Result<Self, MultirotorError> {
        config.validate()?;
        let mixer = compute_mixer(&config.rotors, config.center_of_mass)?;
        let pose = checked_pose(translation, rotation).map_err(|_| MultirotorError::InvalidPose)?;
        if !linear_velocity.is_finite() {
            return Err(MultirotorError::InvalidPose);
        }
        Self::from_existing_body(config, mixer, chassis, None, pose, linear_velocity)
    }

    fn from_existing_body(
        config: MultirotorConfig,
        mixer: RotorMixer,
        chassis: RigidBodyHandle,
        chassis_collider: Option<ColliderHandle>,
        pose: (Vec3, Quat),
        linear_velocity: Vec3,
    ) -> Result<Self, MultirotorError> {
        let mut rotor_rpms = [0.0_f32; MAX_ROTORS];
        let mut rotors = Vec::with_capacity(config.rotors.len());
        for (i, r) in config.rotors.iter().enumerate() {
            rotor_rpms[i] = r.idle_rpm;
            let norm = (r.idle_rpm / r.max_rpm).clamp(0.0, 1.0);
            let thrust = r.max_thrust_n * norm * norm;
            let torque = -r.spin.sign() * r.torque_ratio_m * thrust;
            rotors.push(RotorTelemetry {
                position: r.position,
                spin: r.spin,
                rpm: r.idle_rpm,
                normalized_rpm: norm,
                thrust_n: thrust,
                load: (thrust / r.max_thrust_n).clamp(0.0, 1.0),
                reaction_torque_nm: torque,
            });
        }
        let (heading_rad, pitch_rad, roll_rad) = multirotor_attitude(pose.1);
        let body_velocity = pose.1.inverse() * linear_velocity;
        let controller = FlightControllerState::new(pose.0, pose.1);
        let telemetry = MultirotorTelemetry {
            position: pose.0,
            rotation: pose.1,
            linear_velocity,
            body_velocity,
            angular_velocity: Vec3::ZERO,
            body_rates: Vec3::ZERO,
            speed: linear_velocity.length(),
            altitude: pose.0.y,
            heading_rad,
            pitch_rad,
            roll_rad,
            boost_throttle: 0.0,
            boost_thrust_n: 0.0,
            mode: FlightMode::Stabilized,
            phase: FlightPhase::Normal,
            tumble_rotations: 0.0,
            last_flip_duration_s: None,
            last_recovery_duration_s: None,
            rotors,
            steps: 0,
        };
        Ok(Self {
            config,
            mixer,
            chassis,
            chassis_collider,
            controller,
            rotor_rpms,
            boost_throttle: 0.0,
            telemetry,
            last_command: MultirotorCommand::default(),
            steps: 0,
        })
    }

    /// Rigid-body handle of the drone chassis.
    #[must_use]
    pub fn chassis(&self) -> RigidBodyHandle {
        self.chassis
    }

    /// Collider handle of the drone chassis, if spawned with one.
    #[must_use]
    pub fn chassis_collider(&self) -> Option<ColliderHandle> {
        self.chassis_collider
    }

    /// Airframe and controller configuration.
    #[must_use]
    pub fn config(&self) -> &MultirotorConfig {
        &self.config
    }

    /// Latest flight telemetry snapshot (per-rotor RPM, load, body velocity, phase).
    #[must_use]
    pub fn telemetry(&self) -> &MultirotorTelemetry {
        &self.telemetry
    }

    /// Last sanitized command applied.
    #[must_use]
    pub fn last_command(&self) -> MultirotorCommand {
        self.last_command
    }

    /// Number of fixed steps executed.
    #[must_use]
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Applies an external world-space linear and/or angular impulse (e.g. a blast or shock wave)
    /// through `seam`.
    ///
    /// # Errors
    /// Returns [`MultirotorError::InvalidPose`] if any impulse component is non-finite, or
    /// [`MultirotorError::ChassisMissing`] if the body is missing or not dynamic.
    pub fn apply_impulse<S: MultirotorBodySeam>(
        &mut self,
        seam: &mut S,
        impulse: MultirotorImpulse,
    ) -> Result<(), MultirotorError> {
        if !impulse.linear.is_finite() || !impulse.angular.is_finite() {
            return Err(MultirotorError::InvalidPose);
        }
        if !seam.apply_impulse(self.chassis, impulse) {
            return Err(MultirotorError::ChassisMissing);
        }
        Ok(())
    }

    /// Advances the multirotor flight controller and actuators by one fixed step `dt` and writes
    /// the resulting net force and torque through `seam`.
    ///
    /// Allocation-free in steady state.
    ///
    /// # Errors
    /// Returns [`MultirotorError::InvalidTimeStep`] or [`MultirotorError::ChassisMissing`].
    pub fn update<S: MultirotorBodySeam>(
        &mut self,
        seam: &mut S,
        command: MultirotorCommand,
        env: &AeroEnvironment,
        gravity: Vec3,
        external_wrench: MultirotorWrench,
        dt: f32,
    ) -> Result<(), MultirotorError> {
        if !(dt.is_finite() && dt > 0.0) {
            return Err(MultirotorError::InvalidTimeStep);
        }
        let body = seam
            .read_body(self.chassis)
            .ok_or(MultirotorError::ChassisMissing)?;
        let cmd = command.sanitized();

        let altitude = body.translation.y - env.sea_level_y;
        let density = isa_density(altitude);
        let density_ratio = (density / ISA_SEA_LEVEL_DENSITY).clamp(0.15, 2.0);

        let control = self.controller.step(
            &self.config,
            &self.mixer,
            &body,
            &cmd,
            ControlStepEnv {
                gravity,
                sea_level_y: env.sea_level_y,
                density_ratio,
                dt,
            },
        );

        let mut net_force_body = Vec3::ZERO;
        let mut net_torque_body = Vec3::ZERO;

        // 1. Per-rotor motor lag, thrust and reaction torque.
        for (i, rotor) in self.config.rotors.iter().enumerate() {
            let thrust_cmd = control.rotor_thrust_cmds[i].clamp(rotor.idle_thrust_n(), rotor.max_thrust_n);
            let target_norm = det_math::sqrt((thrust_cmd / rotor.max_thrust_n).clamp(0.0, 1.0));
            let target_rpm = (target_norm * rotor.max_rpm).clamp(rotor.idle_rpm, rotor.max_rpm);
            let prev_rpm = self.rotor_rpms[i];
            let tau = if target_rpm >= prev_rpm {
                rotor.spin_up_tau_s
            } else {
                rotor.spin_down_tau_s
            };
            let next_rpm = if tau > 1.0e-5 {
                let alpha = 1.0 - det_math::exp(-dt / tau);
                prev_rpm + (target_rpm - prev_rpm) * alpha
            } else {
                target_rpm
            };
            self.rotor_rpms[i] = next_rpm.clamp(rotor.idle_rpm, rotor.max_rpm);

            let norm_rpm = (self.rotor_rpms[i] / rotor.max_rpm).clamp(0.0, 1.0);
            let thrust_n = rotor.max_thrust_n * density_ratio * norm_rpm * norm_rpm;
            let reaction_torque_nm = -rotor.spin.sign() * rotor.torque_ratio_m * thrust_n;

            let arm = rotor.position - body.center_of_mass;
            let rotor_force = UP * thrust_n;
            net_force_body += rotor_force;
            net_torque_body += arm.cross(rotor_force) + UP * reaction_torque_nm;

            // Motor load in 0..=1: aerodynamic drag torque fraction plus spin-up effort.
            let steady_load = (norm_rpm * norm_rpm).clamp(0.0, 1.0);
            let accel_effort = ((target_rpm - prev_rpm) / rotor.max_rpm).max(0.0) * 1.5;
            let load = (0.75 * steady_load + 0.25 * (steady_load + accel_effort).min(1.0)).clamp(0.0, 1.0);

            if let Some(slot) = self.telemetry.rotors.get_mut(i) {
                slot.rpm = self.rotor_rpms[i];
                slot.normalized_rpm = norm_rpm;
                slot.thrust_n = thrust_n;
                slot.load = load;
                slot.reaction_torque_nm = reaction_torque_nm;
            }
        }

        // 2. Rear jet boost thruster with first-order spool lag.
        let boost_cfg = &self.config.boost;
        let boost_tau = if control.boost_cmd >= self.boost_throttle {
            boost_cfg.spool_up_tau_s
        } else {
            boost_cfg.spool_down_tau_s
        };
        if boost_tau > 1.0e-5 {
            let alpha = 1.0 - det_math::exp(-dt / boost_tau);
            self.boost_throttle += (control.boost_cmd - self.boost_throttle) * alpha;
        } else {
            self.boost_throttle = control.boost_cmd;
        }
        self.boost_throttle = self.boost_throttle.clamp(0.0, 1.0);
        let boost_thrust_n = self.boost_throttle * boost_cfg.max_thrust_n;
        if boost_thrust_n > 0.0 {
            let dir = boost_cfg.direction.normalize_or(FORWARD);
            let boost_force = dir * boost_thrust_n;
            let arm = boost_cfg.position - body.center_of_mass;
            net_force_body += boost_force;
            net_torque_body += arm.cross(boost_force);
        }

        // 3. Anisotropic quadratic airframe drag, linear rotor-disk drag and rotational drag.
        let air_vel_world = body.linear_velocity - env.wind;
        let air_vel_body = body.rotation.inverse() * air_vel_world;
        let q_half = 0.5 * density;
        let drag_body = Vec3::new(
            -q_half * self.config.drag_area.x * air_vel_body.x * air_vel_body.x.abs()
                - self.config.rotor_linear_drag * air_vel_body.x,
            -q_half * self.config.drag_area.y * air_vel_body.y * air_vel_body.y.abs(),
            -q_half * self.config.drag_area.z * air_vel_body.z * air_vel_body.z.abs()
                - self.config.rotor_linear_drag * air_vel_body.z,
        );
        let body_rates = body.rotation.inverse() * body.angular_velocity;
        let ang_drag_body = Vec3::new(
            -self.config.angular_drag_linear.x * body_rates.x
                - self.config.angular_drag_quad.x * body_rates.x * body_rates.x.abs(),
            -self.config.angular_drag_linear.y * body_rates.y
                - self.config.angular_drag_quad.y * body_rates.y * body_rates.y.abs(),
            -self.config.angular_drag_linear.z * body_rates.z
                - self.config.angular_drag_quad.z * body_rates.z * body_rates.z.abs(),
        );
        net_force_body += drag_body;
        net_torque_body += ang_drag_body;

        // 4. Transform wrench to world space and write through the narrow seam.
        let mut world_force = body.rotation * net_force_body + external_wrench.force;
        let mut world_torque = body.rotation * net_torque_body + external_wrench.torque;
        if !(world_force.is_finite() && world_torque.is_finite()) {
            world_force = Vec3::ZERO;
            world_torque = Vec3::ZERO;
        }
        if !seam.set_wrench(
            self.chassis,
            MultirotorWrench {
                force: world_force,
                torque: world_torque,
            },
        ) {
            return Err(MultirotorError::ChassisMissing);
        }

        // 5. Update telemetry snapshot.
        let (heading_rad, pitch_rad, roll_rad) = multirotor_attitude(body.rotation);
        self.telemetry.position = body.translation;
        self.telemetry.rotation = body.rotation;
        self.telemetry.linear_velocity = body.linear_velocity;
        self.telemetry.body_velocity = body.rotation.inverse() * body.linear_velocity;
        self.telemetry.angular_velocity = body.angular_velocity;
        self.telemetry.body_rates = body_rates;
        self.telemetry.speed = body.linear_velocity.length();
        self.telemetry.altitude = altitude;
        self.telemetry.heading_rad = heading_rad;
        self.telemetry.pitch_rad = pitch_rad;
        self.telemetry.roll_rad = roll_rad;
        self.telemetry.boost_throttle = self.boost_throttle;
        self.telemetry.boost_thrust_n = boost_thrust_n;
        self.telemetry.mode = cmd.mode;
        self.telemetry.phase = self.controller.phase;
        self.telemetry.tumble_rotations = self.controller.tumble_angle_rad / TAU;
        self.telemetry.last_flip_duration_s = self.controller.last_flip_duration_s;
        self.telemetry.last_recovery_duration_s = self.controller.last_recovery_duration_s;
        self.last_command = cmd;
        self.steps += 1;
        self.telemetry.steps = self.steps;
        Ok(())
    }
}

/// ECS component holding a live [`Multirotor`] instance on a drone entity.
#[derive(Component, Debug, Clone)]
pub struct MultirotorController {
    /// Live multirotor dynamics and flight controller.
    pub multirotor: Multirotor,
    /// Last step error, if any.
    pub last_error: Option<MultirotorError>,
}

/// Spawns a multirotor entity into `world` with its physics body, collider, [`Transform`],
/// [`Velocity`], [`MultirotorController`], [`MultirotorCommand`] and [`MultirotorTelemetry`].
///
/// # Errors
/// Returns [`MultirotorError::NoPhysicsWorld`] or a config/pose validation error; no entity is
/// left behind on error.
pub fn spawn_multirotor(
    world: &mut World,
    config: MultirotorConfig,
    translation: Vec3,
    rotation: Quat,
    linear_velocity: Vec3,
) -> Result<Entity, MultirotorError> {
    if !world.contains_resource::<PhysicsWorld>() {
        return Err(MultirotorError::NoPhysicsWorld);
    }
    let entity = world.spawn_empty().id();
    let spawn_result = {
        let mut physics = world.resource_mut::<PhysicsWorld>();
        Multirotor::spawn_for_entity(
            &mut physics,
            entity,
            config,
            translation,
            rotation,
            linear_velocity,
        )
    };
    let multirotor = match spawn_result {
        Ok(drone) => drone,
        Err(err) => {
            let _ = world.despawn(entity);
            return Err(err);
        }
    };
    let chassis = multirotor.chassis();
    let collider = multirotor.chassis_collider();
    let telemetry = multirotor.telemetry().clone();
    let pose_t = telemetry.position;
    let pose_r = telemetry.rotation;
    let mut e = world.entity_mut(entity);
    e.insert((
        chassis,
        Transform {
            translation: pose_t,
            rotation: pose_r,
            scale: Vec3::ONE,
        },
        Velocity {
            linear: linear_velocity,
            angular: Vec3::ZERO,
        },
        PhysicsPose {
            translation: pose_t,
            rotation: pose_r,
        },
        PreviousPhysicsPose {
            translation: pose_t,
            rotation: pose_r,
        },
        MultirotorController {
            multirotor,
            last_error: None,
        },
        MultirotorCommand::default(),
        telemetry,
    ));
    if let Some(ch) = collider {
        e.insert(ch);
    }
    Ok(entity)
}

/// ECS query for active multirotors driven each fixed step.
type DriveMultirotorsQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut MultirotorController,
        Option<&'static mut MultirotorCommand>,
        Option<&'static mut MultirotorTelemetry>,
        Option<&'static ExternalForce>,
    ),
    Without<LayerParked>,
>;

/// Fixed-step ECS system driving every [`MultirotorController`] in deterministic spawn order.
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn drive_multirotors(
    fixed: Option<Res<FixedTime>>,
    physics: Option<ResMut<PhysicsWorld>>,
    gravity: Option<Res<Gravity>>,
    env: Option<Res<AeroEnvironment>>,
    order: Option<Res<regia_ecs::spawn_order::SpawnOrder<MultirotorController>>>,
    mut drones: DriveMultirotorsQuery,
    mut drive: Local<Vec<Entity>>,
) {
    let (Some(fixed), Some(mut physics)) = (fixed, physics) else {
        return;
    };
    let _span = debug_span!("drive_multirotors").entered();
    let env = env.as_deref().copied().unwrap_or_default();
    let gravity_vec = gravity
        .map(|g| crate::convert::from_rapier_vec3(g.0))
        .unwrap_or(Vec3::new(0.0, -9.81, 0.0));
    let dt = fixed.step().as_secs_f32();

    drive.clear();
    drive.extend(drones.iter().map(|(entity, _, _, _, _)| entity));
    drive.sort_unstable_by_key(|entity| crate::step::spawn_key(order.as_deref(), *entity));

    for entity in drive.iter().copied() {
        let Ok((_, mut controller, mut command, telemetry_comp, ext_force)) = drones.get_mut(entity) else {
            continue;
        };
        let cmd = command.as_deref().copied().unwrap_or_default();
        if let Some(ref mut c) = command {
            if c.trigger_flip_and_burn {
                c.trigger_flip_and_burn = false;
            }
            if c.cancel_flip_and_burn {
                c.cancel_flip_and_burn = false;
            }
        }
        let ext = ext_force
            .map(|f| MultirotorWrench {
                force: f.force,
                torque: f.torque,
            })
            .unwrap_or_default();
        let error = controller
            .multirotor
            .update(&mut *physics, cmd, &env, gravity_vec, ext, dt)
            .err();
        if controller.last_error != error {
            controller.last_error = error;
        }
        if let Some(mut out) = telemetry_comp {
            *out = controller.multirotor.telemetry().clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::multirotor::control::attitude_quat;

    #[test]
    fn mixer_pseudoinverse_recovers_unit_wrench_for_quad_and_hex() {
        for config in [MultirotorConfig::quad_x(), MultirotorConfig::hex_x()] {
            let mixer = compute_mixer(&config.rotors, config.center_of_mass).expect("valid mixer");
            let requests = [
                (40.0_f32, 0.0_f32, 0.0_f32, 0.0_f32),
                (40.0, 2.5, 0.0, 0.0),
                (40.0, 0.0, 0.5, 0.0),
                (40.0, 0.0, 0.0, -3.0),
            ];
            for (t_req, tx_req, ty_req, tz_req) in requests {
                let mut f_sum = 0.0_f32;
                let mut tx = 0.0_f32;
                let mut ty = 0.0_f32;
                let mut tz = 0.0_f32;
                for (i, rotor) in config.rotors.iter().enumerate() {
                    let row = mixer.rows[i];
                    let ti = row.x * t_req + row.y * tx_req + row.z * ty_req + row.w * tz_req;
                    let r = rotor.position - config.center_of_mass;
                    f_sum += ti;
                    tx += -r.z * ti;
                    ty += -rotor.spin.sign() * rotor.torque_ratio_m * ti;
                    tz += r.x * ti;
                }
                assert!((f_sum - t_req).abs() < 1.0e-4, "thrust {f_sum} vs {t_req}");
                assert!((tx - tx_req).abs() < 1.0e-4, "pitch {tx} vs {tx_req}");
                assert!((ty - ty_req).abs() < 1.0e-4, "yaw {ty} vs {ty_req}");
                assert!((tz - tz_req).abs() < 1.0e-4, "roll {tz} vs {tz_req}");
            }
        }
    }

    #[test]
    fn singular_all_cw_layout_is_rejected() {
        let mut bad = MultirotorConfig::quad_x();
        for r in &mut bad.rotors {
            r.spin = crate::multirotor::SpinDirection::Cw;
        }
        let err = bad.validate().expect_err("all-CW quad cannot control yaw");
        assert_eq!(err.code(), "drone_singular_mixer");
    }

    #[test]
    fn attitude_round_trips_deterministically() {
        for (h, p, r) in [(0.0, 0.0, 0.0), (0.6, 0.25, -0.3), (-1.4, -0.35, 0.4)] {
            let q = attitude_quat(h, p, r);
            let (h2, p2, r2) = multirotor_attitude(q);
            assert!((h2 - h).abs() < 1.0e-5, "heading {h2} vs {h}");
            assert!((p2 - p).abs() < 1.0e-5, "pitch {p2} vs {p}");
            assert!((r2 - r).abs() < 1.0e-5, "roll {r2} vs {r}");
        }
    }

    #[test]
    fn multirotor_flight_path_calls_no_platform_libm() {
        const FORBIDDEN: [&str; 21] = [
            ".sin()",
            ".cos()",
            ".tan()",
            ".sin_cos()",
            ".asin()",
            ".acos()",
            ".atan()",
            ".atan2(",
            ".exp()",
            ".exp2()",
            ".exp_m1()",
            ".ln()",
            ".log(",
            ".log2()",
            ".log10()",
            ".powf(",
            ".powi(",
            ".tanh()",
            ".hypot(",
            ".cbrt()",
            "Quat::from_",
        ];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/multirotor");
        for name in ["mod.rs", "seam.rs", "control.rs", "body.rs"] {
            let path = src.join(name);
            let text = std::fs::read_to_string(&path).expect("read source");
            for (idx, line) in text
                .lines()
                .enumerate()
                .take_while(|(_, l)| l.trim() != "#[cfg(test)]")
            {
                let code = line.split("//").next().unwrap_or_default();
                if FORBIDDEN.iter().any(|f| code.contains(f)) && !code.contains("Quat::from_xyzw") {
                    panic!(
                        "platform libm on multirotor flight path: {}:{}: {}",
                        name,
                        idx + 1,
                        line.trim()
                    );
                }
            }
        }
    }
}
