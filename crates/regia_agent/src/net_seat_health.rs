// SPDX-License-Identifier: MPL-2.0
//! Agent method `net.seat_health` (`book/agents/net-seat-health.md`, ADR-17190).
//!
//! Reports per-seat health and host-side slow-client graceful degradation state across both
//! `NetAgentState` endpoints (merged with `ServerReplication::seat_health` when present) and
//! published `NetExternalStats` replications. Read-only: opens no socket and mutates nothing.

use regia_app::prelude::*;
use regia_net::external_replication::NetExternalStats;
use regia_net::replication::ServerReplication;
use regia_net::slow_seat::SeatHealth;
use regia_net::{NetAgentState, PeerId};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

const METHOD: &str = "net.seat_health";

fn bad_params(message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "seat_health_bad_params",
        message,
        "pass {}, {\"endpoint\": \"<label>\"}, {\"peer\": <u32>}, or both",
    )
}

#[derive(Debug, Default)]
struct SeatHealthFilter<'a> {
    endpoint: Option<&'a str>,
    peer: Option<u32>,
}

fn parse_filter(params: &Value) -> Result<SeatHealthFilter<'_>, RpcError> {
    match params {
        Value::Null => Ok(SeatHealthFilter::default()),
        Value::Object(map) => {
            if let Some(key) = map.keys().find(|k| !matches!(k.as_str(), "endpoint" | "peer")) {
                return Err(bad_params(format!("{METHOD}: unknown parameter `{key}`")));
            }
            let endpoint = match map.get("endpoint") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
                Some(_) => {
                    return Err(bad_params(format!(
                        "{METHOD}: `endpoint` must be a non-empty string"
                    )));
                }
            };
            let peer = match map.get("peer") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => {
                    let Some(v) = n.as_u64().and_then(|u| u32::try_from(u).ok()) else {
                        return Err(bad_params(format!(
                            "{METHOD}: `peer` must be an integer in 0..=4294967295"
                        )));
                    };
                    Some(v)
                }
                Some(_) => {
                    return Err(bad_params(format!(
                        "{METHOD}: `peer` must be an integer in 0..=4294967295"
                    )));
                }
            };
            Ok(SeatHealthFilter { endpoint, peer })
        }
        _ => Err(bad_params(format!("{METHOD} takes an object"))),
    }
}

fn seat_fields(h: &SeatHealth) -> Value {
    json!({
        "estimated_client_fps": h.estimated_client_fps,
        "ack_interval_ms": h.ack_interval_ms,
        "ack_interval_max_ms": h.ack_interval_max_ms,
        "credit_limited_ms": h.credit_limited_ms,
        "state_ack_lag_ticks": h.state_ack_lag_ticks,
        "max_state_ack_lag_ticks": h.max_state_ack_lag_ticks,
        "coalesced_states": h.coalesced_states,
        "degradation_tier": h.degradation_tier,
        "send_interval_scale": h.send_interval_scale,
        "detail_scale": h.detail_scale,
    })
}

/// `net.seat_health`: per-seat client health and host-side graceful degradation metrics across
/// published `NetAgentState` endpoints and `NetExternalStats` replications.
pub fn seat_health(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let filter = parse_filter(params)?;
    let agent_state = world.get_resource::<NetAgentState>();
    let external = world.get_resource::<NetExternalStats>();
    let server_rep = world.get_resource::<ServerReplication>();

    if let Some(wanted) = filter.endpoint {
        let in_agent = agent_state.is_some_and(|s| s.reports().contains_key(wanted));
        let in_ext = external.is_some_and(|e| e.get(wanted).is_some());
        if !in_agent && !in_ext {
            let mut known: Vec<&str> = Vec::new();
            if let Some(s) = agent_state {
                known.extend(s.reports().keys().map(String::as_str));
            }
            if let Some(e) = external {
                known.extend(e.entries().keys().map(String::as_str));
            }
            known.sort_unstable();
            known.dedup();
            return Err(RpcError::new(
                NOT_FOUND,
                "seat_health_unknown_endpoint",
                format!("no endpoint or external replication named `{wanted}`"),
                format!("published: {known:?} ({METHOD} with {{}} lists them)"),
            ));
        }
    }

    let mut endpoints = Vec::new();
    let mut matched_peer = false;
    if let Some(state) = agent_state {
        for (label, report) in state.reports() {
            if filter.endpoint.is_some_and(|wanted| wanted != label.as_str()) {
                continue;
            }
            let mut seats = Vec::new();
            for row in &report.peers {
                if filter.peer.is_some_and(|wanted| wanted != row.id) {
                    continue;
                }
                matched_peer = true;
                let mut health = row.seat_health;
                if report.status.role == "server"
                    && let Some(rep) = server_rep
                    && let Some(rep_health) = rep.seat_health(PeerId(row.id))
                {
                    health = SeatHealth {
                        ack_interval_ms: row.seat_health.ack_interval_ms,
                        ack_interval_max_ms: row.seat_health.ack_interval_max_ms,
                        credit_limited_ms: row.seat_health.credit_limited_ms,
                        ..rep_health
                    };
                }
                let mut entry = seat_fields(&health);
                if let Value::Object(ref mut obj) = entry {
                    obj.insert("peer".into(), json!(row.id));
                    obj.insert("name".into(), json!(row.name));
                    obj.insert("rtt_ms".into(), json!(row.rtt_ms));
                }
                seats.push(entry);
            }
            endpoints.push(json!({
                "label": label,
                "role": report.status.role,
                "seats": seats,
            }));
        }
    }

    let mut replications = Vec::new();
    if let Some(ext) = external {
        for (label, entry) in ext.entries() {
            if filter.endpoint.is_some_and(|wanted| wanted != label.as_str()) {
                continue;
            }
            let mut seats = Vec::new();
            for client in &entry.stats.clients {
                if filter.peer.is_some_and(|wanted| wanted != client.peer) {
                    continue;
                }
                matched_peer = true;
                let mut seat = seat_fields(&client.seat_health);
                if let Value::Object(ref mut obj) = seat {
                    obj.insert("peer".into(), json!(client.peer));
                    obj.insert("rate".into(), json!(client.rate));
                }
                seats.push(seat);
            }
            replications.push(json!({
                "label": label,
                "tick": entry.tick,
                "seats": seats,
            }));
        }
    }

    if let Some(wanted_peer) = filter.peer
        && !matched_peer
    {
        return Err(RpcError::new(
            NOT_FOUND,
            "seat_health_unknown_peer",
            format!("no seat with peer id {wanted_peer}"),
            format!("call {METHOD} with {{}} to list every published seat"),
        ));
    }

    Ok(json!({
        "endpoints": endpoints,
        "replications": replications,
    }))
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::*;
    use regia_net::external_replication::{ExternalConfig, ExternalReplication, NetExternalStats};
    use regia_net::slow_seat::{SeatHealth, SeatTransportSample, SlowSeatPolicy};
    use regia_net::snapshot_delta::{FieldDef, FieldKind, SnapshotSchema};
    use regia_net::{EndpointReport, NetAgentState, NetStatus, NetTick, PeerId, PeerRow};
    use serde_json::{Value, json};

    use crate::protocol::RpcError;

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

    fn sample_peer(id: u32, name: &str, health: SeatHealth) -> PeerRow {
        PeerRow {
            id,
            name: name.into(),
            role: "player".into(),
            addr: "127.0.0.1:7000".into(),
            rtt_ms: 112.0,
            jitter_ms: 3.0,
            loss_fraction: 0.0,
            silent_ms: 10,
            interrupted: false,
            flagged: false,
            missed_input_ticks: 0,
            inputs_too_far_ahead: 0,
            input_feedback: None,
            grade: regia_net::LinkGrade::Good,
            quality: None,
            link: Default::default(),
            sealed: true,
            rebinds: 0,
            rebinds_refused: 0,
            path_candidate: None,
            path_probes: 0,
            path_mirrored: 0,
            inbound: Default::default(),
            streams: Vec::new(),
            compression: None,
            seat_health: health,
        }
    }

    fn sample_server_report() -> EndpointReport {
        EndpointReport {
            status: NetStatus {
                interrupted: false,
                role: "server".into(),
                password_required: None,
                state: "listening".into(),
                local_addr: Some("127.0.0.1:7777".into()),
                remote_addr: None,
                peer_id: None,
                tick: 12,
                tick_rate_hz: 60,
                peer_count: 1,
                max_peers: 8,
                conditioner: regia_net::ConditionerConfig::default(),
                conditioner_stats: Default::default(),
                totals: Default::default(),
                link: None,
                crypto: Default::default(),
                version_mismatch: None,
                refusal: None,
                input_timing: None,
                reconnect: None,
                streams: Vec::new(),
                socket: None,
                resume_refusals: Default::default(),
                quality: None,
                spectators: None,
                password_backoff: None,
                tick_timeline: None,
                local_seat: None,
                tables: None,
                flush_budget: None,
                payload_compression: None,
            },
            peers: Vec::new(),
            rejections: Vec::new(),
        }
    }

    #[test]
    fn idle_world_returns_empty_lists() {
        let mut world = World::new();
        let value = call(&mut world, json!({})).expect("idle");
        crate::contract::assert_result_named(super::METHOD, &value);
        assert_eq!(value["endpoints"], json!([]));
        assert_eq!(value["replications"], json!([]));
    }

    #[test]
    fn reports_endpoint_and_external_seats_and_filters() {
        let mut world = World::new();
        let mut state = NetAgentState::default();
        let mut report = sample_server_report();
        report.peers.push(sample_peer(
            2,
            "remote",
            SeatHealth {
                estimated_client_fps: None,
                ack_interval_ms: 145.0,
                ack_interval_max_ms: 210,
                credit_limited_ms: 120,
                state_ack_lag_ticks: 26,
                max_state_ack_lag_ticks: 32,
                coalesced_states: 18,
                degradation_tier: 2,
                send_interval_scale: 3,
                detail_scale: 0.5,
            },
        ));
        state.publish("server", report);
        world.insert_resource(state);

        let schema = SnapshotSchema::new(vec![FieldDef::new("state", FieldKind::U8)]).expect("schema");
        let mut ext_rep = ExternalReplication::<u32>::new(schema, ExternalConfig::default()).expect("ext");
        ext_rep.set_slow_seat_policy(SlowSeatPolicy::default());
        ext_rep.add_client(PeerId(9)).expect("client");
        ext_rep
            .update_seat_transport(
                PeerId(9),
                SeatTransportSample {
                    rtt_ms: 110.0,
                    ack_interval_ms: 95.0,
                    ack_interval_max_ms: 115,
                    credit_limited_ms: 40,
                    send_allowance_bps: Some(64 * 1024),
                    base_rate_bytes: 160 * 1024,
                },
            )
            .expect("transport");
        let mut published = NetExternalStats::default();
        assert!(ext_rep.publish_stats("world", NetTick(42), &mut published));
        world.insert_resource(published);

        let all = call(&mut world, json!({})).expect("all");
        crate::contract::assert_result_named(super::METHOD, &all);
        assert_eq!(all["endpoints"][0]["label"], "server");
        assert_eq!(all["endpoints"][0]["seats"][0]["peer"], 2);
        assert_eq!(all["endpoints"][0]["seats"][0]["degradation_tier"], 2);
        assert_eq!(all["endpoints"][0]["seats"][0]["send_interval_scale"], 3);
        assert_eq!(all["endpoints"][0]["seats"][0]["coalesced_states"], 18);
        assert_eq!(all["endpoints"][0]["seats"][0]["credit_limited_ms"], 120);
        assert!(all["endpoints"][0]["seats"][0]["estimated_client_fps"].is_null());

        assert_eq!(all["replications"][0]["label"], "world");
        assert_eq!(all["replications"][0]["tick"], 42);
        assert_eq!(all["replications"][0]["seats"][0]["peer"], 9);
        assert_eq!(all["replications"][0]["seats"][0]["ack_interval_max_ms"], 115);

        let by_endpoint = call(&mut world, json!({ "endpoint": "server" })).expect("endpoint");
        assert_eq!(by_endpoint["endpoints"].as_array().map(Vec::len), Some(1));
        assert_eq!(by_endpoint["replications"].as_array().map(Vec::len), Some(0));

        let by_peer = call(&mut world, json!({ "peer": 9 })).expect("peer");
        assert_eq!(by_peer["endpoints"][0]["seats"], json!([]));
        assert_eq!(by_peer["replications"][0]["seats"][0]["peer"], 9);

        let unknown_ep = call(&mut world, json!({ "endpoint": "missing" })).expect_err("unknown ep");
        assert_eq!(code(&unknown_ep), "seat_health_unknown_endpoint");

        let unknown_peer = call(&mut world, json!({ "peer": 777 })).expect_err("unknown peer");
        assert_eq!(code(&unknown_peer), "seat_health_unknown_peer");
    }

    #[test]
    fn bad_params_are_refused() {
        let mut world = World::new();
        for bad in [
            json!({ "extra": 1 }),
            json!({ "endpoint": "" }),
            json!({ "endpoint": 5 }),
            json!({ "peer": "1" }),
            json!({ "peer": 1.5 }),
        ] {
            let err = call(&mut world, bad.clone()).expect_err("bad");
            assert_eq!(code(&err), "seat_health_bad_params", "{bad}: {err:?}");
        }
        // Out-of-range numeric `peer` values are caught by the contract range check before dispatch.
        for out_of_range in [json!({ "peer": -1 }), json!({ "peer": 4_294_967_296_u64 })] {
            let err = call(&mut world, out_of_range.clone()).expect_err("range");
            assert_eq!(code(&err), "F0002", "{out_of_range}: {err:?}");
        }
    }
}
