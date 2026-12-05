// SPDX-License-Identifier: MPL-2.0
//! `regia logs ask | on | off | status | send` (spec 28 § 10, ADR-10631), driven through the real
//! binary. Every run points the config, the outbox, the log folders and the relay at a temp dir
//! and a loopback mock server; no test contacts the real relay or the user's own config.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::Value;

struct Env {
    root: PathBuf,
    url: String,
}

impl Env {
    fn new(label: &str, url: &str) -> Self {
        let root = regia_test_utils::unique_temp_dir(label);
        let logs = root.join("data/regia-editor/logs");
        std::fs::create_dir_all(&logs).expect("logs");
        std::fs::write(
            logs.join("2026-11-23_20-00-00.log"),
            "INFO opened /home/alice/p on 10.1.2.3\n",
        )
        .expect("log");
        std::fs::write(
            logs.join("crash-2026-11-23_20-05-00.txt"),
            "panic: boom password=hunter2\n",
        )
        .expect("crash");
        std::fs::write(logs.join("feedback-2026-11-23.zip"), "PK screenshot").expect("feedback");
        std::fs::write(logs.join("level.scene.ron"), "(asset)").expect("asset");
        Self {
            root,
            url: url.to_owned(),
        }
    }

    fn regia(&self, args: &[&str]) -> (i32, Value, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_regia"))
            .args(args)
            .env("REGIA_CONFIG_DIR", self.root.join("config"))
            .env("REGIA_LOG_RELAY_DIR", self.root.join("relay"))
            .env("REGIA_LOG_SHARING_DIRS", self.root.join("data/regia-editor/logs"))
            .env("REGIA_LOG_URL", &self.url)
            .env("HOME", self.root.join("home"))
            .stdin(Stdio::null())
            .output()
            .expect("run regia");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let json = stdout
            .lines()
            .rev()
            .find_map(|l| serde_json::from_str::<Value>(l).ok())
            .unwrap_or(Value::Null);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code().unwrap_or(-1), json, stderr)
    }

    fn consent_file(&self) -> PathBuf {
        self.root.join("config/log-sharing.txt")
    }
}

/// The requests a mock relay received: `(head, body)`.
type Received = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A loopback relay answering each request with the next status.
struct Mock {
    url: String,
    bodies: Received,
}

fn mock(statuses: &[u16]) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!(
        "http://127.0.0.1:{}/api/logs",
        listener.local_addr().expect("addr").port()
    );
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&bodies);
    let statuses = statuses.to_vec();
    std::thread::spawn(move || {
        for status in statuses {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap_or(0))
                })
                .unwrap_or(0usize);
            let mut body = vec![0; len];
            let _ = reader.read_exact(&mut body);
            log.lock().expect("log").push((head, body));
            let mut stream = reader.into_inner();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    Mock { url, bodies }
}

/// A URL nothing listens on (so a test that should send nothing would fail loudly if it tried).
fn dead_url() -> String {
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    format!("http://127.0.0.1:{port}/api/logs")
}

fn file_names(report: &Value) -> Vec<String> {
    report["files"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| f["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_default_is_off_and_on_off_round_trip() {
    let env = Env::new("cli-log-sharing-onoff", &dead_url());
    let (code, status, _) = env.regia(&["logs", "status", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(status["setting"], "not_answered");
    assert_eq!(status["enabled"], false);
    assert!(!env.consent_file().exists(), "status writes nothing");

    let (code, on, _) = env.regia(&["logs", "on", "--tester", "octo-cat", "--json"]);
    assert_eq!(code, 0, "{on}");
    assert_eq!(on["setting"], "on");
    assert_eq!(on["install"].as_str().map(str::len), Some(8));
    assert_eq!(on["tester"], "octo-cat");
    assert!(
        std::fs::read_to_string(env.consent_file())
            .expect("saved")
            .contains("send_logs = yes")
    );

    let (code, off, _) = env.regia(&["logs", "off", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(off["setting"], "off");
    assert_eq!(off["install"], Value::Null);
    let text = std::fs::read_to_string(env.consent_file()).expect("saved");
    assert!(
        text.contains("send_logs = no") && !text.contains("install"),
        "{text}"
    );
}

#[test]
fn bad_tester_logins_and_missing_terminals_are_refused_with_codes() {
    let env = Env::new("cli-log-sharing-codes", &dead_url());
    let (code, out, _) = env.regia(&["logs", "on", "--tester", "not a login", "--json"]);
    assert_eq!(
        (code, out["error"]["code"].as_str()),
        (1, Some("logs_bad_tester"))
    );
    assert!(!env.consent_file().exists());
    let (code, out, _) = env.regia(&["logs", "ask", "--json"]);
    assert_eq!(
        (code, out["error"]["code"].as_str()),
        (1, Some("logs_needs_terminal"))
    );
    let (code, out, _) = env.regia(&["logs", "send", "--no-doctor", "--json"]);
    assert_eq!(
        (code, out["error"]["code"].as_str()),
        (1, Some("logs_send_needs_confirm"))
    );
}

#[test]
fn a_dry_run_lists_only_allowlisted_files_and_sends_nothing() {
    let env = Env::new("cli-log-sharing-dry", &dead_url());
    let (code, out, stderr) = env.regia(&["logs", "send", "--dry-run", "--no-doctor", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(out["sent"], false);
    let names = file_names(&out["report"]);
    assert_eq!(
        names,
        [
            "regia-editor/2026-11-23_20-00-00.log",
            "regia-editor/crash-2026-11-23_20-05-00.txt"
        ]
    );
    assert_eq!(out["report"]["manifest"]["app"], "regia");
    assert_eq!(out["report"]["manifest"]["reason"], "manual");
    assert!(
        out["report"]["manifest"].get("install").is_none(),
        "no install id while sharing is off"
    );
    assert!(
        !env.root.join("relay/outbox").exists()
            || std::fs::read_dir(env.root.join("relay/outbox"))
                .map(|d| d.count())
                .unwrap_or(0)
                == 0
    );
}

#[test]
fn a_confirmed_send_posts_one_scrubbed_report_to_the_relay() {
    let relay = mock(&[202]);
    let env = Env::new("cli-log-sharing-send", &relay.url);
    let (code, out, stderr) = env.regia(&[
        "logs",
        "send",
        "--yes",
        "--no-doctor",
        "--summary",
        "froze at 10.9.8.7",
        "--json",
    ]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(out["result"], "sent", "{out}");
    let bodies = relay.bodies.lock().expect("log").clone();
    assert_eq!(bodies.len(), 1);
    let (head, body) = &bodies[0];
    assert!(head.to_ascii_lowercase().contains("user-agent: regia/"), "{head}");
    let body = String::from_utf8_lossy(body);
    assert!(
        body.contains("\"app\":\"regia\"") && body.contains("\"reason\":\"manual\""),
        "{body}"
    );
    assert!(body.contains("froze at <ip>"), "the summary is scrubbed");
    for secret in [
        "/home/alice",
        "10.1.2.3",
        "hunter2",
        "10.9.8.7",
        "PK screenshot",
        "(asset)",
    ] {
        assert!(!body.contains(secret), "{secret} left the machine");
    }
}

#[test]
fn a_busy_relay_keeps_the_report_until_sharing_is_turned_off() {
    let relay = mock(&[503, 503]);
    let env = Env::new("cli-log-sharing-busy", &relay.url);
    env.regia(&["logs", "on", "--json"]);
    let (code, out, stderr) = env.regia(&["logs", "send", "--yes", "--no-doctor", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(out["result"], "queued", "{out}");
    let (_, status, _) = env.regia(&["logs", "status", "--json"]);
    assert_eq!(status["outbox"].as_array().map(Vec::len), Some(1), "{status}");
    let (_, off, _) = env.regia(&["logs", "off", "--json"]);
    assert_eq!(off["outbox"], serde_json::json!([]));
    assert!(!Path::new(&env.root.join("relay/outbox")).exists());
}

#[test]
fn doctor_shows_the_log_sharing_setting() {
    let env = Env::new("cli-log-sharing-doctor", &dead_url());
    let output = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["doctor", "--platform", "deck", "--json"])
        .env("REGIA_CONFIG_DIR", env.root.join("config"))
        .output()
        .expect("doctor");
    let report: Value = serde_json::from_slice(&output.stdout).expect("doctor json");
    let row = report["checks"]
        .as_array()
        .and_then(|c| c.iter().find(|c| c["name"] == "log sharing"))
        .cloned()
        .unwrap_or(Value::Null);
    assert!(
        row["detail"].as_str().is_some_and(|d| d.starts_with("off")),
        "{report}"
    );
}

/// Spec 28 § 10.5 through the CLI: `regia logs send` sends the
/// user's own report whatever the setting, but its outbox flush must not post an automatic crash
/// report that was queued while sharing was on once the consent file reads no.
#[test]
fn a_manual_send_while_sharing_is_off_leaves_a_queued_crash_report_alone() {
    use regia_crash::relay::Reason;
    use regia_crash::relay::scrub::Scrubber;
    use regia_crash::relay::send::LogSharing;

    let relay = mock(&[202, 202]);
    let env = Env::new("cli-log-sharing-held", &relay.url);
    let (code, _, stderr) = env.regia(&["logs", "on", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    // What the editor's launch check queues while sharing is on.
    let sharing = LogSharing {
        consent_path: env.consent_file(),
        relay_dir: env.root.join("relay"),
        log_dirs: vec![env.root.join("data/regia-editor/logs")],
    };
    assert!(sharing.consent().enabled());
    let crash = sharing
        .prepare(Reason::Crash, Some("1 new report(s)"), &[], &Scrubber::default())
        .expect("prepare");
    sharing.enqueue(&crash).expect("queue the crash report");
    // The setting now reads no, but the outbox was not deleted (a hand edit, or a failed delete).
    std::fs::write(env.consent_file(), "send_logs = no\n").expect("revoke");

    let (code, out, stderr) = env.regia(&["logs", "send", "--yes", "--no-doctor", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(out["result"], "sent", "{out}");
    assert_eq!(out["outbox_sent"], 0, "{out}");
    assert_eq!(out["outbox_left"], 1, "the crash report stays queued: {out}");
    let bodies = relay.bodies.lock().expect("log").clone();
    assert_eq!(bodies.len(), 1, "only the user's own report was posted");
    let body = String::from_utf8_lossy(&bodies[0].1);
    assert!(body.contains("\"reason\":\"manual\""), "{body}");
    assert!(!body.contains("\"reason\":\"crash\""), "{body}");
}
