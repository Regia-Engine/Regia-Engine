// SPDX-License-Identifier: MPL-2.0
//! CT-30: `logs.read` filters agree with the ring, and wait/expect still see checkpoint text.
use crossbeam_channel::unbounded;
use regia_agent::protocol::Request;
use regia_agent::server::Inbound;
use regia_agent::{AgentInbox, AgentPlugin, AgentSettings};
use regia_app::prelude::*;
use regia_core::log::ring::{self, LogContext, LogQuery};
use regia_core::log::session::{PeerLog, SessionOptions};
use regia_test_utils::TempDir;
use serde_json::{Value, json};

#[test]
fn typed_filters_agree_with_the_ring_and_checkpoints_still_wait() {
    let project = TempDir::new("agent-log-correlation");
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
        .expect("test operation");
        for _ in 0..3 {
            app.update();
        }
        let answer = replies
            .try_recv()
            .expect("dispatcher answered within fixed steps");
        assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
        answer.result.expect("test operation")
    };

    let guide = call("agent.guide", json!({ "topic": "log-extras" }));
    let text = guide["text"].as_str().expect("guide text");
    assert!(text.contains("hash_trace"));
    assert!(text.contains("session"));
    assert!(text.contains("peer"));
    assert!(text.contains("tick"));
    assert!(text.contains("overwritten"));

    let start = ring::recent(&LogQuery::default()).1;
    let body = "peer=9\nready";
    ring::push_with(
        "INFO",
        "corr.agent",
        body.into(),
        LogContext {
            session: Some("alpha".into()),
            peer: Some(4),
            tick: Some(11),
            sequence: Some(1),
        },
        None,
    );
    ring::push_with(
        "INFO",
        "corr.agent",
        body.into(),
        LogContext {
            session: Some("alpha".into()),
            peer: Some(5),
            tick: Some(11),
            sequence: Some(1),
        },
        None,
    );
    let read = call(
        "logs.read",
        json!({ "target": "corr.agent", "session": "alpha", "peer": 4, "tick": 11, "since": start }),
    );
    let page = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.agent".into()),
        session: Some("alpha".into()),
        peer: Some(4),
        tick: Some(11),
        limit: Some(200),
        ..LogQuery::default()
    });
    let records = read["records"].as_array().expect("records");
    assert_eq!(records.len(), page.records.len());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["seq"].as_u64(), Some(page.records[0].seq));
    assert_eq!(records[0]["message"], body);
    assert_eq!(records[0]["context"]["peer"].as_u64(), Some(4));
    assert_eq!(records[0]["context"]["tick"].as_u64(), Some(11));
    for key in ["seq", "unix_ms", "level", "target", "message"] {
        assert!(records[0].get(key).is_some(), "{key}");
    }
    assert!(read["overwritten"].is_number());
    assert_eq!(read["next"].as_u64(), Some(page.next));
    let forged = call(
        "logs.read",
        json!({ "target": "corr.agent", "peer": 9, "since": start }),
    );
    assert!(forged["records"].as_array().expect("records").is_empty());

    let logs = project.join("peer-logs");
    let peer = PeerLog::create(&logs, "beta", 12, SessionOptions::default()).expect("test operation");
    peer.hash_trace("world", 37, 0x1234).expect("test operation");
    let checkpoint = "t=37 peer=12 hash_trace name=world hash=0000000000001234";
    let waited = call(
        "play.wait_until",
        json!({ "condition": { "logs_contain": checkpoint } }),
    );
    assert_eq!(waited["satisfied"], true, "{waited}");
    let expected = call(
        "play.expect",
        json!({ "assertions": [
            { "name": "checkpoint", "condition": { "logs_contain": checkpoint } }
        ] }),
    );
    assert_eq!(expected["pass"], true, "{expected}");
    let traced = call(
        "logs.read",
        json!({ "target": "regia_core::log::hash_trace", "peer": 12, "tick": 37 }),
    );
    let traced_records = traced["records"].as_array().expect("checkpoint records");
    assert_eq!(traced_records.len(), 1);
    assert_eq!(traced_records[0]["message"], checkpoint);
    assert_eq!(traced_records[0]["context"]["peer"].as_u64(), Some(12));
    assert_eq!(traced_records[0]["context"]["tick"].as_u64(), Some(37));
    peer.finish().expect("test operation");
}
