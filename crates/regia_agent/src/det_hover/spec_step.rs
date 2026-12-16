// SPDX-License-Identifier: MPL-2.0
//! `detsim.hover_spec_step`: one stateless run of [`regia_detsim::hover::spec::step_spec`].
//!
//! The call carries its own feel, definition, motion, input, state and ground. It does not read a
//! hull entity. Error codes: `hover_spec_bad_params` (a feel, definition or motion field is unknown
//! or out of range; `data.field` and `data.reason`), `hover_spec_bad_input` (input, state, ground or
//! `dt`), `hover_spec_steps_limit` (`steps` outside 1 to 100000). See `book/agents/det-hover-spec.md`.

use regia_detsim::hover::spec::{
    SpecError, SpecFeel, SpecGround, SpecInput, SpecMotion, SpecOdf, SpecParams, SpecState, from_odf,
    step_spec,
};
use regia_detsim::tick::tick_dt;
use regia_ecs::prelude::World;
use regia_phys_core::PinnedLibm;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most ticks one call steps.
const MAX_STEPS: u64 = 100_000;
/// Largest `dt` a call may step with, seconds.
const MAX_DT: f32 = 0.1;

const PAGE: &str = "see book/agents/det-hover-spec.md";

pub(crate) fn hover_spec_step(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let spec = params_from(params)?;
    let input = input_from(params)?;
    let mut state = state_from(params)?;
    let ground = ground_from(params)?;
    let dt = dt_from(params)?;
    let steps = steps_from(params)?;
    let math = PinnedLibm;
    for _ in 0..steps {
        step_spec(&math, &spec, &mut state, &input, &ground, dt);
    }
    let digest = digest(&state);
    let state = serde_json::to_value(state).map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(json!({
        "state": state,
        "report": { "steps": steps, "dt": dt },
        "digest": digest,
    }))
}

fn params_from(params: &Value) -> Result<SpecParams, RpcError> {
    let feel: SpecFeel = overlay(&SpecFeel::REGIA, object(params, "feel", true)?, "feel")?;
    let probe = SpecParams {
        motion: SpecMotion::REGIA,
        feel,
    };
    if let Err(err) = probe.validate() {
        return Err(spec_err("feel", err));
    }
    let motion_over = object(params, "motion", true)?;
    let motion = match object(params, "odf", true)? {
        Some(odf_over) => motion_from_odf(odf_over, motion_over, &feel)?,
        None => overlay(&SpecMotion::REGIA, motion_over, "motion")?,
    };
    let spec = SpecParams { motion, feel };
    spec.validate()
        .map_err(|err| spec_err(field_prefix(err.field), err))?;
    Ok(spec)
}

fn motion_from_odf(
    odf_over: &Map<String, Value>,
    motion_over: Option<&Map<String, Value>>,
    feel: &SpecFeel,
) -> Result<SpecMotion, RpcError> {
    let odf: SpecOdf = overlay(&SpecOdf::REGIA, Some(odf_over), "odf")?;
    let built = match from_odf(&odf, feel) {
        Ok(built) => built.motion,
        Err(err) => {
            let prefix = if from_odf(&odf, &SpecFeel::REGIA).is_err() {
                "odf"
            } else {
                "motion"
            };
            return Err(spec_err(prefix, err));
        }
    };
    overlay(&built, motion_over, "motion")
}

fn input_from(params: &Value) -> Result<SpecInput, RpcError> {
    let input: SpecInput = overlay(&SpecInput::default(), object(params, "input", false)?, "input")?;
    if finite_input(&input) {
        Ok(input)
    } else {
        Err(bad_input("`input` holds a number that is not a finite f32"))
    }
}

fn state_from(params: &Value) -> Result<SpecState, RpcError> {
    let state: SpecState = overlay(&SpecState::default(), object(params, "state", false)?, "state")?;
    if finite_state(&state) {
        Ok(state)
    } else {
        Err(bad_input("`state` holds a number that is not a finite f32"))
    }
}

fn ground_from(params: &Value) -> Result<SpecGround, RpcError> {
    let ground: SpecGround = overlay(&SpecGround::LEVEL, object(params, "ground", false)?, "ground")?;
    if finite_ground(&ground) {
        Ok(ground)
    } else {
        Err(bad_input("`ground` holds a number that is not a finite f32"))
    }
}

fn dt_from(params: &Value) -> Result<f32, RpcError> {
    match params.get("dt").filter(|v| !v.is_null()) {
        None => Ok(tick_dt()),
        Some(v) => {
            let dt = f32_of(v, "dt")?;
            if dt > 0.0 && dt <= MAX_DT {
                Ok(dt)
            } else {
                Err(bad_input(format!("`dt` = {dt} is outside (0, {MAX_DT}]")))
            }
        }
    }
}

fn steps_from(params: &Value) -> Result<u32, RpcError> {
    match params.get("steps").filter(|v| !v.is_null()) {
        None => Ok(1),
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_STEPS).contains(&n) => Ok(n as u32),
            _ => Err(RpcError::new(
                INVALID_PARAMS,
                "hover_spec_steps_limit",
                format!("[hover_spec_steps_limit] `steps` = {v} is not a whole number from 1 to {MAX_STEPS}"),
                format!("split a longer run into calls and pass each result's `state` to the next; {PAGE}"),
            )),
        },
    }
}

fn finite_input(input: &SpecInput) -> bool {
    [input.throttle, input.strafe, input.turn]
        .iter()
        .all(|v| v.is_finite())
        && input.yaw_command.is_none_or(f32::is_finite)
        && input.up.iter().all(|v| v.is_finite())
}

fn finite_state(state: &SpecState) -> bool {
    state
        .position
        .iter()
        .chain(state.velocity.iter())
        .all(|v| v.is_finite())
        && [
            state.heading_x,
            state.heading_z,
            state.yaw_rate,
            state.throttle,
            state.strafe,
            state.turn,
        ]
        .iter()
        .all(|v| v.is_finite())
}

fn finite_ground(ground: &SpecGround) -> bool {
    [
        ground.height,
        ground.ahead,
        ground.rise_rate,
        ground.slope_x,
        ground.slope_z,
    ]
    .iter()
    .chain(ground.normal.iter())
    .all(|v| v.is_finite())
}

fn field_prefix(field: &str) -> &'static str {
    match field {
        "ride" | "forward_speed" | "reverse_speed" | "strafe_speed" | "thrust_accel" | "brake_accel"
        | "shed_accel" | "jump_accel" | "yaw_at_speed" | "yaw_at_rest" | "yaw_response" | "yaw_decay" => {
            "motion"
        }
        _ => "feel",
    }
}

fn spec_err(prefix: &str, err: SpecError) -> RpcError {
    bad_params(
        &format!("{prefix}.{}", err.field),
        err.reason,
        format!("`{prefix}.{}` {}", err.field, err.reason),
    )
}

fn bad_params(field: &str, reason: &str, message: impl Into<String>) -> RpcError {
    let mut err = RpcError::new(
        INVALID_PARAMS,
        "hover_spec_bad_params",
        format!("[hover_spec_bad_params] {}", message.into()),
        format!("send feel, odf and motion fields inside their ranges; {PAGE}"),
    );
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("field".into(), Value::String(field.into()));
        data.insert("reason".into(), Value::String(reason.into()));
    }
    err
}

fn bad_input(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "hover_spec_bad_input",
        format!("[hover_spec_bad_input] {}", message.into()),
        format!("send finite numbers for the input, state, ground and dt; {PAGE}"),
    )
}

fn object<'a>(
    params: &'a Value,
    key: &str,
    params_error: bool,
) -> Result<Option<&'a Map<String, Value>>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => {
            let message = format!("`{key}` must be an object");
            Err(if params_error {
                bad_params(key, "wrong_type", message)
            } else {
                bad_input(message)
            })
        }
    }
}

/// `base` with `over` written on top. An unknown field or a wrong type uses the caller's error.
fn overlay<T: Serialize + DeserializeOwned>(
    base: &T,
    over: Option<&Map<String, Value>>,
    what: &str,
) -> Result<T, RpcError> {
    let Some(over) = over else {
        return serde_json::to_value(base)
            .and_then(serde_json::from_value)
            .map_err(|e| RpcError::internal(e.to_string()));
    };
    let mut value = serde_json::to_value(base).map_err(|e| RpcError::internal(e.to_string()))?;
    let Value::Object(fields) = &mut value else {
        return Err(RpcError::internal(format!(
            "{what} does not serialize to an object"
        )));
    };
    for (key, v) in over {
        if !fields.contains_key(key) {
            let message = format!("`{what}` has no field `{key}`");
            return Err(if what == "input" || what == "state" || what == "ground" {
                bad_input(message)
            } else {
                bad_params(&format!("{what}.{key}"), "unknown_field", message)
            });
        }
        fields.insert(key.clone(), v.clone());
    }
    serde_json::from_value(value).map_err(|e| {
        let message = format!("`{what}`: {e}");
        if what == "input" || what == "state" || what == "ground" {
            bad_input(message)
        } else {
            bad_params(what, "wrong_type", message)
        }
    })
}

fn f32_of(value: &Value, what: &str) -> Result<f32, RpcError> {
    let n = value
        .as_f64()
        .ok_or_else(|| bad_input(format!("`{what}` must be a number")))?;
    let x = n as f32;
    if x.is_finite() {
        Ok(x)
    } else {
        Err(bad_input(format!("`{what}` = {n} is not a finite f32")))
    }
}

/// FNV-1a over the debug text of the answered state. `{:?}` of an `f32` round-trips, so the text is the bits.
fn digest(state: &SpecState) -> String {
    let text = format!("{state:?}");
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::*;
    use regia_detsim::hover::spec::{SpecGround, SpecInput, SpecParams, SpecState, step_spec};
    use regia_detsim::tick::tick_dt;
    use regia_framework::det_hover::DetHoverPlugin;
    use regia_phys_core::PinnedLibm;

    use serde_json::{Value, json};

    use super::hover_spec_step;
    use crate::dispatch::{AgentInbox, process_requests};
    use crate::protocol::{Request, Response};
    use crate::safety::{AgentConfig, AgentPermissions};
    use crate::server::Inbound;

    fn call(world: &mut World, method: &str, params: Value) -> Response {
        let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        inbox_tx
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply: reply_tx,
            })
            .expect("queue request");
        world.insert_resource(AgentInbox(inbox_rx));
        process_requests(world);
        reply_rx.try_recv().expect("dispatcher answered")
    }

    fn ok(world: &mut World, params: Value) -> Value {
        let response = call(world, "detsim.hover_spec_step", params);
        assert!(response.error.is_none(), "{:?}", response.error);
        response.result.expect("a result")
    }

    fn err(world: &mut World, params: Value) -> Value {
        let response = call(world, "detsim.hover_spec_step", params);
        let error = response.error.expect("an error");
        error.data.expect("error data")
    }

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .add_plugins(DetHoverPlugin)
            .insert_resource(AgentPermissions {
                config: AgentConfig {
                    rate_limit_per_second: 10_000,
                    heavy_rate_limit_per_second: 10_000,
                    ..AgentConfig::default()
                },
                source: None,
            })
            .init_resource::<crate::safety::AuditLog>()
            .init_resource::<crate::safety::AgentSession>();
        enable_fixed_step(&mut app, 60.0);
        app
    }

    fn bits(value: &Value) -> u32 {
        let n = value.as_f64().expect("a number");
        (n as f32).to_bits()
    }

    #[test]
    fn an_empty_call_is_stable_and_a_throttle_step_matches_step_spec() {
        let mut app = app();
        let world = app.world_mut();
        let first = ok(world, json!({}));
        let second = ok(world, json!({}));
        assert_eq!(first["digest"], second["digest"]);
        assert_eq!(first["report"]["steps"], 1);

        let stepped = ok(world, json!({ "input": { "throttle": 1.0 }, "steps": 1 }));
        let mut state = SpecState::default();
        let input = SpecInput {
            throttle: 1.0,
            ..SpecInput::default()
        };
        step_spec(
            &PinnedLibm,
            &SpecParams::REGIA,
            &mut state,
            &input,
            &SpecGround::LEVEL,
            tick_dt(),
        );
        assert_eq!(
            bits(&stepped["state"]["velocity"][2]),
            state.velocity[2].to_bits()
        );
        assert_eq!(
            bits(&stepped["state"]["velocity"][1]),
            state.velocity[1].to_bits()
        );
        assert_eq!(
            bits(&stepped["state"]["position"][1]),
            state.position[1].to_bits()
        );
        assert_eq!(
            bits(&stepped["state"]["position"][2]),
            state.position[2].to_bits()
        );
        // The handler is the same function the dispatcher runs.
        let direct = hover_spec_step(world, &json!({ "input": { "throttle": 1.0 } })).expect("direct");
        assert_eq!(direct["state"]["velocity"][2], stepped["state"]["velocity"][2]);
    }

    #[test]
    fn a_bad_feel_or_an_unknown_field_is_hover_spec_bad_params() {
        let mut app = app();
        let world = app.world_mut();
        let data = err(world, json!({ "feel": { "omega": -1.0 } }));
        assert_eq!(data["code"], "hover_spec_bad_params");
        assert_eq!(data["field"], "feel.omega");
        assert_eq!(data["reason"], "negative");
        let data = err(world, json!({ "feel": { "nope": 1.0 } }));
        assert_eq!(data["code"], "hover_spec_bad_params");
        assert_eq!(data["reason"], "unknown_field");
        let data = err(world, json!({ "odf": { "forward_speed": -2.0 } }));
        assert_eq!(data["code"], "hover_spec_bad_params");
        assert_eq!(data["field"], "odf.forward_speed");
        assert_eq!(data["reason"], "negative");
    }

    #[test]
    fn a_bad_dt_or_a_non_finite_state_is_hover_spec_bad_input() {
        let mut app = app();
        let world = app.world_mut();
        let data = err(world, json!({ "dt": 0.0 }));
        assert_eq!(data["code"], "hover_spec_bad_input");
        let data = err(world, json!({ "state": { "position": [0.0, 1.0e40, 0.0] } }));
        assert_eq!(data["code"], "hover_spec_bad_input");
        let data = err(world, json!({ "ground": "flat" }));
        assert_eq!(data["code"], "hover_spec_bad_input");
    }

    #[test]
    fn steps_outside_the_limit_is_hover_spec_steps_limit() {
        let mut app = app();
        let world = app.world_mut();
        let data = err(world, json!({ "steps": 0 }));
        assert_eq!(data["code"], "hover_spec_steps_limit");
        let data = err(world, json!({ "steps": 100_001 }));
        assert_eq!(data["code"], "hover_spec_steps_limit");
    }
}
