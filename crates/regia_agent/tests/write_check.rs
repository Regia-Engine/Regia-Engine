// SPDX-License-Identifier: MPL-2.0
//! Protocol tests for post-write checks and `scene.check` (spec 32 § 14, ADR-16449).

use std::time::Instant;

use crossbeam_channel::{Sender, bounded};
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_agent::write_check::{
    MAX_INLINE_FINDINGS, MISSING_REFERENCE_CODE, PlayBlockThreshold, WritePolicy, WritePolicyMode,
    WritePolicyOverride,
};
use regia_agent::{AgentInbox, AgentPermissions, AgentPlugin, AgentSettings};
use regia_app::prelude::*;
use serde_json::{Value, json};

#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component)]
struct Door {
    key_item: Entity,
}

#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct Prop {
    label: String,
}

struct Client {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Client {
    fn new(project_dir: Option<std::path::PathBuf>) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(AgentSettings { project_dir });
        app.add_plugins(AgentPlugin);
        app.register_type::<Door>();
        app.register_type::<Prop>();
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(AgentInbox(requests));
        let mut permissions = AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 1,
        }
    }

    fn raw_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let (reply_tx, reply_rx) = bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(id)),
                    method: method.into(),
                    params,
                },
                reply: reply_tx,
            })
            .expect("send request");
        self.app.update();
        let resp = reply_rx.recv().expect("response");
        match (resp.result, resp.error) {
            (Some(v), None) => Ok(v),
            (None, Some(e)) => Err(e),
            other => panic!("unexpected response: {other:?}"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.raw_call(method, params)
            .unwrap_or_else(|e| panic!("{method} failed: {e:?}"))
    }
}

/// Acceptance 2: `scene.apply_edits` despawning an entity another entity references returns
/// `check.errors == 1` with code and entity; the same call with `dry_run: true` returns the
/// same finding and changes nothing.
#[test]
fn apply_edits_despawn_reports_broken_reference_inline_and_in_dry_run() {
    let mut client = Client::new(None);
    let key = client.app.world_mut().spawn(Name::new("Key")).id();
    let door = client
        .app
        .world_mut()
        .spawn((Name::new("Door"), Door { key_item: key }))
        .id();

    let edit_params = json!({
        "edits": [{ "op": "despawn", "entity": key.to_bits() }],
        "dry_run": true,
    });
    let preview = client.call("scene.apply_edits", edit_params);
    assert_eq!(preview["applied"], json!(false), "{preview}");
    assert_eq!(preview["check"]["ran"], json!(true), "{preview}");
    assert_eq!(preview["check"]["errors"], json!(1), "{preview}");
    assert_eq!(preview["check"]["warnings"], json!(0), "{preview}");
    assert_eq!(preview["check"]["truncated"], json!(false), "{preview}");
    assert_eq!(
        preview["check"]["findings"][0]["code"],
        json!(MISSING_REFERENCE_CODE),
        "{preview}"
    );
    assert_eq!(
        preview["check"]["findings"][0]["entity"],
        json!(door.to_bits()),
        "{preview}"
    );
    assert!(preview["check"]["findings"][0]["path"].is_null(), "{preview}");
    // dry_run left the key alive.
    assert!(
        client.app.world().get_entity(key).is_ok(),
        "dry_run must not despawn the entity"
    );

    // Commit the despawn for real -> same finding inline.
    let committed = client.call(
        "scene.apply_edits",
        json!({ "edits": [{ "op": "despawn", "entity": key.to_bits() }] }),
    );
    assert_eq!(committed["applied_all"], json!(true), "{committed}");
    assert_eq!(committed["check"]["ran"], json!(true), "{committed}");
    assert_eq!(committed["check"]["errors"], json!(1), "{committed}");
    assert_eq!(
        committed["check"]["findings"][0]["code"],
        json!(MISSING_REFERENCE_CODE),
        "{committed}"
    );
    assert_eq!(
        committed["check"]["findings"][0]["entity"],
        json!(door.to_bits()),
        "{committed}"
    );
    assert!(client.app.world().get_entity(key).is_err());

    // Fix the broken reference -> write check reports 0 errors.
    let new_key = client.call("scene.spawn", json!({ "name": "ReplacementKey" }));
    assert_eq!(new_key["check"]["errors"], json!(0), "{new_key}");
    let new_key_bits = new_key["entity"].as_u64().expect("entity bits");

    let fixed = client.call(
        "scene.set_property",
        json!({
            "entity": door.to_bits(),
            "component": "Door",
            "path": "key_item",
            "value": new_key_bits,
        }),
    );
    assert_eq!(fixed["applied"], json!(true), "{fixed}");
    assert_eq!(fixed["check"]["errors"], json!(0), "{fixed}");

    let level = client.call("scene.check", json!({ "scope": "level" }));
    assert_eq!(level["ran"], json!(true), "{level}");
    assert_eq!(level["errors"], json!(0), "{level}");
}

/// Policy `Off` omits `check` from write responses while `scene.check` still runs on demand.
#[test]
fn policy_off_omits_check_from_writes_but_scene_check_still_runs() {
    let mut client = Client::new(None);
    client
        .app
        .world_mut()
        .insert_resource(WritePolicyOverride(WritePolicy {
            mode: WritePolicyMode::Off,
            block_play_on: PlayBlockThreshold::Error,
        }));
    let key = client.app.world_mut().spawn(Name::new("Key")).id();
    let door = client
        .app
        .world_mut()
        .spawn((Name::new("Door"), Door { key_item: key }))
        .id();

    let res = client.call(
        "scene.apply_edits",
        json!({ "edits": [{ "op": "despawn", "entity": key.to_bits() }] }),
    );
    assert!(
        res.get("check").is_none(),
        "policy Off must omit `check` from write results: {res}"
    );

    // `scene.check` still works under Off.
    let checked = client.call("scene.check", json!({ "scope": "level" }));
    assert_eq!(checked["ran"], json!(true), "{checked}");
    assert_eq!(checked["errors"], json!(1), "{checked}");
    assert_eq!(checked["findings"][0]["entity"], json!(door.to_bits()));
}

/// Inline findings cap at 50 (`truncated: true`), while `errors` counts all findings.
#[test]
fn inline_findings_cap_at_50_with_truncated_flag() {
    let mut client = Client::new(None);
    let key = client.app.world_mut().spawn(Name::new("SharedKey")).id();
    for i in 0..60 {
        client
            .app
            .world_mut()
            .spawn((Name::new(format!("Door{i}")), Door { key_item: key }));
    }
    let res = client.call(
        "scene.apply_edits",
        json!({ "edits": [{ "op": "despawn", "entity": key.to_bits() }] }),
    );
    assert_eq!(res["check"]["errors"], json!(60), "{res}");
    assert_eq!(res["check"]["truncated"], json!(true), "{res}");
    assert_eq!(
        res["check"]["findings"].as_array().map(Vec::len),
        Some(MAX_INLINE_FINDINGS),
        "{res}"
    );
}

/// Cost bound measurement (spec 32 § 14): 100 touched entities through `scene.check`.
/// Deterministic correctness check (no wall-clock assertion); prints elapsed microseconds.
#[test]
fn bench_100_touched_entities_scene_check() {
    let mut client = Client::new(None);
    let mut ids = Vec::with_capacity(100);
    let shared_target = client.app.world_mut().spawn(Name::new("Target")).id();
    for i in 0..100 {
        let e = client
            .app
            .world_mut()
            .spawn((
                Name::new(format!("Entity{i}")),
                Door {
                    key_item: shared_target,
                },
                Prop {
                    label: format!("prop_{i}"),
                },
            ))
            .id();
        ids.push(e.to_bits());
    }
    // Warm one call, then measure 7 reps for median microseconds.
    let warm = client.call("scene.check", json!({ "scope": "changed", "entities": ids }));
    assert_eq!(warm["errors"], json!(0));
    let mut samples_us = Vec::with_capacity(7);
    for _ in 0..7 {
        let t0 = Instant::now();
        let rep = client.call("scene.check", json!({ "scope": "changed", "entities": ids }));
        let wall_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        assert_eq!(rep["errors"], json!(0));
        samples_us.push((rep["duration_us"].as_u64().unwrap_or(0), wall_us));
    }
    samples_us.sort_by_key(|(check_us, _)| *check_us);
    let median = samples_us[samples_us.len() / 2];
    eprintln!(
        "BENCH write_check 100 touched entities: median check_duration_us={} (rpc_wall_us={}), samples={:?}",
        median.0, median.1, samples_us
    );
}
