// SPDX-License-Identifier: MPL-2.0
//! ADR-8552: retention status, inspect, preview and prune through the agent.
use crossbeam_channel::unbounded;
use regia_agent::protocol::Request;
use regia_agent::server::Inbound;
use regia_agent::{AgentInbox, AgentPlugin, AgentSettings};
use regia_app::prelude::*;
use regia_core::log::session::{PeerLog, SessionOptions};
use regia_test_utils::TempDir;
use serde_json::{Value, json};

#[test]
fn retention_methods_keep_unclean_evidence_and_publish_counters() {
    let project = TempDir::new("agent-peer-retention");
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
        replies
            .try_recv()
            .expect("dispatcher answered within fixed steps")
    };
    let guide = call("agent.guide", json!({ "topic": "log-retention" }));
    assert!(guide.error.is_none(), "{:?}", guide.error);
    let guide_text = guide.result.expect("guide")["text"]
        .as_str()
        .expect("guide text")
        .to_owned();
    assert!(guide_text.contains("logs.retention_status"), "{guide_text}");
    assert!(guide_text.contains("logs.retention_inspect"), "{guide_text}");
    assert!(
        guide_text.contains("logs.retention_prune_preview"),
        "{guide_text}"
    );
    assert!(guide_text.contains("logs.retention_prune"), "{guide_text}");

    let logs = project.join("peer-logs");
    let finished = PeerLog::create(&logs, "keep-001", 7, SessionOptions::default()).expect("peer 7");
    finished
        .line_at(1, tracing::Level::INFO, "net", format_args!("alpha"))
        .expect("line");
    finished.finish().expect("finish");
    let finished_dir = finished.directory().to_owned();
    drop(finished);
    let unclean = PeerLog::create(&logs, "keep-002", 8, SessionOptions::default()).expect("peer 8");
    unclean
        .line_at(2, tracing::Level::INFO, "net", format_args!("beta"))
        .expect("line");
    let unclean_dir = unclean.directory().to_owned();

    let missing = call("logs.retention_status", json!({}));
    let missing_code = missing
        .error
        .as_ref()
        .and_then(|error| error.data.as_ref())
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str);
    assert_eq!(missing_code, Some("retention_root"), "{missing:?}");

    let unknown = call(
        "logs.retention_inspect",
        json!({ "root": logs, "session": "missing-session" }),
    );
    let unknown_code = unknown
        .error
        .as_ref()
        .and_then(|error| error.data.as_ref())
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str);
    assert_eq!(unknown_code, Some("retention_not_owned"), "{unknown:?}");

    let status = call("logs.retention_status", json!({ "root": logs }));
    assert!(status.error.is_none(), "{:?}", status.error);
    let status = status.result.expect("status");
    assert_eq!(status["layer"], "default");
    assert_eq!(status["scan_complete"], true);
    assert!(status["owned_sessions"].as_u64().unwrap_or(0) >= 2, "{status}");

    let inspect = call("logs.retention_inspect", json!({ "root": logs }));
    assert!(inspect.error.is_none(), "{:?}", inspect.error);
    let rows = inspect.result.expect("inspect")["sessions"]
        .as_array()
        .expect("sessions")
        .len();
    assert!(rows >= 2, "{rows}");

    let preview = call("logs.retention_prune_preview", json!({ "root": logs }));
    assert!(preview.error.is_none(), "{:?}", preview.error);
    let preview = preview.result.expect("preview");
    assert_eq!(preview["deleted"], 0, "{preview}");
    assert_eq!(preview["scan_complete"], true);

    let pruned = call("logs.retention_prune", json!({ "root": logs }));
    assert!(pruned.error.is_none(), "{:?}", pruned.error);
    let pruned = pruned.result.expect("prune");
    assert_eq!(pruned["deleted"], 0, "{pruned}");
    assert!(finished_dir.exists(), "default cap keeps the finished session");
    assert!(unclean_dir.exists(), "unclean evidence stays");
    drop(unclean);

    let waited = call(
        "play.wait_until",
        json!({ "condition": { "logs_contain": "retention truncated_lines=" } }),
    );
    assert!(waited.error.is_none(), "{:?}", waited.error);
    assert_eq!(waited.result.expect("wait")["satisfied"], true);

    let expected = call(
        "play.expect",
        json!({ "assertions": [
            { "name": "retention census", "condition": { "logs_contain": "retention deleted=" } }
        ] }),
    );
    assert!(expected.error.is_none(), "{:?}", expected.error);
    assert_eq!(expected.result.expect("expect")["pass"], true);
}
