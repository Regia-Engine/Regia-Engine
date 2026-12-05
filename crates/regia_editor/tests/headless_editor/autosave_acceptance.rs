// SPDX-License-Identifier: MPL-2.0
//! KI-ED-054 (ADR-10180) over the real headless editor: a trailer Vehicle Tuning has open beside
//! the car autosaves its unsaved edit, survives a killed editor process, and a fresh process
//! offers it back and restores it through the protocol. Content checks only, no timing.

use super::*;

const TRAILER: &str = "vehicles/box.trailer.ron";

#[test]
fn a_trailer_edit_survives_a_killed_editor() {
    let fixture = Fixture::new("headless-editor-trailer-autosave");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    let opened = call(
        &mut client,
        "editor.vehicle_tuning_open",
        json!({ "path": TRAILER, "create": true }),
    );
    assert_eq!(opened["opened"], "trailer", "{opened}");
    call(
        &mut client,
        "editor.vehicle_tuning_save",
        json!({ "asset": "trailer" }),
    );
    call(
        &mut client,
        "editor.vehicle_tuning_set",
        json!({ "asset": "trailer", "field": "chassis.chassis_mass", "value": 900.0 }),
    );
    let state = call(&mut client, "editor.autosave_state", json!({}));
    let dirty = state["dirty"].as_array().cloned().unwrap_or_default();
    assert!(
        dirty.iter().any(|row| row["kind"] == "trailer"),
        "the unsaved trailer is a dirty document: {state}"
    );
    let now = call(&mut client, "editor.autosave_now", json!({}));
    assert_eq!(now["docs"].as_array().map(Vec::len), Some(1), "{now}");
    assert_eq!(now["errors"], json!([]), "{now}");
    // The crash: no exit path runs, so the autosave stays.
    drop(client);
    let _ = editor.running.0.kill();
    let _ = editor.wait();

    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    let list = call(&mut client, "editor.recovery_list", json!({}));
    let row = list["items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["kind"] == "trailer").cloned())
        .unwrap_or_else(|| panic!("the trailer is offered back: {list}"));
    assert_eq!(row["label"], "box.trailer.ron", "{row}");
    let restored = call(
        &mut client,
        "editor.recovery_restore",
        json!({ "ids": [row["id"].clone()] }),
    );
    assert_eq!(restored["restored"], json!([row["id"].clone()]), "{restored}");
    let tuning = call(&mut client, "editor.vehicle_tuning_state", json!({}));
    let trailer = &tuning["trailer"];
    assert_eq!(trailer["path"], TRAILER, "{tuning}");
    assert_eq!(trailer["dirty"], true, "unsaved until a save: {tuning}");
    assert_eq!(
        trailer["config"]["chassis"]["chassis_mass"],
        json!(900.0),
        "the edit came back: {tuning}"
    );
    let _ = client.call("agent.shutdown", json!({}));
    let _ = editor.wait();
}
