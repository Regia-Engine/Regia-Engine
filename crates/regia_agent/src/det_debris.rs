// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for deterministic debris (`regia_phys_core::debris`,
//! `book/agents/det-debris.md`, ADR-14320).
//!
//! - `physics.det_debris_step` initializes or advances the session's [`DebrisSystem`] (optionally
//!   spawning one rigid or ballistic chunk and stepping `steps` ticks).
//! - `physics.det_debris_state` reads counts, sleeping state, removed IDs, worst static
//!   penetration and the Strict [`StateHash`] without mutating the world.

use regia_app::prelude::*;
use regia_phys_core::debris::{
    ChunkKindSpec, DebrisConfig, DebrisSystem, FlatFloor, PoseScalarKind, QuantizeGrid, RigidDebrisConfig,
    SpawnChunkRequest, SpawnOutcome,
};
use regia_phys_core::{
    BodyDef, BodyType, Material, Mode, PinnedLibm, Quaternion, Shape, ShapeDef, StateHash, Vec3, WorldDef,
};
use serde_json::{Value, json};

use crate::params::{opt_bool, opt_f64, opt_str, opt_u64};
use crate::protocol::{INVALID_PARAMS, RpcError};

/// Stable error code for invalid `physics.det_debris_step` parameters.
pub const DET_DEBRIS_BAD_INPUT: &str = "det_debris_bad_input";

const DEFAULT_DT: f32 = 1.0 / 60.0;
const MAX_STEPS_PER_CALL: u64 = 600;
const MAX_COORD: f64 = 10_000.0;

#[derive(Resource, Clone)]
struct DetDebrisSession {
    system: DebrisSystem,
    floor_y: f32,
}

impl DetDebrisSession {
    fn new(
        mode: Mode,
        max_chunks: usize,
        default_lifetime: f32,
        quantize: bool,
        floor_y: f32,
        dt: f32,
    ) -> Self {
        let mut system = DebrisSystem::new(
            WorldDef {
                mode,
                enable_sleep: true,
                substeps: 4,
                ..WorldDef::default()
            },
            DebrisConfig {
                max_chunks,
                default_lifetime,
                nominal_dt: dt,
                rigid: RigidDebrisConfig {
                    quantize: quantize.then(|| QuantizeGrid::mm_mrad_q10(1.0 / dt)),
                    ..RigidDebrisConfig::default()
                },
                ..DebrisConfig::default()
            },
        );
        let floor = ShapeDef::new(Shape::half_space(Vec3::Y, floor_y));
        let _ = system
            .world_mut()
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, floor));
        Self { system, floor_y }
    }
}

fn bad_input(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        DET_DEBRIS_BAD_INPUT,
        format!("[{DET_DEBRIS_BAD_INPUT}] {detail}"),
        "see book/agents/det-debris.md for valid mode, tier, dt, steps and spawn fields",
    )
}

fn recode_input_error(error: RpcError) -> RpcError {
    let mut mapped = bad_input(error.message);
    if let (Some(Value::Object(source)), Some(Value::Object(target))) = (error.data, mapped.data.as_mut()) {
        for (key, value) in source {
            if key != "code" && key != "hint" {
                target.insert(key, value);
            }
        }
    }
    mapped
}

fn parse_vec3(value: &Value, name: &str) -> Result<Vec3, RpcError> {
    let arr = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad_input(format!("`{name}` must be [x, y, z]")))?;
    let mut out = [0.0f32; 3];
    for (slot, elem) in out.iter_mut().zip(arr) {
        let n = elem
            .as_f64()
            .ok_or_else(|| bad_input(format!("`{name}` entries must be numbers")))?;
        if !n.is_finite() || n.abs() > MAX_COORD {
            return Err(bad_input(format!(
                "`{name}` must be finite within +/-{MAX_COORD}"
            )));
        }
        *slot = n as f32;
    }
    Ok(Vec3::new(out[0], out[1], out[2]))
}

fn parse_spawn(spawn: &Value) -> Result<SpawnChunkRequest, RpcError> {
    let obj = spawn
        .as_object()
        .ok_or_else(|| bad_input("`spawn` must be an object"))?;
    let pos_val = obj
        .get("position")
        .ok_or_else(|| bad_input("`spawn.position` ([x, y, z]) is required"))?;
    let position = parse_vec3(pos_val, "spawn.position")?;
    let linear_velocity = match obj.get("velocity") {
        None | Some(Value::Null) => Vec3::ZERO,
        Some(v) => parse_vec3(v, "spawn.velocity")?,
    };
    let half = match obj.get("half_extents") {
        None | Some(Value::Null) => Vec3::new(0.2, 0.2, 0.2),
        Some(v) => {
            let h = parse_vec3(v, "spawn.half_extents")?;
            if h.x <= 0.0 || h.y <= 0.0 || h.z <= 0.0 {
                return Err(bad_input("`spawn.half_extents` entries must be positive"));
            }
            h
        }
    };
    let lifetime = match obj.get("lifetime") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v
                .as_f64()
                .ok_or_else(|| bad_input("`spawn.lifetime` must be a number"))?;
            if !n.is_finite() || n < 0.0 || !(n as f32).is_finite() || (n > 0.0 && n as f32 == 0.0) {
                return Err(bad_input("`spawn.lifetime` must be finite and >= 0"));
            }
            Some(n as f32)
        }
    };
    let tier = match obj.get("tier") {
        None | Some(Value::Null) => "rigid",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(bad_input("`spawn.tier` must be a string")),
    };
    let kind = match tier {
        "rigid" => ChunkKindSpec::rigid(Shape::cuboid(half.x, half.y, half.z), 600.0, Material::default()),
        "stepped_f32" => ChunkKindSpec::BallisticStepped {
            scalar: PoseScalarKind::F32,
            half_height: half.y,
        },
        "stepped_fixed" => ChunkKindSpec::BallisticStepped {
            scalar: PoseScalarKind::Fixed,
            half_height: half.y,
        },
        "closed_form" => ChunkKindSpec::BallisticClosedForm {
            half_height: half.y,
            seed: 1,
        },
        other => {
            return Err(bad_input(format!(
                "unknown `spawn.tier` `{other}`: expected rigid, stepped_f32, stepped_fixed or closed_form"
            )));
        }
    };
    Ok(SpawnChunkRequest {
        position,
        rotation: Quaternion::IDENTITY,
        orientation_rad: [0.0, 0.0, 0.0],
        linear_velocity,
        angular_velocity: Vec3::ZERO,
        lifetime,
        kind,
    })
}

fn state_json(session: Option<&DetDebrisSession>, spawn_outcome: Option<&str>) -> Value {
    let Some(session) = session else {
        return json!({
            "present": false,
            "tick": 0,
            "mode": "strict",
            "quantize": false,
            "active_chunks": 0,
            "awake_rigid": 0,
            "sleeping_rigid": 0,
            "last_removed": [],
            "max_static_penetration": 0.0,
            "spawn_outcome": Value::Null,
            "state_hash": "0000000000000000",
        });
    };
    let sys = &session.system;
    let mode = match sys.world().def().mode {
        Mode::Strict => "strict",
        Mode::Fast => "fast",
    };
    let removed: Vec<u64> = sys.last_removed().iter().map(|id| id.0).collect();
    json!({
        "present": true,
        "tick": sys.tick(),
        "mode": mode,
        "quantize": sys.config().rigid.quantize.is_some(),
        "active_chunks": sys.active_count(),
        "awake_rigid": sys.awake_rigid_count(),
        "sleeping_rigid": sys.sleeping_rigid_count(),
        "last_removed": removed,
        "max_static_penetration": sys.max_rigid_static_penetration(),
        "spawn_outcome": spawn_outcome,
        "state_hash": format!("{:016x}", sys.state_hash()),
    })
}

/// `physics.det_debris_state`: inspect the current deterministic debris session without mutating it.
pub fn det_debris_state(world: &World, _params: &Value) -> Result<Value, RpcError> {
    Ok(state_json(world.get_resource::<DetDebrisSession>(), None))
}

/// `physics.det_debris_step`: initialize/reset, optionally spawn one chunk, and advance the
/// deterministic debris session by `steps` fixed steps.
pub fn det_debris_step(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("physics.det_debris_step", params, &[])
        .map_err(recode_input_error)?;
    let reset = opt_bool(params, "reset")
        .map_err(recode_input_error)?
        .unwrap_or(false);
    let mode = match opt_str(params, "mode").map_err(recode_input_error)? {
        None | Some("strict") => Mode::Strict,
        Some("fast") => Mode::Fast,
        Some(other) => return Err(bad_input(format!("unknown `mode` `{other}`: strict or fast"))),
    };
    let max_chunks = match opt_u64(params, "max_chunks").map_err(recode_input_error)? {
        None => 512usize,
        Some(v) if v <= 4096 => v as usize,
        Some(_) => return Err(bad_input("`max_chunks` must be in 0..=4096")),
    };
    let default_lifetime = match opt_f64(params, "lifetime").map_err(recode_input_error)? {
        None => 20.0f32,
        Some(v) if v.is_finite() && v >= 0.0 && (v as f32).is_finite() && (v == 0.0 || v as f32 > 0.0) => {
            v as f32
        }
        Some(_) => return Err(bad_input("`lifetime` must be finite and >= 0")),
    };
    let quantize = opt_bool(params, "quantize")
        .map_err(recode_input_error)?
        .unwrap_or(false);
    let floor_y = match opt_f64(params, "floor_y").map_err(recode_input_error)? {
        None => 0.0f32,
        Some(v) if v.is_finite() && v.abs() <= MAX_COORD => v as f32,
        Some(_) => return Err(bad_input("`floor_y` must be finite")),
    };
    let saved_dt = (!reset)
        .then(|| world.get_resource::<DetDebrisSession>())
        .flatten()
        .map(|session| session.system.config().nominal_dt);
    let dt = match opt_f64(params, "dt").map_err(recode_input_error)? {
        None => saved_dt.unwrap_or(DEFAULT_DT),
        Some(v)
            if v.is_finite()
                && v > 0.0
                && v <= 0.25
                && (v as f32) > 0.0
                && (1.0 / (v as f32)).is_finite() =>
        {
            v as f32
        }
        Some(_) => {
            return Err(bad_input(
                "`dt` must be representable as positive f32 with finite reciprocal, in (0, 0.25]",
            ));
        }
    };
    if saved_dt.is_some_and(|saved| saved != dt) {
        return Err(bad_input(
            "`dt` must match the session timestep; use reset to change it",
        ));
    }
    let steps = match opt_u64(params, "steps").map_err(recode_input_error)? {
        None => 1u64,
        Some(v) if v <= MAX_STEPS_PER_CALL => v,
        Some(_) => return Err(bad_input(format!("`steps` must be in 0..={MAX_STEPS_PER_CALL}"))),
    };
    let spawn_req = match params.get("spawn") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_spawn(v)?),
    };

    let mut session = if reset || world.get_resource::<DetDebrisSession>().is_none() {
        DetDebrisSession::new(mode, max_chunks, default_lifetime, quantize, floor_y, dt)
    } else {
        world.resource::<DetDebrisSession>().clone()
    };

    let spawn_outcome = spawn_req.map(|req| match session.system.spawn_chunk(req, &PinnedLibm) {
        SpawnOutcome::Spawned(_) => "spawned",
        SpawnOutcome::DroppedOverlap => "dropped_overlap",
        SpawnOutcome::InvalidBody(_) => "invalid_body",
    });

    let floor = FlatFloor::at(session.floor_y);
    for _ in 0..steps {
        session.system.step(dt, &floor, &PinnedLibm);
    }

    let body = state_json(Some(&session), spawn_outcome);
    world.insert_resource(session);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn det_debris_rejects_unrepresentable_numbers_without_mutation() {
        let mut world = World::new();
        det_debris_step(&mut world, &json!({"steps": 0})).expect("session");
        let before = det_debris_state(&world, &json!({})).expect("before");
        for params in [
            json!({"dt": 1.0e-100}),
            json!({"lifetime": 1.0e100}),
            json!([]),
            json!({"spawn": {"position": [0.0, 1.0, 0.0], "lifetime": 1.0e100}}),
            json!({"steps": "bad"}),
        ] {
            let err = det_debris_step(&mut world, &params).expect_err("invalid input");
            assert_eq!(
                err.data.as_ref().and_then(|d| d["code"].as_str()),
                Some(DET_DEBRIS_BAD_INPUT)
            );
            assert_eq!(det_debris_state(&world, &json!({})).expect("after"), before);
        }
    }

    #[test]
    fn det_debris_rejects_lifetime_underflow() {
        for params in [
            json!({"lifetime": 1.0e-100}),
            json!({"spawn": {"position": [0.0, 1.0, 0.0], "lifetime": 1.0e-100}}),
        ] {
            let mut world = World::new();
            let error = det_debris_step(&mut world, &params).expect_err("positive lifetime became zero");
            assert_eq!(
                error.data.as_ref().and_then(|data| data["code"].as_str()),
                Some(DET_DEBRIS_BAD_INPUT)
            );
            assert!(world.get_resource::<DetDebrisSession>().is_none());
        }
    }

    #[test]
    fn det_debris_fixed_timestep_is_bound_on_creation() {
        let mut world = World::new();
        det_debris_step(&mut world, &json!({"dt": 0.1, "steps": 0})).expect("session");
        assert_eq!(
            world.resource::<DetDebrisSession>().system.config().nominal_dt,
            0.1
        );
        det_debris_step(&mut world, &json!({"steps": 1})).expect("uses saved dt");
        let before = det_debris_state(&world, &json!({})).expect("before");
        assert!(det_debris_step(&mut world, &json!({"dt": 0.2})).is_err());
        assert_eq!(det_debris_state(&world, &json!({})).expect("after"), before);
    }

    #[test]
    fn det_debris_step_and_state_are_deterministic_and_strict_equals_fast() {
        let mut a = World::new();
        let mut b = World::new();
        assert_eq!(det_debris_state(&a, &json!({})).expect("state")["present"], false);

        let p_strict = json!({
            "reset": true,
            "mode": "strict",
            "quantize": true,
            "spawn": { "tier": "rigid", "position": [0.0, 1.0, 0.0], "velocity": [0.2, 0.0, 0.0] },
            "steps": 60
        });
        let p_fast = json!({
            "reset": true,
            "mode": "fast",
            "quantize": true,
            "spawn": { "tier": "rigid", "position": [0.0, 1.0, 0.0], "velocity": [0.2, 0.0, 0.0] },
            "steps": 60
        });
        let ra = det_debris_step(&mut a, &p_strict).expect("strict step");
        let rb = det_debris_step(&mut b, &p_fast).expect("fast step");
        assert_eq!(ra["state_hash"], rb["state_hash"]);
        assert_eq!(ra["spawn_outcome"], "spawned");
        assert_eq!(ra["active_chunks"], 1);

        let bad = det_debris_step(&mut a, &json!({ "dt": -1.0 })).expect_err("bad dt");
        assert_eq!(
            bad.data.as_ref().and_then(|d| d["code"].as_str()),
            Some(DET_DEBRIS_BAD_INPUT)
        );
        assert_eq!(det_debris_state(&a, &json!({})).expect("state")["tick"], 60);
    }
}
