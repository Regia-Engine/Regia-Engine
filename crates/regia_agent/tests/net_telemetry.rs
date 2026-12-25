// SPDX-License-Identifier: MPL-2.0
//! The playtest recorder through the agent protocol (book/agents/net-playtest-telemetry.md,
//! ADR-16174): `net.telemetry_start` opens a ring in a project folder, a server recorder writes
//! rows and events through the shared `PlaytestControl`, `net.telemetry_flush`,
//! `net.telemetry_status` and `net.telemetry_stop` drive it, and `net.telemetry_summary` reads the
//! folder back.

use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_agent::{AgentConfig, AgentInbox, AgentPermissions, AgentPlugin, AgentSettings};
use regia_app::prelude::*;
use regia_net::playtest::{ClientSample, EventKind, PlaytestControl, Role};
use regia_net::quality::PeerQuality;
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

struct Harness {
    app: App,
    inbox: Sender<Inbound>,
    replies: Receiver<Response>,
    reply: Sender<Response>,
    project: std::path::PathBuf,
}

impl Harness {
    fn new(control: Option<PlaytestControl>) -> Self {
        let project = unique_temp_dir("agent-net-telemetry");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(AgentSettings {
                project_dir: Some(project.clone()),
            })
            .add_plugins(AgentPlugin)
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
        if let Some(control) = control {
            app.insert_resource(control);
        }
        app.finish_plugins();
        let (inbox, inbox_rx) = unbounded();
        app.insert_resource(AgentInbox(inbox_rx));
        app.insert_resource(AgentPermissions {
            config: AgentConfig {
                rate_limit_per_second: u32::MAX,
                permissions: ["read", "play"].into_iter().map(String::from).collect(),
                ..AgentConfig::default()
            },
            source: None,
        });
        app.update();
        let (reply, replies) = unbounded();
        Self {
            app,
            inbox,
            replies,
            reply,
            project,
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: method.into(),
            params,
        };
        self.inbox
            .send(Inbound {
                request,
                reply: self.reply.clone(),
            })
            .expect("inbox open");
        for _ in 0..2 {
            self.app.update();
        }
        let response = self.replies.try_recv().expect("one reply per request");
        match (response.result, response.error) {
            (Some(result), None) => Ok(result),
            (None, Some(error)) => Err(serde_json::to_value(error).expect("error serializes")),
            other => panic!("malformed response {other:?}"),
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.project);
    }
}

fn code(err: &Value) -> Option<&str> {
    err["data"]["code"].as_str()
}

fn reason(err: &Value) -> Option<&str> {
    err["data"]["reason"].as_str()
}

fn sample(peer: u32, rtt: f32) -> ClientSample {
    ClientSample {
        peer,
        addr: format!("198.51.100.{peer}:4000"),
        quality: PeerQuality {
            rtt_ms: rtt,
            ..PeerQuality::default()
        },
        recv_bps: 2_000,
        update_age_ms: Some(50),
        send_queue: Some(0),
    }
}

#[test]
fn the_recorder_starts_writes_stops_and_summarizes_through_the_agent() {
    let control = PlaytestControl::new(Role::Server);
    let mut h = Harness::new(Some(control.clone()));

    let status = h.call("net.telemetry_status", json!({})).expect("status");
    assert_eq!(status["running"], false);
    assert_eq!(status["role"], "server");

    let started = h
        .call(
            "net.telemetry_start",
            json!({ "folder": "saved/pt", "label": "agent", "max_files": 4 }),
        )
        .expect("start");
    assert_eq!(started["status"]["records"], 0);
    assert!(control.is_running());

    // Three seconds of a 4-client server, one connect and one drop.
    for second in 0..3u64 {
        let now = 1_000 + second * 1_000;
        control.with_server(now, |r| {
            for _ in 0..60 {
                r.record_tick(4.0, false);
            }
            if second == 1 {
                r.record_connect(now, 9, "198.51.100.9:4000");
                r.record_event(
                    now,
                    EventKind::Disconnect {
                        peer: 3,
                        reason: "timeout".into(),
                    },
                );
            }
            let rows: Vec<ClientSample> = (0..4).map(|p| sample(p, 40.0 + p as f32)).collect();
            r.record_second(now, &rows);
        });
    }
    assert!(control.mark("before stop"));

    let flushed = h.call("net.telemetry_flush", json!({})).expect("flush");
    assert!(flushed["status"]["bytes"].as_u64().unwrap_or(0) > 0, "{flushed}");

    let status = h.call("net.telemetry_status", json!({})).expect("status");
    assert_eq!(status["running"], true);

    let stopped = h.call("net.telemetry_stop", json!({})).expect("stop");
    assert_eq!(stopped["stopped"], true);
    assert!(!control.is_running());
    let err = h
        .call("net.telemetry_flush", json!({}))
        .expect_err("nothing runs");
    assert_eq!(code(&err), Some("telemetry_not_running"));

    let summary = h
        .call("net.telemetry_summary", json!({ "folder": "saved/pt" }))
        .expect("summary");
    assert_eq!(
        summary["summary"]["runs"].as_array().map(Vec::len),
        Some(1),
        "{summary}"
    );
    let table = summary["table"].as_str().unwrap_or_default();
    assert!(
        table.contains("timeout"),
        "the disconnect reason is in the table:\n{table}"
    );
    let files = std::fs::read_dir(h.project.join("saved/pt"))
        .expect("folder")
        .count();
    assert!(files >= 1);
}

#[test]
fn telemetry_errors_carry_their_codes() {
    let mut bare = Harness::new(None);
    let err = bare
        .call("net.telemetry_start", json!({}))
        .expect_err("no recorder");
    assert_eq!(code(&err), Some("telemetry_no_recorder"));
    let err = bare
        .call("net.telemetry_stop", json!({}))
        .expect_err("no recorder");
    assert_eq!(code(&err), Some("telemetry_no_recorder"));

    let mut h = Harness::new(Some(PlaytestControl::new(Role::Relay)));
    let err = h
        .call("net.telemetry_start", json!({ "max_file_kb": 1 }))
        .expect_err("too small");
    assert_eq!(code(&err), Some("telemetry_bad_params"));
    let err = h
        .call("net.telemetry_start", json!({ "folder": "../outside" }))
        .expect_err("outside");
    // The path rule answers `F0002` with `data.reason` `path_outside_project` (req_path::project_path).
    assert_eq!(code(&err), Some("F0002"));
    assert_eq!(reason(&err), Some("path_outside_project"));
    let err = h
        .call("net.telemetry_summary", json!({ "folder": "missing" }))
        .expect_err("missing");
    assert_eq!(code(&err), Some("telemetry_folder_unreadable"));
}
