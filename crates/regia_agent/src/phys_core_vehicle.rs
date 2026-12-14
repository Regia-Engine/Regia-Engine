// SPDX-License-Identifier: MPL-2.0
//! `physics.v2_vehicle_simulate`: run Regia's solver-substepped wheeled or tracked vehicle
//! (`regia_phys_core::vehicle`, ADR-14303) headlessly for scripted maneuvers or custom inputs.
//!
//! Stateless and read-only (`Permission::Read`): answers summary metrics, sampled telemetry trace
//! frames, and the final Strict deterministic `state_hash`. Refusals are `F0002` with
//! `data.reason`: `bad_params` or `steps_limit`.

use std::time::Instant;

use regia_phys_core::body::{BodyDef, BodyType, ShapeDef};
use regia_phys_core::constants::PI;
use regia_phys_core::det_math::{DetMath, PinnedLibm};
use regia_phys_core::float::{det_clamp, det_max, det_min};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Quaternion, Transform, Vec3, mul_add, mul_sub, sqrt};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::vehicle::{
    TrackedVehicleInput, WheeledVehicle, WheeledVehicleInput, quat_from_axis_angle, spawn_sample_car,
    spawn_sample_tracked, step_wheeled_vehicles,
};
use regia_phys_core::world::{World, WorldDef};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const HINT: &str = "see book/agents/phys-core-vehicles.md for parameters";
const DT: f32 = 1.0 / 60.0;
const MAX_STEPS: u32 = 3600;

fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, HINT);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

fn bad_params(message: impl Into<String>) -> RpcError {
    refused("bad_params", message)
}

fn create_ground(world: &mut World, slope: f32, math: &dyn DetMath) {
    let angle = -DetMath::atan2(math, slope, 1.0);
    let box_hull = Hull::make_transformed_box(
        400.0,
        1.0,
        400.0,
        Transform::new(Vec3::new(0.0, -1.0, 0.0), Quaternion::IDENTITY),
    );
    let mut def = BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(Shape::Hull(box_hull)));
    def.rotation = quat_from_axis_angle(Vec3::Z, angle, math);
    let _ = world.create_body(&def);
}

#[derive(Clone, Copy, Default)]
struct CustomStepInput {
    forward: f32,
    right: f32,
    brake: f32,
    hand_brake: f32,
    left_ratio: f32,
    right_ratio: f32,
}

fn parse_custom_inputs(params: &Value) -> Result<Vec<CustomStepInput>, RpcError> {
    let Some(val) = params.get("inputs") else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = val.as_array() else {
        return Err(bad_params("`inputs` must be an array of input objects"));
    };
    if arr.len() > MAX_STEPS as usize {
        return Err(refused(
            "steps_limit",
            format!("`inputs` has {} items; at most {MAX_STEPS} allowed", arr.len()),
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(bad_params(format!("`inputs[{idx}]` must be an object")));
        };
        let get = |k: &str, default: f32| -> Result<f32, RpcError> {
            match obj.get(k) {
                None | Some(Value::Null) => Ok(default),
                Some(v) => v
                    .as_f64()
                    .map(|n| n as f32)
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| bad_params(format!("`inputs[{idx}].{k}` must be a finite number"))),
            }
        };
        out.push(CustomStepInput {
            forward: det_clamp(get("forward", 0.0)?, -1.0, 1.0),
            right: det_clamp(get("right", 0.0)?, -1.0, 1.0),
            brake: det_clamp(get("brake", 0.0)?, 0.0, 1.0),
            hand_brake: det_clamp(get("hand_brake", 0.0)?, 0.0, 1.0),
            left_ratio: det_clamp(get("left_ratio", 1.0)?, -1.0, 1.0),
            right_ratio: det_clamp(get("right_ratio", 1.0)?, -1.0, 1.0),
        });
    }
    Ok(out)
}

fn chassis_angles_deg(q: Quaternion, math: &dyn DetMath) -> (f32, f32, f32) {
    let fwd = q.rotate(Vec3::X);
    let up = q.rotate(Vec3::Y);
    let right = q.rotate(Vec3::Z);
    let yaw = DetMath::atan2(math, -fwd.z, fwd.x) * 180.0 / PI;
    let pitch = DetMath::atan2(math, fwd.y, sqrt(det_max(1.0 - fwd.y * fwd.y, 0.0))) * 180.0 / PI;
    let world_up_yz = mul_sub(Vec3::Y, Vec3::Y.dot(fwd), fwd);
    let roll =
        DetMath::atan2(math, world_up_yz.dot(right), det_max(world_up_yz.dot(up), 1.0e-6)) * 180.0 / PI;
    (yaw, pitch, roll)
}

fn wheeled_maneuver_input(
    maneuver: &str,
    step: u32,
    custom: &[CustomStepInput],
    math: &dyn DetMath,
) -> WheeledVehicleInput {
    match maneuver {
        "launch" => {
            if step < 20 {
                WheeledVehicleInput {
                    brake: 1.0,
                    ..WheeledVehicleInput::default()
                }
            } else {
                WheeledVehicleInput {
                    forward: 1.0,
                    ..WheeledVehicleInput::default()
                }
            }
        }
        "brake" => {
            if step < 20 {
                WheeledVehicleInput {
                    brake: 1.0,
                    ..WheeledVehicleInput::default()
                }
            } else if step < 200 {
                WheeledVehicleInput {
                    forward: 1.0,
                    ..WheeledVehicleInput::default()
                }
            } else {
                WheeledVehicleInput {
                    brake: 1.0,
                    ..WheeledVehicleInput::default()
                }
            }
        }
        "slalom" => {
            if step < 20 {
                WheeledVehicleInput {
                    brake: 1.0,
                    ..WheeledVehicleInput::default()
                }
            } else if step < 110 {
                WheeledVehicleInput {
                    forward: 0.9,
                    ..WheeledVehicleInput::default()
                }
            } else {
                let t = (step - 110) as f32 * DT;
                WheeledVehicleInput {
                    forward: 0.45,
                    right: 0.48 * DetMath::sin(math, 2.0 * PI * 0.45 * t),
                    brake: 0.0,
                    hand_brake: 0.0,
                }
            }
        }
        "handbrake" => {
            if step < 20 {
                WheeledVehicleInput {
                    brake: 1.0,
                    ..WheeledVehicleInput::default()
                }
            } else if step < 140 {
                WheeledVehicleInput {
                    forward: 1.0,
                    ..WheeledVehicleInput::default()
                }
            } else if step < 210 {
                WheeledVehicleInput {
                    forward: 0.15,
                    right: 0.85,
                    brake: 0.0,
                    hand_brake: 1.0,
                }
            } else if step < 290 {
                // Countersteer and throttle out of the handbrake turn.
                WheeledVehicleInput {
                    forward: 0.65,
                    right: -0.25,
                    brake: 0.0,
                    hand_brake: 0.0,
                }
            } else {
                WheeledVehicleInput {
                    brake: 0.8,
                    ..WheeledVehicleInput::default()
                }
            }
        }
        "slope20" => WheeledVehicleInput {
            brake: 1.0,
            ..WheeledVehicleInput::default()
        },
        "custom" => {
            if custom.is_empty() {
                WheeledVehicleInput::default()
            } else {
                let c = custom[(step as usize).min(custom.len() - 1)];
                WheeledVehicleInput {
                    forward: c.forward,
                    right: c.right,
                    brake: c.brake,
                    hand_brake: c.hand_brake,
                }
            }
        }
        _ => WheeledVehicleInput::default(),
    }
}

fn tracked_maneuver_input(maneuver: &str, step: u32, custom: &[CustomStepInput]) -> TrackedVehicleInput {
    match maneuver {
        "pivot" => {
            if step < 30 {
                TrackedVehicleInput {
                    brake: 1.0,
                    ..TrackedVehicleInput::default()
                }
            } else {
                TrackedVehicleInput {
                    forward: 1.0,
                    left_ratio: 1.0,
                    right_ratio: -1.0,
                    brake: 0.0,
                }
            }
        }
        "slope30" => TrackedVehicleInput {
            forward: 1.0,
            left_ratio: 1.0,
            right_ratio: 1.0,
            brake: 0.0,
        },
        "kerb" => TrackedVehicleInput {
            forward: 0.75,
            left_ratio: 1.0,
            right_ratio: 1.0,
            brake: 0.0,
        },
        "custom" => {
            if custom.is_empty() {
                TrackedVehicleInput::default()
            } else {
                let c = custom[(step as usize).min(custom.len() - 1)];
                TrackedVehicleInput {
                    forward: c.forward,
                    left_ratio: c.left_ratio,
                    right_ratio: c.right_ratio,
                    brake: c.brake,
                }
            }
        }
        _ => TrackedVehicleInput::default(),
    }
}

/// `physics.v2_vehicle_simulate`: run Regia's solver-substepped wheeled, tracked, or 40-car lot
/// vehicle simulation headlessly and return telemetry traces, summary metrics, and the Strict hash.
pub fn simulate(params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!("physics.v2_vehicle_simulate").entered();
    let kind = params
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_params("`kind` must be \"wheeled\", \"tracked\", or \"lot40\""))?;

    let default_maneuver = match kind {
        "wheeled" => "launch",
        "tracked" => "pivot",
        "lot40" => "lot60s",
        other => {
            return Err(bad_params(format!(
                "`kind` is `{other}`; expected \"wheeled\", \"tracked\", or \"lot40\""
            )));
        }
    };
    let maneuver = match params.get("maneuver") {
        None | Some(Value::Null) => default_maneuver,
        Some(v) => v
            .as_str()
            .ok_or_else(|| bad_params("`maneuver` must be a string"))?,
    };

    let valid_maneuver = match kind {
        "wheeled" => matches!(
            maneuver,
            "launch" | "brake" | "slalom" | "handbrake" | "slope20" | "custom"
        ),
        "tracked" => matches!(maneuver, "pivot" | "slope30" | "kerb" | "custom"),
        "lot40" => matches!(maneuver, "lot60s"),
        _ => false,
    };
    if !valid_maneuver {
        return Err(bad_params(format!(
            "`maneuver` `{maneuver}` is not valid for kind `{kind}`"
        )));
    }

    let default_steps: u32 = match (kind, maneuver) {
        ("wheeled", "launch") => 260,
        ("wheeled", "brake") => 420,
        ("wheeled", "slalom") => 380,
        ("wheeled", "handbrake") => 360,
        ("wheeled", "slope20") => 360,
        ("wheeled", "custom") => 120,
        ("tracked", "pivot") => 270,
        ("tracked", "slope30") => 300,
        ("tracked", "kerb") => 300,
        ("tracked", "custom") => 120,
        ("lot40", _) => 3600,
        _ => 120,
    };

    let steps = match params.get("steps") {
        None | Some(Value::Null) => default_steps,
        Some(v) => match v.as_u64() {
            Some(0) | None => return Err(bad_params("`steps` must be an integer from 1 to 3600")),
            Some(n) if n > u64::from(MAX_STEPS) => {
                return Err(refused(
                    "steps_limit",
                    format!("`steps` is {n}; at most {MAX_STEPS} allowed"),
                ));
            }
            Some(n) => n as u32,
        },
    };

    let substeps = match params.get("substeps") {
        None | Some(Value::Null) => 4usize,
        Some(v) => match v.as_u64() {
            Some(n @ 1..=16) => n as usize,
            _ => return Err(bad_params("`substeps` must be an integer from 1 to 16")),
        },
    };

    let brush_enabled = match params.get("brush_enabled") {
        None | Some(Value::Null) => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad_params("`brush_enabled` must be a boolean"))?,
    };

    let trace_stride = match params.get("trace_stride") {
        None | Some(Value::Null) => 6u32,
        Some(v) => match v.as_u64() {
            Some(n @ 1..=60) => n as u32,
            _ => return Err(bad_params("`trace_stride` must be an integer from 1 to 60")),
        },
    };

    let custom = parse_custom_inputs(params)?;
    let math = PinnedLibm;

    match kind {
        "wheeled" => run_wheeled(
            maneuver,
            steps,
            substeps,
            brush_enabled,
            trace_stride,
            &custom,
            &math,
        ),
        "tracked" => run_tracked(maneuver, steps, substeps, trace_stride, &custom, &math),
        "lot40" => run_lot40(maneuver, steps, substeps, brush_enabled, trace_stride, &math),
        // invariant: the `default_maneuver` match above returns an error for every other kind.
        _ => unreachable!(),
    }
}

fn run_wheeled(
    maneuver: &str,
    steps: u32,
    substeps: usize,
    brush_enabled: bool,
    trace_stride: u32,
    custom: &[CustomStepInput],
    math: &dyn DetMath,
) -> Result<Value, RpcError> {
    let mut world = World::new(WorldDef {
        substeps,
        ..WorldDef::default()
    });
    let (start_pos, start_rot) = if maneuver == "slope20" {
        let angle = 20.0 * PI / 180.0;
        let (s, c) = DetMath::sin_cos(math, angle);
        create_ground(&mut world, s / c, math);
        let q = quat_from_axis_angle(Vec3::Z, -angle, math);
        (mul_add(Vec3::ZERO, 0.56, q.rotate(Vec3::Y)), q)
    } else {
        create_ground(&mut world, 0.0, math);
        (Vec3::new(0.0, 0.56, 0.0), Quaternion::IDENTITY)
    };
    let mut car = spawn_sample_car(&mut world, start_pos, start_rot, 0x10, brush_enabled)
        .map_err(|e| RpcError::internal(format!("spawn_sample_car failed: {e}")))?;

    let mut prev_pos = world.position(car.chassis_id);
    let mut prev_fwd = world.rotation(car.chassis_id).rotate(Vec3::X);
    let mut distance_m = 0.0f32;
    let mut peak_speed_mps = 0.0f32;
    let mut peak_lateral_mps = 0.0f32;
    let mut peak_roll_deg = 0.0f32;
    let mut peak_pitch_deg = 0.0f32;
    let mut total_yaw_deg = 0.0f32;
    let mut peak_slip = 0.0f32;
    let mut trace = Vec::new();

    for step in 0..steps {
        let input = wheeled_maneuver_input(maneuver, step, custom, math);
        car.step(&mut world, input, DT, math);

        let pos = world.position(car.chassis_id);
        let q = world.rotation(car.chassis_id);
        distance_m += (pos - prev_pos).length();
        prev_pos = pos;

        let fwd = q.rotate(Vec3::X);
        let cross_y = prev_fwd.z * fwd.x - prev_fwd.x * fwd.z;
        let dot_xz = prev_fwd.x * fwd.x + prev_fwd.z * fwd.z;
        total_yaw_deg += DetMath::atan2(math, cross_y, dot_xz) * 180.0 / PI;
        prev_fwd = fwd;

        let speed = car.forward_speed(&world);
        let lat = car.lateral_speed(&world);
        let (yaw_deg, pitch_deg, roll_deg) = chassis_angles_deg(q, math);
        peak_speed_mps = det_max(peak_speed_mps, speed.abs());
        peak_lateral_mps = det_max(peak_lateral_mps, lat.abs());
        peak_roll_deg = det_max(peak_roll_deg, roll_deg.abs());
        peak_pitch_deg = det_max(peak_pitch_deg, pitch_deg.abs());
        for w in &car.wheels {
            peak_slip = det_max(
                peak_slip,
                det_max(w.longitudinal_slip.abs(), w.lateral_slip.abs()),
            );
        }

        if step.is_multiple_of(trace_stride) || step + 1 == steps {
            let grounded = car.wheels.iter().filter(|w| w.grounded).count();
            trace.push(json!({
                "step": step,
                "t": step as f32 * DT,
                "x": pos.x,
                "y": pos.y,
                "z": pos.z,
                "yaw_deg": yaw_deg,
                "pitch_deg": pitch_deg,
                "roll_deg": roll_deg,
                "speed_mps": speed,
                "lateral_mps": lat,
                "rpm": car.engine.current_rpm,
                "gear": car.transmission.current_gear,
                "grounded": grounded,
                "steer_rad": car.wheels.first().map_or(0.0, |w| w.steer_angle),
                "fl_slip": car.wheels.first().map_or(0.0, |w| w.lateral_slip),
                "rl_slip": car.wheels.get(2).map_or(0.0, |w| w.longitudinal_slip),
                "saturated": car.wheels.iter().filter(|w| w.saturated).count(),
            }));
        }
    }

    let end_pos = world.position(car.chassis_id);
    let mut m = Mix::new(u64::from_le_bytes(*b"AGTV2WHL"));
    world.hash_into(&mut m);
    car.hash_into(&mut m);
    let state_hash = format!("{:016x}", m.finish());

    Ok(json!({
        "kind": "wheeled",
        "maneuver": maneuver,
        "steps": steps,
        "substeps": substeps,
        "brush_enabled": brush_enabled,
        "state_hash": state_hash,
        "summary": {
            "start_pos": [start_pos.x, start_pos.y, start_pos.z],
            "end_pos": [end_pos.x, end_pos.y, end_pos.z],
            "distance_m": distance_m,
            "peak_speed_mps": peak_speed_mps,
            "final_speed_mps": car.forward_speed(&world),
            "peak_lateral_mps": peak_lateral_mps,
            "peak_roll_deg": peak_roll_deg,
            "peak_pitch_deg": peak_pitch_deg,
            "total_yaw_deg": total_yaw_deg,
            "peak_slip": peak_slip,
            "final_gear": car.transmission.current_gear,
            "final_rpm": car.engine.current_rpm,
        },
        "trace": trace,
    }))
}

fn run_tracked(
    maneuver: &str,
    steps: u32,
    substeps: usize,
    trace_stride: u32,
    custom: &[CustomStepInput],
    math: &dyn DetMath,
) -> Result<Value, RpcError> {
    let mut world = World::new(WorldDef {
        substeps,
        ..WorldDef::default()
    });
    let (start_pos, start_rot) = if maneuver == "slope30" {
        let angle = 30.0 * PI / 180.0;
        let (s, c) = DetMath::sin_cos(math, angle);
        create_ground(&mut world, -(s / c), math);
        let q = quat_from_axis_angle(Vec3::Z, angle, math);
        (mul_add(Vec3::ZERO, 0.88, q.rotate(Vec3::Y)), q)
    } else {
        create_ground(&mut world, 0.0, math);
        if maneuver == "kerb" {
            let kerb = BodyDef::new(
                BodyType::Static,
                Vec3::new(7.0, 0.05, 0.0),
                ShapeDef::new(Shape::cuboid(1.5, 0.05, 6.0)),
            );
            let _ = world.create_body(&kerb);
        }
        (Vec3::new(0.0, 0.88, 0.0), Quaternion::IDENTITY)
    };
    let mut tank = spawn_sample_tracked(&mut world, start_pos, start_rot, 0x40)
        .map_err(|e| RpcError::internal(format!("spawn_sample_tracked failed: {e}")))?;

    let mut prev_pos = world.position(tank.chassis_id);
    let mut prev_fwd = world.rotation(tank.chassis_id).rotate(Vec3::X);
    let mut distance_m = 0.0f32;
    let mut peak_speed_mps = 0.0f32;
    let mut peak_lateral_mps = 0.0f32;
    let mut peak_roll_deg = 0.0f32;
    let mut peak_pitch_deg = 0.0f32;
    let mut total_yaw_deg = 0.0f32;
    let mut trace = Vec::new();

    for step in 0..steps {
        let input = tracked_maneuver_input(maneuver, step, custom);
        tank.step(&mut world, input, DT, math);

        let pos = world.position(tank.chassis_id);
        let q = world.rotation(tank.chassis_id);
        distance_m += (pos - prev_pos).length();
        prev_pos = pos;

        let fwd = q.rotate(Vec3::X);
        let cross_y = prev_fwd.z * fwd.x - prev_fwd.x * fwd.z;
        let dot_xz = prev_fwd.x * fwd.x + prev_fwd.z * fwd.z;
        total_yaw_deg += DetMath::atan2(math, cross_y, dot_xz) * 180.0 / PI;
        prev_fwd = fwd;

        let speed = tank.forward_speed(&world);
        let lateral_speed = world.linear_velocity(tank.chassis_id).dot(q.rotate(Vec3::Z));
        peak_lateral_mps = det_max(peak_lateral_mps, lateral_speed.abs());
        let (yaw_deg, pitch_deg, roll_deg) = chassis_angles_deg(q, math);
        peak_speed_mps = det_max(peak_speed_mps, speed.abs());
        peak_roll_deg = det_max(peak_roll_deg, roll_deg.abs());
        peak_pitch_deg = det_max(peak_pitch_deg, pitch_deg.abs());

        if step.is_multiple_of(trace_stride) || step + 1 == steps {
            let grounded = tank.wheels.iter().filter(|w| w.grounded).count();
            trace.push(json!({
                "step": step,
                "t": step as f32 * DT,
                "x": pos.x,
                "y": pos.y,
                "z": pos.z,
                "yaw_deg": yaw_deg,
                "pitch_deg": pitch_deg,
                "roll_deg": roll_deg,
                "speed_mps": speed,
                "lateral_mps": lateral_speed,
                "rpm": tank.engine.current_rpm,
                "gear": tank.transmission.current_gear,
                "grounded": grounded,
                "left_track_omega": tank.tracks[0].angular_velocity,
                "right_track_omega": tank.tracks[1].angular_velocity,
            }));
        }
    }

    let end_pos = world.position(tank.chassis_id);
    let mut m = Mix::new(u64::from_le_bytes(*b"AGTV2TRK"));
    world.hash_into(&mut m);
    tank.hash_into(&mut m);
    let state_hash = format!("{:016x}", m.finish());

    Ok(json!({
        "kind": "tracked",
        "maneuver": maneuver,
        "steps": steps,
        "substeps": substeps,
        "brush_enabled": false,
        "state_hash": state_hash,
        "summary": {
            "start_pos": [start_pos.x, start_pos.y, start_pos.z],
            "end_pos": [end_pos.x, end_pos.y, end_pos.z],
            "distance_m": distance_m,
            "peak_speed_mps": peak_speed_mps,
            "final_speed_mps": tank.forward_speed(&world),
            "peak_lateral_mps": peak_lateral_mps,
            "peak_roll_deg": peak_roll_deg,
            "peak_pitch_deg": peak_pitch_deg,
            "total_yaw_deg": total_yaw_deg,
            "final_gear": tank.transmission.current_gear,
            "final_rpm": tank.engine.current_rpm,
        },
        "trace": trace,
    }))
}

fn run_lot40(
    maneuver: &str,
    steps: u32,
    substeps: usize,
    brush_enabled: bool,
    trace_stride: u32,
    math: &dyn DetMath,
) -> Result<Value, RpcError> {
    let mut world = World::new(WorldDef {
        substeps,
        ..WorldDef::default()
    });
    create_ground(&mut world, 0.0, math);

    let mut cars: Vec<WheeledVehicle> = Vec::with_capacity(40);
    for row in 0..5 {
        for col in 0..8 {
            let x = (col as f32 - 3.5) * 14.0;
            let z = (row as f32 - 2.0) * 10.0;
            let car = spawn_sample_car(
                &mut world,
                Vec3::new(x, 0.56, z),
                Quaternion::IDENTITY,
                0x20,
                brush_enabled,
            )
            .map_err(|e| RpcError::internal(format!("spawn_sample_car failed: {e}")))?;
            cars.push(car);
        }
    }

    let mut inputs = vec![WheeledVehicleInput::default(); cars.len()];
    let mut worst_roll_deg = 0.0f32;
    let mut worst_min_up_y = 1.0f32;
    let mut step_ms = Vec::with_capacity(steps as usize);
    let mut trace = Vec::new();

    for step in 0..steps {
        let t = step as f32 * DT;
        let phase = step % 600;
        let (forward, brake) = if phase < 420 {
            (0.65, 0.0)
        } else if phase < 520 {
            (0.0, 0.85)
        } else {
            (0.35, 0.0)
        };
        for (i, inp) in inputs.iter_mut().enumerate() {
            *inp = WheeledVehicleInput {
                forward,
                right: 0.5 * DetMath::sin(math, 0.5 * t + i as f32),
                brake,
                hand_brake: 0.0,
            };
        }

        let t0 = Instant::now();
        step_wheeled_vehicles(&mut world, &mut cars, &inputs, DT, math);
        let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        step_ms.push(dt_ms);

        let mut step_max_roll = 0.0f32;
        for car in &cars {
            let q = world.rotation(car.chassis_id);
            let up = q.rotate(Vec3::Y);
            let (_, _, roll_deg) = chassis_angles_deg(q, math);
            worst_min_up_y = det_min(worst_min_up_y, up.y);
            step_max_roll = det_max(step_max_roll, roll_deg.abs());
            worst_roll_deg = det_max(worst_roll_deg, roll_deg.abs());
        }

        if step.is_multiple_of(trace_stride * 5) || step + 1 == steps {
            let lead = &cars[0];
            let lp = world.position(lead.chassis_id);
            trace.push(json!({
                "step": step,
                "t": t,
                "lead_x": lp.x,
                "lead_z": lp.z,
                "step_max_roll_deg": step_max_roll,
                "step_ms": dt_ms,
            }));
        }
    }

    let mut flipped_count = 0usize;
    for car in &cars {
        let up = world.rotation(car.chassis_id).rotate(Vec3::Y);
        if up.y < 0.5 {
            flipped_count += 1;
        }
    }
    let total_ms: f64 = step_ms.iter().sum();
    step_ms.sort_by(|a, b| a.total_cmp(b));
    let mean_ms = total_ms / (steps as f64);
    let p50_ms = step_ms[step_ms.len() / 2];
    let p99_ms = step_ms[(step_ms.len() * 99) / 100];
    let max_ms = *step_ms.last().unwrap_or(&0.0);

    let mut m = Mix::new(u64::from_le_bytes(*b"AGTV2LOT"));
    world.hash_into(&mut m);
    for car in &cars {
        car.hash_into(&mut m);
    }
    let state_hash = format!("{:016x}", m.finish());

    Ok(json!({
        "kind": "lot40",
        "maneuver": maneuver,
        "steps": steps,
        "substeps": substeps,
        "brush_enabled": brush_enabled,
        "state_hash": state_hash,
        "summary": {
            "vehicles": 40,
            "flipped_count": flipped_count,
            "worst_roll_deg": worst_roll_deg,
            "worst_min_up_y": worst_min_up_y,
            "wall_mean_ms": mean_ms,
            "wall_p50_ms": p50_ms,
            "wall_p99_ms": p99_ms,
            "wall_max_ms": max_ms,
        },
        "trace": trace,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheeled_maneuvers_succeed_and_match_schema() {
        let schema = crate::schema::method("physics.v2_vehicle_simulate").expect("schema");
        assert_eq!(schema.tool, "physics_v2_vehicle_simulate");

        for maneuver in ["launch", "brake", "slalom", "handbrake", "slope20"] {
            let res = simulate(&json!({
                "kind": "wheeled",
                "maneuver": maneuver,
                "steps": 60,
                "trace_stride": 10,
            }))
            .expect("wheeled maneuver");
            assert_eq!(res["kind"], "wheeled");
            assert_eq!(res["maneuver"], maneuver);
            assert!(res["state_hash"].as_str().unwrap_or("").len() == 16);
            assert!(!res["trace"].as_array().expect("vehicle trace array").is_empty());
        }
    }

    #[test]
    fn tracked_and_lot40_succeed_and_refusals_work() {
        for maneuver in ["pivot", "slope30", "kerb"] {
            let res = simulate(&json!({
                "kind": "tracked",
                "maneuver": maneuver,
                "steps": 60,
                "trace_stride": 15,
            }))
            .expect("tracked maneuver");
            assert_eq!(res["kind"], "tracked");
            assert!(res["state_hash"].as_str().unwrap_or("").len() == 16);
        }

        let lot = simulate(&json!({
            "kind": "lot40",
            "steps": 30,
            "trace_stride": 10,
        }))
        .expect("lot40");
        assert_eq!(lot["summary"]["flipped_count"], 0);

        let err = simulate(&json!({ "kind": "boat" })).expect_err("unsupported vehicle kind");
        assert_eq!(err.code, protocol::INVALID_PARAMS);
        let err = simulate(&json!({ "kind": "wheeled", "steps": 9999 })).expect_err("step limit");
        assert_eq!(
            err.data.as_ref().expect("structured refusal")["reason"],
            "steps_limit"
        );
    }

    // Minimal pure-Rust 2D RGBA canvas for driving-feel trajectory + telemetry screenshots.
    struct Canvas {
        w: usize,
        h: usize,
        buf: Vec<u8>,
    }

    impl Canvas {
        fn new(w: usize, h: usize, bg: [u8; 4]) -> Self {
            let mut buf = vec![0u8; w * h * 4];
            for px in buf.as_chunks_mut::<4>().0 {
                px.copy_from_slice(&bg);
            }
            Self { w, h, buf }
        }

        fn put(&mut self, x: i32, y: i32, c: [u8; 4]) {
            if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
                let idx = ((y as usize) * self.w + (x as usize)) * 4;
                self.buf[idx..idx + 4].copy_from_slice(&c);
            }
        }

        fn fill_rect(&mut self, x0: i32, y0: i32, w: i32, h: i32, c: [u8; 4]) {
            for y in y0..(y0 + h) {
                for x in x0..(x0 + w) {
                    self.put(x, y, c);
                }
            }
        }

        fn draw_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: i32, c: [u8; 4]) {
            let dx = (x1 - x0).abs();
            let dy = -(y1 - y0).abs();
            let sx = if x0 < x1 { 1 } else { -1 };
            let sy = if y0 < y1 { 1 } else { -1 };
            let mut err = dx + dy;
            let mut x = x0;
            let mut y = y0;
            loop {
                for oy in -thickness..=thickness {
                    for ox in -thickness..=thickness {
                        self.put(x + ox, y + oy, c);
                    }
                }
                if x == x1 && y == y1 {
                    break;
                }
                let e2 = 2 * err;
                if e2 >= dy {
                    err += dy;
                    x += sx;
                }
                if e2 <= dx {
                    err += dx;
                    y += sy;
                }
            }
        }

        fn save_png(&self, path: &std::path::Path) {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let file = std::fs::File::create(path).expect("create png");
            let mut enc = png::Encoder::new(file, self.w as u32, self.h as u32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer.write_image_data(&self.buf).expect("png data");
        }
    }

    fn render_maneuver_png(trace: &[Value], out_path: &std::path::Path) {
        let mut canvas = Canvas::new(1280, 720, [18, 22, 28, 255]);
        // Panel frames: left = top-down vehicle footprint & path (20..640, 20..700),
        // right = 3 stacked telemetry charts (660..1260): Speed, Yaw/Roll, Slip/RPM.
        canvas.fill_rect(20, 20, 620, 680, [26, 32, 40, 255]);
        for i in 0..3 {
            let y0 = 20 + i * 230;
            canvas.fill_rect(660, y0, 600, 210, [26, 32, 40, 255]);
        }
        if trace.len() < 2 {
            canvas.save_png(out_path);
            return;
        }

        // Compute world XZ bounds for top-down view.
        let mut min_x = f32::MAX;
        let mut max_x = -f32::MAX;
        let mut min_z = f32::MAX;
        let mut max_z = -f32::MAX;
        for pt in trace {
            let x = pt["x"].as_f64().unwrap_or(0.0) as f32;
            let z = pt["z"].as_f64().unwrap_or(0.0) as f32;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_z = min_z.min(z);
            max_z = max_z.max(z);
        }
        let span = (max_x - min_x).max(max_z - min_z).max(12.0) + 8.0;
        let cx = 0.5 * (min_x + max_x);
        let cz = 0.5 * (min_z + max_z);
        let to_px = |x: f32, z: f32| -> (i32, i32) {
            let px = 330.0 + ((x - cx) / span) * 560.0;
            let py = 360.0 + ((z - cz) / span) * 600.0;
            (px as i32, py as i32)
        };

        // 5 m grid lines.
        let g0x = ((cx - 0.5 * span) / 5.0).floor() as i32;
        let g1x = ((cx + 0.5 * span) / 5.0).ceil() as i32;
        for gx in g0x..=g1x {
            let (px, _) = to_px(gx as f32 * 5.0, cz);
            if (24..636).contains(&px) {
                canvas.draw_line(px, 24, px, 696, 0, [38, 46, 58, 255]);
            }
        }
        let g0z = ((cz - 0.5 * span) / 5.0).floor() as i32;
        let g1z = ((cz + 0.5 * span) / 5.0).ceil() as i32;
        for gz in g0z..=g1z {
            let (_, py) = to_px(cx, gz as f32 * 5.0);
            if (24..696).contains(&py) {
                canvas.draw_line(24, py, 636, py, 0, [38, 46, 58, 255]);
            }
        }

        // Trajectory path colored by tire saturation (cyan = grip, orange/red = sliding).
        for w in trace.windows(2) {
            let p0 = to_px(
                w[0]["x"].as_f64().unwrap_or(0.0) as f32,
                w[0]["z"].as_f64().unwrap_or(0.0) as f32,
            );
            let p1 = to_px(
                w[1]["x"].as_f64().unwrap_or(0.0) as f32,
                w[1]["z"].as_f64().unwrap_or(0.0) as f32,
            );
            let sat = w[1]["saturated"].as_u64().unwrap_or(0);
            let col = if sat >= 2 {
                [255, 95, 70, 255]
            } else if sat == 1 {
                [255, 195, 65, 255]
            } else {
                [70, 210, 240, 255]
            };
            canvas.draw_line(p0.0, p0.1, p1.0, p1.1, 1, col);
        }

        // Draw car footprints every ~10% of the trace so heading & drift angle are visible.
        let stride = (trace.len() / 12).max(1);
        for (idx, pt) in trace.iter().enumerate() {
            if !idx.is_multiple_of(stride) && idx + 1 != trace.len() {
                continue;
            }
            let x = pt["x"].as_f64().unwrap_or(0.0) as f32;
            let z = pt["z"].as_f64().unwrap_or(0.0) as f32;
            let yaw = (pt["yaw_deg"].as_f64().unwrap_or(0.0) as f32) * PI / 180.0;
            let (s, c) = (yaw.sin(), yaw.cos());
            // Forward = (c, -s), Right = (s, c).
            let corners_local = [(2.15f32, -0.90f32), (2.15, 0.90), (-2.15, 0.90), (-2.15, -0.90)];
            let corners: Vec<(i32, i32)> = corners_local
                .iter()
                .map(|&(lx, lz)| to_px(x + lx * c + lz * s, z - lx * s + lz * c))
                .collect();
            let col = if idx + 1 == trace.len() {
                [120, 255, 140, 255]
            } else {
                [220, 230, 245, 255]
            };
            for k in 0..4 {
                let a = corners[k];
                let b = corners[(k + 1) % 4];
                canvas.draw_line(a.0, a.1, b.0, b.1, 0, col);
            }
            // Nose marker.
            let nose = to_px(x + 2.5 * c, z - 2.5 * s);
            let ctr = to_px(x, z);
            canvas.draw_line(ctr.0, ctr.1, nose.0, nose.1, 1, [255, 220, 90, 255]);
        }

        // Plot helper for right-hand telemetry strip charts.
        let plot_series = |canvas: &mut Canvas, y0: i32, vals: &[f32], vmin: f32, vmax: f32, col: [u8; 4]| {
            let denom = (vmax - vmin).max(1.0e-4);
            // Zero reference line if in range.
            if vmin <= 0.0 && vmax >= 0.0 {
                let zy = y0 + 200 - (((0.0 - vmin) / denom) * 185.0) as i32;
                canvas.draw_line(665, zy, 1255, zy, 0, [60, 70, 85, 255]);
            }
            for i in 1..vals.len() {
                let x0 = 670 + ((i - 1) * 580 / (vals.len() - 1).max(1)) as i32;
                let x1 = 670 + (i * 580 / (vals.len() - 1).max(1)) as i32;
                let py0 = y0 + 200 - (((vals[i - 1].clamp(vmin, vmax) - vmin) / denom) * 185.0) as i32;
                let py1 = y0 + 200 - (((vals[i].clamp(vmin, vmax) - vmin) / denom) * 185.0) as i32;
                canvas.draw_line(x0, py0, x1, py1, 1, col);
            }
        };

        let speed: Vec<f32> = trace
            .iter()
            .map(|p| p["speed_mps"].as_f64().unwrap_or(0.0) as f32)
            .collect();
        let lateral: Vec<f32> = trace
            .iter()
            .map(|p| p["lateral_mps"].as_f64().unwrap_or(0.0) as f32)
            .collect();
        let roll: Vec<f32> = trace
            .iter()
            .map(|p| p["roll_deg"].as_f64().unwrap_or(0.0) as f32)
            .collect();
        let pitch: Vec<f32> = trace
            .iter()
            .map(|p| p["pitch_deg"].as_f64().unwrap_or(0.0) as f32)
            .collect();
        let rpm: Vec<f32> = trace
            .iter()
            .map(|p| p["rpm"].as_f64().unwrap_or(0.0) as f32 / 1000.0)
            .collect();
        let rl_slip: Vec<f32> = trace
            .iter()
            .map(|p| p["rl_slip"].as_f64().unwrap_or(0.0) as f32)
            .collect();

        // Chart 0: Forward speed (cyan, 0..25 m/s) + lateral speed (amber, -10..15 m/s scaled).
        plot_series(&mut canvas, 20, &speed, -2.0, 26.0, [70, 210, 240, 255]);
        plot_series(&mut canvas, 20, &lateral, -10.0, 10.0, [255, 185, 70, 255]);
        // Chart 1: Roll deg (magenta, -10..10) + Pitch deg (green, -10..10).
        plot_series(&mut canvas, 250, &roll, -10.0, 10.0, [240, 110, 220, 255]);
        plot_series(&mut canvas, 250, &pitch, -10.0, 10.0, [110, 235, 140, 255]);
        // Chart 2: Engine kRPM (yellow, 0..7) + Rear longitudinal slip (red, -2..4).
        plot_series(&mut canvas, 480, &rpm, 0.0, 7.0, [255, 225, 90, 255]);
        plot_series(&mut canvas, 480, &rl_slip, -2.0, 4.0, [255, 95, 70, 255]);

        canvas.save_png(out_path);
    }

    #[test]
    #[ignore = "generates driving telemetry and the release-mode 40-car lot benchmark"]
    fn capture_driving_feel_review_evidence() {
        let dir = match std::env::var_os("REGIA_S7_EVIDENCE_DIR") {
            Some(path) => std::path::PathBuf::from(path),
            None => regia_test_utils::unique_temp_dir("vehicle-evidence"),
        };
        let _ = std::fs::create_dir_all(&dir);

        for (maneuver, steps) in [
            ("launch", 260u32),
            ("brake", 420),
            ("slalom", 380),
            ("handbrake", 360),
        ] {
            let res = simulate(&json!({
                "kind": "wheeled",
                "maneuver": maneuver,
                "steps": steps,
                "substeps": 4,
                "brush_enabled": true,
                "trace_stride": 2,
            }))
            .expect("maneuver");
            let json_path = dir.join(format!("wheeled_{maneuver}.json"));
            std::fs::write(
                &json_path,
                serde_json::to_string_pretty(&res).expect("serializable vehicle result"),
            )
            .expect("write json");
            let png_path = dir.join(format!("wheeled_{maneuver}.png"));
            render_maneuver_png(res["trace"].as_array().expect("vehicle trace array"), &png_path);
            eprintln!(
                "FEEL [{maneuver}]: summary={} hash={}",
                res["summary"], res["state_hash"]
            );
        }

        for (maneuver, steps) in [("pivot", 270u32), ("kerb", 300)] {
            let res = simulate(&json!({
                "kind": "tracked",
                "maneuver": maneuver,
                "steps": steps,
                "substeps": 4,
                "trace_stride": 2,
            }))
            .expect("tracked maneuver");
            let json_path = dir.join(format!("tracked_{maneuver}.json"));
            std::fs::write(
                &json_path,
                serde_json::to_string_pretty(&res).expect("serializable vehicle result"),
            )
            .expect("write json");
            let png_path = dir.join(format!("tracked_{maneuver}.png"));
            render_maneuver_png(res["trace"].as_array().expect("vehicle trace array"), &png_path);
            eprintln!(
                "TRACKED [{maneuver}]: summary={} hash={}",
                res["summary"], res["state_hash"]
            );
        }

        let lot = simulate(&json!({
            "kind": "lot40",
            "steps": 3600,
            "substeps": 4,
            "brush_enabled": true,
            "trace_stride": 12,
        }))
        .expect("lot40");
        let lot_path = dir.join("lot40_60s.json");
        std::fs::write(
            &lot_path,
            serde_json::to_string_pretty(&lot).expect("serializable lot result"),
        )
        .expect("write lot40");
        eprintln!(
            "LOT40 (3600 steps): summary={} hash={}",
            lot["summary"], lot["state_hash"]
        );
    }
}

#[cfg(test)]
mod review_regressions {
    #[test]
    fn tracked_lateral_telemetry_is_measured() {
        let result = super::simulate(&serde_json::json!({
            "kind": "tracked", "maneuver": "custom", "steps": 240, "trace_stride": 1,
            "inputs": [{"forward": 1.0, "left_ratio": 1.0, "right_ratio": 0.6}]
        }))
        .expect("custom tracked turn");
        let peak = result["summary"]["peak_lateral_mps"].as_f64().expect("peak");
        let trace_peak = result["trace"]
            .as_array()
            .expect("trace")
            .iter()
            .map(|frame| frame["lateral_mps"].as_f64().expect("lateral speed").abs())
            .fold(0.0_f64, f64::max);
        assert!(peak > 1.0e-4, "a skid turn must report its lateral motion");
        assert_eq!(peak, trace_peak);
    }

    #[test]
    fn vehicle_simulation_uses_the_heavy_budget() {
        let contract = crate::contract::contract("physics.v2_vehicle_simulate").expect("contract");
        assert_eq!(contract.cost, crate::contract::Cost::Heavy);
    }
}
