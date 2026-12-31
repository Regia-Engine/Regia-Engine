// SPDX-License-Identifier: MPL-2.0
//! Agent method `net.drawn_contact` (`book/agents/net-drawn-contact.md`, ADR-17379).
//!
//! Reports live contact-lead drawn pose blending state from both the ECS proxy interpolator
//! (`regia_net::interp::ecs_contact_lead_report`) and any external-simulation interpolators that
//! published snapshots into `regia_net::NetContactLeadStats`
//! (`ExternalInterpolator::publish_contact_lead_stats`). Read-only, no socket.

use regia_app::prelude::*;
use regia_net::NetContactLeadStats;
use regia_net::external_replication::ContactLeadStatsEntry;
use regia_net::interp::ecs_contact_lead_report;
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

const METHOD: &str = "net.drawn_contact";

fn bad_params(message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "drawn_contact_bad_params",
        message,
        "pass {} for ECS and all published external interpolators, or { \"label\": \"<label>\" }",
    )
}

/// Reads `{}` or `{label}`.
fn parse_label(params: &Value) -> Result<Option<&str>, RpcError> {
    match params {
        Value::Null => Ok(None),
        Value::Object(map) => {
            if let Some(key) = map.keys().find(|k| k.as_str() != "label") {
                return Err(bad_params(format!("{METHOD}: unknown parameter `{key}`")));
            }
            match map.get("label") {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.as_str())),
                Some(_) => Err(bad_params(format!(
                    "{METHOD}: `label` must be a non-empty string"
                ))),
            }
        }
        _ => Err(bad_params(format!("{METHOD} takes an object"))),
    }
}

fn external_entry_json(label: &str, entry: &ContactLeadStatsEntry) -> Value {
    let stats = entry.snapshot.stats;
    let mut out = Map::new();
    out.insert("label".into(), json!(label));
    out.insert("tick".into(), json!(entry.tick));
    out.insert("publishes".into(), json!(entry.publishes));
    out.insert("config".into(), json!(entry.snapshot.config));
    out.insert("active_entities".into(), json!(stats.active_entities));
    out.insert("lead_entries".into(), json!(stats.lead_entries));
    out.insert("lead_exits".into(), json!(stats.lead_exits));
    out.insert("blended_samples".into(), json!(stats.blended_samples));
    out.insert("unled_samples".into(), json!(stats.unled_samples));
    out.insert("max_blend_out_step_m".into(), json!(stats.max_blend_out_step_m));
    out.insert("max_active_weight".into(), json!(stats.max_active_weight));
    out.insert("entities".into(), json!(entry.snapshot.entities));
    Value::Object(out)
}

/// `net.drawn_contact`: live contact-lead drawn pose blending counters and active remote entities
/// for ECS interpolation (`ecs`) and published external interpolators (`external`).
pub fn drawn_contact(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let label = parse_label(params)?;
    let published = world.get_resource::<NetContactLeadStats>();
    if let Some(label) = label
        && published.and_then(|p| p.get(label)).is_none()
    {
        let known: Vec<&str> =
            published.map_or_else(Vec::new, |p| p.entries().keys().map(String::as_str).collect());
        return Err(RpcError::new(
            NOT_FOUND,
            "drawn_contact_unknown",
            format!("no contact-lead snapshot named `{label}`"),
            format!("published: {known:?} ({METHOD} with {{}} lists them)"),
        ));
    }

    let external: Vec<Value> = published
        .iter()
        .flat_map(|p| p.entries())
        .filter(|(l, _)| label.is_none_or(|wanted| wanted == l.as_str()))
        .map(|(l, entry)| external_entry_json(l, entry))
        .collect();

    let ecs = ecs_contact_lead_report(world).map(|report| {
        json!({
            "config": report.config,
            "active_entities": report.stats.active_entities,
            "lead_entries": report.stats.lead_entries,
            "lead_exits": report.stats.lead_exits,
            "blended_samples": report.stats.blended_samples,
            "unled_samples": report.stats.unled_samples,
            "max_blend_out_step_m": report.stats.max_blend_out_step_m,
            "max_active_weight": report.stats.max_active_weight,
            "entities": report.entities,
        })
    });

    Ok(json!({
        "ecs": ecs,
        "external": external,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;
    use regia_net::external_replication::{
        ExternalConfig, ExternalInterpolator, ExternalReplication, ExternalSource, InterpolatorConfig,
    };
    use regia_net::interp::{NetContactLead, NetInterpolation, install_interpolation};
    use regia_net::model::{NetMode, NetTick, PeerId};
    use regia_net::runtime::NetEntities;
    use regia_net::snapshot_delta::{FieldDef, FieldKind, FieldValue, SnapshotSchema};
    use regia_net::testing::LoopbackHub;
    use regia_net::{NetId, Replicated, net_interpolate};
    use regia_scene::transform::Transform;

    fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
        crate::dispatch::call_in_process(world, METHOD, params).expect("answers immediately")
    }

    fn err_code(err: &RpcError) -> String {
        match err.data.as_ref().and_then(|d| d.get("code")) {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        }
    }

    fn schema() -> SnapshotSchema {
        SnapshotSchema::new(vec![FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-256.0),
                max: Vec3::splat(256.0),
                bits: 16,
            },
        )])
        .expect("schema")
    }

    struct OnePos(Vec3);
    impl ExternalSource<u32> for OnePos {
        fn record(&self, _key: u32, out: &mut Vec<FieldValue>) {
            out.push(FieldValue::Vec3(self.0));
        }
    }

    fn setup(_: &mut World) {}

    #[test]
    fn net_drawn_contact_reports_ecs_external_and_error_codes() {
        // 1. Empty world returns null ecs and empty external list.
        let mut empty = World::new();
        let ans = call(&mut empty, json!({})).expect("empty");
        crate::contract::assert_result_named(METHOD, &ans);
        assert_eq!(ans["ecs"], Value::Null);
        assert_eq!(ans["external"], json!([]));

        // 2. External interpolator snapshot published into NetContactLeadStats.
        let mut rep = ExternalReplication::<u32>::new(schema(), ExternalConfig::default()).expect("rep");
        let peer = PeerId(1);
        rep.add_client(peer).expect("client");
        rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
        let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
        let mut pkts = Vec::new();
        for t in 0..12u32 {
            let p = Vec3::new(0.0, 0.0, t as f32 * 0.25);
            rep.upsert(7, p, 0).expect("upsert");
            pkts.clear();
            rep.send_tick(NetTick(t), &OnePos(p), &mut pkts).expect("send");
            for pkt in pkts.drain(..) {
                interp.receive(&pkt.bytes).expect("rx");
            }
            interp.advance(1.0);
        }
        interp.lead(7, 1.0);
        let mut out = Vec::new();
        let drawn = interp
            .sample_with(7, 20.0, &[FieldValue::Vec3(Vec3::new(0.0, 0.0, 5.0))], &mut out)
            .expect("sample_with");
        assert_eq!(drawn, 20.0);

        let mut published = NetContactLeadStats::default();
        assert!(interp.publish_contact_lead_stats("world", NetTick(20), &mut published));
        empty.insert_resource(published);

        let filtered = call(&mut empty, json!({ "label": "world" })).expect("filtered");
        crate::contract::assert_result_named(METHOD, &filtered);
        let ext = filtered["external"].as_array().expect("array");
        assert_eq!(ext.len(), 1);
        assert_eq!(ext[0]["label"], "world");
        assert_eq!(ext[0]["active_entities"], 1);
        assert_eq!(ext[0]["entities"][0]["net_id"], 7);
        assert_eq!(ext[0]["entities"][0]["drawn_tick"], 20.0);

        // 3. Live ECS proxy contact lead.
        let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 4, setup);
        let c = hub.add_client();
        install_interpolation(&mut hub.clients[c].world, 60.0, 1.0);
        let srv_ent = hub
            .server
            .world
            .spawn((Replicated::default(), Transform::default()))
            .id();
        for step in 1..=20u32 {
            let now = f64::from(step) * 1000.0 / 60.0;
            hub.clients[c].world.resource_mut::<NetInterpolation>().now_ms = now;
            if let Some(mut tr) = hub.server.world.get_mut::<Transform>(srv_ent) {
                tr.translation.z = step as f32 * 0.2;
            }
            hub.step();
            if step == 15 {
                let id = *hub.server.world.get::<NetId>(srv_ent).expect("id");
                let proxy = hub.clients[c]
                    .world
                    .resource::<NetEntities>()
                    .entity(id)
                    .expect("proxy");
                hub.clients[c].world.entity_mut(proxy).insert(NetContactLead {
                    weight: 1.0,
                    predicted_tick: 28.0,
                    predicted_pose: Transform::from_translation(Vec3::new(0.0, 0.0, 5.6)),
                    predicted_velocity: None,
                });
            }
            net_interpolate(&mut hub.clients[c].world, now);
        }
        let ecs_ans = call(&mut hub.clients[c].world, json!({})).expect("ecs");
        crate::contract::assert_result_named(METHOD, &ecs_ans);
        assert_eq!(ecs_ans["ecs"]["active_entities"], 1);
        assert_eq!(ecs_ans["ecs"]["entities"][0]["drawn_tick"], 28.0);

        // 4. Error codes.
        let err = call(&mut empty, json!({ "label": "missing" })).expect_err("unknown");
        assert_eq!(err_code(&err), "drawn_contact_unknown");
        for bad in [
            json!({ "extra": 1 }),
            json!({ "label": "" }),
            json!({ "label": 42 }),
        ] {
            let err = call(&mut empty, bad).expect_err("bad params");
            assert_eq!(err_code(&err), "drawn_contact_bad_params");
        }
        // Params that are not an object are refused by the dispatcher before the handler (F0002).
        let err = call(&mut empty, json!([1])).expect_err("not an object");
        assert_eq!(err_code(&err), "F0002");
    }
}
