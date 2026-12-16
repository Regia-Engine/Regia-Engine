// SPDX-License-Identifier: MPL-2.0
//! `regia agent web-bridge` stops cleanly on SIGTERM and SIGINT (ADR-11836): it exits 0, withdraws
//! the endpoint it advertised and deletes the WebDriver session it opened. The browser is a loopback
//! stand-in WebDriver server whose page answers the bridge's facade-wait and authorize frames; no
//! browser is started.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regia_test_utils::TempDir;
use serde_json::{Value, json};

const ORIGIN: &str = "http://127.0.0.1:8080";
const PAGE: &str = "http://127.0.0.1:8080/index.html";

/// Poll limit for the child's start-up and exit (a stuck child fails the test instead of hanging).
const POLLS: u32 = 2400;
const POLL: Duration = Duration::from_millis(50);

fn route(log: &Mutex<Vec<String>>, method: &str, path: &str, body: &Value) -> (u16, Value) {
    if let Ok(mut log) = log.lock() {
        log.push(format!("{method} {path}"));
    }
    match (method, path) {
        ("POST", "/session") => (200, json!({ "value": { "sessionId": "s1", "capabilities": {} } })),
        ("DELETE", "/session/s1") => (200, json!({ "value": null })),
        ("POST", "/session/s1/url" | "/session/s1/frame" | "/session/s1/timeouts") => {
            (200, json!({ "value": null }))
        }
        ("POST", "/session/s1/execute/sync") => (200, json!({ "value": PAGE })),
        // The facade wait: installed from the start.
        ("POST", "/session/s1/execute/async") if body["args"][0].is_u64() => (200, json!({ "value": true })),
        ("POST", "/session/s1/execute/async") => {
            let frame: Value =
                serde_json::from_str(body["args"][0].as_str().unwrap_or_default()).unwrap_or(Value::Null);
            let answer = match frame["kind"].as_str() {
                Some("authorize") => json!({ "kind": "authorized", "origin": ORIGIN, "frame": "top" }),
                _ => json!({ "kind": "refused", "error": { "code": -32603, "message": "stand-in page" } }),
            };
            (200, json!({ "value": answer.to_string() }))
        }
        _ => (
            404,
            json!({ "value": { "error": "unknown command", "message": path } }),
        ),
    }
}

fn serve(log: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = answer(stream, &log);
        }
    });
    base
}

fn answer(mut stream: TcpStream, log: &Mutex<Vec<String>>) -> std::io::Result<()> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let (head_end, length) = loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).to_string();
            let length = head
                .lines()
                .find_map(|l| {
                    l.split_once(':')
                        .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                })
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (at + 4, length);
        }
    };
    while raw.len() < head_end + length {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let mut words = head.split_whitespace();
    let (method, path) = (
        words.next().unwrap_or_default().to_string(),
        words.next().unwrap_or_default().to_string(),
    );
    let body: Value = serde_json::from_slice(&raw[head_end..]).unwrap_or(Value::Null);
    let (status, value) = route(log, &method, &path, &body);
    let text = value.to_string();
    write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
        text.len()
    )
}

fn stops_cleanly_on(signal: &str) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let base = serve(log.clone());
    let project_dir = TempDir::new("web_bridge_signal");
    let project: &Path = &project_dir;
    let agent_dir = project.join("agent");
    let stderr = std::fs::File::create(project.join("stderr.txt")).expect("stderr file");
    let mut child = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args([
            "agent",
            "web-bridge",
            "--webdriver",
            &base,
            "--browser",
            "firefox",
        ])
        .args(["--page-url", PAGE, "--origin", ORIGIN, "--wait-secs", "5"])
        .arg("--project")
        .arg(project)
        .env("REGIA_AGENT_DIR", &agent_dir)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("spawn regia");
    let endpoint = agent_dir.join("endpoint.json");
    let stderr_text = |p: &Path| std::fs::read_to_string(p.join("stderr.txt")).unwrap_or_default();

    let mut advertised = false;
    for _ in 0..POLLS {
        if endpoint.exists() {
            advertised = true;
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "regia exited before advertising ({status}): {}",
                stderr_text(project)
            );
        }
        std::thread::sleep(POLL);
    }
    if !advertised {
        let _ = child.kill();
        panic!("no endpoint advertised: {}", stderr_text(project));
    }

    let sent = Command::new("kill")
        .args([signal, &child.id().to_string()])
        .status()
        .expect("kill");
    assert!(sent.success(), "kill {signal}");
    let mut exited = None;
    for _ in 0..POLLS {
        if let Ok(Some(status)) = child.try_wait() {
            exited = Some(status);
            break;
        }
        std::thread::sleep(POLL);
    }
    let Some(status) = exited else {
        let _ = child.kill();
        panic!("regia did not stop on {signal}: {}", stderr_text(project));
    };
    assert!(
        status.success(),
        "{signal}: regia ended with {status}, not a clean exit: {}",
        stderr_text(project)
    );
    assert!(
        !endpoint.exists(),
        "{signal}: the dead bridge is still advertised in {}",
        endpoint.display()
    );
    let log = log.lock().map(|l| l.clone()).unwrap_or_default();
    assert!(
        log.iter().any(|line| line == "DELETE /session/s1"),
        "{signal}: the WebDriver session was not deleted: {log:?}"
    );
}

#[test]
fn web_bridge_stops_cleanly_on_sigterm() {
    stops_cleanly_on("-TERM");
}

#[test]
fn web_bridge_stops_cleanly_on_sigint() {
    stops_cleanly_on("-INT");
}
