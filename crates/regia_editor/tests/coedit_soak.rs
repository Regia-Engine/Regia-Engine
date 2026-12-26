// SPDX-License-Identifier: MPL-2.0
//! Two-process co-editing soak test over real `regia-editor --headless --no-gpu` processes:
//! loopback UDP presence, Noise NX encrypted TCP edit channel with TOFU pinning, staged scopes,
//! interleaved leases/edits/duplicates across host and guest, asset claims/push/pull/manifest,
//! resync, opt-in session-log export, offline archive inspection, and clean shutdown.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use regia_agent::client::Client;
use regia_test_utils::process::{Running, wait_within};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

const HANG_BOUND: Duration = Duration::from_secs(600);
const POLL_LIMIT: usize = 4_000;

struct ProjectDir(PathBuf);

impl ProjectDir {
    fn new(name: &str) -> Self {
        let dir = unique_temp_dir(name);
        std::fs::create_dir_all(dir.join("assets/maps")).expect("assets/maps");
        std::fs::write(
            dir.join("Regia.toml"),
            format!("[project]\nname = \"{name}\"\nid = \"com.example.{name}\"\n[agent]\nseat = \"drive\"\n"),
        )
        .expect("Regia.toml");
        Self(dir)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.0.join("editor.err")).unwrap_or_default()
    }
}

impl Drop for ProjectDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct HeadlessProc {
    running: Running,
    lines: Receiver<String>,
}

impl HeadlessProc {
    fn start(project: &ProjectDir) -> Self {
        let err = std::fs::File::create(project.0.join("editor.err")).expect("editor.err");
        let binary = std::env::var_os("REGIA_EDITOR_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_regia-editor").into());
        let mut child: Child = Command::new(binary)
            .args(["--headless", "--no-gpu"])
            .arg("--project")
            .arg(&project.0)
            .env("HOME", &project.0)
            .env("XDG_CONFIG_HOME", project.0.join("config"))
            .env("XDG_DATA_HOME", project.0.join("data"))
            .env("APPDATA", project.0.join("appdata"))
            .env_remove("REGIA_AGENT_DIR")
            .env_remove("FERRITE_AGENT_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(err))
            .spawn()
            .expect("spawn regia-editor --headless");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            running: Running(child),
            lines,
        }
    }

    fn wait_ready(&self, project: &ProjectDir) {
        loop {
            let line = self
                .lines
                .recv_timeout(HANG_BOUND)
                .unwrap_or_else(|e| panic!("no ready line ({e}); stderr:\n{}", project.log()));
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && value["event"] == "ready"
            {
                return;
            }
        }
    }

    fn wait_exit(&mut self) -> ExitStatus {
        wait_within(&mut self.running.0, HANG_BOUND).expect("wait for editor exit")
    }
}

fn connect(project: &ProjectDir) -> Client {
    let mut client = Client::connect_project(&project.0).expect("connect agent");
    client.set_read_timeout(Some(HANG_BOUND)).expect("timeout");
    client
}

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    client
        .call(method, params)
        .unwrap_or_else(|e| panic!("{method} failed: {e}"))
}

fn poll_both(
    host: &mut Client,
    guest: &mut Client,
    mut check: impl FnMut(&Value, &Value) -> bool,
    what: &str,
) -> (Value, Value) {
    let mut last_h = Value::Null;
    let mut last_g = Value::Null;
    for _ in 0..POLL_LIMIT {
        last_h = call(host, "editor.collab_participants", json!({}));
        last_g = call(guest, "editor.collab_participants", json!({}));
        if check(&last_h, &last_g) {
            return (last_h, last_g);
        }
        // Pump an idle status call on each process to advance the headless tick loop.
        let _ = call(host, "editor.headless_status", json!({}));
        let _ = call(guest, "editor.headless_status", json!({}));
    }
    panic!("timed out waiting for {what}\nhost={last_h}\nguest={last_g}");
}

fn poll_locks(
    host: &mut Client,
    guest: &mut Client,
    mut check: impl FnMut(&Value) -> bool,
    what: &str,
) -> Value {
    let mut last = Value::Null;
    for _ in 0..POLL_LIMIT {
        last = call(host, "editor.collab_locks", json!({}));
        if check(&last) {
            return last;
        }
        let _ = call(host, "editor.headless_status", json!({}));
        let _ = call(guest, "editor.headless_status", json!({}));
    }
    panic!("timed out waiting for {what}\nlocks={last}");
}

#[test]
fn two_process_coedit_soak_converges_pins_exports_and_archives() {
    let host_dir = ProjectDir::new("coedit-soak-host");
    let guest_dir = ProjectDir::new("coedit-soak-guest");
    let mut host_proc = HeadlessProc::start(&host_dir);
    let mut guest_proc = HeadlessProc::start(&guest_dir);
    host_proc.wait_ready(&host_dir);
    guest_proc.wait_ready(&guest_dir);

    let mut host = connect(&host_dir);
    let mut guest = connect(&guest_dir);

    // 1. Host starts session on ephemeral loopback port and enables opt-in session-log export.
    let hosted = call(
        &mut host,
        "editor.collab_host",
        json!({ "action": "start", "address": "127.0.0.1:0", "name": "SoakHost" }),
    );
    let address = hosted["address"].as_str().expect("host address").to_owned();
    let epoch = hosted["epoch"].as_u64().expect("host epoch");
    let host_fp = hosted["host_fingerprint"]
        .as_str()
        .expect("host fingerprint")
        .to_owned();
    assert!(host_dir.0.join(".regia/collab/server.key").exists());

    let exported = call(&mut host, "editor.collab_export_log", json!({ "enabled": true }));
    assert_eq!(exported["enabled"], true);

    // 2. Guest requests join; host stages [observe, edit] scope before accepting.
    call(
        &mut guest,
        "editor.collab_join",
        json!({ "address": address, "name": "SoakGuest" }),
    );
    let (h_pending, _) = poll_both(
        &mut host,
        &mut guest,
        |h, _| h["pending"].as_array().is_some_and(|p| !p.is_empty()),
        "guest pending admission",
    );
    let guest_id = h_pending["pending"][0]["id"].as_u64().expect("pending id");
    call(
        &mut host,
        "editor.collab_edit_scope",
        json!({ "participant": guest_id, "capabilities": ["observe", "edit"] }),
    );
    call(
        &mut host,
        "editor.collab_host",
        json!({ "action": "accept", "participant": guest_id }),
    );

    // 3. Wait for Noise NX handshake, TOFU pin, and initial snapshot sync.
    let (_, g_joined) = poll_both(
        &mut host,
        &mut guest,
        |_, g| {
            g["state"] == "joined"
                && g["syncing"] == false
                && g["pin_state"] == "pinned"
                && g["epoch"] == json!(epoch)
        },
        "guest joined and pinned over Noise NX",
    );
    assert_eq!(g_joined["host_fingerprint"].as_str(), Some(host_fp.as_str()));
    assert!(guest_dir.0.join(".regia/collab/known_hosts.ron").exists());

    // 4. Interleaved multi-round soak: host spawns, moves, duplicates, releases; guest locks, moves, releases.
    const ROUNDS: usize = 8;
    for round in 0..ROUNDS {
        let name = format!("SoakCrate_{round}");
        let spawned = call(
            &mut host,
            "editor.spawn",
            json!({ "name": name, "translation": [round as f64, 0.0, 0.0] }),
        );
        let guid = spawned["guid"].as_str().expect("guid").to_owned();
        let host_entity = spawned["entity"].as_u64().expect("entity");
        let expected_seq = spawned["seq"].as_u64().expect("spawn seq");

        if round.is_multiple_of(2) {
            let dup = call(
                &mut host,
                "editor.duplicate",
                json!({ "entity": host_entity, "offset": [0.0, 1.0, 0.0] }),
            );
            assert!(dup["copies"].is_object(), "duplicate copies: {dup}");
        }
        call(
            &mut host,
            "editor.collab_lock",
            json!({ "action": "release_all" }),
        );

        let (h_after_host, _) = poll_both(
            &mut host,
            &mut guest,
            |h, g| {
                let hseq = h["sequence"].as_u64().unwrap_or(0);
                hseq >= expected_seq && g["sequence"].as_u64() == Some(hseq) && g["syncing"] == false
            },
            "guest caught up after host round",
        );
        let seq_before_guest = h_after_host["sequence"].as_u64().expect("seq");

        // Guest acquires explicit lease on the entity, edits its translation, then releases.
        call(
            &mut guest,
            "editor.collab_lock",
            json!({ "action": "acquire", "entities": [guid] }),
        );
        poll_locks(
            &mut host,
            &mut guest,
            |locks| {
                locks["leases"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|r| r["holder"] == json!(guest_id)))
            },
            "guest lease acquired on host",
        );

        let guest_entities = call(&mut guest, "scene.query_entities", json!({ "name": name }));
        let guest_entity = guest_entities["entities"]
            .as_array()
            .and_then(|rows| rows.first())
            .and_then(|r| r["entity"].as_u64())
            .unwrap_or_else(|| panic!("guest missing {name}: {guest_entities}"));
        let moved = call(
            &mut guest,
            "editor.set_property",
            json!({
                "entity": guest_entity,
                "component": "Transform",
                "path": "translation",
                "value": [round as f64, 2.0, 3.0]
            }),
        );
        assert_eq!(moved["pending"], true);
        poll_both(
            &mut host,
            &mut guest,
            |h, g| h["sequence"].as_u64().unwrap_or(0) > seq_before_guest && g["sequence"] == h["sequence"],
            "guest edit committed and converged",
        );
        call(
            &mut guest,
            "editor.collab_lock",
            json!({ "action": "release_all" }),
        );
        poll_locks(
            &mut host,
            &mut guest,
            |locks| locks["leases"].as_array().is_some_and(Vec::is_empty),
            "guest lease released",
        );
    }

    // 5. Host asset replication path: claim, push, manifest broadcast, pull, release.
    call(
        &mut host,
        "editor.collab_assets",
        json!({ "action": "claim", "path": "assets/soak.txt" }),
    );
    let pushed = call(
        &mut host,
        "editor.collab_assets",
        json!({ "action": "push", "path": "assets/soak.txt", "bytes_b64": "c29haw==" }),
    );
    assert_eq!(pushed["committed"], true, "{pushed}");
    let pulled = call(
        &mut host,
        "editor.collab_assets",
        json!({ "action": "pull", "path": "assets/soak.txt" }),
    );
    assert_eq!(pulled["bytes_b64"], "c29haw==");
    call(
        &mut host,
        "editor.collab_assets",
        json!({ "action": "release", "path": "assets/soak.txt" }),
    );
    poll_both(
        &mut host,
        &mut guest,
        |_, g| g["manifest_counter"].as_u64().unwrap_or(0) >= 1,
        "guest mirrored asset manifest counter",
    );

    // 6. Explicit resync + final convergence check.
    let resync = call(&mut guest, "editor.collab_resync", json!({}));
    assert_eq!(resync["requested"], true);
    let (h_final, g_final) = poll_both(
        &mut host,
        &mut guest,
        |h, g| g["syncing"] == false && g["sequence"] == h["sequence"],
        "post-resync convergence",
    );
    let final_seq = h_final["sequence"].as_u64().expect("final seq");
    assert!(final_seq >= (ROUNDS * 2) as u64, "expected commits: {h_final}");
    assert_eq!(h_final["unreplicated_edits"], 0);
    assert_eq!(g_final["unreplicated_edits"], 0);

    // 7. Host leaves: writes session-log export, guest ends with collab_host_left.
    call(&mut host, "editor.collab_leave", json!({}));
    poll_both(
        &mut host,
        &mut guest,
        |_, g| g["state"] == "off" && g["error"] == "collab_host_left",
        "guest sees collab_host_left",
    );

    // 8. Offline session archive round-trip on the exported log.
    let listed = call(&mut host, "editor.collab_archive", json!({ "action": "list" }));
    assert!(
        listed["archives"]
            .as_array()
            .is_some_and(|a| a.iter().any(|e| e["epoch"] == json!(epoch))),
        "archive missing epoch {epoch}: {listed}"
    );
    let opened = call(
        &mut host,
        "editor.collab_archive",
        json!({ "action": "open", "epoch": epoch }),
    );
    assert_eq!(opened["canonical"], true, "{opened}");
    assert!(opened["rows"].as_u64().unwrap_or(0) >= final_seq, "{opened}");
    let page = call(
        &mut host,
        "editor.collab_archive",
        json!({ "action": "rows", "from": 1, "count": 64 }),
    );
    assert!(!page["rows"].as_array().expect("rows").is_empty());
    let closed = call(&mut host, "editor.collab_archive", json!({ "action": "close" }));
    assert_eq!(closed["closed"], true);

    // 9. Clean shutdown of both editor processes.
    let _ = host.call("agent.shutdown", json!({ "save": false }));
    let _ = guest.call("agent.shutdown", json!({ "save": false }));
    assert!(
        host_proc.wait_exit().success(),
        "host stderr:\n{}",
        host_dir.log()
    );
    assert!(
        guest_proc.wait_exit().success(),
        "guest stderr:\n{}",
        guest_dir.log()
    );
}
