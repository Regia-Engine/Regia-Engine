// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of spec 73 and spec 120 addendum A1 (client prediction,
//! reconciliation and per-connection input delay; `book/agents/net-prediction.md`, ADR-1793,
//! ADR-16447): `net.prediction`, `net.input_buffer`, `net.prediction_history`,
//! `net.force_correction`, `net.set_input_delay`.
//!
//! Errors are `F0002` with `data.reason` set to one of: `net_not_client`, `net_not_server`,
//! `entity_not_predicted`, `peer_unknown`, `net_not_running`, `input_delay_out_of_range`,
//! `net_dev_only`.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_net::play_feel::format_hash_hex;
use regia_net::predict::{
    InputDelayPolicy, InputDelaySetError, PredictQueryError, force_correction, input_buffer_report,
    prediction_history, prediction_report, prediction_status, set_input_delay as apply_input_delay,
};
use regia_net::session::PeerId;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

#[doc(hidden)]
pub fn err(e: PredictQueryError) -> RpcError {
    let (message, hint) = match e {
        PredictQueryError::NotClient => (
            "prediction state lives on clients; this process is a server or offline",
            "call it on a client process",
        ),
        PredictQueryError::NotServer => (
            "the input buffer and forced corrections live on the server; this process is a client",
            "call it on the server process",
        ),
        PredictQueryError::EntityNotPredicted => (
            "the entity is not predicted here",
            "on a client pass a NetRole::Predicted copy; on the server an entity with NetPredicted and a Transform",
        ),
        PredictQueryError::PeerUnknown => ("no connected peer has that id", "net.peers lists the peers"),
        PredictQueryError::NotRunning => (
            "prediction is not running (no input type registered, or no server state received yet)",
            "register the input with regia_net::add_net_input and predicted components with regia_net::predict",
        ),
    };
    let mut r = RpcError::new(INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = r.data.as_mut() {
        data.insert("reason".into(), json!(e.as_str()));
    }
    r
}

/// Serializes the live [`regia_net::PredictionStatus`] of `world` for `net.stats`,
/// `net.prediction`, and `net.play_feel` (ADR-17195).
pub(crate) fn prediction_status_value(world: &World) -> Value {
    let st = prediction_status(world);
    json!({
        "state": st.state.as_str(),
        "reason": st.reason,
        "rules_mismatch": st.rules_mismatch,
        "rules_mismatch_safe": st.rules_mismatch_safe,
        "local_rules_hash": st.local_rules_hash.map(format_hash_hex),
        "remote_rules_hash": st.remote_rules_hash.map(format_hash_hex),
        "predict_on_rules_mismatch": st.predict_on_rules_mismatch,
        "predicted_ticks_total": st.predicted_ticks_total,
    })
}

/// `net.prediction`: the client's clock and correction counters.
#[doc(hidden)]
pub fn prediction(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let status = prediction_status(world);
    let r = prediction_report(world).map_err(|e| {
        let mut rpc = err(e);
        if matches!(e, PredictQueryError::NotRunning)
            && let Some(Value::Object(data)) = rpc.data.as_mut()
        {
            data.insert("prediction".into(), prediction_status_value(world));
        }
        rpc
    })?;
    let pred_settings = world
        .get_resource::<regia_net::NetSettings>()
        .map(|s| s.prediction.clone())
        .unwrap_or_default();
    let (
        dilation_lag,
        input_delay_ticks,
        predicted_ticks,
        resim_ticks_saved,
        input_delay_policy,
        snaps_over_25cm,
        own_correction_max_m,
        spawn_placements,
    ) = world
        .get_resource::<regia_net::predict::ClientPrediction>()
        .map_or((0.0, 0, 0, 0, pred_settings.input_delay, 0, 0.0, 0), |cp| {
            (
                cp.dilation_lag(),
                cp.input_delay_ticks(),
                cp.predicted_ticks(),
                cp.resim_ticks_saved(),
                cp.input_delay_policy(&pred_settings),
                cp.snaps_over_25cm(),
                cp.own_correction_max_m(),
                cp.spawn_placements(),
            )
        });
    // ADR-10900: the per-step cap on the drawn correction (null when off) and the largest
    // correction offset still being drawn, so an agent can watch a recovery settle.
    let step_ms = f64::from(regia_net::predict::tick_step_seconds_of(world)) * 1000.0;
    let max_correction_step_m = world
        .get_resource::<regia_net::NetSettings>()
        .and_then(|s| regia_net::predict::max_correction_step_m(&s.prediction, step_ms));
    let visual_offset_m = {
        let mut q = world.query::<&regia_net::NetVisualOffset>();
        q.iter(world)
            .map(|o| o.translation.length())
            .fold(0.0f32, f32::max)
    };
    let tiered_enabled = world
        .get_resource::<regia_net::NetSettings>()
        .is_some_and(|s| s.prediction.tiered.enabled);
    let mut body = serde_json::Map::new();
    if let Value::Object(status_fields) = json!({
        "state": status.state.as_str(),
        "reason": status.reason,
        "rules_mismatch": status.rules_mismatch,
        "rules_mismatch_safe": status.rules_mismatch_safe,
        "local_rules_hash": status.local_rules_hash.map(format_hash_hex),
        "remote_rules_hash": status.remote_rules_hash.map(format_hash_hex),
        "predict_on_rules_mismatch": status.predict_on_rules_mismatch,
        "predicted_ticks_total": status.predicted_ticks_total,
        "own_correction_snaps_over_25cm": snaps_over_25cm,
        "own_correction_max_m": own_correction_max_m,
        "spawn_placements": spawn_placements,
    }) {
        body.extend(status_fields);
    }
    if let Value::Object(core_fields) = json!({
        "client_tick": r.client_tick,
        "lead": r.lead,
        "rtt_ms": r.rtt_ms,
        "jitter_ms": r.jitter_ms,
        "margin": r.margin,
        "corrections_per_s": r.corrections_per_s,
        "max_error_m": r.stats.max_error_m,
        "resim_ticks_last": r.stats.resim_ticks_last,
        "resets": r.stats.resets,
        "rejected_spawns": r.stats.rejected_spawns,
        "corrections": r.stats.corrections,
        "resyncs": r.stats.resyncs,
        "teleports": r.stats.teleports,
        "bound_spawns": r.stats.bound_spawns,
        "deferred": r.stats.deferred,
        "dilated": r.stats.dilated,
        "dilation_lag": dilation_lag,
        "resim_depth": r.resim_depth,
        "snaps": r.stats.snaps,
        "last_correction_m": r.stats.last_correction_m,
        "max_correction_step_m": max_correction_step_m,
        "visual_offset_m": visual_offset_m,
        "resim_ticks_max": r.stats.resim_ticks_max,
        "resim_capped": r.stats.resim_capped,
        "input_delay_ticks": input_delay_ticks,
        "predicted_ticks": predicted_ticks,
        "resim_ticks_saved": resim_ticks_saved,
        "input_delay_policy": policy_json(input_delay_policy),
    }) {
        body.extend(core_fields);
    }
    if let Value::Object(tiered_fields) = json!({
        "tiered_enabled": tiered_enabled,
        "tiered_skipped_resims": r.stats.tiered_skipped_resims,
        "tiered_mid_snaps": r.stats.tiered_mid_snaps,
        "tiered_far_extrapolations": r.stats.tiered_far_extrapolations,
        "tiered_near_entities": r.stats.tiered_near_entities,
        "tiered_mid_entities": r.stats.tiered_mid_entities,
        "tiered_far_entities": r.stats.tiered_far_entities,
    }) {
        body.extend(tiered_fields);
    }
    Ok(Value::Object(body))
}

fn policy_json(p: InputDelayPolicy) -> Value {
    json!({
        "min_ticks": p.min_ticks,
        "max_ticks": p.max_ticks,
        "max_predicted_ticks": p.max_predicted_ticks,
    })
}

fn delay_err(e: InputDelaySetError) -> RpcError {
    match e {
        InputDelaySetError::NotClient => err(PredictQueryError::NotClient),
        InputDelaySetError::NotRunning => err(PredictQueryError::NotRunning),
        InputDelaySetError::OutOfRange(inner) => {
            let mut r = RpcError::new(
                INVALID_PARAMS,
                "F0002",
                inner.to_string(),
                "pass 0 <= min_ticks <= max_ticks <= 15 and max_predicted_ticks >= 1 (or null)",
            );
            if let Some(Value::Object(data)) = r.data.as_mut() {
                data.insert("reason".into(), json!(inner.code()));
            }
            r
        }
    }
}

fn out_of_range_error(message: &str) -> RpcError {
    let mut r = RpcError::new(
        INVALID_PARAMS,
        "F0002",
        message,
        "pass 0 <= min_ticks <= max_ticks <= 15 and max_predicted_ticks >= 1 (or null)",
    );
    if let Some(Value::Object(data)) = r.data.as_mut() {
        data.insert("reason".into(), json!("input_delay_out_of_range"));
    }
    r
}

/// `net.set_input_delay`: sets the per-connection client-server input delay policy (dev builds).
#[doc(hidden)]
pub fn set_input_delay(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    set_input_delay_gated(world, params, crate::net_model::SET_OWNER_AVAILABLE)
}

/// [`set_input_delay`] with the dev-build flag as a parameter so tests verify shipping refusal
/// (`net_dev_only`, spec 120 addendum A1).
fn set_input_delay_gated(world: &mut World, params: &Value, dev_build: bool) -> Result<Value, RpcError> {
    crate::net_model::dev_only_gate(
        dev_build,
        "net.set_input_delay",
        "run a development build; a shipping game configures prediction.input_delay in config/net.ron",
    )?;
    let min_i64 = params
        .get("min_ticks")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::invalid_params("`min_ticks` (integer) is required"))?;
    let max_i64 = params
        .get("max_ticks")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::invalid_params("`max_ticks` (integer) is required"))?;
    let max_pred = match params.get("max_predicted_ticks") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_i64().ok_or_else(|| {
                RpcError::invalid_params("`max_predicted_ticks` must be a positive integer or null")
            })?;
            if n <= 0 || n > i64::from(u16::MAX) {
                return Err(out_of_range_error(
                    "input_delay_out_of_range: max_predicted_ticks must be in 1..=65535",
                ));
            }
            Some(n as u16)
        }
    };
    let min_ticks = u8::try_from(min_i64)
        .map_err(|_| out_of_range_error("input_delay_out_of_range: min_ticks must be in 0..=15"))?;
    let max_ticks = u8::try_from(max_i64)
        .map_err(|_| out_of_range_error("input_delay_out_of_range: max_ticks must be in 0..=15"))?;
    let policy = InputDelayPolicy {
        min_ticks,
        max_ticks,
        max_predicted_ticks: max_pred,
    };
    let applied = apply_input_delay(world, policy).map_err(delay_err)?;
    Ok(policy_json(applied))
}

/// `net.input_buffer`: per player of a peer, the server's input stream counters.
#[doc(hidden)]
pub fn input_buffer(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let peer = crate::params::opt_u64(params, "peer")?
        .and_then(|p| u32::try_from(p).ok())
        .ok_or_else(|| RpcError::invalid_params("`peer` (peer id) is required"))?;
    let rows = input_buffer_report(world, PeerId(peer)).map_err(err)?;
    let players: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "local": r.local,
                "newest_tick": r.stats.newest_tick.map(|t| t.0),
                "margin": r.stats.margin,
                "missing": r.stats.missing,
                "late": r.stats.late,
                "early": r.stats.early,
                "flood": r.stats.flood,
                "trusted": r.stats.trusted,
                "buffered": r.buffered,
            })
        })
        .collect();
    Ok(json!({ "players": players }))
}

fn entity_param(world: &World, params: &Value) -> Result<Option<Entity>, RpcError> {
    let bits = params
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`entity` (entity bits) is required"))?;
    Ok(Entity::try_from_bits(bits).filter(|e| world.get_entity(*e).is_ok()))
}

/// `net.prediction_history`: an entity's predicted values per tick and whether the server
/// confirmed them.
#[doc(hidden)]
pub fn history(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let e = entity_param(world, params)?;
    let ticks = crate::params::opt_u64(params, "ticks")?.map(|t| usize::try_from(t).unwrap_or(usize::MAX));
    let rows = match e {
        Some(e) => prediction_history(world, e, ticks).map_err(err)?,
        None => {
            // The client check comes first; a missing entity is not predicted either.
            prediction_report(world).map_err(err)?;
            return Err(err(PredictQueryError::EntityNotPredicted));
        }
    };
    let rows: Vec<Value> = rows
        .iter()
        .map(|r| {
            let values: serde_json::Map<String, Value> = r
                .values
                .iter()
                .map(|(k, v)| ((*k).to_string(), json!(v)))
                .collect();
            json!({ "tick": r.tick, "values": values, "confirmed": r.confirmed })
        })
        .collect();
    Ok(json!({ "ticks": rows }))
}

/// `net.force_correction`: moves the server copy of a predicted entity (dev builds).
#[doc(hidden)]
pub fn force(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    force_gated(world, params, crate::net_model::SET_OWNER_AVAILABLE)
}

/// [`force`] with the build's dev-build answer as a parameter, so a test sees the shipping
/// refusal (`net_dev_only`, spec 73 § 12 "server, dev builds", ADR-5993).
fn force_gated(world: &mut World, params: &Value, dev_build: bool) -> Result<Value, RpcError> {
    crate::net_model::dev_only_gate(
        dev_build,
        "net.force_correction",
        "run a development build; a shipping server moves entities through gameplay code",
    )?;
    let offset = crate::params::opt_array(params, "offset")?
        .filter(|a| a.len() == 3)
        .and_then(|a| {
            let v: Vec<f32> = a.iter().filter_map(Value::as_f64).map(|f| f as f32).collect();
            (v.len() == 3 && v.iter().all(|f| f.is_finite())).then(|| Vec3::new(v[0], v[1], v[2]))
        })
        .ok_or_else(|| RpcError::invalid_params("`offset` must be [x, y, z] in meters"))?;
    let e = entity_param(world, params)?;
    let tick = match e {
        Some(e) => force_correction(world, e, offset).map_err(err)?,
        None => {
            if !world
                .get_resource::<regia_net::NetMode>()
                .is_some_and(|m| m.is_server())
            {
                return Err(err(PredictQueryError::NotServer));
            }
            return Err(err(PredictQueryError::EntityNotPredicted));
        }
    };
    Ok(json!({ "applied_tick": tick.0 }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_net::predict::{InputCommand, NetInput, set_transport_rtt};
    use regia_net::replication::NetPredicted;
    use regia_net::testing::LoopbackHub;
    use regia_net::{NetMode, NetOwner, Replicated, Tolerance};
    use regia_scene::transform::Transform;

    #[derive(Clone, Debug, PartialEq, Default, regia_net::Replicate)]
    struct Walk {
        x: i8,
    }

    impl NetInput for Walk {}

    fn step(
        cx: regia_net::PredictionCx,
        inputs: Query<&InputCommand<Walk>>,
        mut q: Query<(&mut Transform, Option<&regia_net::NetRole>), With<NetPredicted>>,
    ) {
        let x = inputs.iter().next().map_or(0, |c| c.value.x);
        for (mut t, role) in &mut q {
            if cx.simulates(role) {
                t.translation.x += f32::from(x) * 0.1;
            }
        }
    }

    fn setup(world: &mut World) {
        regia_net::add_net_input::<Walk>(world).expect("input");
        regia_net::predict::<Transform>(world, Tolerance::position(0.01)).expect("transform");
        regia_net::add_predicted_systems(world, step);
    }

    fn reason(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d["reason"].as_str())
            .map(str::to_string)
    }

    /// Spec 73 § 13 test 16: every method round-trips and each error code is produced.
    #[test]
    fn net_predict_methods_round_trip_and_every_reason() {
        let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 5, setup);
        let a = hub.add_client();
        hub.down.delay_ticks = 2;
        hub.up.delay_ticks = 2;
        set_transport_rtt(&mut hub.clients[a].world, 5.0 * 1000.0 / 60.0, 0.0);
        // Before any state: not running.
        let e = prediction(&mut hub.clients[a].world, &json!({})).expect_err("not started");
        assert_eq!(reason(&e).as_deref(), Some("net_not_running"));
        let hero = hub
            .server
            .world
            .spawn((
                Replicated::default(),
                Transform::default(),
                NetPredicted,
                NetOwner(hub.clients[a].peer),
            ))
            .id();
        hub.run(60);
        let r = prediction(&mut hub.clients[a].world, &json!({})).expect("prediction");
        assert!(r["client_tick"].as_u64().is_some_and(|t| t > 0));
        assert_eq!(r["corrections"], 0);
        // Spec 120 § 9.3 (ADR-8217): the dilation counters.
        assert!(r["dilated"].as_i64().is_some(), "{r}");
        assert!(
            r["dilation_lag"]
                .as_f64()
                .is_some_and(|l| (0.0..1.0).contains(&l)),
            "{r}"
        );
        let b = input_buffer(&mut hub.server.world, &json!({ "peer": 1 })).expect("buffer");
        assert_eq!(b["players"].as_array().map(Vec::len), Some(1));
        let applied = force(
            &mut hub.server.world,
            &json!({ "entity": hero.to_bits(), "offset": [0.0, 0.0, 1.0] }),
        )
        .expect("force");
        assert!(applied["applied_tick"].as_u64().is_some());
        hub.run(20);
        let r = prediction(&mut hub.clients[a].world, &json!({})).expect("prediction");
        assert_eq!(r["corrections"], 1);
        // ADR-10900: the default cap, 5 m/s × one 60 Hz step; the 1 m offset is still drawn and
        // has closed by at most that much a step since the correction.
        assert!(
            r["max_correction_step_m"]
                .as_f64()
                .is_some_and(|c| (c - 5.0 / 60.0).abs() < 1e-3),
            "{r}"
        );
        assert!(
            r["visual_offset_m"].as_f64().is_some_and(|v| v > 0.0 && v <= 1.0),
            "{r}"
        );
        let copy = {
            let w = &mut hub.clients[a].world;
            let mut q = w.query::<(Entity, &regia_net::NetRole)>();
            q.iter(w)
                .find(|(_, r)| **r == regia_net::NetRole::Predicted)
                .map(|(e, _)| e)
                .expect("predicted copy")
        };
        let h = history(
            &mut hub.clients[a].world,
            &json!({ "entity": copy.to_bits(), "ticks": 4 }),
        )
        .expect("history");
        let ticks = h["ticks"].as_array().expect("rows");
        assert!(!ticks.is_empty() && ticks.len() <= 4);
        assert!(ticks[0]["values"].as_object().is_some_and(|v| !v.is_empty()));

        // Errors.
        let e = prediction(&mut hub.server.world, &json!({})).expect_err("server");
        assert_eq!(reason(&e).as_deref(), Some("net_not_client"));
        let e = input_buffer(&mut hub.clients[a].world, &json!({ "peer": 1 })).expect_err("client");
        assert_eq!(reason(&e).as_deref(), Some("net_not_server"));
        let e = input_buffer(&mut hub.server.world, &json!({ "peer": 99 })).expect_err("peer");
        assert_eq!(reason(&e).as_deref(), Some("peer_unknown"));
        let plain = hub.clients[a].world.spawn_empty().id();
        let e = history(&mut hub.clients[a].world, &json!({ "entity": plain.to_bits() })).expect_err("plain");
        assert_eq!(reason(&e).as_deref(), Some("entity_not_predicted"));
        let e = force(
            &mut hub.clients[a].world,
            &json!({ "entity": plain.to_bits(), "offset": [0, 0, 1] }),
        )
        .expect_err("client");
        assert_eq!(reason(&e).as_deref(), Some("net_not_server"));
        assert!(force(&mut hub.server.world, &json!({ "entity": hero.to_bits() })).is_err());
    }

    /// Spec 73 § 12 lists `net.force_correction` for dev builds only (ADR-5993, like `net.set_owner`):
    /// a shipping build refuses it with `net_dev_only` before it reads a parameter or the world.
    #[test]
    fn force_correction_is_refused_in_a_shipping_build() {
        let mut world = World::new();
        let err = force_gated(
            &mut world,
            &json!({ "entity": 1, "offset": [0.0, 0.0, 1.0] }),
            false,
        )
        .expect_err("shipping build");
        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
        let data = err.data.expect("data");
        assert_eq!(data["reason"], "net_dev_only", "{data}");
        assert!(err.message.contains("net.force_correction"), "{}", err.message);
    }

    /// Spec 120 addendum A1 test 7 (ADR-16447): `net.set_input_delay` round-trips, reports
    /// `input_delay_ticks`, `predicted_ticks`, `resim_ticks_saved` and `input_delay_policy` on
    /// `net.prediction`, and rejects out-of-range bounds, server callers and shipping builds.
    #[test]
    fn set_input_delay_round_trips_and_reports_every_error() {
        let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 17, setup);
        let a = hub.add_client();
        // 150 ms RTT at 60 Hz = 9 ticks (4 ticks each way + 1).
        hub.down.delay_ticks = 4;
        hub.up.delay_ticks = 4;
        set_transport_rtt(&mut hub.clients[a].world, 150.0, 0.0);
        let hero = hub
            .server
            .world
            .spawn((
                Replicated::default(),
                Transform::default(),
                NetPredicted,
                NetOwner(hub.clients[a].peer),
            ))
            .id();
        hub.run(60);

        // Policy starts off.
        let r0 = prediction(&mut hub.clients[a].world, &json!({})).expect("prediction");
        assert_eq!(r0["input_delay_ticks"], 0, "{r0}");
        assert_eq!(r0["resim_ticks_saved"], 0, "{r0}");
        assert_eq!(
            r0["input_delay_policy"],
            json!({ "min_ticks": 0, "max_ticks": 0, "max_predicted_ticks": null })
        );
        assert!(r0["predicted_ticks"].as_u64().is_some_and(|p| p > 0), "{r0}");

        // Set fixed d = 3 and let dilation settle.
        let applied = set_input_delay(
            &mut hub.clients[a].world,
            &json!({ "min_ticks": 3, "max_ticks": 3 }),
        )
        .expect("set fixed");
        assert_eq!(
            applied,
            json!({ "min_ticks": 3, "max_ticks": 3, "max_predicted_ticks": null })
        );
        hub.run(120);
        let r1 = prediction(&mut hub.clients[a].world, &json!({})).expect("prediction");
        assert_eq!(r1["input_delay_ticks"], 3, "{r1}");
        assert_eq!(
            r1["input_delay_policy"],
            json!({ "min_ticks": 3, "max_ticks": 3, "max_predicted_ticks": null })
        );

        // Force a correction: reconcile saves 3 ticks.
        force(
            &mut hub.server.world,
            &json!({ "entity": hero.to_bits(), "offset": [0.0, 0.0, 1.0] }),
        )
        .expect("force");
        hub.run(20);
        let r2 = prediction(&mut hub.clients[a].world, &json!({})).expect("prediction");
        assert!(
            r2["resim_ticks_saved"].as_u64().is_some_and(|s| s >= 3),
            "expected saved ticks >= 3: {r2}"
        );

        // Adaptive policy round-trip.
        let adaptive = set_input_delay(
            &mut hub.clients[a].world,
            &json!({ "min_ticks": 0, "max_ticks": 4, "max_predicted_ticks": 6 }),
        )
        .expect("set adaptive");
        assert_eq!(
            adaptive,
            json!({ "min_ticks": 0, "max_ticks": 4, "max_predicted_ticks": 6 })
        );

        // Out-of-range errors.
        for bad in [
            json!({ "min_ticks": 0, "max_ticks": 16 }),
            json!({ "min_ticks": 5, "max_ticks": 4 }),
            json!({ "min_ticks": 0, "max_ticks": 4, "max_predicted_ticks": 0 }),
            json!({ "min_ticks": -1, "max_ticks": 4 }),
        ] {
            let e = set_input_delay(&mut hub.clients[a].world, &bad).expect_err("out of range");
            assert_eq!(reason(&e).as_deref(), Some("input_delay_out_of_range"), "{bad}");
        }

        // Server caller -> net_not_client.
        let e = set_input_delay(&mut hub.server.world, &json!({ "min_ticks": 0, "max_ticks": 3 }))
            .expect_err("server");
        assert_eq!(reason(&e).as_deref(), Some("net_not_client"));

        // Client without ClientPrediction installed -> net_not_running.
        let mut bare_client = World::new();
        bare_client.insert_resource(NetMode::Client);
        let e = set_input_delay(&mut bare_client, &json!({ "min_ticks": 0, "max_ticks": 3 }))
            .expect_err("not running");
        assert_eq!(reason(&e).as_deref(), Some("net_not_running"));

        // Shipping build -> net_dev_only.
        let mut world = World::new();
        let e = set_input_delay_gated(&mut world, &json!({ "min_ticks": 0, "max_ticks": 3 }), false)
            .expect_err("shipping build");
        assert_eq!(reason(&e).as_deref(), Some("net_dev_only"));
        assert!(e.message.contains("net.set_input_delay"), "{}", e.message);
    }

    /// ADR-17195: `net.prediction` exposes operational state, reason, and rules-hash mismatch
    /// details both while running (`active_rules_mismatch`) and in `net_not_running` error data.
    #[test]
    fn prediction_reports_rules_mismatch_state_and_hashes() {
        let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 29, setup);
        let a = hub.add_client();
        hub.down.delay_ticks = 2;
        hub.up.delay_ticks = 2;
        set_transport_rtt(&mut hub.clients[a].world, 66.0, 0.0);
        let _hero = hub
            .server
            .world
            .spawn((
                Replicated::default(),
                Transform::default(),
                NetPredicted,
                NetOwner(hub.clients[a].peer),
            ))
            .id();
        regia_net::predict::report_rules_hashes(
            &mut hub.clients[a].world,
            0x0102_0304_0506_0708,
            0xf0e0_d0c0_b0a0_9080,
            true,
        );
        // Before first server state: net_not_running still carries prediction status & hashes.
        let pre = prediction(&mut hub.clients[a].world, &json!({})).expect_err("not started");
        assert_eq!(reason(&pre).as_deref(), Some("net_not_running"));
        let pre_data = pre.data.expect("error data");
        assert_eq!(pre_data["prediction"]["state"], "waiting_for_server_state");
        assert_eq!(pre_data["prediction"]["local_rules_hash"], "0x0102030405060708");
        assert_eq!(pre_data["prediction"]["remote_rules_hash"], "0xf0e0d0c0b0a09080");

        hub.run(60);
        let active = prediction(&mut hub.clients[a].world, &json!({})).expect("running");
        assert_eq!(active["state"], "active_rules_mismatch", "{active}");
        assert_eq!(
            active["reason"], "rules_hash_mismatch_predicting_local",
            "{active}"
        );
        assert_eq!(active["rules_mismatch"], true, "{active}");
        assert!(
            active["predicted_ticks_total"].as_u64().is_some_and(|n| n > 0),
            "{active}"
        );
    }
}
