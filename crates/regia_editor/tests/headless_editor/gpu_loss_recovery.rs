// SPDX-License-Identifier: MPL-2.0
//! A lost GPU device in the real headless editor (ADR-16809), rehearsed with
//! `editor.gpu_loss_test` on lavapipe: the unsaved documents go to a recovery folder and the
//! originals keep their bytes, the editor starts again on the same backend without counting a
//! failed start, and a second loss inside the window ends it with the documents saved.

use super::*;

const TRAILER: &str = "vehicles/box.trailer.ron";
const ROOM: &str = "assets/maps/room.level.ron";

fn start(fixture: &Fixture) -> Option<(Editor, Value)> {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return None;
    };
    let editor = Editor::start_with(
        fixture,
        &[],
        &[
            ("VK_ICD_FILENAMES", icd.as_str()),
            ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
        ],
    );
    let ready = editor.event("ready", fixture);
    assert_eq!(ready["adapter"]["device_type"], "cpu", "lavapipe: {ready}");
    Some((editor, ready))
}

/// Opens a saved level and a saved trailer and edits both without saving.
fn edit_two_documents(client: &mut Client) {
    make_and_open_room(client);
    call(client, "editor.spawn", json!({ "name": "Unsaved" }));
    call(
        client,
        "editor.vehicle_tuning_open",
        json!({ "path": TRAILER, "create": true }),
    );
    call(
        client,
        "editor.vehicle_tuning_save",
        json!({ "asset": "trailer" }),
    );
    call(
        client,
        "editor.vehicle_tuning_set",
        json!({ "asset": "trailer", "field": "chassis.chassis_mass", "value": 912.5 }),
    );
}

fn bytes(fixture: &Fixture, rel: &str) -> Vec<u8> {
    std::fs::read(fixture.0.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// The recovery folder of `lost`, after checking that it holds both edits.
fn assert_recovered(lost: &Value, fixture: &Fixture) -> PathBuf {
    let folder = PathBuf::from(
        lost["folder"]
            .as_str()
            .unwrap_or_else(|| panic!("no recovery folder: {lost}\nstderr:\n{}", fixture.log())),
    );
    assert_eq!(lost["failed"], json!([]), "{lost}");
    for name in [ROOM, TRAILER] {
        assert!(
            lost["saved"]
                .as_array()
                .is_some_and(|saved| saved.iter().any(|key| key == name)),
            "{name} is listed: {lost}"
        );
    }
    let level = std::fs::read_to_string(folder.join(ROOM)).expect("the recovered level");
    assert!(
        level.contains("Unsaved"),
        "the level holds the unsaved entity:\n{level}"
    );
    let trailer = std::fs::read_to_string(folder.join(TRAILER)).expect("the recovered trailer");
    assert!(
        trailer.contains("912.5"),
        "the trailer holds the unsaved mass:\n{trailer}"
    );
    folder
}

#[test]
fn a_lost_device_saves_both_documents_beside_untouched_originals_and_restarts() {
    let fixture = Fixture::new("headless-editor-gpu-loss");
    let Some((mut editor, ready)) = start(&fixture) else {
        return;
    };
    let mut client = connect(&fixture);
    edit_two_documents(&mut client);
    let before = (bytes(&fixture, ROOM), bytes(&fixture, TRAILER));

    let scheduled = call(&mut client, "editor.gpu_loss_test", json!({}));
    assert_eq!(
        scheduled,
        json!({ "scheduled": true, "action": "restart" }),
        "{scheduled}"
    );
    drop(client);
    let lost = editor.event("device_lost", &fixture);
    assert_eq!(lost["reason"], "destroyed", "{lost}");
    assert_eq!(lost["action"], "restart", "{lost}");
    let folder = assert_recovered(&lost, &fixture);
    assert_eq!(
        before,
        (bytes(&fixture, ROOM), bytes(&fixture, TRAILER)),
        "the originals keep their bytes"
    );

    let again = editor.event("ready", &fixture);
    assert_eq!(again["adapter"], ready["adapter"], "the same adapter and backend");
    let mut client = connect(&fixture);
    let state = call(&mut client, "editor.gpu_recovery", json!({}));
    assert_eq!(state["restarted"], true, "{state}");
    assert_eq!(state["last"]["folder"], lost["folder"], "{state}");
    assert_eq!(state["last"]["saved"], lost["saved"], "{state}");
    assert_eq!(state["last"]["reason"], "destroyed", "{state}");
    assert_eq!(
        state["folders"][0]["path"].as_str().map(PathBuf::from),
        Some(folder),
        "{state}"
    );
    // The restart keeps the process id, so a writer lease left behind would lock the project.
    let lock = call(&mut client, "editor.project_lock", json!({}));
    assert_eq!(lock["read_only"], false, "{lock}");
    // The same edits are on offer in place.
    let offers = call(&mut client, "editor.recovery_list", json!({}));
    assert!(
        offers["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["kind"] == "trailer")),
        "{offers}"
    );
    call(&mut client, "agent.shutdown", json!({}));
    editor.event("exit", &fixture);
    assert!(editor.wait().success());
}

#[test]
fn a_renderer_panic_restarts_on_the_same_backend_without_a_failed_start() {
    let fixture = Fixture::new("headless-editor-gpu-panic");
    let Some((mut editor, _)) = start(&fixture) else {
        return;
    };
    let mut client = connect(&fixture);
    let first = call(&mut client, "editor.gpu_recovery", json!({}));
    assert_eq!(first["restarted"], false, "{first}");
    assert_eq!(first["last"], Value::Null, "{first}");
    assert_eq!(first["pinned_backend"], Value::Null, "{first}");
    call(&mut client, "editor.gpu_loss_test", json!({ "kind": "panic" }));
    drop(client);
    let lost = editor.event("device_lost", &fixture);
    assert_eq!(lost["reason"], "renderer_panic", "{lost}");
    assert_eq!(lost["action"], "restart", "{lost}");
    assert_eq!(lost["backend"], first["backend"], "{lost}");
    assert_eq!(lost["folder"], Value::Null, "nothing was dirty: {lost}");

    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    let state = call(&mut client, "editor.gpu_recovery", json!({}));
    assert_eq!(state["backend"], first["backend"], "{state}");
    assert_eq!(state["pinned_backend"], first["backend"], "{state}");
    // A start counts as failed when the session before it left its marker. Only the running
    // session's own marker is there.
    let config = fixture.0.join("config");
    let markers = markers_under(&config);
    assert_eq!(markers, 1, "one start-up marker, the running session's");
    call(&mut client, "agent.shutdown", json!({}));
    editor.event("exit", &fixture);
    assert!(editor.wait().success());
    assert_eq!(markers_under(&config), 0, "no failed start is left behind");
}

fn markers_under(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                markers_under(&path)
            } else {
                usize::from(entry.file_name().to_string_lossy().starts_with("editor-startup-"))
            }
        })
        .sum()
}

#[test]
fn a_second_loss_inside_the_window_saves_and_exits() {
    let fixture = Fixture::new("headless-editor-gpu-loss-twice");
    let Some((mut editor, _)) = start(&fixture) else {
        return;
    };
    let mut client = connect(&fixture);
    call(&mut client, "editor.gpu_loss_test", json!({ "kind": "loss" }));
    drop(client);
    editor.event("device_lost", &fixture);
    editor.event("ready", &fixture);

    let mut client = connect(&fixture);
    edit_two_documents(&mut client);
    let scheduled = call(&mut client, "editor.gpu_loss_test", json!({ "kind": "panic" }));
    assert_eq!(scheduled["action"], "exit", "{scheduled}");
    drop(client);
    let lost = editor.event("device_lost", &fixture);
    assert_eq!(lost["action"], "exit", "{lost}");
    assert_recovered(&lost, &fixture);
    let exit = editor.event("exit", &fixture);
    assert_eq!(exit["cause"], "device_lost", "{exit}");
    assert_eq!(exit["status"], 0, "{exit}");
    assert!(editor.wait().success(), "the exit is clean");
}

#[test]
fn a_loss_test_needs_a_device_and_a_known_kind() {
    let fixture = Fixture::new("headless-editor-gpu-loss-refused");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    assert_eq!(
        error_code(client.call("editor.gpu_loss_test", json!({ "kind": "smoke" }))),
        "gpu_loss_kind_unknown"
    );
    assert_eq!(
        error_code(client.call("editor.gpu_loss_test", json!({}))),
        "editor_headless"
    );
    call(&mut client, "agent.shutdown", json!({}));
    assert!(editor.wait().success());
}
