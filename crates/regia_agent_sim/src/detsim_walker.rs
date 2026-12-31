// SPDX-License-Identifier: MPL-2.0
//! `detsim.walker_simulate`: the lockstep walker stepped over a flat floor for a list of inputs
//! (book/agents/det-walker.md).
//!
//! Stateless: every call builds the walker from its parameters, steps it and returns the end state,
//! the jumps, landings and thrust ticks, and a hash of every tick's state (the golden harness's
//! FNV-1a over every [`WalkerState`] word), so an agent can compare two hosts or two settings.

use regia_detsim::ballistic::LowG;
use regia_detsim::golden::{self, StateHasher};
use regia_detsim::site_physics::WorldPhysics;
use regia_detsim::tick::TickRate;
use regia_detsim::walker::{
    self, Facing, FlatMover, JumpRule, SuitFlight, WalkerInput, WalkerParams, WalkerState,
};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most ticks one call steps.
#[doc(hidden)]
pub const MAX_STEPS: u64 = 100_000;
/// Most input entries one call takes.
#[doc(hidden)]
pub const MAX_INPUTS: usize = 4096;
/// Most landings the reply lists (the count is always exact).
const MAX_LANDINGS: usize = 256;

fn bad(code: &str, message: String, hint: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn bad_params(message: String) -> RpcError {
    bad(
        "walker_bad_params",
        message,
        "see book/agents/det-walker.md for the params fields and their ranges",
    )
}

fn object<'a>(value: &'a Value, what: &str, code: &str) -> Result<&'a Map<String, Value>, RpcError> {
    value
        .as_object()
        .ok_or_else(|| bad(code, format!("`{what}` must be an object"), "pass a JSON object"))
}

/// Refuses keys outside `known`, so a typo never silently keeps a default.
fn known_keys(map: &Map<String, Value>, known: &[&str], what: &str, code: &str) -> Result<(), RpcError> {
    match map.keys().find(|k| !known.contains(&k.as_str())) {
        Some(k) => Err(bad(
            code,
            format!("`{what}` has no field `{k}`"),
            "see book/agents/det-walker.md for the fields",
        )),
        None => Ok(()),
    }
}

fn num(map: &Map<String, Value>, key: &str, default: f32, code: &str) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite())
            .ok_or_else(|| bad(code, format!("`{key}` must be a finite number"), "pass a number")),
    }
}

fn flag(map: &Map<String, Value>, key: &str, code: &str) -> Result<bool, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(bad(
            code,
            format!("`{key}` must be a boolean"),
            "pass true or false",
        )),
    }
}

const PARAM_KEYS: &[&str] = &[
    "radius",
    "half_height",
    "max_walk_speed",
    "sprint_speed_multiplier",
    "acceleration",
    "braking_deceleration",
    "air_control",
    "jump_velocity",
    "jump_apex_m",
    "max_jumps",
    "coyote_time",
    "jump_buffer_time",
    "gravity_scale",
    "max_slope_angle",
    "step_height",
    "snap_to_ground",
    "crouch_half_height",
    "crouch_speed_multiplier",
    "turn_rate",
    "facing",
    "suit",
];

fn parse_params(value: Option<&Value>) -> Result<WalkerParams, RpcError> {
    let d = WalkerParams::DEFAULT;
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(d);
    };
    let code = "walker_bad_params";
    let m = object(value, "params", code)?;
    known_keys(m, PARAM_KEYS, "params", code)?;
    let jump = match (m.get("jump_velocity"), m.get("jump_apex_m")) {
        (Some(_), Some(_)) => {
            return Err(bad_params(
                "give `jump_velocity` or `jump_apex_m`, not both".into(),
            ));
        }
        (_, Some(_)) => JumpRule::Apex {
            earth_apex_m: num(m, "jump_apex_m", 0.0, code)?,
        },
        _ => JumpRule::Velocity(num(m, "jump_velocity", 8.0, code)?),
    };
    let max_jumps = match m.get("max_jumps") {
        None | Some(Value::Null) => d.max_jumps,
        Some(v) => v
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| bad_params("`max_jumps` must be an integer 0 to 255".into()))?,
    };
    let facing = match m.get("facing").map(|v| v.as_str()) {
        None | Some(Some("movement")) => Facing::Movement,
        Some(Some("controller")) => Facing::Controller,
        Some(_) => {
            return Err(bad_params(
                "`facing` must be \"movement\" or \"controller\"".into(),
            ));
        }
    };
    let suit = match m.get("suit") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = object(v, "suit", code)?;
            known_keys(
                s,
                &[
                    "thrust_m_s2",
                    "max_climb_m_s",
                    "fuel_s",
                    "recharge_s",
                    "atmosphere_driven",
                ],
                "suit",
                code,
            )?;
            let r = SuitFlight::ROCKET;
            Some(SuitFlight {
                thrust_m_s2: num(s, "thrust_m_s2", r.thrust_m_s2, code)?,
                max_climb_m_s: num(s, "max_climb_m_s", r.max_climb_m_s, code)?,
                fuel_s: num(s, "fuel_s", r.fuel_s, code)?,
                recharge_s: num(s, "recharge_s", r.recharge_s, code)?,
                atmosphere_driven: flag(s, "atmosphere_driven", code)?,
            })
        }
    };
    let params = WalkerParams {
        radius: num(m, "radius", d.radius, code)?,
        half_height: num(m, "half_height", d.half_height, code)?,
        max_walk_speed: num(m, "max_walk_speed", d.max_walk_speed, code)?,
        sprint_speed_multiplier: num(m, "sprint_speed_multiplier", d.sprint_speed_multiplier, code)?,
        acceleration: num(m, "acceleration", d.acceleration, code)?,
        braking_deceleration: num(m, "braking_deceleration", d.braking_deceleration, code)?,
        air_control: num(m, "air_control", d.air_control, code)?,
        jump,
        max_jumps,
        coyote_time: num(m, "coyote_time", d.coyote_time, code)?,
        jump_buffer_time: num(m, "jump_buffer_time", d.jump_buffer_time, code)?,
        gravity_scale: num(m, "gravity_scale", d.gravity_scale, code)?,
        max_slope_angle: num(m, "max_slope_angle", d.max_slope_angle, code)?,
        step_height: num(m, "step_height", d.step_height, code)?,
        snap_to_ground: num(m, "snap_to_ground", d.snap_to_ground, code)?,
        crouch_half_height: num(m, "crouch_half_height", d.crouch_half_height, code)?,
        crouch_speed_multiplier: num(m, "crouch_speed_multiplier", d.crouch_speed_multiplier, code)?,
        turn_rate: num(m, "turn_rate", d.turn_rate, code)?,
        facing,
        suit,
    };
    params
        .validate()
        .map_err(|e| bad_params(format!("params: {e}")))?;
    Ok(params)
}

fn parse_world(value: Option<&Value>) -> Result<WorldPhysics, RpcError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(WorldPhysics::EARTH);
    };
    let code = "walker_bad_world";
    let m = object(value, "world", code)?;
    known_keys(
        m,
        &["gravity_m_s2", "air_density_kg_m3", "vacuum", "low_g"],
        "world",
        code,
    )?;
    let e = WorldPhysics::EARTH;
    let low_g = match m.get("low_g").map(|v| v.as_str()) {
        None | Some(Some("governor")) => LowG::Governor,
        Some(Some("physical")) => LowG::Physical,
        Some(_) => {
            return Err(bad(
                code,
                "`low_g` must be \"governor\" or \"physical\"".into(),
                "mode A is governor, mode B physical",
            ));
        }
    };
    let world = WorldPhysics {
        gravity_m_s2: num(m, "gravity_m_s2", e.gravity_m_s2, code)?,
        air_density_kg_m3: num(m, "air_density_kg_m3", e.air_density_kg_m3, code)?,
        vacuum: flag(m, "vacuum", code)?,
        low_g,
    };
    world.validate().map_err(|e| {
        bad(
            code,
            format!("world: {e}"),
            "gravity in (0, 1000] m/s², air density in [0, 1000] kg/m³",
        )
    })?;
    Ok(world)
}

/// One input entry: the input and how many ticks it is held (a jump presses on the first only).
fn parse_inputs(value: Option<&Value>) -> Result<Vec<(WalkerInput, u64)>, RpcError> {
    let code = "walker_bad_inputs";
    let list = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => {
            return Err(bad(
                code,
                "`inputs` must be an array".into(),
                "pass a list of inputs",
            ));
        }
    };
    if list.len() > MAX_INPUTS {
        return Err(bad(
            code,
            format!("at most {MAX_INPUTS} inputs, got {}", list.len()),
            "hold an input with `ticks` instead of repeating it",
        ));
    }
    list.iter()
        .map(|entry| {
            let m = object(entry, "inputs[]", code)?;
            known_keys(
                m,
                &[
                    "move_x", "move_z", "yaw", "sprint", "crouch", "jump", "fly", "ticks",
                ],
                "inputs[]",
                code,
            )?;
            let ticks = match m.get("ticks") {
                None | Some(Value::Null) => 1,
                Some(v) => v
                    .as_u64()
                    .filter(|n| (1..=MAX_STEPS).contains(n))
                    .ok_or_else(|| bad(code, "`ticks` must be 1 to 100000".into(), "pass a tick count"))?,
            };
            Ok((
                WalkerInput {
                    move_x: num(m, "move_x", 0.0, code)?,
                    move_z: num(m, "move_z", 0.0, code)?,
                    yaw: num(m, "yaw", 0.0, code)?,
                    sprint: flag(m, "sprint", code)?,
                    crouch: flag(m, "crouch", code)?,
                    jump_pressed: flag(m, "jump", code)?,
                    fly_held: flag(m, "fly", code)?,
                },
                ticks,
            ))
        })
        .collect()
}

fn state_json(s: &WalkerState) -> Value {
    json!({
        "pos": s.pos,
        "vel": s.vel,
        "yaw": s.yaw,
        "grounded": s.grounded,
        "ground_normal": s.ground_normal,
        "crouched": s.crouched,
        "jumps_used": s.jumps_used,
        "coyote_left": s.coyote_left,
        "buffer_left": s.buffer_left,
        "fuel_left": s.fuel_left,
        "landed_speed": s.landed_speed,
        "jumping": s.jumping,
        "mode": s.mode.name(),
    })
}

/// The `detsim.walker_simulate` handler.
#[doc(hidden)]
pub fn walker_simulate(params: &Value) -> Result<Value, RpcError> {
    if params.get("family").is_some() {
        return crate::detsim_character_family::simulate(params);
    }
    // A wrong type keeps the method's own `walker_bad_steps` code (book/agents/det-walker.md).
    let steps = crate::params::opt_u64(params, "steps")
        .ok()
        .flatten()
        .filter(|n| (1..=MAX_STEPS).contains(n))
        .ok_or_else(|| {
            bad(
                "walker_bad_steps",
                "`steps` must be an integer 1 to 100000".into(),
                "pass how many ticks to step",
            )
        })?;
    let rate = match params.get("rate_hz") {
        None | Some(Value::Null) => TickRate::DEFAULT,
        Some(v) => v
            .as_u64()
            .filter(|hz| (1..=1000).contains(hz))
            .and_then(|hz| u32::try_from(hz).ok())
            .and_then(TickRate::new)
            .ok_or_else(|| {
                bad(
                    "walker_bad_steps",
                    "`rate_hz` must be an integer 1 to 1000".into(),
                    "60 is the default tick rate",
                )
            })?,
    };
    let walker_params = parse_params(params.get("params"))?;
    let world = parse_world(params.get("world"))?;
    let inputs = parse_inputs(params.get("inputs"))?;
    let floor_y = match params.get("floor_y") {
        None | Some(Value::Null) => 0.0,
        Some(v) => v
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite() && v.abs() <= 1.0e6)
            .ok_or_else(|| {
                bad(
                    "walker_bad_world",
                    "`floor_y` must be a finite number within ±1e6".into(),
                    "the floor's height in metres",
                )
            })?,
    };
    let mover = FlatMover::new(floor_y);
    let rest = floor_y + walker_params.radius + walker_params.half_height;
    let mut state = match params.get("start") {
        None | Some(Value::Null) => WalkerState::at(&walker_params, [0.0, rest, 0.0], true),
        Some(v) => {
            let p = v
                .as_array()
                .filter(|a| a.len() == 3)
                .and_then(|a| {
                    let xs: Vec<f32> = a
                        .iter()
                        .filter_map(Value::as_f64)
                        .map(|x| x as f32)
                        .filter(|x| x.is_finite())
                        .collect();
                    (xs.len() == 3).then(|| [xs[0], xs[1], xs[2]])
                })
                .ok_or_else(|| {
                    bad(
                        "walker_bad_params",
                        "`start` must be the capsule centre [x, y, z], three finite numbers".into(),
                        "omit it to stand on the floor at the origin",
                    )
                })?;
            WalkerState::at(&walker_params, p, p[1] <= rest)
        }
    };
    let dt = rate.dt();
    let mut tick_hashes = Vec::with_capacity(steps as usize);
    let (mut jumps, mut thrust_ticks, mut landing_count) = (0u64, 0u64, 0u64);
    let mut landings = Vec::new();
    let mut entry = 0usize;
    let mut held = 0u64;
    let mut top = state.pos[1];
    for tick in 0..steps {
        let input = match inputs.get(entry) {
            Some((input, ticks)) => {
                let mut input = *input;
                input.jump_pressed &= held == 0;
                held += 1;
                if held >= *ticks {
                    entry += 1;
                    held = 0;
                }
                input
            }
            None => WalkerInput {
                yaw: state.yaw,
                ..WalkerInput::default()
            },
        };
        let report = walker::step(&walker_params, &world, &mover, &mut state, &input, dt);
        jumps += u64::from(report.jumped);
        thrust_ticks += u64::from(report.thrusting);
        if report.landed {
            landing_count += 1;
            if landings.len() < MAX_LANDINGS {
                landings.push(json!({ "tick": tick, "speed": state.landed_speed }));
            }
        }
        if state.pos[1] > top {
            top = state.pos[1];
        }
        let mut h = StateHasher::new();
        walker::hash_walker(&mut h, &state);
        tick_hashes.push(h.finish());
    }
    Ok(json!({
        "steps": steps,
        "rate_hz": rate.hz(),
        "final": state_json(&state),
        "jumps": jumps,
        "thrust_ticks": thrust_ticks,
        "landings": landings,
        "landing_count": landing_count,
        "max_height": top - rest,
        "hash": format!("{:016x}", golden::run_hash(&tick_hashes)),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(e: &RpcError) -> Option<&str> {
        e.data.as_ref().and_then(|d| d["code"].as_str())
    }

    #[test]
    fn walker_simulate_walks_jumps_and_hashes() {
        let call = json!({
            "steps": 180,
            "inputs": [
                { "move_z": -1.0, "ticks": 60 },
                { "move_z": -1.0, "jump": true, "ticks": 60 },
                { "ticks": 60 }
            ]
        });
        let reply = walker_simulate(&call).expect("simulate");
        assert_eq!(reply["jumps"], 1);
        assert_eq!(reply["landing_count"], 1);
        assert_eq!(reply["final"]["grounded"], true);
        assert_eq!(reply["final"]["mode"], "walking");
        assert!(reply["final"]["pos"][2].as_f64().is_some_and(|z| z < -8.0));
        assert!(reply["max_height"].as_f64().is_some_and(|h| h > 3.0));
        // Stateless and deterministic: the same call gives the same hash; another input does not.
        assert_eq!(walker_simulate(&call).expect("again")["hash"], reply["hash"]);
        let other = json!({ "steps": 180, "inputs": [{ "move_z": -0.5, "ticks": 180 }] });
        assert_ne!(walker_simulate(&other).expect("other")["hash"], reply["hash"]);
        // A suit in vacuum with an air-driven fan never thrusts; a rocket does.
        let fan = json!({
            "steps": 30,
            "params": { "suit": { "atmosphere_driven": true } },
            "world": { "gravity_m_s2": 1.62, "air_density_kg_m3": 0.0, "vacuum": true, "low_g": "physical" },
            "inputs": [{ "fly": true, "ticks": 30 }]
        });
        assert_eq!(walker_simulate(&fan).expect("fan")["thrust_ticks"], 0);
        let mut rocket = fan.clone();
        rocket["params"]["suit"]["atmosphere_driven"] = json!(false);
        assert_eq!(walker_simulate(&rocket).expect("rocket")["thrust_ticks"], 30);
    }

    #[test]
    fn walker_simulate_bad_params_have_codes() {
        for (call, want) in [
            (json!({}), "walker_bad_steps"),
            (json!({ "steps": 0 }), "walker_bad_steps"),
            (json!({ "steps": 200_000 }), "walker_bad_steps"),
            (json!({ "steps": 10, "rate_hz": 0 }), "walker_bad_steps"),
            (
                json!({ "steps": 10, "params": { "radius": 0.0 } }),
                "walker_bad_params",
            ),
            (
                json!({ "steps": 10, "params": { "raduis": 0.3 } }),
                "walker_bad_params",
            ),
            (
                json!({ "steps": 10, "params": { "jump_velocity": 5.0, "jump_apex_m": 2.0 } }),
                "walker_bad_params",
            ),
            (json!({ "steps": 10, "start": [0, "x", 0] }), "walker_bad_params"),
            (
                json!({ "steps": 10, "world": { "gravity_m_s2": 0.0 } }),
                "walker_bad_world",
            ),
            (
                json!({ "steps": 10, "world": { "low_g": "c" } }),
                "walker_bad_world",
            ),
            (json!({ "steps": 10, "floor_y": "low" }), "walker_bad_world"),
            (json!({ "steps": 10, "inputs": {} }), "walker_bad_inputs"),
            (
                json!({ "steps": 10, "inputs": [{ "move_x": "left" }] }),
                "walker_bad_inputs",
            ),
            (
                json!({ "steps": 10, "inputs": [{ "ticks": 0 }] }),
                "walker_bad_inputs",
            ),
        ] {
            let e = walker_simulate(&call).expect_err("invalid");
            assert_eq!(code(&e), Some(want), "{call}");
        }
    }

    /// Through the dispatcher's method table.
    #[test]
    fn walker_simulate_dispatches() {
        let mut world = regia_app::prelude::World::new();
        let params = json!({ "steps": 10 });
        let direct = walker_simulate(&params).expect("direct");
        match crate::call_local(&mut world, "detsim.walker_simulate", params, None) {
            crate::LocalReply::Done(Ok(dispatched)) => assert_eq!(dispatched, direct),
            crate::LocalReply::Done(Err(e)) => panic!("dispatch failed: {e:?}"),
            crate::LocalReply::Pending(_) => panic!("walker_simulate is not deferred"),
        }
    }
}
