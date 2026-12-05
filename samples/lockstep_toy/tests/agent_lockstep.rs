// SPDX-License-Identifier: MIT-0
//! Rule 8 dogfooding (ADR-8527): an agent drives the lockstep toy over the real agent protocol.
//!
//! Peer A runs the agent server; a script thread waits (`play.wait_until`) for 120 lockstep steps,
//! takes `sim.lockstep_snapshot`, lets the sim run on, rolls it back with `sim.lockstep_restore`,
//! waits 100 steps past the snapshot and judges the sim with `play.expect`. Peer B, with other
//! presentation spawns and no agent, steps only while it is behind A's newest step label, so it never
//! rolls back. At the end every step label both peers recorded carries the same desync words: the
//! restored run resumed bit-identically. No window, no GPU.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use lockstep_toy::headless_app;
use regia::agent::client::Client;
use regia::agent::endpoint;
use regia::framework::desync_hash::{MAX_TRACE_ROWS, desync_rows};
use regia::prelude::*;
use serde_json::{Value, json};

/// Hang guard only: the conversation takes a few hundred frames.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

fn tally(path: &str, op: &str, value: u64) -> Value {
    json!({
        "entity": { "component": "Tally" }, "component": "Tally",
        "path": path, "op": op, "value": value
    })
}

fn newest(app: &App) -> u64 {
    desync_rows(app.world(), None, 1)
        .and_then(|r| r.newest)
        .unwrap_or(0)
}

#[test]
fn an_agent_snapshots_and_rolls_back_the_lockstep_toy() {
    let project = regia_test_utils::temp::unique_temp_dir("lockstep-toy-agent");
    let mut a = headless_app(2, 5).expect("peer a");
    a.insert_resource(regia::agent::AgentSettings {
        project_dir: Some(project.clone()),
    })
    .add_plugins(regia::agent::AgentPlugin);
    let mut b = headless_app(0, 0).expect("peer b");

    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let agent_dir = endpoint::agent_dir(&project);
    let script = std::thread::Builder::new()
        .name("lockstep-toy-agent".into())
        .spawn(move || {
            let mut agent = None;
            for _ in 0..3000 {
                if let Ok((advertised, token)) = endpoint::read(&agent_dir)
                    && let Ok(connected) = Client::connect(&advertised.url, &token)
                {
                    agent = Some(connected);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let Some(mut agent) = agent else {
                panic!("no endpoint at {}", agent_dir.display());
            };
            let waited = call(&mut agent, "play.wait_until", json!({
                "condition": tally("steps", "gte", 120), "timeout_ms": 60_000
            }));
            assert_eq!(waited["satisfied"], true, "{waited}");

            let snap = call(&mut agent, "sim.lockstep_snapshot", json!({}));
            let tick = snap["tick"].as_u64().expect("tick");
            assert!(tick >= 120, "{snap}");
            assert_eq!(snap["header_hash"].as_str().map(str::len), Some(16), "{snap}");
            let bytes = snap["bytes"].as_str().expect("debug builds answer the bytes").to_string();
            assert_eq!(snap["size"].as_u64(), Some(bytes.len() as u64 / 2), "{snap}");

            let waited = call(&mut agent, "play.wait_until", json!({
                "condition": tally("steps", "gte", tick + 30), "timeout_ms": 60_000
            }));
            assert_eq!(waited["satisfied"], true, "{waited}");
            let restored = call(&mut agent, "sim.lockstep_restore", json!({ "bytes": bytes }));
            assert_eq!(restored["tick"], tick, "{restored}");
            assert_eq!(restored["recorded"], tick, "{restored}");

            let waited = call(&mut agent, "play.wait_until", json!({
                "condition": tally("steps", "gte", tick + 100), "timeout_ms": 60_000
            }));
            assert_eq!(waited["satisfied"], true, "{waited}");
            let expected = call(&mut agent, "play.expect", json!({
                "assertions": [
                    { "name": "the sim ran past the snapshot", "condition": tally("steps", "gte", tick + 100) },
                    { "name": "motes were harvested", "condition": tally("harvested", "gte", 1) }
                ]
            }));
            assert_eq!(expected["pass"], true, "{expected}");
            let rows = call(&mut agent, "sim.desync_rows", json!({ "count": 8 }));
            assert_eq!(rows["systems"], json!(["drift", "harvest"]), "{rows}");
            flag.store(true, Ordering::Relaxed);
        })
        .expect("script thread");

    a.finish_plugins();
    b.finish_plugins();
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while !done.load(Ordering::Relaxed) && !script.is_finished() && Instant::now() < deadline {
        a.update();
        // B never rolls back: it steps only while it is behind A's newest label.
        while newest(&b) < newest(&a) {
            b.update();
        }
    }
    script.join().expect("the script passed");
    assert!(done.load(Ordering::Relaxed), "the conversation did not finish");

    let rows_a = desync_rows(a.world(), None, MAX_TRACE_ROWS).expect("a rows").rows;
    let rows_b = desync_rows(b.world(), None, MAX_TRACE_ROWS).expect("b rows").rows;
    let mut common = 0;
    for row in &rows_a {
        if let Some(other) = rows_b.iter().find(|r| r.tick == row.tick) {
            assert_eq!(
                row.words, other.words,
                "step {}: the rolled-back peer split",
                row.tick
            );
            common += 1;
        }
    }
    // The whole window (the newest `MAX_TRACE_ROWS` steps, all after the rollback) is shared.
    assert_eq!(common, MAX_TRACE_ROWS, "{common} common steps");
    let _ = std::fs::remove_dir_all(&project);
}
