// SPDX-License-Identifier: MPL-2.0
//! Agent method `net.play_feel` (`book/agents/net-play-feel.md`, ADR-17195).
//!
//! Reports live player-felt netcode state and metrics: client prediction operational state and
//! reason (including rules/data hash mismatches, never silent), own-entity reconciliation snaps,
//! spawn placements, proxy interpolation underruns and extrapolation time, input stream loss on a
//! server, and any harness- or game-published [`PlayFeelMetrics`] counters. Read-only.

use regia_app::prelude::*;
use regia_net::PlayFeelMetrics;
use regia_net::interp::NetInterpolation;
use regia_net::play_feel::SoakReport;
use regia_net::predict::{ClientPrediction, ServerPrediction};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

const METHOD: &str = "net.play_feel";

fn bad_params(message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "play_feel_bad_params",
        message,
        "pass {} (net.play_feel takes no parameters)",
    )
}

fn check_empty_params(params: &Value) -> Result<(), RpcError> {
    match params {
        Value::Null => Ok(()),
        Value::Object(map) => {
            if let Some(key) = map.keys().next() {
                return Err(bad_params(format!("{METHOD}: unknown parameter `{key}`")));
            }
            Ok(())
        }
        _ => Err(bad_params(format!("{METHOD} takes an object"))),
    }
}

/// `net.play_feel`: player-felt netcode state and counters (prediction state/reason/hashes,
/// own-entity correction snaps, proxy interpolation underruns and extrapolation time, and server
/// input loss). A host can also publish an independent, completed motion soak window.
pub fn play_feel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_empty_params(params)?;
    let pred_status = crate::net_predict::prediction_status_value(world);
    let published = world.get_resource::<PlayFeelMetrics>().cloned();

    let (cp_snaps, cp_max_err, cp_corrections, cp_spawns, cp_delay_ticks) = world
        .get_resource::<ClientPrediction>()
        .map_or((0, 0.0f32, 0, 0, None), |cp| {
            let latency = cp.started.then(|| f32::from(cp.input_delay_ticks()));
            (
                cp.snaps_over_25cm(),
                cp.own_correction_max_m(),
                cp.stats.corrections,
                cp.spawn_placements(),
                latency,
            )
        });

    let (ni_underruns, ni_extrap_ms, ni_delay_ms, ni_dilated_frames, ni_hitches_detected) = world
        .get_resource::<NetInterpolation>()
        .map_or((0, 0.0f64, None, 0, 0), |ni| {
            let underruns = ni
                .counters
                .frames_starved
                .saturating_add(ni.counters.frames_extrapolated);
            (
                underruns,
                ni.counters.extrapolation_ms,
                ni.clock
                    .delay_ms(ni.now_ms)
                    .or_else(|| Some(ni.clock.target_delay_ms())),
                ni.clock.dilated_frames(),
                ni.clock.hitches_detected(),
            )
        });

    let (sp_dropped, sp_dup) = world
        .get_resource::<ServerPrediction>()
        .map_or((0u64, 0u64), |sp| {
            let dropped: u64 = sp
                .players
                .values()
                .map(|p| p.missing.saturating_add(p.flood))
                .sum();
            let dup: u64 = sp.players.values().map(|p| p.late).sum();
            (dropped, dup)
        });

    let own_correction_snaps_over_25cm = published
        .as_ref()
        .map_or(cp_snaps, |m| cp_snaps.max(m.own_correction_snaps_over_25cm));
    let own_correction_max_m = published
        .as_ref()
        .map_or(cp_max_err, |m| cp_max_err.max(m.own_correction_max_m));
    let own_corrections = published
        .as_ref()
        .map_or(cp_corrections, |m| cp_corrections.max(m.own_corrections));
    let spawn_placements = published
        .as_ref()
        .map_or(cp_spawns, |m| cp_spawns.max(m.spawn_placements));
    let interp_underruns = published
        .as_ref()
        .map_or(ni_underruns, |m| ni_underruns.max(m.interp_underruns));
    let interp_extrapolation_ms = published
        .as_ref()
        .map_or(ni_extrap_ms, |m| ni_extrap_ms.max(m.interp_extrapolation_ms));
    let interp_delay_ms = ni_delay_ms.or_else(|| published.as_ref().and_then(|m| m.interp_delay_ms));
    let interp_dilated_frames = published.as_ref().map_or(ni_dilated_frames, |m| {
        ni_dilated_frames.max(m.interp_dilated_frames)
    });
    let interp_hitches_detected = published.as_ref().map_or(ni_hitches_detected, |m| {
        ni_hitches_detected.max(m.interp_hitches_detected)
    });
    let dropped_inputs = published
        .as_ref()
        .map_or(sp_dropped, |m| sp_dropped.max(m.dropped_inputs));
    let duplicated_inputs = published
        .as_ref()
        .map_or(sp_dup, |m| sp_dup.max(m.duplicated_inputs));
    let input_to_own_motion_latency_ticks = published
        .as_ref()
        .and_then(|m| m.input_to_own_motion_latency_ticks)
        .or(cp_delay_ticks);
    let remote_jitter_max_m = published.as_ref().map_or(0.0, |m| m.remote_jitter_max_m);
    let remote_jitter_p95_m = published.as_ref().map_or(0.0, |m| m.remote_jitter_p95_m);
    let host_seat_lag_ticks = published.as_ref().map_or(0, |m| m.host_seat_lag_ticks);
    let stall_recovery_ms = published.as_ref().and_then(|m| m.stall_recovery_ms);

    let rules_transfer = crate::net_session::rules_transfer_value(world);
    Ok(json!({
        "prediction": pred_status,
        "rules_transfer": rules_transfer,
        "input_to_own_motion_latency_ticks": input_to_own_motion_latency_ticks,
        "own_correction_snaps_over_25cm": own_correction_snaps_over_25cm,
        "own_correction_max_m": own_correction_max_m,
        "own_corrections": own_corrections,
        "spawn_placements": spawn_placements,
        "remote_jitter_max_m": remote_jitter_max_m,
        "remote_jitter_p95_m": remote_jitter_p95_m,
        "interp_underruns": interp_underruns,
        "interp_extrapolation_ms": interp_extrapolation_ms,
        "interp_delay_ms": interp_delay_ms,
        "interp_dilated_frames": interp_dilated_frames,
        "interp_hitches_detected": interp_hitches_detected,
        "host_seat_lag_ticks": host_seat_lag_ticks,
        "dropped_inputs": dropped_inputs,
        "duplicated_inputs": duplicated_inputs,
        "stall_recovery_ms": stall_recovery_ms,
        "soak_report": world.get_resource::<SoakReport>(),
        "shared_base": crate::net_shared_base_stats::shared_base_summary_value(world),
    }))
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::*;
    use regia_net::predict::{InputCommand, NetInput, report_rules_hashes};
    use regia_net::{NetMode, NetSettings, PlayFeelMetrics};
    use serde_json::{Value, json};

    use crate::protocol::RpcError;

    #[derive(Clone, Debug, PartialEq, Default, regia_net::Replicate)]
    struct TestMove {
        x: i8,
    }

    impl NetInput for TestMove {}

    fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
        crate::dispatch::call_in_process(world, super::METHOD, params).expect("answers at once")
    }

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn idle_world_reports_not_configured_and_zero_counters() {
        let mut world = World::new();
        let value = call(&mut world, json!({})).expect("idle");
        assert_eq!(value["prediction"]["state"], "not_configured");
        assert_eq!(value["prediction"]["reason"], "not_configured");
        assert_eq!(value["prediction"]["rules_mismatch"], false);
        assert_eq!(value["prediction"]["predict_on_rules_mismatch"], true);
        assert_eq!(value["own_correction_snaps_over_25cm"], 0);
        assert_eq!(value["interp_underruns"], 0);
        assert_eq!(value["interp_dilated_frames"], 0);
        assert_eq!(value["interp_hitches_detected"], 0);
        assert_eq!(value["dropped_inputs"], 0);
        assert_eq!(value.get("soak_report"), Some(&Value::Null));
    }

    #[test]
    fn published_window_round_trips_without_changing_live_counters() {
        let mut world = World::new();
        let report = regia_net::play_feel::SoakReport {
            profile: "host-hitches".into(),
            seconds: 120,
            visible_snaps: 9,
            own_snaps: 2,
            resim_ticks: 507,
            resim_tick_max_ms: 0.25,
            dilated_frames: 240,
            hitches_detected: 48,
            up_kbps: vec![31.0, 32.0, 33.0, 34.0],
            down_kbps: vec![48.0, 49.0, 50.0, 51.0],
            ..Default::default()
        };
        world.insert_resource(report.clone());
        let response = call(&mut world, json!({})).expect("net.play_feel");
        crate::contract::assert_result_named("net.play_feel", &response);
        assert_eq!(response["soak_report"], json!(report));
        assert_eq!(response["own_correction_snaps_over_25cm"], 0);
        assert_eq!(call(&mut world, Value::Null).expect("same window"), response);
    }

    #[test]
    fn rules_mismatch_reports_hashes_and_reason_without_silence() {
        let mut world = World::new();
        world.insert_resource(NetMode::Client);
        world.insert_resource(NetSettings::default());
        regia_net::add_net_input::<TestMove>(&mut world).expect("input");
        let _ = std::marker::PhantomData::<InputCommand<TestMove>>;

        // Safe mismatch with default predict_on_rules_mismatch = true: stays enabled (awaiting state).
        report_rules_hashes(&mut world, 0x1111_2222_3333_4444, 0xaaaa_bbbb_cccc_dddd, true);
        let allowed = call(&mut world, json!({})).expect("allowed");
        assert_eq!(allowed["prediction"]["state"], "waiting_for_server_state");
        assert_eq!(allowed["prediction"]["rules_mismatch"], true);
        assert_eq!(allowed["prediction"]["rules_mismatch_safe"], true);
        assert_eq!(allowed["prediction"]["local_rules_hash"], "0x1111222233334444");
        assert_eq!(allowed["prediction"]["remote_rules_hash"], "0xaaaabbbbccccdddd");

        // Policy off -> explicitly disabled with reason and both hashes.
        world
            .resource_mut::<NetSettings>()
            .session
            .predict_on_rules_mismatch = false;
        let disabled = call(&mut world, json!({})).expect("disabled");
        assert_eq!(disabled["prediction"]["state"], "disabled");
        assert_eq!(disabled["prediction"]["reason"], "rules_hash_mismatch_disabled");
        assert_eq!(disabled["prediction"]["predict_on_rules_mismatch"], false);
    }

    #[test]
    fn published_play_feel_metrics_are_surfaced() {
        let mut world = World::new();
        world.insert_resource(PlayFeelMetrics {
            remote_jitter_max_m: 0.04,
            remote_jitter_p95_m: 0.015,
            interp_dilated_frames: 14,
            interp_hitches_detected: 3,
            host_seat_lag_ticks: 1,
            stall_recovery_ms: Some(320.0),
            ..PlayFeelMetrics::default()
        });
        let value = call(&mut world, json!({})).expect("published");
        assert!((value["remote_jitter_max_m"].as_f64().unwrap_or(0.0) - 0.04).abs() < 1e-5);
        assert!((value["remote_jitter_p95_m"].as_f64().unwrap_or(0.0) - 0.015).abs() < 1e-5);
        assert_eq!(value["interp_dilated_frames"], 14);
        assert_eq!(value["interp_hitches_detected"], 3);
        assert_eq!(value["host_seat_lag_ticks"], 1);
        assert_eq!(value["stall_recovery_ms"], 320.0);
    }

    #[test]
    fn unknown_parameters_are_refused() {
        let mut world = World::new();
        let err = call(&mut world, json!({ "peer": 1 })).expect_err("bad params");
        assert_eq!(code(&err), "play_feel_bad_params");
    }
}
