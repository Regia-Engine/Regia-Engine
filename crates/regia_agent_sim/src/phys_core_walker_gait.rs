// SPDX-License-Identifier: MPL-2.0
//! `physics.v2_walker_gait_simulate`: run Regia's deterministic legged walker gait
//! (`regia_phys_core::gait`, ADR-15581) headlessly over flat, sloped, obstacle, layered bridge,
//! turn-in-place, stomp-contact, or custom scenarios.
//!
//! Stateless and read-only (`Permission::Read`, `Cost::Heavy`): answers summary metrics, sampled
//! telemetry trace frames, and the final Strict deterministic `state_hash` and `events_hash`.
//! Refusals are `F0002` with `data.reason`: `bad_params`, `steps_limit`, or `gait_error`.

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::response::{DiscBody, DiscFloorRule, DiscPushParams, DiscPushSolver, DiscRole};
use regia_phys_core::det_math::{DetMath, Mode, PinnedLibm, PortableTrig};
use regia_phys_core::event::TickEvents;
use regia_phys_core::float::{det_clamp, det_max, det_min};
use regia_phys_core::gait::{
    ClosureGround, FlatGround, FootDiscMode, FootEventKind, GaitGround, GaitGroundHit, GaitPattern,
    GaitPatternSet, HeightFnGround, LayeredGaitGround, WalkerGaitParams, WalkerGaitStepper, WalkerInput,
    push_gait_disc_events, resolve_foot_contacts,
};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp, Scale};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::query::layered::LayeredGround;
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const HINT: &str = "see book/agents/phys-core-walker-gait.md for parameters";
const DEFAULT_DT: f32 = 1.0 / 60.0;
const MAX_STEPS: u32 = 3600;
const MAX_TRACE_STRIDE: u32 = 60;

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    FlatWalk,
    SlopeClimb,
    ObstacleStep,
    LayeredBridge,
    StompContact,
    TurnInPlace,
    Custom,
}

impl Scenario {
    fn parse(s: &str) -> Result<Self, RpcError> {
        match s {
            "flat_walk" => Ok(Self::FlatWalk),
            "slope_climb" => Ok(Self::SlopeClimb),
            "obstacle_step" => Ok(Self::ObstacleStep),
            "layered_bridge" => Ok(Self::LayeredBridge),
            "stomp_contact" => Ok(Self::StompContact),
            "turn_in_place" => Ok(Self::TurnInPlace),
            "custom" => Ok(Self::Custom),
            other => Err(bad_params(format!("unknown scenario `{other}`"))),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::FlatWalk => "flat_walk",
            Self::SlopeClimb => "slope_climb",
            Self::ObstacleStep => "obstacle_step",
            Self::LayeredBridge => "layered_bridge",
            Self::StompContact => "stomp_contact",
            Self::TurnInPlace => "turn_in_place",
            Self::Custom => "custom",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MathChoice {
    PinnedLibm,
    PortableTrig,
}

impl MathChoice {
    fn parse(s: &str) -> Result<Self, RpcError> {
        match s {
            "pinned_libm" => Ok(Self::PinnedLibm),
            "portable_trig" => Ok(Self::PortableTrig),
            other => Err(bad_params(format!("unknown math provider `{other}`"))),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::PinnedLibm => "pinned_libm",
            Self::PortableTrig => "portable_trig",
        }
    }
}

fn parse_pattern(name: &str) -> Result<GaitPatternSet, RpcError> {
    let set = match name {
        "tripod" => GaitPatternSet::tripod(),
        "ripple" => {
            GaitPatternSet::single(GaitPattern::ripple(6).map_err(|e| refused("gait_error", e.to_string()))?)
        }
        "wave" => {
            GaitPatternSet::single(GaitPattern::wave(6).map_err(|e| refused("gait_error", e.to_string()))?)
        }
        "auto" => {
            GaitPatternSet::hexapod_auto(1.6, 3.6, 0.25).map_err(|e| refused("gait_error", e.to_string()))?
        }
        "quadruped_walk" => GaitPatternSet::single(GaitPattern::quadruped_walk()),
        "trot" => GaitPatternSet::single(GaitPattern::trot()),
        "biped_walk" => GaitPatternSet::single(GaitPattern::biped_walk()),
        other => return Err(bad_params(format!("unknown pattern `{other}`"))),
    };
    Ok(set)
}

fn parse_custom_inputs(params: &Value) -> Result<Vec<WalkerInput>, RpcError> {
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
        let get_f = |k: &str, default: f32| -> Result<f32, RpcError> {
            match obj.get(k) {
                None | Some(Value::Null) => Ok(default),
                Some(v) => v
                    .as_f64()
                    .map(|n| n as f32)
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| bad_params(format!("`inputs[{idx}].{k}` must be a finite number"))),
            }
        };
        let get_b = |k: &str| -> Result<bool, RpcError> {
            match obj.get(k) {
                None | Some(Value::Null) => Ok(false),
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| bad_params(format!("`inputs[{idx}].{k}` must be a boolean"))),
            }
        };
        out.push(WalkerInput {
            forward: det_clamp(get_f("forward", 0.0)?, -1.0, 1.0),
            strafe: det_clamp(get_f("strafe", 0.0)?, -1.0, 1.0),
            steer: det_clamp(get_f("steer", 0.0)?, -1.0, 1.0),
            aim: det_clamp(get_f("aim", 0.0)?, -1.0, 1.0),
            jump: get_b("jump")?,
            turbo: get_b("turbo")?,
            crouch: get_b("crouch")?,
            performance: det_clamp(get_f("performance", 1.0)?, 0.0, 1.0),
        });
    }
    Ok(out)
}

fn apply_param_overrides(
    gait: &mut WalkerGaitParams,
    obj: &serde_json::Map<String, Value>,
) -> Result<(), RpcError> {
    for (key, val) in obj {
        let f = val
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| n.is_finite())
            .ok_or_else(|| bad_params(format!("`params.{key}` must be a finite number")))?;
        match key.as_str() {
            "forward_speed" => gait.motion.forward_speed = f,
            "reverse_speed" => gait.motion.reverse_speed = f,
            "strafe_speed" => gait.motion.strafe_speed = f,
            "acceleration" => gait.motion.acceleration = f,
            "step_length" => gait.step_length = f,
            "clearance" => gait.clearance = f,
            "swing_lift" => gait.swing_lift = f,
            "max_slope" => gait.max_slope = f,
            "max_step_height" => gait.max_step_height = f,
            "obstacle_clearance" => gait.obstacle_clearance = f,
            "attitude_weight" => gait.posture.attitude_weight = f,
            "max_pitch" => gait.posture.max_pitch = f,
            "max_roll" => gait.posture.max_roll = f,
            "stomp_min_speed" => gait.contacts.stomp_min_speed = f,
            "foot_radius" => gait.contacts.foot_radius = [f; 16],
            other => return Err(bad_params(format!("unknown override `params.{other}`"))),
        }
    }
    Ok(())
}

fn make_layered_bridge() -> Result<(HeightGrid, StaticTriSet), RpcError> {
    let cols = 17;
    let rows = 17;
    let frame = GridFrame {
        origin: [-32.0, -32.0],
        spacing: 4.0,
        mirror_x: false,
        height_scale: Scale::IDENTITY,
        ..GridFrame::default()
    };
    let grid = HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, vec![0.0; cols * rows])
        .map_err(|_| refused("gait_error", "layered bridge grid fixture invalid"))?;
    let bridge = [
        [[-10.0, 6.0, -24.0], [10.0, 6.0, 8.0], [10.0, 6.0, -24.0]],
        [[-10.0, 6.0, -24.0], [-10.0, 6.0, 8.0], [10.0, 6.0, 8.0]],
    ];
    let surfaces = StaticTriSet::build(&bridge, &[], &[], LayeredGroundParams::default())
        .map_err(|_| refused("gait_error", "layered bridge deck fixture invalid"))?;
    Ok((grid, surfaces))
}

fn input_for_step(scenario: Scenario, step: u32, custom: &[WalkerInput]) -> WalkerInput {
    match scenario {
        Scenario::FlatWalk | Scenario::SlopeClimb | Scenario::ObstacleStep | Scenario::LayeredBridge => {
            WalkerInput {
                forward: 0.8,
                ..WalkerInput::default()
            }
        }
        Scenario::StompContact => WalkerInput {
            forward: 0.75,
            ..WalkerInput::default()
        },
        Scenario::TurnInPlace => WalkerInput {
            steer: 0.9,
            ..WalkerInput::default()
        },
        Scenario::Custom => {
            if custom.is_empty() {
                WalkerInput::default()
            } else {
                let idx = (step as usize).min(custom.len() - 1);
                custom[idx]
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "generic simulation runner takes math, scenario, params, counts, custom inputs and ground"
)]
fn run_with_ground<M: DetMath + Copy>(
    math: M,
    scenario: Scenario,
    gait_params: &WalkerGaitParams,
    start_y: f32,
    steps: u32,
    dt: f32,
    trace_stride: u32,
    custom: &[WalkerInput],
    ground: &impl GaitGround,
    with_stomp_targets: bool,
) -> Result<Value, RpcError> {
    let stepper = WalkerGaitStepper::strict(math);
    let mut state = stepper
        .at_rest(gait_params, [0.0, start_y, 0.0], 0.0, ground)
        .map_err(|e| refused("gait_error", e.to_string()))?;

    let start_pos = state.position;
    let mut min_body_y = state.position[1];
    let mut max_body_y = state.position[1];
    let mut peak_pitch = state.pitch.abs();
    let mut peak_roll = state.roll.abs();
    let mut min_margin = state.stability_margin;
    let mut touchdowns = 0_u32;
    let mut liftoffs = 0_u32;
    let mut disc_pushes = 0_u32;
    let mut stomp_contacts = 0_u32;

    let mut targets = if with_stomp_targets {
        vec![
            DiscBody::new(
                EntityId {
                    index: 200,
                    generation: 1,
                },
                [-1.35, 0.0, -3.2],
                [0.0; 3],
                0.5,
            )
            .with_role(DiscRole::Foot),
            DiscBody::new(
                EntityId {
                    index: 201,
                    generation: 1,
                },
                [1.35, 0.0, -4.4],
                [0.0, 0.0, 4.0],
                0.7,
            )
            .with_role(DiscRole::Hull),
        ]
    } else {
        Vec::new()
    };
    let disc_params = DiscPushParams {
        floor: DiscFloorRule::SameLayer,
        crush_foot_reach_m: 0.65,
        ..DiscPushParams::default()
    };
    let solver = DiscPushSolver::new(math);
    let walker_id = EntityId {
        index: 10,
        generation: 1,
    };
    let mut events_mix = Mix::new(u64::from_le_bytes(*b"GAITEVTS"));
    let mut trace = Vec::new();

    for step in 0..steps {
        let input = input_for_step(scenario, step, custom);
        let report = stepper
            .step(gait_params, &mut state, input, dt, ground)
            .map_err(|e| refused("gait_error", e.to_string()))?;

        let mut step_td = 0_u32;
        for ev in report.events() {
            if ev.kind == FootEventKind::LiftOff {
                liftoffs += 1;
            } else if ev.is_touchdown() {
                touchdowns += 1;
                step_td += 1;
            }
        }
        report.hash_into(&mut events_mix);

        let mut step_stomps = 0_u32;
        if !targets.is_empty() {
            let res = resolve_foot_contacts(
                &solver,
                &disc_params,
                &gait_params.contacts,
                walker_id,
                &mut state,
                report.events(),
                &mut targets,
                u64::from(step) + 1,
                None,
                &mut |_, _| true,
            );
            disc_pushes += res.stats.pushed;
            step_stomps = res.stomps.len() as u32;
            stomp_contacts += step_stomps;
            let mut tick_events = TickEvents::new();
            push_gait_disc_events(&mut tick_events, &res);
            tick_events.finish();
            tick_events.hash_into(&mut events_mix);
        }

        min_body_y = det_min(min_body_y, state.position[1]);
        max_body_y = det_max(max_body_y, state.position[1]);
        peak_pitch = det_max(peak_pitch, state.pitch.abs());
        peak_roll = det_max(peak_roll, state.roll.abs());
        min_margin = det_min(min_margin, state.stability_margin);

        let is_last = step + 1 == steps;
        if step.is_multiple_of(trace_stride) || is_last {
            trace.push(json!({
                "step": step + 1,
                "t": (step + 1) as f32 * dt,
                "pos": state.position,
                "yaw": state.yaw,
                "pitch": state.pitch,
                "roll": state.roll,
                "planted_mask": state.planted_mask(),
                "stability_margin": state.stability_margin,
                "layer": state.layer,
                "touchdowns": step_td,
                "stomps": step_stomps,
            }));
        }
    }

    let dx = state.position[0] - start_pos[0];
    let dz = state.position[2] - start_pos[2];
    let distance_m = DetMath::sqrt(&math, dx * dx + dz * dz);
    let state_hash = format!("{:016x}", state.state_hash());
    let events_hash = format!("{:016x}", events_mix.finish());

    Ok(json!({
        "state_hash": state_hash,
        "events_hash": events_hash,
        "summary": {
            "start_pos": start_pos,
            "end_pos": state.position,
            "distance_m": distance_m,
            "final_yaw_rad": state.yaw,
            "min_body_y": min_body_y,
            "max_body_y": max_body_y,
            "peak_pitch_rad": peak_pitch,
            "peak_roll_rad": peak_roll,
            "min_stability_margin": min_margin,
            "touchdowns": touchdowns,
            "liftoffs": liftoffs,
            "forced_steps": state.forced_steps,
            "refused_footholds": state.refused,
            "replants": state.replants,
            "disc_pushes": disc_pushes,
            "stomp_contacts": stomp_contacts,
            "settled": state.settled,
        },
        "trace": trace,
    }))
}

fn run_scenario<M: DetMath + Copy>(
    math: M,
    scenario: Scenario,
    gait_params: &mut WalkerGaitParams,
    steps: u32,
    dt: f32,
    trace_stride: u32,
    custom: &[WalkerInput],
) -> Result<Value, RpcError> {
    match scenario {
        Scenario::FlatWalk | Scenario::TurnInPlace | Scenario::Custom => {
            let ground = FlatGround::ZERO;
            run_with_ground(
                math,
                scenario,
                gait_params,
                gait_params.clearance,
                steps,
                dt,
                trace_stride,
                custom,
                &ground,
                false,
            )
        }
        Scenario::SlopeClimb => {
            let ground = ClosureGround(|x: f32, z: f32, _exp: f32, _band: f32| {
                let y = if z < -2.0 {
                    (-z - 2.0) * 0.2 + x * 0.08
                } else {
                    0.0
                };
                let n = if z < -2.0 {
                    [-0.08, 1.0, 0.2]
                } else {
                    [0.0, 1.0, 0.0]
                };
                Some(GaitGroundHit::terrain(y, n))
            });
            run_with_ground(
                math,
                scenario,
                gait_params,
                gait_params.clearance,
                steps,
                dt,
                trace_stride,
                custom,
                &ground,
                false,
            )
        }
        Scenario::ObstacleStep => {
            gait_params.max_slope = det_max(gait_params.max_slope, 2.0);
            gait_params.motion.block_steep_body = false;
            let ground = HeightFnGround(
                |_x: f32, z: f32| {
                    if (-4.0..=-3.2).contains(&z) { 0.45 } else { 0.0 }
                },
            );
            run_with_ground(
                math,
                scenario,
                gait_params,
                gait_params.clearance,
                steps,
                dt,
                trace_stride,
                custom,
                &ground,
                false,
            )
        }
        Scenario::LayeredBridge => {
            let (grid, surfaces) = make_layered_bridge()?;
            let layered = LayeredGround::new(&grid, Some(&surfaces), LayeredGroundParams::default());
            let ground = LayeredGaitGround::new(&layered, Mode::Strict);
            gait_params.ground_band = det_min(gait_params.ground_band, 2.0);
            run_with_ground(
                math,
                scenario,
                gait_params,
                6.0 + gait_params.clearance,
                steps,
                dt,
                trace_stride,
                custom,
                &ground,
                false,
            )
        }
        Scenario::StompContact => {
            gait_params.contacts.foot_radius = [0.6; 16];
            gait_params.contacts.disc_mode = FootDiscMode::PlantedAnchor;
            gait_params.contacts.stomp_min_speed = det_min(gait_params.contacts.stomp_min_speed, 0.25);
            let ground = FlatGround::ZERO;
            run_with_ground(
                math,
                scenario,
                gait_params,
                gait_params.clearance,
                steps,
                dt,
                trace_stride,
                custom,
                &ground,
                true,
            )
        }
    }
}

/// `physics.v2_walker_gait_simulate`: run Regia's deterministic legged walker gait
/// (`regia_phys_core::gait`, ADR-15581) headlessly.
#[doc(hidden)]
pub fn simulate(params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!("physics.v2_walker_gait_simulate").entered();
    let scenario_str = match params.get("scenario") {
        None | Some(Value::Null) => "flat_walk",
        Some(v) => v
            .as_str()
            .ok_or_else(|| bad_params("`scenario` must be a string"))?,
    };
    let scenario = Scenario::parse(scenario_str)?;

    let pattern_str = match params.get("pattern") {
        None | Some(Value::Null) => "tripod",
        Some(v) => v
            .as_str()
            .ok_or_else(|| bad_params("`pattern` must be a string"))?,
    };
    let pattern_set = parse_pattern(pattern_str)?;

    let math_str = match params.get("math") {
        None | Some(Value::Null) => "pinned_libm",
        Some(v) => v.as_str().ok_or_else(|| bad_params("`math` must be a string"))?,
    };
    let math_choice = MathChoice::parse(math_str)?;

    let steps = match params.get("steps") {
        None | Some(Value::Null) => 120_u32,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| bad_params("`steps` must be a positive integer"))?;
            if n == 0 {
                return Err(bad_params("`steps` must be at least 1"));
            }
            if n > u64::from(MAX_STEPS) {
                return Err(refused(
                    "steps_limit",
                    format!("`steps` {n} exceeds limit {MAX_STEPS}"),
                ));
            }
            n as u32
        }
    };

    let dt = match params.get("dt") {
        None | Some(Value::Null) => DEFAULT_DT,
        Some(v) => {
            let f = v
                .as_f64()
                .map(|n| n as f32)
                .filter(|n| n.is_finite())
                .ok_or_else(|| bad_params("`dt` must be a finite number"))?;
            if !(0.001..=0.1).contains(&f) {
                return Err(bad_params("`dt` must be in [0.001, 0.1]"));
            }
            f
        }
    };

    let trace_stride = match params.get("trace_stride") {
        None | Some(Value::Null) => 10_u32,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| bad_params("`trace_stride` must be an integer in 1..=60"))?;
            if n == 0 || n > u64::from(MAX_TRACE_STRIDE) {
                return Err(bad_params("`trace_stride` must be in 1..=60"));
            }
            n as u32
        }
    };

    let custom = parse_custom_inputs(params)?;
    let mut gait_params = WalkerGaitParams::regia_hexapod();
    gait_params.patterns = pattern_set;
    if gait_params.legs() == 4 {
        gait_params.hip_offsets = regia_phys_core::gait::leg_array(
            [[-1.1, 1.3], [1.1, 1.3], [-1.1, -1.3], [1.1, -1.3]],
            [0.0, 0.0],
        );
    } else if gait_params.legs() == 2 {
        gait_params.hip_offsets = regia_phys_core::gait::leg_array([[-0.5, 0.0], [0.5, 0.0]], [0.0, 0.0]);
    }

    if let Some(overrides) = params.get("params")
        && !overrides.is_null()
    {
        let obj = overrides
            .as_object()
            .ok_or_else(|| bad_params("`params` must be an object"))?;
        apply_param_overrides(&mut gait_params, obj)?;
    }
    gait_params
        .validate()
        .map_err(|e| refused("gait_error", e.to_string()))?;

    let mut result = match math_choice {
        MathChoice::PinnedLibm => run_scenario(
            PinnedLibm,
            scenario,
            &mut gait_params,
            steps,
            dt,
            trace_stride,
            &custom,
        )?,
        MathChoice::PortableTrig => run_scenario(
            PortableTrig,
            scenario,
            &mut gait_params,
            steps,
            dt,
            trace_stride,
            &custom,
        )?,
    };

    if let Some(obj) = result.as_object_mut() {
        obj.insert("scenario".into(), json!(scenario.name()));
        obj.insert("pattern".into(), json!(pattern_str));
        obj.insert("math".into(), json!(math_choice.name()));
        obj.insert("steps".into(), json!(steps));
        obj.insert("dt".into(), json!(dt));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_and_contract_match_walker_gait_method() {
        let schema = crate::schema::method("physics.v2_walker_gait_simulate").expect("schema");
        assert_eq!(schema.tool, "physics_v2_walker_gait_simulate");
        assert!(!schema.mutating);
        let contract = crate::contract::contract("physics.v2_walker_gait_simulate").expect("contract");
        assert_eq!(contract.cost, crate::contract::Cost::Heavy);
    }

    #[test]
    fn flat_slope_obstacle_bridge_stomp_and_turn_scenarios_succeed() {
        for scenario in [
            "flat_walk",
            "slope_climb",
            "obstacle_step",
            "layered_bridge",
            "stomp_contact",
            "turn_in_place",
        ] {
            let res = simulate(&json!({ "scenario": scenario, "steps": 90 })).expect(scenario);
            assert_eq!(res["scenario"], scenario);
            assert!(res["state_hash"].as_str().is_some_and(|s| s.len() == 16));
            assert!(res["events_hash"].as_str().is_some_and(|s| s.len() == 16));
            assert!(res["trace"].as_array().is_some_and(|t| !t.is_empty()));
        }
        let stomp = simulate(&json!({ "scenario": "stomp_contact", "steps": 90 })).expect("stomp");
        assert!(stomp["summary"]["disc_pushes"].as_u64().unwrap_or(0) > 0);
        assert!(stomp["summary"]["stomp_contacts"].as_u64().unwrap_or(0) > 0);

        let slope = simulate(&json!({ "scenario": "slope_climb", "steps": 120 })).expect("slope");
        assert!(slope["summary"]["peak_pitch_rad"].as_f64().unwrap_or(0.0) > 0.05);
    }

    #[test]
    fn deterministic_repeat_and_refusals() {
        let a = simulate(&json!({
            "scenario": "flat_walk",
            "pattern": "auto",
            "math": "portable_trig",
            "steps": 60
        }))
        .expect("run a");
        let b = simulate(&json!({
            "scenario": "flat_walk",
            "pattern": "auto",
            "math": "portable_trig",
            "steps": 60
        }))
        .expect("run b");
        assert_eq!(a["state_hash"], b["state_hash"]);
        assert_eq!(a["events_hash"], b["events_hash"]);

        let err = simulate(&json!({ "scenario": "nope" })).expect_err("bad scenario");
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("bad_params"))
        );

        let err = simulate(&json!({ "steps": 5000 })).expect_err("steps limit");
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("steps_limit"))
        );

        let err = simulate(&json!({ "params": { "step_length": 0.0 } })).expect_err("bad gait");
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("gait_error"))
        );
    }
}
