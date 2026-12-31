// SPDX-License-Identifier: MPL-2.0
#![cfg(test)]

use std::time::Duration;

use regia_framework::desync_hash::{DesyncHashPlugin, Systems};
use regia_framework::lockstep_ecs::{DetEntityId, spawn_det_in};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::*;
use crate::dispatch::{AgentInbox, RateLimit, process_requests};
use crate::protocol::{Request, Response};
use crate::safety::{AgentConfig, AgentPermissions, AgentSession, AuditLog};
use crate::server::Inbound;

#[derive(Component, Serialize, Deserialize)]
struct Pos([i32; 2]);

#[derive(Resource, Serialize, Deserialize, Default)]
struct Steps(u64);

const SYSTEMS: Systems<2> = Systems::new(["movement", "clock"]);

fn step(mut q: Query<&mut Pos>, mut steps: ResMut<Steps>) {
    steps.0 += 1;
    for mut pos in &mut q {
        pos.0[0] += 1;
    }
}

/// A minimal app with the dispatch resources and a lockstep toy recording in `Update`.
fn app(lockstep: bool) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(AgentPermissions {
            config: AgentConfig::default(),
            source: None,
        })
        .init_resource::<AuditLog>()
        .init_resource::<AgentSession>()
        .init_resource::<crate::playtest::AgentTimeControl>()
        .init_resource::<RateLimit>()
        .init_resource::<Steps>();
    app.add_systems(Update, step);
    if lockstep {
        app.add_plugins(
            DesyncHashPlugin::lockstep(SYSTEMS)
                .lockstep_component::<Pos>("movement")
                .lockstep_resource::<Steps>("clock")
                .in_schedule(Update)
                .after(step),
        );
        for i in 0..3 {
            spawn_det_in(app.world_mut(), Pos([i, 0])).expect("an id");
        }
    }
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Response {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
    inbox_tx
        .send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: method.into(),
                params,
            },
            reply: tx,
        })
        .expect("queued");
    app.world_mut().insert_resource(AgentInbox(inbox_rx));
    process_requests(app.world_mut());
    drop(inbox_tx);
    rx.recv_timeout(Duration::from_secs(2)).expect("answered")
}

fn ok(app: &mut App, method: &str, params: Value) -> Value {
    let response = call(app, method, params.clone());
    match response.result {
        Some(result) => result,
        None => panic!("{method} {params}: {:?}", response.error),
    }
}

fn error_message(app: &mut App, method: &str, params: Value) -> String {
    let response = call(app, method, params);
    match response.error {
        Some(error) => error.message,
        None => panic!("{method} answered {:?}", response.result),
    }
}

fn x_positions(app: &mut App) -> Vec<i32> {
    let mut rows: Vec<(u32, i32)> = app
        .world_mut()
        .query::<(&DetEntityId, &Pos)>()
        .iter(app.world())
        .map(|(id, pos)| (id.id(), pos.0[0]))
        .collect();
    rows.sort_unstable();
    rows.into_iter().map(|(_, x)| x).collect()
}

#[test]
fn agent_snapshots_and_restores_a_lockstep_world() {
    let mut app = app(true);
    for _ in 0..5 {
        app.update();
    }
    let snap = ok(&mut app, "sim.lockstep_snapshot", json!({}));
    assert_eq!(snap["tick"], 5, "{snap}");
    assert_eq!(snap["header_hash"].as_str().map(str::len), Some(16), "{snap}");
    assert_eq!(snap["bytes_included"], cfg!(debug_assertions));
    let bytes = snap["bytes"]
        .as_str()
        .expect("debug builds answer the bytes")
        .to_string();
    assert_eq!(snap["size"].as_u64(), Some(bytes.len() as u64 / 2));
    assert_eq!(x_positions(&mut app), [5, 6, 7]);

    for _ in 0..4 {
        app.update();
    }
    assert_eq!(x_positions(&mut app), [9, 10, 11]);
    let restored = ok(&mut app, "sim.lockstep_restore", json!({ "bytes": bytes }));
    assert_eq!(restored, json!({ "tick": 5, "entities": 3, "recorded": 5 }));
    assert_eq!(x_positions(&mut app), [5, 6, 7]);
    // The same state answers the same header hash.
    let again = ok(&mut app, "sim.lockstep_snapshot", json!({}));
    assert_eq!(again["header_hash"], snap["header_hash"]);
}

#[test]
fn agent_restore_errors_are_coded() {
    let mut app = app(true);
    app.update();
    let message = error_message(&mut app, "sim.lockstep_restore", json!({}));
    assert!(message.contains("[bad_bytes]"), "{message}");
    let message = error_message(&mut app, "sim.lockstep_restore", json!({ "bytes": "zz" }));
    assert!(message.contains("[bad_bytes]"), "{message}");
    let message = error_message(&mut app, "sim.lockstep_restore", json!({ "bytes": "52474453" }));
    assert!(message.contains("[truncated]"), "{message}");

    // A snapshot of another component set.
    let mut other = App::new();
    other
        .add_plugins(MinimalPlugins)
        .init_resource::<Steps>()
        .add_plugins(
            DesyncHashPlugin::lockstep(SYSTEMS)
                .lockstep_resource::<Steps>("clock")
                .in_schedule(Update),
        );
    other.update();
    let foreign = save_lockstep_world(other.world()).expect("saved");
    let message = error_message(
        &mut app,
        "sim.lockstep_restore",
        json!({ "bytes": hex(&foreign) }),
    );
    assert!(message.contains("[snapshot_component_mismatch]"), "{message}");

    let mut bare = self::app(false);
    let response = call(&mut bare, "sim.lockstep_snapshot", json!({}));
    let error = response.error.expect("refused");
    assert!(error.message.contains("[no_lockstep_world]"), "{}", error.message);
    assert_eq!(
        error.data.as_ref().map(|d| d["code"].clone()),
        Some(json!("F0003"))
    );
}

#[test]
fn release_builds_refuse_restore_and_omit_bytes() {
    let mut app = app(true);
    app.update();
    let snap = snapshot_with(app.world(), false).expect("snapshot");
    assert_eq!(snap["bytes_included"], false);
    assert!(snap.get("bytes").is_none(), "{snap}");
    let full = save_lockstep_world(app.world()).expect("saved");
    let error = restore_with(app.world_mut(), &json!({ "bytes": hex(&full) }), false).expect_err("refused");
    assert!(
        error.message.contains("[lockstep_restore_disabled]"),
        "{}",
        error.message
    );
    assert_eq!(error.code, crate::protocol::UNSUPPORTED);
}

#[test]
fn hex_round_trips() {
    let bytes = [0u8, 1, 0xab, 0xff, 0x10];
    assert_eq!(hex(&bytes), "0001abff10");
    assert_eq!(unhex("0001ABff10").as_deref(), Some(&bytes[..]));
    assert_eq!(unhex("abc"), None);
    assert_eq!(unhex("g0"), None);
}
