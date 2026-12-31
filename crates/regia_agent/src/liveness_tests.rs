// SPDX-License-Identifier: MPL-2.0
//! The agent connection stays bounded when the app or the peer goes quiet (ADR-16903).
#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::client::{Client, ClientError};
use crate::dispatch::process_requests;
use crate::{AgentInbox, AuditLog};

/// Ends a test that would hang; no assertion depends on how long anything took.
const HANG_GUARD: Duration = Duration::from_secs(60);

/// A request that needs a frame ends with `no_frame` when the app stops drawing, and is not run when
/// frames come back.
#[test]
fn a_frame_bound_request_ends_when_frames_stop_and_never_runs_later() {
    let dir = regia_test_utils::unique_temp_dir("agent-no-frame");
    let audit_path = dir.join("audit.jsonl");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .init_resource::<crate::safety::AgentSession>()
        .insert_resource(AuditLog::open(audit_path.clone()));
    let server = crate::server::start("secret".into()).expect("server starts");
    app.world_mut().insert_resource(AgentInbox(server.inbox.clone()));
    app.world_mut().insert_resource(server.progress.clone());
    for _ in 0..3 {
        process_requests(app.world_mut());
    }
    let mut client = Client::connect(&format!("ws://{}", server.addr), "secret").expect("connects");
    let error = match client.call("seeing.screenshot", json!({})) {
        Err(ClientError::Rpc(error)) => error,
        other => panic!("expected an error answer, got {other:?}"),
    };
    let data = error.data.clone().unwrap_or_default();
    assert_eq!(data["error_code"], "no_frame", "{error:?}");
    // Frames resume.
    process_requests(app.world_mut());
    let log = std::fs::read_to_string(&audit_path).unwrap_or_default();
    let lines: Vec<Value> = log
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|line: &Value| line["method"] == "seeing.screenshot")
        .collect();
    assert_eq!(lines.len(), 1, "the withdrawn request is audited once: {log}");
    assert_eq!(lines[0]["outcome"], "expired", "it is not run: {log}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A peer that sends nothing is cut when the handshake time is over, and that time is 2 s.
#[test]
fn a_silent_peer_is_cut_after_the_handshake_time() {
    assert!(crate::server::HANDSHAKE_TIMEOUT <= Duration::from_secs(2));
    let server = crate::server::start("secret".into()).expect("server starts");
    let mut peer = TcpStream::connect(server.addr).expect("connects");
    peer.set_read_timeout(Some(HANG_GUARD)).expect("guard");
    let mut buf = [0_u8; 64];
    match peer.read(&mut buf) {
        Ok(0) => {}
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("the server closes a silent connection: {other:?}"),
    }
}

/// A 2 MiB handshake is refused: no upgrade, and the connection closes.
#[test]
fn a_two_mebibyte_handshake_is_refused() {
    let server = crate::server::start("secret".into()).expect("server starts");
    let mut peer = TcpStream::connect(server.addr).expect("connects");
    peer.set_read_timeout(Some(HANG_GUARD)).expect("guard");
    peer.set_write_timeout(Some(HANG_GUARD)).expect("guard");
    let mut head = b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret\r\nX-Pad: ".to_vec();
    head.resize(head.len() + 2 * 1024 * 1024, b'a');
    head.extend_from_slice(b"\r\n\r\n");
    // The server may close before it took everything; the write then fails, which is a refusal too.
    let _ = peer.write_all(&head);
    let mut answer = Vec::new();
    let _ = peer.read_to_end(&mut answer);
    let answer = String::from_utf8_lossy(&answer);
    assert!(!answer.contains(" 101 "), "{answer}");
}

/// A listener that accepts the connection and never answers does not hold the client.
#[test]
fn a_silent_server_does_not_hold_the_client() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let url = format!("ws://{}", listener.local_addr().expect("addr"));
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send(Client::connect(&url, "secret").map(|_| ()));
    });
    let result = rx
        .recv_timeout(HANG_GUARD)
        .expect("the client gives up by itself");
    assert!(matches!(result, Err(ClientError::Connection(_))), "{result:?}");
    drop(listener);
}

/// When another listener holds the local socket, the error names its process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_held_local_socket_names_its_owner() {
    let dir = regia_test_utils::unique_temp_dir("agent-held");
    let rules = || crate::transport::ListenerRules::new(crate::transport::TransportLimits::default(), false);
    let first = crate::local::start_with_rules("one".into(), &dir, None, rules())
        .expect("starts")
        .expect("a transport");
    let error = crate::local::start_with_rules("two".into(), &dir, None, rules())
        .map(|_| ())
        .expect_err("the socket is held");
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    let text = error.to_string();
    assert!(text.contains(&format!("pid {}", std::process::id())), "{text}");
    #[cfg(target_os = "linux")]
    assert!(text.contains("started_unix_ms "), "{text}");
    drop(first);
    let _ = std::fs::remove_dir_all(&dir);
}
