// SPDX-License-Identifier: MPL-2.0
//! Agent methods of the DSP graph's modulation runtime (spec 130 § 8, ADR-10768,
//! `book/agents/dsp-graph.md`): `audio.dsp_state` (read) and `audio.dsp_set` (play).
//!
//! A world without [`regia_audio::Audio`] returns `UNSUPPORTED` (`F0013`).

use regia_app::prelude::*;
use regia_audio::Audio;
use serde_json::{Value, json};

use crate::audio_mix::{fields, require_audio};
use crate::protocol::{self, RpcError};

/// The longest game-parameter name `audio.dsp_set` accepts, bytes (the format's name cap).
const MAX_NAME_BYTES: usize = regia_audio::dsp_graph::MAX_NAME_BYTES;

/// `audio.dsp_state`: every modulator's value, every target's base, sum and written value, the
/// counters (`dsp_rebuilds_total`, `dsp_rejected_values`, `dropped`, ...), `tick_hz` and the load
/// outcome.
pub fn dsp_state(world: &mut World) -> Result<Value, RpcError> {
    require_audio(world)?;
    let state = world.resource::<Audio>().dsp_state();
    serde_json::to_value(&state).map_err(|e| RpcError::internal(e.to_string()))
}

/// `audio.dsp_set { name, value }`: sets a `game_param` modulator. A finite number past the
/// `f32` range is clamped to it.
pub fn dsp_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_audio(world)?;
    let fields = fields(params)?;
    if let Some(extra) = fields.keys().find(|k| *k != "name" && *k != "value") {
        return Err(RpcError::invalid_params(format!(
            "unknown parameter `{extra}` (audio.dsp_set takes name and value)"
        )));
    }
    let name = match fields.get("name") {
        Some(Value::String(s)) if !s.is_empty() && s.len() <= MAX_NAME_BYTES => s.clone(),
        _ => {
            return Err(RpcError::invalid_params(format!(
                "`name` (a game_param modulator, 1..={MAX_NAME_BYTES} bytes) is required"
            )));
        }
    };
    // A required number: absent, wrong-typed and non-finite all refuse with `BAD_VALUE` (ADR-2622,
    // matched on the JSON type like `name` above).
    let finite = match fields.get("value") {
        Some(Value::Number(n)) => n.as_f64().filter(|v| v.is_finite()),
        _ => None,
    };
    let value = match finite {
        Some(v) => v.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32,
        _ => {
            return Err(RpcError::new(
                protocol::INVALID_PARAMS,
                regia_audio::dsp_graph::codes::BAD_VALUE,
                "`value` must be a finite number",
                "pass { name, value } with a number value",
            ));
        }
    };
    let mut audio = world.resource_mut::<Audio>();
    match audio.dsp_set(&name, value) {
        Ok(()) => Ok(json!({ "name": name, "value": value })),
        Err(error) => Err(RpcError::new(
            protocol::INVALID_PARAMS,
            error.code(),
            error.to_string(),
            "audio.dsp_state lists the loaded modulators; only game_param modulators take a value",
        )),
    }
}

#[cfg(test)]
mod tests {
    use regia_audio::dsp_graph::{
        AudioGraphDef, ConstantDef, DspTarget, GameParamDef, ModulationDef, ModulatorDef, ModulatorSource,
    };
    use regia_audio::{AudioPlugin, AudioSettings};
    use serde_json::json;

    use super::*;

    fn code(error: &RpcError) -> String {
        error
            .data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .unwrap_or_default()
            .to_string()
    }

    fn graph() -> AudioGraphDef {
        AudioGraphDef {
            modulators: vec![
                ModulatorDef::new(
                    "throttle",
                    ModulatorSource::GameParam(GameParamDef { name: "speed".into() }),
                ),
                ModulatorDef::new("one", ModulatorSource::Constant(ConstantDef { value: 1.0 })),
            ],
            modulations: vec![ModulationDef::new(
                DspTarget::BusVolume { bus: "Sfx".into() },
                "throttle",
                -1.0,
            )],
            ..AudioGraphDef::default()
        }
    }

    #[test]
    fn audio_dsp_no_audio_is_unsupported() {
        let mut world = World::new();
        for error in [
            dsp_state(&mut world).err(),
            dsp_set(&mut world, &json!({ "name": "speed", "value": 1.0 })).err(),
        ] {
            assert_eq!(code(&error.expect("an error")), "F0013");
        }
    }

    #[test]
    fn audio_dsp_bad_params_are_invalid() {
        let mut world = World::new();
        world.insert_resource(Audio::new(&AudioSettings {
            headless: true,
            ..Default::default()
        }));
        for (params, expected) in [
            (json!({}), "F0002"),
            (json!({ "value": 1.0 }), "F0002"),
            (json!({ "name": "", "value": 1.0 }), "F0002"),
            (json!({ "name": "x".repeat(65), "value": 1.0 }), "F0002"),
            (json!({ "name": "speed", "value": 1.0, "extra": 1 }), "F0002"),
            (json!({ "name": "speed" }), "dsp_bad_value"),
            (json!({ "name": "speed", "value": "loud" }), "dsp_bad_value"),
            (json!([1]), "F0002"),
            (json!({ "name": "speed", "value": 1.0 }), "dsp_unknown_modulator"),
        ] {
            let error = dsp_set(&mut world, &params).expect_err("invalid");
            assert_eq!(error.code, protocol::INVALID_PARAMS, "{params}");
            assert_eq!(code(&error), expected, "{params}");
        }
    }

    /// The dispatcher end to end: `audio.dsp_state` before and after a graph loads,
    /// `audio.dsp_set` moves the game parameter, the next `DspSync` writes it, and the refusals
    /// carry the documented codes.
    #[test]
    fn audio_dsp_methods_through_the_protocol_dispatcher() {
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

        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(AudioSettings {
                headless: true,
                ..Default::default()
            })
            .add_plugins(AudioPlugin)
            .insert_resource(AgentPermissions {
                config: AgentConfig {
                    rate_limit_per_second: 10_000,
                    ..AgentConfig::default()
                },
                source: None,
            })
            .init_resource::<crate::safety::AuditLog>()
            .init_resource::<crate::safety::AgentSession>();
        let world = app.world_mut();

        let state = call(world, "audio.dsp_state", json!({}));
        assert!(state.error.is_none(), "{:?}", state.error);
        let state = state.result.expect("state");
        assert_eq!(state["loaded"], false);
        assert_eq!(state["load"]["status"], "no_file");
        assert_eq!(state["counters"]["dsp_rebuilds_total"], 0);

        let unknown = call(world, "audio.dsp_set", json!({ "name": "speed", "value": 2.0 }));
        let error = unknown.error.expect("no graph: unknown");
        assert_eq!(
            error.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("dsp_unknown_modulator")
        );

        let loaded = world.resource_mut::<Audio>().dsp_install(&graph());
        assert!(loaded.is_ok(), "{loaded:?}");
        let set = call(world, "audio.dsp_set", json!({ "name": "speed", "value": 6.0 }));
        assert!(set.error.is_none(), "{:?}", set.error);
        assert_eq!(set.result.expect("set")["value"], 6.0);
        {
            let mut audio = world.resource_mut::<Audio>();
            audio.tick(1.0 / 60.0);
            audio.dsp_step(1.0 / 60.0);
        }
        let state = call(world, "audio.dsp_state", json!({})).result.expect("state");
        assert_eq!(state["loaded"], true);
        assert_eq!(state["load"]["status"], "loaded");
        assert_eq!(state["tick_hz"], 60);
        assert_eq!(state["game_params"][0], json!(["speed", 6.0]));
        let target = &state["targets"][0];
        assert_eq!(target["target"], "bus_volume(Sfx)");
        assert_eq!(target["sum"], -6.0);
        assert_eq!(target["value"], -6.0);
        let modulators: Vec<&str> = state["modulators"]
            .as_array()
            .expect("modulators")
            .iter()
            .map(|m| m["kind"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(modulators, ["game_param", "constant"]);
        assert!(state["counters"]["writes"].as_u64().is_some_and(|w| w >= 1));

        let bad = call(world, "audio.dsp_set", json!({ "name": "speed", "value": "x" }));
        assert_eq!(
            bad.error
                .expect("bad")
                .data
                .as_ref()
                .and_then(|d| d["code"].as_str()),
            Some("dsp_bad_value")
        );
        let constant = call(world, "audio.dsp_set", json!({ "name": "one", "value": 1.0 }));
        assert_eq!(
            constant
                .error
                .expect("not a game param")
                .data
                .as_ref()
                .and_then(|d| d["code"].as_str()),
            Some("dsp_unknown_modulator"),
            "a constant modulator takes no value"
        );
    }
}
