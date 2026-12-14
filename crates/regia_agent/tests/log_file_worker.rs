// SPDX-License-Identifier: MPL-2.0
//! ADR-11291: real worker output and counters through logs.read, wait_until and expect.

use crossbeam_channel::unbounded;
use regia_agent::protocol::Request;
use regia_agent::server::Inbound;
use regia_agent::{AgentInbox, AgentPlugin, AgentSettings};
use regia_app::prelude::*;
use regia_core::log::{AsyncFileOptions, LogConfig, init_with_file_options};
use regia_test_utils::TempDir;
use serde_json::{Value, json};
use std::time::Duration;

#[test]
fn standard_worker_is_observable_through_the_agent_protocol() {
    let project = TempDir::new("agent-log-file-worker");
    let guard = init_with_file_options(
        LogConfig {
            filter: "off,worker_protocol=info".into(),
            file_dir: Some(project.join("logs")),
            panic_hook: false,
            ..Default::default()
        },
        AsyncFileOptions {
            jsonl: Some(project.join("events.jsonl")),
            ..Default::default()
        },
    )
    .expect("logging");
    for index in 0..3 {
        tracing::info!(target: "worker_protocol", index, "worker protocol marker");
    }
    assert!(guard.flush_within(Duration::from_secs(10)));
    let text = std::fs::read_to_string(guard.file_path().expect("path")).expect("session");
    assert!(text.contains("index=2"), "{text}");
    let jsonl = std::fs::read_to_string(project.join("events.jsonl")).expect("jsonl");
    let rows: Vec<Value> = jsonl
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON row"))
        .collect();
    assert_eq!(rows.len(), 3);
    for (index, row) in rows.iter().enumerate() {
        assert!(
            row["message"]
                .as_str()
                .expect("message")
                .contains(&format!("index={index}"))
        );
    }

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(AgentSettings {
            project_dir: Some(project.path().to_owned()),
        })
        .add_plugins(AgentPlugin);
    app.finish_plugins();
    let (send, recv) = unbounded();
    app.insert_resource(AgentInbox(recv));
    app.update();
    let (reply, replies) = unbounded();
    let mut call = |method: &str, params: Value| {
        send.send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: method.into(),
                params,
            },
            reply: reply.clone(),
        })
        .expect("request");
        for _ in 0..3 {
            app.update();
        }
        let response = replies.try_recv().expect("fixed-step dispatch");
        assert!(response.error.is_none(), "{method}: {:?}", response.error);
        response.result.expect("result")
    };
    let guide = call("agent.guide", json!({"topic":"log-file-worker"}));
    assert!(guide["text"].as_str().expect("guide").contains("file_writer"));
    let read = call("logs.read", json!({"target":"worker_protocol"}));
    assert_eq!(read["records"].as_array().expect("records").len(), 3);
    assert!(read["file_writer"]["offered"].as_u64().expect("offered") >= 3);
    assert_eq!(read["file_writer"]["repeated"], 0);
    assert_eq!(read["file_writer"]["dropped"], 0);
    let waited = call(
        "play.wait_until",
        json!({"condition":{"logs_contain":"worker protocol marker"}}),
    );
    assert_eq!(waited["satisfied"], true);
    let expected = call(
        "play.expect",
        json!({"assertions":[{"name":"worker event in ring","condition":{"logs_contain":"worker protocol marker"}}]}),
    );
    assert_eq!(expected["pass"], true);
}
