// SPDX-License-Identifier: MIT-0
//! The benchmark driven over the real agent protocol: pause, step, and look at the battle. No
//! window, no GPU.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use army_bench::{ArmyConfig, Mode, headless_app};
use regia_agent::client::Client;
use regia_agent::endpoint;
use serde_json::{Value, json};

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

#[test]
fn the_battle_over_the_agent_protocol() {
    let project = regia_test_utils::unique_temp_dir("army_bench_agent");
    let mut app = headless_app(&ArmyConfig {
        mode: Mode::Headless,
        units: 20,
        lua_vms: 2,
        clients: 0,
        ..ArmyConfig::default()
    })
    .expect("the bench builds");
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    })
    .add_plugins(regia_agent::AgentPlugin);

    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let agent_dir = endpoint::agent_dir(&project);
    let script = std::thread::Builder::new()
        .name("agent-army-bench".into())
        .spawn(move || {
            let mut client = None;
            for _ in 0..2000 {
                if let Ok((advertised, _)) = endpoint::read(&agent_dir)
                    && let Ok(token) = std::fs::read_to_string(agent_dir.join("token"))
                    && let Ok(connected) = Client::connect(&advertised.url, &token)
                {
                    client = Some(connected);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let Some(mut client) = client else {
                panic!("no endpoint at {}", agent_dir.display());
            };
            let _ = call(&mut client, "play.pause", json!({}));
            let _ = call(&mut client, "play.step", json!({ "frames": 60 }));
            let stats = call(&mut client, "physics.stats", json!({}));
            // 20 units, 300 props and the terrain.
            assert_eq!(stats["bodies"], 321, "{stats}");
            let ray = call(
                &mut client,
                "physics.raycast",
                json!({ "origin": [900.0, 100.0, 900.0], "direction": [0.0, -1.0, 0.0] }),
            );
            let y = ray["hit"]["point"][1].as_f64().expect("the ground is there");
            assert!(y.abs() < 10.0, "{ray}");
            flag.store(true, Ordering::SeqCst);
            let _ = client.call("agent.shutdown", json!({}));
        })
        .expect("script thread");

    app.finish_plugins();
    for _ in 0..1_000_000 {
        app.update();
        if done.load(Ordering::SeqCst) || script.is_finished() {
            break;
        }
    }
    let _ = script.join();
    assert!(done.load(Ordering::SeqCst), "the agent script did not finish");
    let _ = std::fs::remove_dir_all(&project);
}
