// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for playable multirotor drones (`regia_physics::multirotor`,
//! `regia_framework::drone`, ADR-15927, `book/agents/drone-flight.md`).
//!
//! - `drone.spawn`: spawns a quad/hex multirotor body with optional gimbal/chase camera and
//!   procedural 3D visual model.
//! - `drone.command`: sets flight mode, attitude/rate/altitude/velocity setpoints, rear boost,
//!   flip-and-burn trigger, automatic recovery flag, camera view toggle (`first_person`,
//!   `third_person`, `toggle`), gimbal angles and wind.
//! - `drone.apply_impulse`: applies a world-space linear and/or angular impulse (e.g. a blast or
//!   shock wave) through the narrow multirotor body seam.
//! - `drone.state`: reports live pose, world and body velocities, angular rates, attitude, phase,
//!   tumble rotations, recovery/flip durations, per-rotor RPM/load/thrust/torque and camera/model
//!   visibility.

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_framework::drone::model::spawn_playable_drone;
use regia_framework::drone::{DroneBindings, DroneCameraController, DroneViewMode, DroneVisualModel};
use regia_physics::aero::AeroEnvironment;
use regia_physics::multirotor::{
    FlightMode, FlightPhase, MultirotorBodySeam, MultirotorCommand, MultirotorConfig, MultirotorController,
    MultirotorError, MultirotorImpulse, MultirotorLayout, spawn_multirotor,
};
use regia_physics::{Gravity, PhysicsWorld};
use regia_scene::Transform;
use regia_scene::components::Visibility;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

fn arr3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn arr4(q: Quat) -> Value {
    json!([q.x, q.y, q.z, q.w])
}

fn no_physics() -> RpcError {
    RpcError::not_found(
        "no PhysicsWorld in this app",
        "add regia_physics::PhysicsPlugin and regia_framework::drone::DronePlugin",
    )
}

fn not_a_drone(entity: Entity) -> RpcError {
    RpcError::not_found(
        format!("entity {} has no MultirotorController", entity.to_bits()),
        "drone.state lists active drone entities",
    )
}

fn drone_error(err: &MultirotorError) -> RpcError {
    match err {
        MultirotorError::NoPhysicsWorld => no_physics(),
        _ => RpcError::new(
            INVALID_PARAMS,
            err.code(),
            err.to_string(),
            "see book/agents/drone-flight.md",
        ),
    }
}

fn entity_opt(params: &Value) -> Result<Option<Entity>, RpcError> {
    match params.get("entity").filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(Entity::try_from_bits)
            .map(Some)
            .ok_or_else(|| {
                RpcError::invalid_params("`entity` must be an entity id (u64 from drone.spawn / drone.state)")
            }),
    }
}

fn opt_f32(params: &Value, field: &str) -> Result<Option<f32>, RpcError> {
    match params.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| n.is_finite())
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a finite number"))),
    }
}

fn opt_bool(params: &Value, field: &str) -> Result<Option<bool>, RpcError> {
    match params.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a boolean"))),
    }
}

fn opt_str<'a>(params: &'a Value, field: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a string"))),
    }
}

fn opt_vec3(params: &Value, field: &str) -> Result<Option<Vec3>, RpcError> {
    match params.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => {
            let items = value
                .as_array()
                .filter(|a| a.len() == 3)
                .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be [x, y, z]")))?;
            let mut out = [0.0_f32; 3];
            for (slot, item) in out.iter_mut().zip(items) {
                *slot = item
                    .as_f64()
                    .map(|n| n as f32)
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must hold finite numbers")))?;
            }
            Ok(Some(Vec3::from_array(out)))
        }
    }
}

fn opt_quat(params: &Value, field: &str) -> Result<Option<Quat>, RpcError> {
    match params.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => {
            let items = value
                .as_array()
                .filter(|a| a.len() == 4)
                .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be [x, y, z, w]")))?;
            let mut out = [0.0_f32; 4];
            for (slot, item) in out.iter_mut().zip(items) {
                *slot = item
                    .as_f64()
                    .map(|n| n as f32)
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must hold finite numbers")))?;
            }
            let q = Quat::from_xyzw(out[0], out[1], out[2], out[3]);
            if q.length_squared() < 1.0e-8 {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "drone_invalid_pose",
                    "`rotation` must be a non-zero quaternion",
                    "pass a unit quaternion [x, y, z, w], e.g. [0, 0, 0, 1]",
                ));
            }
            Ok(Some(q.normalize()))
        }
    }
}

fn command_json(cmd: &MultirotorCommand) -> Value {
    json!({
        "mode": cmd.mode.name(),
        "pitch": cmd.pitch,
        "roll": cmd.roll,
        "yaw": cmd.yaw,
        "climb": cmd.climb,
        "collective": cmd.collective,
        "boost": cmd.boost,
        "altitude_hold": cmd.altitude_hold,
        "target_altitude": cmd.target_altitude,
        "target_heading_deg": cmd.target_heading_rad.map(f32::to_degrees),
        "target_velocity": cmd.target_velocity.map(arr3),
        "auto_recovery": cmd.auto_recovery,
    })
}

fn drone_model_visible(world: &mut World, drone: Entity) -> Option<bool> {
    let mut query = world.query::<(&DroneVisualModel, &Visibility)>();
    query
        .iter(world)
        .find(|(m, _)| m.drone == drone)
        .map(|(_, vis)| *vis != Visibility::Hidden)
}

/// `drone.spawn`: spawns a quad or hex multirotor drone with optional gimbal/chase camera and
/// procedural 3D visual model.
pub(crate) fn spawn(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<PhysicsWorld>() {
        return Err(no_physics());
    }
    let layout = match opt_str(params, "layout")? {
        None => MultirotorLayout::QuadX,
        Some(raw) => MultirotorLayout::from_name(raw).ok_or_else(|| {
            RpcError::new(
                INVALID_PARAMS,
                "drone_invalid_layout",
                format!("unknown drone layout `{raw}`"),
                "use `quad_x` or `hex_x`",
            )
        })?,
    };
    let view_mode = match opt_str(params, "view_mode")? {
        None => DroneViewMode::FirstPersonGimbal,
        Some(raw) => DroneViewMode::from_name(raw).ok_or_else(|| {
            RpcError::new(
                INVALID_PARAMS,
                "drone_invalid_view",
                format!("unknown drone camera view `{raw}`"),
                "use `first_person` or `third_person`",
            )
        })?,
    };
    let position = opt_vec3(params, "position")?.unwrap_or(Vec3::new(0.0, 10.0, 0.0));
    let rotation = opt_quat(params, "rotation")?.unwrap_or(Quat::IDENTITY);
    let velocity = opt_vec3(params, "velocity")?.unwrap_or(Vec3::ZERO);
    let with_camera = opt_bool(params, "with_camera")?.unwrap_or(true);
    let bind_input = opt_bool(params, "bind_input")?.unwrap_or(false);

    let mut config = MultirotorConfig::for_layout(layout);
    if let Some(mass) = opt_f32(params, "mass")? {
        config.mass = mass;
    }
    if let Some(boost) = opt_f32(params, "boost_thrust")? {
        config.boost.max_thrust_n = boost;
    }
    config.validate().map_err(|e| drone_error(&e))?;

    let g_mag = world.get_resource::<Gravity>().map_or(9.81_f32, |g| {
        regia_physics::convert::from_rapier_vec3(g.0).length()
    });
    let hover_collective = config.hover_collective(g_mag);
    let rotor_count = config.rotors.len();
    let mass = config.mass;

    let (entity, camera_entity, model_entity) = if with_camera {
        let spawned = spawn_playable_drone(world, config, position, rotation, velocity, view_mode)
            .map_err(|e| drone_error(&e))?;
        if let Some(mut bindings) = world.get_mut::<DroneBindings>(spawned.drone) {
            bindings.enabled = bind_input;
        }
        (spawned.drone, Some(spawned.camera), Some(spawned.model))
    } else {
        let entity =
            spawn_multirotor(world, config, position, rotation, velocity).map_err(|e| drone_error(&e))?;
        if bind_input {
            world.entity_mut(entity).insert(DroneBindings::default());
        }
        (entity, None, None)
    };

    let model_visible = drone_model_visible(world, entity);
    Ok(json!({
        "entity": entity.to_bits(),
        "camera_entity": camera_entity.map(Entity::to_bits),
        "model_entity": model_entity.map(Entity::to_bits),
        "layout": layout.name(),
        "rotors": rotor_count,
        "mass": mass,
        "hover_collective": hover_collective,
        "view_mode": camera_entity.map(|_| view_mode.name()),
        "model_visible": model_visible,
    }))
}

/// `drone.command`: updates flight mode, setpoints, boost, flip-and-burn trigger, auto-recovery,
/// camera view mode and gimbal angles on one drone.
pub(crate) fn command(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = entity_opt(params)?.ok_or_else(|| {
        RpcError::invalid_params("`entity` (u64 from drone.spawn / drone.state) is required")
    })?;
    if world.get::<MultirotorController>(entity).is_none() {
        return Err(not_a_drone(entity));
    }

    let mode = match opt_str(params, "mode")? {
        None => None,
        Some(raw) => Some(FlightMode::from_name(raw).ok_or_else(|| {
            RpcError::new(
                INVALID_PARAMS,
                "drone_invalid_mode",
                format!("unknown flight mode `{raw}`"),
                "use `stabilized` or `acro`",
            )
        })?),
    };
    let pitch = opt_f32(params, "pitch")?;
    let roll = opt_f32(params, "roll")?;
    let yaw = opt_f32(params, "yaw")?;
    let climb = opt_f32(params, "climb")?;
    let collective = opt_f32(params, "collective")?;
    let boost = opt_f32(params, "boost")?;
    let altitude_hold = opt_bool(params, "altitude_hold")?;
    let target_altitude = opt_f32(params, "target_altitude")?;
    let clear_target_altitude = opt_bool(params, "clear_target_altitude")?.unwrap_or(false);
    let target_heading_deg = opt_f32(params, "target_heading_deg")?;
    let clear_target_heading = opt_bool(params, "clear_target_heading")?.unwrap_or(false);
    let target_velocity = opt_vec3(params, "target_velocity")?;
    let clear_target_velocity = opt_bool(params, "clear_target_velocity")?.unwrap_or(false);
    let flip_and_burn = opt_bool(params, "flip_and_burn")?;
    let cancel_flip = opt_bool(params, "cancel_flip")?;
    let auto_recovery = opt_bool(params, "auto_recovery")?;
    let gimbal_pitch_deg = opt_f32(params, "gimbal_pitch_deg")?;
    let gimbal_yaw_deg = opt_f32(params, "gimbal_yaw_deg")?;
    let wind = opt_vec3(params, "wind")?;
    let camera_view_raw = opt_str(params, "camera_view")?.map(str::to_string);
    if let Some(ref raw) = camera_view_raw
        && raw != "toggle"
        && DroneViewMode::from_name(raw).is_none()
    {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "drone_invalid_view",
            format!("unknown camera_view `{raw}`"),
            "use `first_person`, `third_person` or `toggle`",
        ));
    }

    let before = world
        .get::<MultirotorCommand>(entity)
        .copied()
        .unwrap_or_default();
    let mut after = before;
    if let Some(m) = mode {
        after.mode = m;
    }
    if let Some(v) = pitch {
        after.pitch = v;
    }
    if let Some(v) = roll {
        after.roll = v;
    }
    if let Some(v) = yaw {
        after.yaw = v;
    }
    if let Some(v) = climb {
        after.climb = v;
    }
    if let Some(v) = collective {
        after.collective = v;
    }
    if let Some(v) = boost {
        after.boost = v;
    }
    if let Some(v) = altitude_hold {
        after.altitude_hold = v;
    }
    if clear_target_altitude {
        after.target_altitude = None;
    } else if let Some(v) = target_altitude {
        after.target_altitude = Some(v);
    }
    if clear_target_heading {
        after.target_heading_rad = None;
    } else if let Some(deg) = target_heading_deg {
        after.target_heading_rad = Some(deg.to_radians());
    }
    if clear_target_velocity {
        after.target_velocity = None;
    } else if let Some(v) = target_velocity {
        after.target_velocity = Some(v);
    }
    if let Some(v) = flip_and_burn {
        after.trigger_flip_and_burn = v;
    }
    if let Some(v) = cancel_flip {
        after.cancel_flip_and_burn = v;
    }
    if let Some(v) = auto_recovery {
        after.auto_recovery = v;
    }
    after = after.sanitized();
    world.entity_mut(entity).insert(after);

    if let Some(wind_vec) = wind {
        let mut env = world
            .get_resource::<AeroEnvironment>()
            .copied()
            .unwrap_or_default();
        env.wind = wind_vec;
        world.insert_resource(env);
    }

    // Update any camera targeting this drone and synchronize model visibility immediately.
    let mut active_view: Option<DroneViewMode> = None;
    {
        let mut cam_query = world.query::<&mut DroneCameraController>();
        for mut cam in cam_query.iter_mut(world) {
            if cam.target != entity {
                continue;
            }
            if let Some(ref raw) = camera_view_raw {
                if raw == "toggle" {
                    cam.toggle();
                } else if let Some(parsed) = DroneViewMode::from_name(raw) {
                    cam.set_view_mode(parsed);
                }
            }
            if let Some(deg) = gimbal_pitch_deg {
                cam.gimbal.pitch_rad = deg
                    .to_radians()
                    .clamp(cam.gimbal.min_pitch_rad, cam.gimbal.max_pitch_rad);
            }
            if let Some(deg) = gimbal_yaw_deg {
                cam.gimbal.yaw_offset_rad = deg.to_radians();
            }
            active_view = Some(cam.view_mode);
        }
    }
    if let Some(view) = active_view {
        let desired = if view == DroneViewMode::ThirdPersonChase {
            Visibility::Visible
        } else {
            Visibility::Hidden
        };
        let mut vis_query = world.query::<(&DroneVisualModel, &mut Visibility)>();
        for (model, mut vis) in vis_query.iter_mut(world) {
            if model.drone == entity && *vis != desired {
                *vis = desired;
            }
        }
    }

    let model_visible = drone_model_visible(world, entity);
    let current_wind = world
        .get_resource::<AeroEnvironment>()
        .copied()
        .unwrap_or_default()
        .wind;

    Ok(json!({
        "entity": entity.to_bits(),
        "command": command_json(&after),
        "view_mode": active_view.map(DroneViewMode::name),
        "model_visible": model_visible,
        "wind": arr3(current_wind),
    }))
}

/// `drone.apply_impulse`: applies a world-space linear and/or angular impulse (e.g. a shock wave)
/// to a multirotor drone through its narrow physics seam.
pub(crate) fn apply_impulse(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<PhysicsWorld>() {
        return Err(no_physics());
    }
    let entity = entity_opt(params)?.ok_or_else(|| {
        RpcError::invalid_params("`entity` (u64 from drone.spawn / drone.state) is required")
    })?;
    let linear = opt_vec3(params, "impulse")?.unwrap_or(Vec3::ZERO);
    let angular = opt_vec3(params, "torque_impulse")?.unwrap_or(Vec3::ZERO);

    let chassis = {
        let controller = world
            .get::<MultirotorController>(entity)
            .ok_or_else(|| not_a_drone(entity))?;
        controller.multirotor.chassis()
    };

    let (linvel, angvel) = {
        let mut physics = world.resource_mut::<PhysicsWorld>();
        let applied =
            MultirotorBodySeam::apply_impulse(&mut *physics, chassis, MultirotorImpulse { linear, angular });
        if !applied {
            return Err(drone_error(&MultirotorError::ChassisMissing));
        }
        let state = MultirotorBodySeam::read_body(&*physics, chassis)
            .ok_or_else(|| drone_error(&MultirotorError::ChassisMissing))?;
        (state.linear_velocity, state.angular_velocity)
    };

    Ok(json!({
        "entity": entity.to_bits(),
        "applied": true,
        "impulse": arr3(linear),
        "torque_impulse": arr3(angular),
        "linear_velocity": arr3(linvel),
        "angular_velocity": arr3(angvel),
    }))
}

/// `drone.state`: lists every multirotor drone (or the one named by `entity`) in entity order,
/// including per-rotor RPM/load, body velocity, phase, tumble/recovery metrics and camera view.
pub(crate) fn state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let only = entity_opt(params)?;
    if !world.contains_resource::<PhysicsWorld>() {
        return Err(no_physics());
    }
    let env = world
        .get_resource::<AeroEnvironment>()
        .copied()
        .unwrap_or_default();

    // Collect drone entities deterministically.
    let mut drone_entities: Vec<Entity> = {
        let mut q = world.query::<(Entity, &MultirotorController)>();
        q.iter(world).map(|(e, _)| e).collect()
    };
    drone_entities.sort_by_key(|e| (e.index().index(), e.to_bits()));

    if let Some(target) = only
        && !drone_entities.contains(&target)
    {
        return Err(not_a_drone(target));
    }

    // Snapshot camera states and model visibility per drone.
    let cameras: Vec<(Entity, DroneCameraController, Transform)> = {
        let mut q = world.query::<(Entity, &DroneCameraController, &Transform)>();
        q.iter(world).map(|(e, c, tf)| (e, *c, *tf)).collect()
    };
    let visuals: Vec<(Entity, bool)> = {
        let mut q = world.query::<(&DroneVisualModel, &Visibility)>();
        q.iter(world)
            .map(|(m, v)| (m.drone, *v != Visibility::Hidden))
            .collect()
    };

    let mut list = Vec::new();
    for entity in drone_entities {
        if only.is_some_and(|o| o != entity) {
            continue;
        }
        let Some(controller) = world.get::<MultirotorController>(entity) else {
            continue;
        };
        let drone = &controller.multirotor;
        let t = drone.telemetry();
        let rotors: Vec<Value> = t
            .rotors
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                json!({
                    "index": idx,
                    "position": arr3(r.position),
                    "spin": r.spin.name(),
                    "rpm": r.rpm,
                    "normalized_rpm": r.normalized_rpm,
                    "thrust_n": r.thrust_n,
                    "load": r.load,
                    "reaction_torque_nm": r.reaction_torque_nm,
                })
            })
            .collect();
        let model_visible = visuals.iter().find(|(d, _)| *d == entity).map(|(_, v)| *v);
        let cam_json = cameras
            .iter()
            .find(|(_, c, _)| c.target == entity)
            .map(|(cam_e, cam, tf)| {
                json!({
                    "entity": cam_e.to_bits(),
                    "view_mode": cam.view_mode.name(),
                    "model_visible": model_visible,
                    "position": arr3(tf.translation),
                    "rotation": arr4(tf.rotation),
                    "gimbal_pitch_deg": cam.gimbal.pitch_rad.to_degrees(),
                    "gimbal_yaw_deg": cam.gimbal.yaw_offset_rad.to_degrees(),
                })
            });

        list.push(json!({
            "entity": entity.to_bits(),
            "layout": drone.config().layout.name(),
            "mode": t.mode.name(),
            "phase": t.phase.name(),
            "position": arr3(t.position),
            "rotation": arr4(t.rotation),
            "linear_velocity": arr3(t.linear_velocity),
            "body_velocity": arr3(t.body_velocity),
            "angular_velocity": arr3(t.angular_velocity),
            "body_rates": arr3(t.body_rates),
            "speed": t.speed,
            "altitude": t.altitude,
            "heading_deg": t.heading_rad.to_degrees(),
            "pitch_deg": t.pitch_rad.to_degrees(),
            "roll_deg": t.roll_rad.to_degrees(),
            "boost_throttle": t.boost_throttle,
            "boost_thrust_n": t.boost_thrust_n,
            "tumble_rotations": t.tumble_rotations,
            "recovering": matches!(t.phase, FlightPhase::Tumbling | FlightPhase::Recovering),
            "last_flip_duration_s": t.last_flip_duration_s,
            "last_recovery_duration_s": t.last_recovery_duration_s,
            "rotors": rotors,
            "camera": cam_json,
            "steps": t.steps,
            "last_error": controller.last_error.as_ref().map(MultirotorError::code),
        }));
    }

    Ok(json!({
        "count": list.len(),
        "wind": arr3(env.wind),
        "sea_level_y": env.sea_level_y,
        "drones": list,
    }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use regia_framework::drone::DronePlugin;
    use regia_physics::PhysicsPlugin;
    use regia_scene::ScenePlugin;
    use serde_json::json;

    use super::*;

    fn test_app() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, ScenePlugin, PhysicsPlugin, DronePlugin));
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        app
    }

    fn err_code(err: &RpcError) -> Option<&str> {
        err.data.as_ref()?.get("code")?.as_str()
    }

    #[test]
    fn spawn_command_impulse_toggle_and_state_round_trip() {
        let mut app = test_app();
        let spawned = spawn(
            app.world_mut(),
            &json!({
                "layout": "quad_x",
                "position": [0.0, 120.0, 0.0],
                "with_camera": true,
                "view_mode": "first_person"
            }),
        )
        .expect("drone.spawn");
        let id = spawned["entity"].as_u64().expect("entity id");
        assert_eq!(spawned["layout"], "quad_x");
        assert_eq!(spawned["rotors"], 4);
        assert_eq!(spawned["view_mode"], "first_person");
        assert_eq!(spawned["model_visible"], false);

        // Toggle to third-person and fire boost.
        let cmd_res = command(
            app.world_mut(),
            &json!({
                "entity": id,
                "boost": 1.0,
                "target_altitude": 120.0,
                "camera_view": "toggle"
            }),
        )
        .expect("drone.command");
        assert_eq!(cmd_res["view_mode"], "third_person");
        assert_eq!(cmd_res["model_visible"], true);

        for _ in 0..30 {
            app.update();
        }

        let st = state(app.world_mut(), &json!({ "entity": id })).expect("drone.state");
        assert_eq!(st["count"], 1);
        let row = &st["drones"][0];
        assert!(row["speed"].as_f64().expect("speed") > 10.0);
        assert_eq!(row["rotors"].as_array().expect("rotors").len(), 4);
        assert_eq!(row["camera"]["view_mode"], "third_person");
        assert_eq!(row["camera"]["model_visible"], true);

        // Apply a shock impulse and verify velocity jumps immediately.
        let imp = apply_impulse(
            app.world_mut(),
            &json!({
                "entity": id,
                "impulse": [0.0, 10.0, 120.0],
                "torque_impulse": [2.4, 0.8, 1.8]
            }),
        )
        .expect("drone.apply_impulse");
        assert_eq!(imp["applied"], true);
        let ang = imp["angular_velocity"].as_array().expect("angvel");
        assert!(ang[0].as_f64().expect("wx").abs() > 10.0);
    }

    #[test]
    fn errors_match_documented_codes() {
        let mut empty = World::new();
        assert_eq!(
            err_code(&spawn(&mut empty, &json!({})).expect_err("no phys")),
            Some("F0003")
        );
        assert_eq!(
            err_code(&state(&mut empty, &json!({})).expect_err("no phys")),
            Some("F0003")
        );

        let mut app = test_app();
        assert_eq!(
            err_code(&spawn(app.world_mut(), &json!({ "layout": "tri" })).expect_err("bad layout")),
            Some("drone_invalid_layout")
        );
        assert_eq!(
            err_code(&spawn(app.world_mut(), &json!({ "view_mode": "ortho" })).expect_err("bad view")),
            Some("drone_invalid_view")
        );
        assert_eq!(
            err_code(&spawn(app.world_mut(), &json!({ "mass": -5.0 })).expect_err("bad mass")),
            Some("drone_invalid_config")
        );
        let spawned = spawn(app.world_mut(), &json!({})).expect("spawn");
        let id = spawned["entity"].as_u64().expect("id");
        assert_eq!(
            err_code(
                &command(app.world_mut(), &json!({ "entity": id, "mode": "hover" })).expect_err("bad mode")
            ),
            Some("drone_invalid_mode")
        );
    }
}
