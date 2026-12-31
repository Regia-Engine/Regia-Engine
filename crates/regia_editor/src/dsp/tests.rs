// SPDX-License-Identifier: MPL-2.0
//! DSP graph editor tests (spec 130 § 5 and § 8, ADR-10788): the agent round trip against the
//! runtime hash, the cycle refusal that writes nothing, undo, the error codes and keyboard
//! operation of every panel control.

use std::path::PathBuf;

use regia_agent::protocol::RpcError;
use regia_audio::dsp_graph::{AudioGraphDef, DSP_GRAPH_PATH};
use regia_audio::{Audio, AudioSettings, BusLayout, DspLoad};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::doc::DspGraphPanel;
use super::methods;
use crate::command::UndoStack;
use crate::viewport_agent::Handler;

const LAYOUT: &str = r#"(buses: [
    (name: "Master"),
    (name: "World", parent: Some("Master")),
    (name: "Ambience", parent: Some("Master"), effects: [LowPass(cutoff_hz: 4000.0, resonance: 0.0)],
     sends: [(bus: "Reverb", volume_db: -12.0)]),
], send_buses: [(name: "Reverb", effects: [Reverb(feedback: 0.5, damping: 0.4, stereo_width: 1.0, mix: 1.0)])])"#;

const PATCH: &str = r#"(
    version: 2,
    name: "rover",
    bus: Some("World"),
    parameters: [
        (name: "rpm", min: 0.0, max: 1.0),
        (name: "load", min: 0.0, max: 1.0),
    ],
    layers: [
        (name: "motor", sound: Some("audio/motor.ogg")),
    ],
)"#;

/// The page that documents every code these methods return.
const PAGE: &str = include_str!("../../../../book/agents/dsp-graph.md");

fn method(name: &str) -> Handler {
    methods()
        .into_iter()
        .find(|(m, _)| m.name == name)
        .map(|(_, h)| h)
        .expect("registered")
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    method(name)(world, &params)
}

fn ok(world: &mut World, name: &str, params: Value) -> Value {
    match call(world, name, params) {
        Ok(v) => v,
        Err(e) => panic!("{name}: {e:?}"),
    }
}

fn reason(e: &RpcError) -> String {
    e.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// A project with `config/audio.ron` and one patch; a world pointed at it.
fn project() -> (World, PathBuf) {
    let root = regia_test_utils::unique_temp_dir("dsp-editor");
    std::fs::create_dir_all(root.join("config")).expect("config dir");
    std::fs::write(root.join("config/audio.ron"), LAYOUT).expect("audio.ron");
    std::fs::create_dir_all(root.join("assets/audio")).expect("assets dir");
    std::fs::write(root.join("assets/audio/rover.audiopatch.ron"), PATCH).expect("patch");
    (world_at(&root), root)
}

fn world_at(root: &std::path::Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    world.insert_resource(UndoStack::new());
    world
}

fn wind_ops() -> Value {
    json!({ "ops": [
        { "op": "add_modulator", "name": "wind", "kind": "lfo",
          "fields": { "shape": "sine", "rate_hz": 0.11 } },
        { "op": "add_modulator", "name": "push", "kind": "game_param", "fields": { "name": "speed" } },
        { "op": "add_modulation", "target": { "kind": "bus_filter_cutoff", "bus": "Ambience" },
          "from": "wind", "amount": 2200.0, "curve": [[-1.0, 0.2], [1.0, 1.8]] },
        { "op": "add_modulation", "target": { "kind": "send_level", "bus": "Ambience", "send": "Reverb" },
          "from": "push", "amount": 3.0 },
        { "op": "move_node", "key": "mod:wind", "at": { "x": -260.0, "y": 90.0 } },
        { "op": "add_note", "text": "underwater wind bed", "at": [-80.0, -40.0] },
    ] })
}

/// Acceptance: new, edit, compile, save, open, and the runtime hash matches.
#[test]
fn editor_dsp_round_trip() {
    let (mut world, root) = project();
    let file = root.join(DSP_GRAPH_PATH);
    let created = ok(&mut world, "editor.dsp_new", json!({}));
    assert_eq!(created["dirty"], json!(true), "{created}");
    assert_eq!(created["on_disk"], json!(false));
    assert!(!file.exists(), "new writes nothing before save");

    let edited = ok(&mut world, "editor.dsp_edit", wind_ops());
    assert_eq!(edited["changed"], json!(true));
    assert_eq!(edited["modulators"].as_array().map(Vec::len), Some(2), "{edited}");
    assert_eq!(edited["modulations"].as_array().map(Vec::len), Some(2));
    assert_eq!(edited["errors"], json!([]), "{edited}");
    // One call, one undo entry.
    assert_eq!(edited["undo_depth"], json!(1));

    let compiled = ok(&mut world, "editor.dsp_compile", json!({}));
    assert_eq!(compiled["ok"], json!(true), "{compiled}");
    let hash = compiled["graph_hash"].as_str().expect("hash").to_owned();
    assert_eq!(hash.len(), 16);
    assert!(
        compiled["diff"][0]["bytes_written"]
            .as_u64()
            .is_some_and(|b| b > 0)
    );
    assert!(!file.exists(), "compile writes nothing");

    let saved = ok(&mut world, "editor.dsp_save", json!({}));
    assert_eq!(saved["graph_hash"], json!(hash));
    let bytes = saved["written"][0]["bytes"].as_u64().expect("bytes");
    let text = std::fs::read_to_string(&file).expect("saved file");
    assert_eq!(text.len() as u64, bytes);
    let def = AudioGraphDef::from_ron(&text).expect("the saved file reads back");
    assert_eq!(
        def.to_ron().expect("canonical"),
        text,
        "written with the format's serializer"
    );
    assert_eq!(def.layout.notes.len(), 1);

    // A second save with no edit leaves the bytes alone.
    let again = ok(&mut world, "editor.dsp_save", json!({}));
    assert_eq!(again["written"], json!([]));
    assert_eq!(again["untouched"], json!([DSP_GRAPH_PATH]));
    assert_eq!(std::fs::read_to_string(&file).expect("reread"), text);

    // Open in a fresh editor world: same document, same hash.
    let mut fresh = world_at(&root);
    let opened = ok(&mut fresh, "editor.dsp_open", json!({}));
    assert_eq!(opened["graph_hash"], json!(hash), "{opened}");
    assert_eq!(opened["dirty"], json!(false));
    assert_eq!(opened["errors"], json!([]));
    assert_eq!(opened["modulators"][0]["fields"]["shape"], json!("sine"));
    let got = ok(&mut fresh, "editor.dsp_get", json!({}));
    assert_eq!(
        got["modulations"][0]["label"],
        json!("bus_filter_cutoff(Ambience)")
    );

    // The runtime loads the saved file and reports the same hash.
    let layout = BusLayout::parse(LAYOUT).expect("layout");
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        buses: layout,
        ..AudioSettings::default()
    });
    audio.dsp_set_path(Some(file.clone()));
    let load = audio.dsp_reload();
    assert!(
        matches!(
            load,
            DspLoad::Loaded {
                modulators: 2,
                modulations: 2
            }
        ),
        "{load:?}"
    );
    assert_eq!(audio.dsp_state().graph_hash.as_deref(), Some(hash.as_str()));

    // A layout-only edit changes the file but not the runtime hash; an amount edit changes both.
    let moved = ok(
        &mut fresh,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "move_node", "key": "bus:World", "at": [40.0, 120.0] }] }),
    );
    assert_eq!(moved["graph_hash"], json!(hash));
    let amount = ok(
        &mut fresh,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_amount", "index": 1, "amount": 4.5 }] }),
    );
    assert_ne!(amount["graph_hash"], json!(hash));
}

/// Acceptance: a cyclic graph fails with a documented code and saves nothing.
#[test]
fn editor_dsp_compile_error_is_a_code() {
    let (mut world, root) = project();
    let file = root.join(DSP_GRAPH_PATH);
    ok(&mut world, "editor.dsp_new", json!({}));
    // rpm drives load, load drives rpm: a loop through patch parameters.
    let edited = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulator", "name": "rpm_in", "kind": "patch_param",
              "fields": { "patch": "audio/rover", "parameter": "rpm" } },
            { "op": "add_modulator", "name": "load_in", "kind": "patch_param",
              "fields": { "patch": "audio/rover", "parameter": "load" } },
            { "op": "add_modulation", "target": { "kind": "patch_parameter", "patch": "audio/rover",
              "parameter": "load" }, "from": "rpm_in", "amount": 0.5 },
            { "op": "add_modulation", "target": { "kind": "patch_parameter", "patch": "audio/rover",
              "parameter": "rpm" }, "from": "load_in", "amount": 0.5 },
        ] }),
    );
    let codes: Vec<&str> = edited["errors"]
        .as_array()
        .expect("errors")
        .iter()
        .filter_map(|e| e["code"].as_str())
        .collect();
    assert_eq!(codes, vec!["dsp_graph_cycle"], "{edited}");

    let compiled = ok(&mut world, "editor.dsp_compile", json!({}));
    assert_eq!(compiled["ok"], json!(false));
    let error = &compiled["errors"][0];
    assert_eq!(error["code"], json!("dsp_graph_cycle"));
    assert_eq!(error["modulator"], json!("rpm_in"));
    assert!(
        error["message"].as_str().is_some_and(|m| m.contains("load_in")),
        "{error}"
    );

    let e = call(&mut world, "editor.dsp_save", json!({})).expect_err("a cyclic graph does not save");
    assert_eq!(reason(&e), "dsp_graph_cycle", "{e:?}");
    assert_eq!(
        e.data.as_ref().and_then(|d| d["issues"][0]["code"].as_str()),
        Some("dsp_graph_cycle")
    );
    assert!(!file.exists(), "nothing was written");
    // The code is documented on the agent page.
    assert!(
        PAGE.contains("`dsp_graph_cycle`"),
        "book/agents/dsp-graph.md documents the code"
    );

    // Disabling one modulation of the loop breaks it: the graph saves.
    ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_enabled", "index": 1, "enabled": false }] }),
    );
    let saved = ok(&mut world, "editor.dsp_save", json!({}));
    assert!(saved["written"][0]["bytes"].as_u64().is_some_and(|b| b > 0));
    let text = std::fs::read_to_string(&file).expect("saved");

    // An existing file keeps its bytes when a later cyclic edit is refused at save.
    ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_enabled", "index": 1, "enabled": true }] }),
    );
    let e = call(&mut world, "editor.dsp_save", json!({})).expect_err("cyclic again");
    assert_eq!(reason(&e), "dsp_graph_cycle");
    assert_eq!(std::fs::read_to_string(&file).expect("unchanged"), text);
}

/// A meter that follows a bus its own modulation shapes is a legal control-rate loop (spec 130
/// § 4): no cycle issue.
#[test]
fn bus_meter_loops_stay_legal() {
    let (mut world, _root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    let edited = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulator", "name": "loud", "kind": "bus_meter",
              "fields": { "bus": "World", "figure": "peak_db" } },
            { "op": "add_modulation", "target": { "kind": "bus_volume", "bus": "World" },
              "from": "loud", "amount": -0.5 },
        ] }),
    );
    assert_eq!(edited["errors"], json!([]), "{edited}");
}

#[test]
fn every_edit_call_is_one_undo_entry() {
    let (mut world, _root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    ok(&mut world, "editor.dsp_edit", wind_ops());
    ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_view", "view": "free" }] }),
    );
    let doc = |w: &World| {
        w.resource::<DspGraphPanel>()
            .doc()
            .map(|d| d.def.clone())
            .expect("doc")
    };
    assert_eq!(doc(&world).layout.view.as_str(), "free");
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(doc(&world).layout.view.as_str(), "chain");
    assert_eq!(doc(&world).modulators.len(), 2);
    assert!(crate::command::undo_world(&mut world));
    assert!(doc(&world).modulators.is_empty());
    assert!(crate::command::redo_world(&mut world));
    assert_eq!(doc(&world).modulations.len(), 2);
    // Consecutive amount drags coalesce into one entry.
    let depth = world.resource::<UndoStack>().undo_depth();
    for amount in [1.0, 2.0, 3.0] {
        ok(
            &mut world,
            "editor.dsp_edit",
            json!({ "ops": [{ "op": "set_amount", "index": 0, "amount": amount }] }),
        );
    }
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
}

#[test]
fn errors_are_documented_codes() {
    let (mut world, root) = project();
    // No document yet.
    let e = call(&mut world, "editor.dsp_get", json!({})).expect_err("no document");
    assert_eq!(reason(&e), "dsp_no_document");
    let e = call(&mut world, "editor.dsp_open", json!({})).expect_err("no file");
    assert_eq!(reason(&e), "dsp_io_failed");
    let e = call(&mut world, "editor.dsp_new", json!({ "path": "../x.ron" })).expect_err("bad path");
    assert_eq!(reason(&e), "dsp_bad_path");
    let mut none = World::new();
    let e = call(&mut none, "editor.dsp_new", json!({})).expect_err("no project");
    assert_eq!(reason(&e), "dsp_no_project");
    std::fs::write(root.join(DSP_GRAPH_PATH), "(format_version: 9)").expect("newer");
    let e = call(&mut world, "editor.dsp_new", json!({})).expect_err("exists");
    assert_eq!(reason(&e), "dsp_file_exists");
    let e = call(&mut world, "editor.dsp_open", json!({})).expect_err("newer");
    assert_eq!(reason(&e), "dsp_graph_newer_format");
    ok(
        &mut world,
        "editor.dsp_new",
        json!({ "path": "config/other_graph.ron" }),
    );
    let cases = [
        (json!({ "op": "dance" }), "dsp_bad_op"),
        (
            json!({ "op": "add_modulator", "name": "x", "kind": "lfo", "fields": { "rate_hz": 1, "wobble": 2 } }),
            "dsp_bad_op",
        ),
        (
            json!({ "op": "add_modulator", "name": "x", "kind": "lfo", "fields": { "shape": "blob", "rate_hz": 1 } }),
            "dsp_bad_value",
        ),
        (
            json!({ "op": "add_modulator", "name": " ", "kind": "constant" }),
            "dsp_bad_name",
        ),
        (
            json!({ "op": "remove_modulator", "name": "ghost" }),
            "dsp_unknown_modulator",
        ),
        (
            json!({ "op": "add_modulation", "target": { "kind": "reverb_feedback", "bus": "World" },
                    "from": "x", "amount": 1 }),
            "dsp_param_not_live",
        ),
        (
            json!({ "op": "add_modulation", "target": "World", "from": "x", "amount": 1 }),
            "dsp_unknown_target",
        ),
        (
            json!({ "op": "set_amount", "index": 7, "amount": 1 }),
            "dsp_bad_index",
        ),
        (json!({ "op": "set_view", "view": "tree" }), "dsp_bad_value"),
    ];
    for (op, code) in cases {
        let e = call(&mut world, "editor.dsp_edit", json!({ "ops": [op] })).expect_err(code);
        assert_eq!(reason(&e), code, "{e:?}");
        assert!(
            PAGE.contains(&format!("`{code}`")),
            "{code} is documented on the page"
        );
    }
    // All or nothing: a bad second op leaves the first unapplied.
    let e = call(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulator", "name": "ok", "kind": "constant", "fields": { "value": 1 } },
            { "op": "remove_modulator", "name": "ghost" },
        ] }),
    )
    .expect_err("second op fails");
    assert_eq!(reason(&e), "dsp_unknown_modulator");
    let got = ok(&mut world, "editor.dsp_get", json!({}));
    assert_eq!(got["modulators"], json!([]));
    // Unresolved names are compile issues, not edit refusals.
    let edited = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulator", "name": "k", "kind": "constant" },
            { "op": "add_modulation", "target": { "kind": "bus_volume", "bus": "Nowhere" }, "from": "k", "amount": 1 },
        ] }),
    );
    assert_eq!(edited["errors"][0]["code"], json!("dsp_unknown_bus"), "{edited}");
    for code in [
        "dsp_no_document",
        "dsp_io_failed",
        "dsp_bad_path",
        "dsp_no_project",
        "dsp_file_exists",
    ] {
        assert!(
            PAGE.contains(&format!("`{code}`")),
            "{code} is documented on the page"
        );
    }
}

/// Undo restores the document, so `editor.dsp_get` must report that document's hash and
/// errors. The panel draws the same `last_compile` (ADR-10788: the hash is how an agent
/// tells that the open graph is the one the runtime would run).
#[test]
fn undo_restores_the_graph_hash_and_clears_the_cycle() {
    let (mut world, _root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    // pa reads rpm and drives load (which pb reads). One edge, no loop.
    let chain = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulator", "name": "pa", "kind": "patch_param",
              "fields": { "patch": "rover", "parameter": "rpm" } },
            { "op": "add_modulator", "name": "pb", "kind": "patch_param",
              "fields": { "patch": "rover", "parameter": "load" } },
            { "op": "add_modulation",
              "target": { "kind": "patch_parameter", "patch": "rover", "parameter": "load" },
              "from": "pa", "amount": 0.5 },
        ] }),
    );
    assert_eq!(chain["errors"], json!([]), "{chain}");
    let hash = chain["graph_hash"].clone();
    // pb drives rpm, which pa reads: a parameter loop. Save must refuse this document.
    let cyclic = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulation",
              "target": { "kind": "patch_parameter", "patch": "rover", "parameter": "rpm" },
              "from": "pb", "amount": 0.5 },
        ] }),
    );
    assert!(
        cyclic["errors"]
            .as_array()
            .is_some_and(|es| es.iter().any(|e| e["code"] == "dsp_graph_cycle")),
        "{cyclic}"
    );
    assert_ne!(cyclic["graph_hash"], hash);
    assert!(crate::command::undo_world(&mut world), "undo the closing edge");
    let undone = ok(&mut world, "editor.dsp_get", json!({}));
    assert_eq!(
        undone["modulations"].as_array().map(Vec::len),
        Some(1),
        "undo restored the chain, {undone}"
    );
    // The document is the chain again. Its hash and its errors must say so, and they must
    // match a fresh compile of that document.
    let fresh = ok(&mut world, "editor.dsp_compile", json!({}));
    assert_eq!(undone["graph_hash"], hash, "stale hash after undo: {undone}");
    assert_eq!(undone["errors"], json!([]), "stale cycle after undo: {undone}");
    assert_eq!(undone["graph_hash"], fresh["graph_hash"], "{undone} vs {fresh}");
    assert_eq!(undone["errors"], fresh["errors"]);
}

/// `editor.dsp_edit` validates against the names read at open or new. A patch file that
/// disappears after that must show up in the edit's errors the same way `editor.dsp_compile`
/// (and therefore save) sees it. Spec 130 § 9: targets resolve against the project now.
#[test]
fn edit_errors_match_compile_after_a_patch_file_disappears() {
    let (mut world, root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    std::fs::remove_file(root.join("assets/audio/rover.audiopatch.ron")).expect("remove patch");
    let edited = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulator", "name": "pa", "kind": "patch_param",
              "fields": { "patch": "rover", "parameter": "rpm" } },
        ] }),
    );
    let compiled = ok(&mut world, "editor.dsp_compile", json!({}));
    assert_eq!(compiled["ok"], json!(false), "the patch file is gone: {compiled}");
    assert!(
        compiled["errors"]
            .as_array()
            .is_some_and(|es| es.iter().any(|e| e["code"] == "dsp_unknown_patch")),
        "{compiled}"
    );
    assert_eq!(
        edited["errors"], compiled["errors"],
        "edit and compile disagree; save follows compile"
    );
}

/// A `random` seed is a u64 (spec 130 § 2.3). A negative number, a fraction or a string is
/// not stored as seed 0.
#[test]
fn a_random_seed_that_is_not_a_u64_is_refused() {
    let mut missed = Vec::new();
    for (label, seed) in [
        ("negative", json!(-1)),
        ("fraction", json!(1.5)),
        ("text", json!("9")),
    ] {
        let (mut world, _root) = project();
        ok(&mut world, "editor.dsp_new", json!({}));
        let params = json!({ "ops": [
            { "op": "add_modulator", "name": "n", "kind": "random",
              "fields": { "rate_hz": 1.0, "seed": seed } },
        ] });
        match call(&mut world, "editor.dsp_edit", params) {
            Err(e) if reason(&e) == "dsp_bad_value" => {}
            Err(e) => missed.push(format!("{label}: {e:?}")),
            Ok(v) => missed.push(format!("{label}: accepted {}", v["modulators"])),
        }
    }
    assert!(missed.is_empty(), "{missed:?}");
}

#[test]
fn edit_resolves_a_patch_added_after_open_and_undo_redo_refresh_the_panel() {
    let (mut world, root) = project();
    let path = root.join("assets/audio/rover.audiopatch.ron");
    std::fs::remove_file(&path).expect("remove patch");
    ok(&mut world, "editor.dsp_new", json!({}));
    let missing = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
        { "op": "add_modulator", "name": "pa", "kind": "patch_param",
          "fields": { "patch": "rover", "parameter": "rpm" } }
    ] }),
    );
    assert!(missing["errors"].as_array().is_some_and(|es| !es.is_empty()));
    let staging = path.with_extension("tmp");
    std::fs::write(&staging, PATCH).expect("stage patch");
    std::fs::rename(staging, &path).expect("install patch atomically");
    let edited = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
        { "op": "set_tick_hz", "tick_hz": 30 }
    ] }),
    );
    assert_eq!(edited["errors"], json!([]));
    let compiled = ok(&mut world, "editor.dsp_compile", json!({}));
    assert_eq!(edited["graph_hash"], compiled["graph_hash"]);
    assert!(crate::command::undo_world(&mut world));
    let undone = ok(&mut world, "editor.dsp_get", json!({}));
    assert_eq!(undone["errors"], json!([]));
    assert_eq!(undone["tick_hz"], 60);
    assert_ne!(undone["graph_hash"], edited["graph_hash"]);
    let panel = world
        .resource::<DspGraphPanel>()
        .last_compile()
        .expect("panel compile");
    assert_eq!(json!(panel.report.graph_hash), undone["graph_hash"]);
    assert!(crate::command::redo_world(&mut world));
    let redone = ok(&mut world, "editor.dsp_get", json!({}));
    assert_eq!(redone["graph_hash"], edited["graph_hash"]);
    assert_eq!(redone["errors"], edited["errors"]);
    std::fs::remove_file(&path).expect("remove patch again");
    assert!(crate::command::undo_world(&mut world));
    let undone = ok(&mut world, "editor.dsp_get", json!({}));
    assert!(
        undone["errors"]
            .as_array()
            .is_some_and(|es| es.iter().any(|e| e["code"] == "dsp_unknown_patch"))
    );
    let panel = world
        .resource::<DspGraphPanel>()
        .last_compile()
        .expect("panel compile");
    assert!(!panel.report.ok());
    assert_eq!(json!(panel.report.graph_hash), undone["graph_hash"]);
}

#[test]
fn random_seed_default_boundaries_and_failed_batch_are_lossless() {
    let (mut world, _root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    for (i, fields, expected) in [
        (0, json!({ "rate_hz": 1.0 }), 0),
        (1, json!({ "rate_hz": 1.0, "seed": 0 }), 0),
        (2, json!({ "rate_hz": 1.0, "seed": u64::MAX }), u64::MAX),
    ] {
        let result = ok(
            &mut world,
            "editor.dsp_edit",
            json!({ "ops": [
            { "op": "add_modulator", "name": format!("n{i}"), "kind": "random", "fields": fields }
        ] }),
        );
        assert_eq!(result["modulators"][i]["fields"]["seed"], json!(expected));
    }
    let before = ok(&mut world, "editor.dsp_get", json!({}));
    for seed in [
        Value::Null,
        json!(true),
        json!([]),
        json!({}),
        json!(1.0),
        json!(18446744073709551616.0),
    ] {
        let error = call(
            &mut world,
            "editor.dsp_edit",
            json!({ "ops": [
            { "op": "set_tick_hz", "tick_hz": 30 },
            { "op": "set_modulator", "name": "n0", "kind": "random",
              "fields": { "rate_hz": 1.0, "seed": seed } }
        ] }),
        )
        .expect_err("present non-u64 seed");
        assert_eq!(reason(&error), "dsp_bad_value");
        assert_eq!(
            ok(&mut world, "editor.dsp_get", json!({})),
            before,
            "failed batch changes nothing, including history"
        );
    }
}

#[test]
fn undo_refresh_failure_clears_stale_compile_and_redo_recovers() {
    let (mut world, root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    let edited = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
        { "op": "set_tick_hz", "tick_hz": 30 }
    ] }),
    );
    world.remove_resource::<crate::agent_ext::EditorProject>();
    assert!(crate::command::undo_world(&mut world));
    let panel = world.resource::<DspGraphPanel>();
    assert_eq!(panel.doc().expect("restored document").def.tick_hz, 60);
    assert!(
        panel.last_compile().is_none(),
        "never display the replaced snapshot's compile"
    );
    assert_eq!(
        panel.last_error.as_ref().expect("refresh error").code,
        "dsp_no_project"
    );
    let undone = ok(&mut world, "editor.dsp_get", json!({}));
    assert!(undone["graph_hash"].is_null());
    world.insert_resource(crate::agent_ext::EditorProject { root: Some(root) });
    assert!(crate::command::redo_world(&mut world));
    let redone = ok(&mut world, "editor.dsp_get", json!({}));
    assert_eq!(redone["graph_hash"], edited["graph_hash"]);
    assert_eq!(redone["errors"], json!([]));
    assert!(world.resource::<DspGraphPanel>().last_error.is_none());
}

#[test]
fn no_op_edit_refreshes_current_names_once_without_an_undo_entry() {
    let (mut world, root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    let edited = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
        { "op": "add_modulator", "name": "pa", "kind": "patch_param",
          "fields": { "patch": "rover", "parameter": "rpm" } }
    ] }),
    );
    let compiles = world.resource::<DspGraphPanel>().compiles();
    std::fs::remove_file(root.join("assets/audio/rover.audiopatch.ron")).expect("remove patch");
    let refreshed = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
        { "op": "set_tick_hz", "tick_hz": 60 }
    ] }),
    );
    assert_eq!(refreshed["changed"], false);
    assert_eq!(refreshed["undo_depth"], edited["undo_depth"]);
    assert_eq!(refreshed["graph_hash"], edited["graph_hash"]);
    assert!(
        refreshed["errors"]
            .as_array()
            .is_some_and(|es| es.iter().any(|e| e["code"] == "dsp_unknown_patch"))
    );
    assert_eq!(
        world.resource::<DspGraphPanel>().compiles(),
        compiles + 1,
        "one compile per edit, including no-op edits"
    );
}

/// A no-op edit refreshes the compile (ADR-10857). When that refresh cannot run, the
/// panel and `editor.dsp_get` must not keep the previous compile: undo clears
/// `last_compile` and records `last_error` for the same `dsp_no_project` failure.
/// The document and its undo history stay put, because the ops changed nothing.
#[test]
fn no_op_edit_refresh_failure_clears_the_stale_compile() {
    let (mut world, _root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    let edited = ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "set_tick_hz", "tick_hz": 30 }
        ] }),
    );
    let hash = edited["graph_hash"].clone();
    assert!(hash.is_string(), "the edit compiled: {edited}");
    let depth = edited["undo_depth"].clone();
    world.remove_resource::<crate::agent_ext::EditorProject>();
    let error = call(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "set_tick_hz", "tick_hz": 30 }
        ] }),
    )
    .expect_err("no-op refresh cannot run without a project");
    assert_eq!(reason(&error), "dsp_no_project");
    let panel = world.resource::<DspGraphPanel>();
    assert_eq!(
        panel.doc().expect("document still open").def.tick_hz,
        30,
        "a no-op must not change the document"
    );
    assert!(
        panel.last_compile().is_none(),
        "stale compile of {hash} is still what the panel draws"
    );
    assert_eq!(
        panel.last_error.as_ref().expect("refresh error").code,
        "dsp_no_project"
    );
    let got = ok(&mut world, "editor.dsp_get", json!({}));
    assert!(
        got["graph_hash"].is_null(),
        "dsp_get still advertises the pre-failure compile: {got}"
    );
    assert_eq!(got["tick_hz"], json!(30));
    assert_eq!(got["undo_depth"], depth, "a no-op pushes no undo entry");
}

// ------------------------------------------------------------------------------------ panel

fn key(k: egui::Key) -> egui::Event {
    egui::Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 900.0),
        )),
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| super::dsp_graph_panel(ui, world));
    output.textures_delta.clear();
}

fn controls(world: &World) -> Vec<(String, egui::Id)> {
    world.resource::<DspGraphPanel>().ui.controls.clone()
}

fn focused(ctx: &egui::Context) -> Option<egui::Id> {
    ctx.memory(|m| m.focused())
}

/// Presses Tab until the control `name` has focus (at most `limit` presses).
fn tab_to(ctx: &egui::Context, world: &mut World, name: &str, limit: usize) {
    for _ in 0..limit {
        let id = controls(world).iter().find(|(n, _)| n == name).map(|(_, id)| *id);
        if id.is_some() && focused(ctx) == id {
            return;
        }
        frame(ctx, world, vec![key(egui::Key::Tab)]);
    }
    panic!("Tab never reached {name}");
}

/// Acceptance: keyboard operation for every new control. Tab reaches every control
/// the panel draws, Enter presses a button, Space toggles a check box and typed text lands in a
/// field.
#[test]
fn dsp_panel_keyboard_reaches_and_operates_every_control() {
    let (mut world, _root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    ok(&mut world, "editor.dsp_edit", wind_ops());
    ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "add_modulator", "name": "noise", "kind": "random",
                          "fields": { "rate_hz": 2.0, "seed": 7 } },
                        { "op": "add_modulator", "name": "k", "kind": "constant", "fields": { "value": 0.5 } }] }),
    );
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, Vec::new());
    frame(&ctx, &mut world, Vec::new());
    let all = controls(&world);
    for name in [
        "path",
        "open",
        "new",
        "compile",
        "save",
        "view.chain",
        "view.free",
        "tick_hz",
        "mod0.shape",
        "mod0.rate",
        "mod0.phase",
        "mod0.remove",
        "mod2.rate",
        "mod2.seed",
        "mod3.value",
        "add_mod.kind",
        "add_mod.name",
        "add_mod",
        "modulation0.enabled",
        "modulation0.amount",
        "modulation0.clear_curve",
        "modulation0.remove",
        "add_modulation.kind",
        "add_modulation.a",
        "add_modulation.from",
        "add_modulation.amount",
        "add_modulation",
        "note.text",
        "note.add",
    ] {
        assert!(all.iter().any(|(n, _)| n == name), "the panel draws {name}");
    }
    // Tab walks every control.
    let mut seen = std::collections::HashSet::new();
    for _ in 0..(all.len() * 3) {
        frame(&ctx, &mut world, vec![key(egui::Key::Tab)]);
        if let Some(id) = focused(&ctx) {
            seen.insert(id);
        }
    }
    let ids = controls(&world);
    let missed: Vec<&str> = ids
        .iter()
        .filter(|(_, id)| !seen.contains(id))
        .map(|(n, _)| n.as_str())
        .collect();
    assert!(missed.is_empty(), "Tab never reached: {missed:?}");

    // Enter presses Compile.
    let before = world.resource::<DspGraphPanel>().compiles();
    tab_to(&ctx, &mut world, "compile", ids.len() * 2);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    assert!(
        world.resource::<DspGraphPanel>().compiles() > before,
        "Enter ran Compile"
    );

    // Space toggles the first modulation's check box.
    tab_to(&ctx, &mut world, "modulation0.enabled", ids.len() * 2);
    frame(&ctx, &mut world, vec![key(egui::Key::Space)]);
    frame(&ctx, &mut world, Vec::new());
    let enabled = world
        .resource::<DspGraphPanel>()
        .doc()
        .map(|d| d.def.modulations[0].enabled);
    assert_eq!(enabled, Some(false), "Space toggled the modulation off");

    // Typed text and Enter add a note.
    let notes = |w: &World| {
        w.resource::<DspGraphPanel>()
            .doc()
            .map_or(0, |d| d.def.layout.notes.len())
    };
    let before = notes(&world);
    tab_to(&ctx, &mut world, "note.text", ids.len() * 2);
    frame(&ctx, &mut world, vec![egui::Event::Text("calm".into())]);
    tab_to(&ctx, &mut world, "note.add", 4);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    assert_eq!(notes(&world), before + 1, "the note was added from the keyboard");
    let last = world
        .resource::<DspGraphPanel>()
        .doc()
        .and_then(|d| d.def.layout.notes.last().map(|(_, t)| t.clone()));
    assert_eq!(last.as_deref(), Some("calm"));

    // Enter on Write targets saves (the graph is valid).
    tab_to(&ctx, &mut world, "save", ids.len() * 2);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    let dirty = world.resource::<DspGraphPanel>().doc().map(super::DspDoc::dirty);
    assert_eq!(dirty, Some(false), "Enter on Write targets saved the graph");
}

#[test]
fn the_panel_draws_headless_without_a_document() {
    let mut world = World::new();
    let shapes = crate::data_panels::test_ui::draw_frames(&mut world, 2, super::dsp_graph_panel);
    assert!(!shapes.is_empty());
    assert!(world.resource::<DspGraphPanel>().doc().is_none());
}

fn canvas_call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match regia_agent::call_local(world, method, params, Some("dsp-canvas-test")) {
        regia_agent::LocalReply::Done(result) => result,
        regia_agent::LocalReply::Pending(_) => panic!("{method} must answer synchronously"),
    }
}

fn canvas_project() -> (World, PathBuf) {
    let (mut world, root) = project();
    world.init_resource::<regia_app::Time>();
    crate::agent_ext::install(&mut world);
    (world, root)
}

/// The Content Browser double-click path. The audio route does not read the open level.
fn open_patch_from_browser(world: &mut World, root: &std::path::Path, rel: &str) -> Option<String> {
    let mut state = crate::content::ContentBrowserState {
        project_root: Some(root.to_path_buf()),
        ..crate::content::ContentBrowserState::default()
    };
    let mut level = crate::level_io::OpenLevel {
        id: regia_scene::prelude::LevelId(regia_core::id::Guid::new_random()),
        path: None,
    };
    crate::asset_open::open_from_browser(world, &mut state, &mut level, rel)
}

fn patch_version_on_disk(path: &std::path::Path) -> u32 {
    let text = std::fs::read_to_string(path).expect("read patch");
    regia_core::version::peek_ron_version(&text).expect("patch version")
}

fn has_control(world: &World, name: &str) -> bool {
    controls(world).iter().any(|(control, _)| control == name)
}

#[test]
fn dsp_canvas_mixer_tracks_the_document_and_shared_mixer_undo() {
    let (mut world, root) = canvas_project();
    ok(&mut world, "editor.dsp_new", json!({}));
    ok(&mut world, "editor.dsp_edit", wind_ops());

    let read = |world: &mut World| canvas_call(world, "editor.dsp_canvas", json!({})).expect("mixer canvas");
    let chain = read(&mut world);
    let extension = world.resource::<regia_agent::extension::AgentExtension>();
    assert_eq!(
        extension.param_shape("editor.dsp_canvas", "view"),
        Some(&json!({ "type": "string", "enum": ["mixer", "patch"] })),
    );
    assert!(regia_agent::guide_mentions("editor.dsp_canvas"));
    assert!(
        regia_agent::toolsets::memberships("editor.dsp_canvas")
            .iter()
            .any(|group| group == "audio")
    );
    assert_eq!(chain["view"], "chain");
    let nodes = chain["nodes"].as_array().expect("nodes");
    let ambience = nodes.iter().find(|n| n["key"] == "bus:Ambience").expect("bus");
    assert_eq!(ambience["effects"].as_array().map(Vec::len), Some(1));
    assert!(ambience["meter"]["peak_db"].is_number());
    let wind = nodes.iter().find(|n| n["key"] == "mod:wind").expect("modulator");
    assert_eq!(wind["at"], json!({ "x": -260.0, "y": 90.0 }));
    let wires = chain["wires"].as_array().expect("wires");
    assert!(
        wires
            .iter()
            .any(|w| w["kind"] == "send" && w["to"] == "send:Reverb")
    );
    assert!(wires.iter().any(|w| w["kind"] == "modulation"
        && w["index"] == 0
        && w["from"] == "mod:wind"
        && w["to"] == "bus:Ambience"
        && w["curve"][1][0] == 1.0));

    ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_view", "view": "free" }] }),
    );
    let free = read(&mut world);
    assert_eq!(free["view"], "free");
    let nodes = free["nodes"].as_array().expect("nodes");
    assert!(
        nodes
            .iter()
            .any(|n| n["kind"] == "effect" && n["bus"] == "Ambience" && n["slot"] == 0)
    );
    assert!(free["wires"].as_array().expect("wires").iter().any(|w| {
        w["kind"] == "send"
            && w["from"] == "effect:bus:Ambience:0"
            && w["to"] == "send:Reverb"
            && w["bus"] == "Ambience"
            && w["tap"] == "post_fader"
    }));
    let before = world.resource::<UndoStack>().undo_depth();
    canvas_call(
        &mut world,
        "editor.audio_mixer_set",
        json!({ "bus": "Ambience", "volume_db": -9.0 }),
    )
    .expect("set fader");
    let updated = read(&mut world);
    assert!(
        updated["nodes"]
            .as_array()
            .expect("nodes")
            .iter()
            .any(|n| n["key"] == "bus:Ambience" && n["volume_db"] == -9.0)
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), before + 1);
    canvas_call(&mut world, "editor.undo", json!({})).expect("undo fader");
    assert_eq!(read(&mut world), free);
    assert!(!root.join(DSP_GRAPH_PATH).exists());

    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        buses: BusLayout::parse(LAYOUT).expect("layout"),
        ..AudioSettings::default()
    });
    let clip = regia_audio::SoundClip::new(
        (0_u32..9_600)
            .map(|frame| if frame.is_multiple_of(2) { 0.5 } else { -0.5 })
            .collect::<Vec<_>>(),
        48_000,
    )
    .expect("clip");
    audio.play(&clip).expect("play");
    audio.drain();
    audio.render_offline(9_600).expect("render meter hops");
    world.insert_resource(audio);
    let mixer = canvas_call(&mut world, "editor.audio_mixer_get", json!({})).expect("mixer taps");
    let meter = &mixer["buses"][0]["meter"];
    assert!(meter["peak_db"].as_f64().expect("peak") > -100.0);
    let graph = read(&mut world);
    let master = graph["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|n| n["key"] == "bus:Master")
        .expect("master");
    assert_eq!(master["meter"], *meter);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

#[test]
fn dsp_canvas_open_asset_projects_patch_curve_and_preserves_bytes() {
    let (mut world, root) = canvas_project();
    let path = "assets/audio/rover.audiopatch.ron";
    let curve_patch = PATCH.replace(
        "sound: Some(\"audio/motor.ogg\")",
        "sound: Some(\"audio/motor.ogg\"), volume_curves: [(parameter: \"rpm\", points: [(0.0, -12.0), (1.0, 0.0)])]",
    );
    crate::atomic_write::write_atomic(&root.join(path), curve_patch.as_bytes()).expect("write fixture");
    canvas_call(&mut world, "editor.open_asset", json!({ "path": path })).expect("open asset");
    let state =
        canvas_call(&mut world, "editor.dsp_canvas", json!({ "view": "patch" })).expect("patch canvas");
    assert_eq!(state["path"], path);
    assert_eq!(state["version"], 2);
    let nodes = state["nodes"].as_array().expect("nodes");
    assert!(
        nodes
            .iter()
            .any(|n| n["kind"] == "patch_parameter" && n["name"] == "rpm")
    );
    assert!(
        nodes
            .iter()
            .any(|n| n["kind"] == "patch_output" && n["bus"] == "World")
    );
    let wires = state["wires"].as_array().expect("wires");
    assert!(wires.iter().any(|w| w["kind"] == "patch_curve"
        && w["curve_kind"] == "volume"
        && w["points"] == json!([[0.0, -12.0], [1.0, 0.0]])));
    assert!(wires.iter().any(|w| w["kind"] == "patch_output"));
    assert_eq!(
        std::fs::read_to_string(root.join(path)).expect("read patch"),
        curve_patch
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);

    let future = curve_patch.replace("version: 2", "version: 900");
    crate::atomic_write::write_atomic(&root.join(path), future.as_bytes()).expect("write future fixture");
    assert_eq!(
        canvas_call(&mut world, "editor.dsp_canvas", json!({ "view": "patch" })).expect("cached"),
        state,
    );
    canvas_call(&mut world, "editor.open_asset", json!({ "path": path })).expect("open future");
    let newer = canvas_call(&mut world, "editor.dsp_canvas", json!({ "view": "patch" })).expect("future");
    assert_eq!(newer["version"], 900);
    assert_eq!(newer["available"], false);
    assert_eq!(newer["nodes"], json!([]));
    assert_eq!(newer["wires"], json!([]));
    assert_eq!(
        std::fs::read_to_string(root.join(path)).expect("read future"),
        future
    );
    std::fs::remove_dir_all(root).expect("remove fixture");
}

#[test]
fn dsp_canvas_move_effect_between_buses_is_one_mixer_undo_step() {
    let (mut world, root) = canvas_project();
    let edit = |world: &mut World, params| canvas_call(world, "editor.audio_mixer_chain", params);
    let bypassed = edit(
        &mut world,
        json!({ "op": "bypass", "bus": "Ambience", "index": 0 }),
    )
    .expect("bypass source effect");
    let effect = bypassed["buses"][2]["effects"][0].clone();
    assert_eq!(effect["bypassed"], true);
    assert_eq!(effect["params"]["cutoff_hz"], 4000.0);
    let refuse = edit(
        &mut world,
        json!({ "op": "move", "bus": "Ambience", "index": 0, "to_bus": "World", "to": 1 }),
    );
    assert_eq!(
        reason(&refuse.expect_err("invalid destination slot")),
        "audio_mixer_bad_index"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    let unchanged = canvas_call(&mut world, "editor.audio_mixer_get", json!({})).expect("mixer state");
    assert_eq!(unchanged["buses"], bypassed["buses"]);

    let moved = edit(
        &mut world,
        json!({ "op": "move", "bus": "Ambience", "index": 0, "to_bus": "World", "to": 0 }),
    )
    .expect("move into the destination chain");
    assert_eq!(moved["undo_depth"], 2);
    assert_eq!(moved["buses"][1]["effects"], json!([effect]));
    assert_eq!(moved["buses"][2]["effects"], json!([]));
    assert_eq!(
        canvas_call(&mut world, "editor.undo", json!({})).expect("undo")["undone"],
        true
    );
    let undone = canvas_call(&mut world, "editor.audio_mixer_get", json!({})).expect("mixer state");
    assert_eq!(undone["buses"], bypassed["buses"]);
    assert_eq!(
        canvas_call(&mut world, "editor.redo", json!({})).expect("redo")["redone"],
        true
    );
    let redone = canvas_call(&mut world, "editor.audio_mixer_get", json!({})).expect("mixer state");
    assert_eq!(redone["buses"], moved["buses"]);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

#[test]
fn dsp_canvas_curve_edits_coalesce_and_undo_to_the_original_points() {
    let (mut world, root) = canvas_project();
    ok(&mut world, "editor.dsp_new", json!({}));
    let original = ok(&mut world, "editor.dsp_edit", wind_ops());
    let last = json!([[-1.0, 0.0], [1.0, 2.0]]);
    for points in [json!([[-1.0, 0.0], [1.0, 1.5]]), last.clone()] {
        ok(
            &mut world,
            "editor.dsp_edit",
            json!({ "ops": [{ "op": "set_curve", "index": 0, "points": points }] }),
        );
    }
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);
    canvas_call(&mut world, "editor.undo", json!({})).expect("undo");
    let undone = ok(&mut world, "editor.dsp_get", json!({}));
    assert_eq!(
        undone["modulations"][0]["curve"],
        original["modulations"][0]["curve"]
    );
    canvas_call(&mut world, "editor.redo", json!({})).expect("redo");
    let redone = ok(&mut world, "editor.dsp_get", json!({}));
    assert_eq!(redone["modulations"][0]["curve"], last);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

#[test]
fn opening_an_audio_patch_focuses_the_dsp_graph_and_names_its_canvas() {
    let (mut world, root) = canvas_project();
    let rel = "assets/audio/rover.audiopatch.ron";
    let full = root.join(rel);
    let before = std::fs::read(&full).expect("read");
    let opened = canvas_call(&mut world, "editor.open_asset", json!({ "path": rel })).expect("open");
    assert_eq!(opened["panel"], json!("DSP Graph"));
    let requests = world.resource::<crate::editor_layout::LayoutRequests>();
    assert!(
        requests.pending.iter().any(|request| {
            matches!(
                request,
                crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::DspGraph)
            )
        }),
        "opening a patch queues the DSP Graph dock"
    );
    let ctx = egui::Context::default();
    let update = crate::canvas_keys::test_input::frame(&ctx, [1400.0, 900.0], Vec::new(), |ui| {
        super::dsp_graph_panel(ui, &mut world);
    });
    let labels = crate::canvas_keys::test_input::labels_of(&update, egui::accesskit::Role::Canvas);
    assert!(
        labels.iter().any(|label| label.contains("Audio patch canvas")),
        "canvas name missing: {labels:?}"
    );
    let state = canvas_call(&mut world, "editor.audio_patch_state", json!({})).expect("state");
    assert_eq!(state["version"], json!(2));
    assert_eq!(state["migrated"], json!(false));
    assert_eq!(state["wrote"], json!(false));
    assert_eq!(std::fs::read(&full).expect("after"), before);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

/// A Content Browser double-click opens the DSP Graph. An older patch shows Upgrade patch;
/// activating it writes the current serializer as one global undo entry, and a parameter edit
/// then saves. A current file has no upgrade control and still saves. A newer body is left alone.
#[test]
fn content_browser_double_click_upgrades_and_saves_an_audio_patch() {
    let (mut world, root) = canvas_project();
    let rel = "assets/audio/rover.audiopatch.ron";
    let full = root.join(rel);
    let before = std::fs::read(&full).expect("read");
    let toast = open_patch_from_browser(&mut world, &root, rel);
    assert_eq!(toast, None, "double-click opens the patch");
    let requests = world.resource::<crate::editor_layout::LayoutRequests>();
    assert!(
        requests.pending.iter().any(|request| {
            matches!(
                request,
                crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::DspGraph)
            )
        }),
        "double-click queues the DSP Graph dock"
    );
    let state = canvas_call(&mut world, "editor.audio_patch_state", json!({})).expect("state");
    assert_eq!(state["path"], json!(rel));
    assert_eq!(state["version"], json!(2));
    assert_eq!(state["wrote"], json!(false));
    assert_eq!(std::fs::read(&full).expect("open does not write"), before);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);

    let ctx = egui::Context::default();
    frame(&ctx, &mut world, Vec::new());
    frame(&ctx, &mut world, Vec::new());
    let names = controls(&world);
    assert!(
        has_control(&world, "canvas.node.param:0"),
        "the opened patch draws its parameter: {names:?}"
    );
    assert!(
        has_control(&world, "canvas.patch.upgrade"),
        "an older patch needs Upgrade patch before the panel can save: {names:?}"
    );
    let update = crate::canvas_keys::test_input::frame(&ctx, [1400.0, 900.0], Vec::new(), |ui| {
        super::dsp_graph_panel(ui, &mut world);
    });
    let labels = crate::canvas_keys::test_input::labels_of(&update, egui::accesskit::Role::Button);
    assert!(
        labels.iter().any(|label| label == "Upgrade patch"),
        "Upgrade patch is the button name: {labels:?}"
    );

    let limit = controls(&world).len() * 2;
    tab_to(&ctx, &mut world, "canvas.patch.upgrade", limit);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    assert_eq!(patch_version_on_disk(&full), regia_audio::PATCH_VERSION);
    assert_ne!(std::fs::read(&full).expect("upgraded"), before);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    assert!(
        !has_control(&world, "canvas.patch.upgrade"),
        "a current serializer no longer offers upgrade"
    );
    let upgraded = std::fs::read(&full).expect("upgraded bytes");

    let limit = controls(&world).len() * 2;
    tab_to(&ctx, &mut world, "canvas.node.param:0", limit);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    assert!(
        has_control(&world, "canvas.param.0.max"),
        "selecting the parameter shows its max control: {:?}",
        controls(&world)
    );
    let edited = canvas_call(
        &mut world,
        "editor.audio_patch_edit",
        json!({ "ops": [{ "op": "set_parameter", "index": 0, "max": 2.0 }] }),
    )
    .expect("parameter edit saves after upgrade");
    assert_eq!(edited["wrote"], json!(true));
    assert_eq!(edited["version"], json!(regia_audio::PATCH_VERSION));
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);
    let saved = regia_audio::AudioPatchDef::from_ron(&std::fs::read_to_string(&full).expect("saved text"))
        .expect("saved patch");
    assert_eq!(saved.parameters[0].max, 2.0);
    canvas_call(&mut world, "editor.undo", json!({})).expect("undo parameter");
    assert_eq!(std::fs::read(&full).expect("parameter undone"), upgraded);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    canvas_call(&mut world, "editor.undo", json!({})).expect("undo upgrade");
    assert_eq!(std::fs::read(&full).expect("upgrade undone"), before);
    assert_eq!(patch_version_on_disk(&full), 2);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);

    let current = regia_audio::AudioPatchDef::from_ron(PATCH)
        .expect("v2 loads")
        .to_ron()
        .expect("current serializer");
    assert!(
        current.contains(&format!("version: {}", regia_audio::PATCH_VERSION)),
        "the current serializer stamps its version: {current}"
    );
    let rel_now = "assets/audio/current.audiopatch.ron";
    let full_now = root.join(rel_now);
    std::fs::write(&full_now, &current).expect("write current");
    let now_bytes = std::fs::read(&full_now).expect("current bytes");
    assert_eq!(open_patch_from_browser(&mut world, &root, rel_now), None);
    frame(&ctx, &mut world, Vec::new());
    frame(&ctx, &mut world, Vec::new());
    assert!(
        !has_control(&world, "canvas.patch.upgrade"),
        "a current patch does not offer upgrade: {:?}",
        controls(&world)
    );
    let limit = controls(&world).len() * 2;
    tab_to(&ctx, &mut world, "canvas.node.param:0", limit);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    assert!(has_control(&world, "canvas.param.0.max"));
    canvas_call(
        &mut world,
        "editor.audio_patch_edit",
        json!({ "ops": [{ "op": "set_parameter", "index": 0, "max": 4.0 }] }),
    )
    .expect("current patch saves without upgrade");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    let raised =
        regia_audio::AudioPatchDef::from_ron(&std::fs::read_to_string(&full_now).expect("raised text"))
            .expect("raised patch");
    assert_eq!(raised.parameters[0].max, 4.0);
    canvas_call(&mut world, "editor.undo", json!({})).expect("undo current edit");
    assert_eq!(std::fs::read(&full_now).expect("current restored"), now_bytes);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);

    let future = current.replacen(
        &format!("version: {}", regia_audio::PATCH_VERSION),
        "version: 900",
        1,
    );
    assert_ne!(future, current);
    let rel_future = "assets/audio/future.audiopatch.ron";
    let full_future = root.join(rel_future);
    std::fs::write(&full_future, &future).expect("write future");
    let future_bytes = std::fs::read(&full_future).expect("future bytes");
    assert_eq!(open_patch_from_browser(&mut world, &root, rel_future), None);
    frame(&ctx, &mut world, Vec::new());
    frame(&ctx, &mut world, Vec::new());
    assert!(
        !has_control(&world, "canvas.patch.upgrade"),
        "a newer body is not upgraded from the dock"
    );
    assert_eq!(
        std::fs::read(&full_future).expect("future untouched"),
        future_bytes
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

#[test]
fn dsp_canvas_keyboard_frames_a_node_and_keeps_view_state_off_the_document() {
    let (mut world, root) = canvas_project();
    ok(&mut world, "editor.dsp_new", json!({}));
    ok(&mut world, "editor.dsp_edit", wind_ops());
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, Vec::new());
    frame(&ctx, &mut world, Vec::new());
    let names = controls(&world);
    assert!(
        names.iter().any(|(name, _)| name == "canvas.node.bus:Master"),
        "the mixer canvas draws a Master button: {names:?}"
    );
    assert!(names.iter().any(|(name, _)| name == "canvas.mixer.zoom_in"));
    let depth = world.resource::<UndoStack>().undo_depth();
    let before = world.resource::<DspGraphPanel>().doc().expect("doc").def.clone();
    let origin = world
        .resource::<super::view::DspCanvasView>()
        .node_pos("bus:Master");
    tab_to(&ctx, &mut world, "canvas.node.bus:Master", names.len() * 3);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    assert_eq!(
        world.resource::<super::view::DspCanvasView>().last_framed(),
        Some("bus:Master")
    );
    world.insert_resource(crate::editor_prefs::EditorPreferences::default());
    world
        .resource_mut::<crate::editor_prefs::EditorPreferences>()
        .set("appearance.ui_scale", &crate::editor_prefs::PrefValue::Float(2.0))
        .expect("ui scale");
    frame(&ctx, &mut world, Vec::new());
    assert_eq!(world.resource::<super::view::DspCanvasView>().meter_px(), 16.0);
    {
        let mut view = world.resource_mut::<super::view::DspCanvasView>();
        view.nudge_pan(24.0, -8.0);
        view.push_reroute("bus:Master", "bus:World");
    }
    frame(&ctx, &mut world, Vec::new());
    let moved = world
        .resource::<super::view::DspCanvasView>()
        .node_pos("bus:Master");
    assert_ne!(moved, origin);
    assert_eq!(world.resource::<super::view::DspCanvasView>().reroute_count(), 1);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    assert_eq!(world.resource::<DspGraphPanel>().doc().expect("doc").def, before);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

/// A position or parameter drag keeps the document, the undo stack and the patch file still
/// until the field loses focus. The commit is one edit.
#[test]
fn dsp_canvas_drag_commits_when_the_gesture_ends() {
    let (mut world, root) = canvas_project();
    ok(&mut world, "editor.dsp_new", json!({}));
    ok(&mut world, "editor.dsp_edit", wind_ops());
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, Vec::new());
    frame(&ctx, &mut world, Vec::new());
    let names = controls(&world);
    tab_to(&ctx, &mut world, "canvas.node.bus:Master", names.len() * 3);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    let names = controls(&world);
    assert!(
        names.iter().any(|(name, _)| name == "canvas.move.bus:Master.x"),
        "selecting Master draws its position fields: {names:?}"
    );
    let depth = world.resource::<UndoStack>().undo_depth();
    let compiles = world.resource::<DspGraphPanel>().compiles();
    let before = world
        .resource::<DspGraphPanel>()
        .doc()
        .expect("doc")
        .def
        .layout
        .nodes
        .get("bus:Master")
        .copied();
    tab_to(&ctx, &mut world, "canvas.move.bus:Master.x", names.len() * 3);
    frame(&ctx, &mut world, vec![key(egui::Key::ArrowUp)]);
    let mid = world
        .resource::<DspGraphPanel>()
        .doc()
        .expect("doc")
        .def
        .layout
        .nodes
        .get("bus:Master")
        .copied();
    assert_eq!(mid, before, "the document stays put while the drag is active");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    assert_eq!(world.resource::<DspGraphPanel>().compiles(), compiles);
    frame(&ctx, &mut world, vec![key(egui::Key::Tab)]);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    let after = world
        .resource::<DspGraphPanel>()
        .doc()
        .expect("doc")
        .def
        .layout
        .nodes
        .get("bus:Master")
        .copied();
    assert_ne!(after, before, "losing focus commits one node move");
    assert!(world.resource::<DspGraphPanel>().compiles() > compiles);

    let rel = "assets/audio/rover.audiopatch.ron";
    let patch = root.join(rel);
    let bytes = std::fs::read(&patch).expect("patch");
    canvas_call(&mut world, "editor.open_asset", json!({ "path": rel })).expect("open patch");
    frame(&ctx, &mut world, Vec::new());
    frame(&ctx, &mut world, Vec::new());
    let names = controls(&world);
    tab_to(&ctx, &mut world, "canvas.node.param:0", names.len() * 3);
    frame(&ctx, &mut world, vec![key(egui::Key::Enter)]);
    frame(&ctx, &mut world, Vec::new());
    let names = controls(&world);
    assert!(
        names.iter().any(|(name, _)| name == "canvas.param.0.max"),
        "selecting the parameter draws its max field: {names:?}"
    );
    let depth = world.resource::<UndoStack>().undo_depth();
    tab_to(&ctx, &mut world, "canvas.param.0.max", names.len() * 3);
    frame(&ctx, &mut world, vec![key(egui::Key::ArrowUp)]);
    assert_eq!(std::fs::read(&patch).expect("mid"), bytes);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    frame(&ctx, &mut world, vec![key(egui::Key::Tab)]);
    assert_ne!(std::fs::read(&patch).expect("committed"), bytes);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

#[test]
fn dsp_canvas_hot_reload_keeps_or_takes_without_a_timer() {
    let (mut world, root) = canvas_project();
    let text = AudioGraphDef::default().to_ron().expect("default graph");
    let path = root.join(DSP_GRAPH_PATH);
    std::fs::write(&path, &text).expect("write graph");
    ok(&mut world, "editor.dsp_open", json!({}));
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    let slower = AudioGraphDef {
        tick_hz: 30,
        ..AudioGraphDef::default()
    };
    let disk30 = slower.to_ron().expect("tick 30");
    super::view::note_dsp_disk(&mut world, disk30.as_bytes());
    assert_eq!(
        world.resource::<DspGraphPanel>().doc().expect("doc").def.tick_hz,
        30
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    assert_eq!(std::fs::read_to_string(&path).expect("file"), text);
    ok(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_tick_hz", "tick_hz": 40 }] }),
    );
    let depth = world.resource::<UndoStack>().undo_depth();
    let newest = AudioGraphDef {
        tick_hz: 50,
        ..AudioGraphDef::default()
    };
    let disk50 = newest.to_ron().expect("tick 50");
    super::view::note_dsp_disk(&mut world, disk50.as_bytes());
    assert!(world.resource::<super::view::DspCanvasView>().dsp_conflict());
    world.resource_mut::<super::view::DspCanvasView>().keep_dsp_mine();
    assert!(!world.resource::<super::view::DspCanvasView>().dsp_conflict());
    assert_eq!(
        world.resource::<DspGraphPanel>().doc().expect("doc").def.tick_hz,
        40
    );
    assert_eq!(std::fs::read_to_string(&path).expect("file"), text);
    super::view::note_dsp_disk(&mut world, disk50.as_bytes());
    super::view::take_dsp_theirs(&mut world);
    assert_eq!(
        world.resource::<DspGraphPanel>().doc().expect("doc").def.tick_hz,
        50
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    assert_eq!(std::fs::read_to_string(&path).expect("file"), text);
    canvas_call(&mut world, "editor.undo", json!({})).expect("undo graph");
    assert_eq!(
        world.resource::<DspGraphPanel>().doc().expect("doc").def.tick_hz,
        40
    );

    let rel = "assets/audio/rover.audiopatch.ron";
    let patch = root.join(rel);
    let before = std::fs::read(&patch).expect("patch");
    canvas_call(&mut world, "editor.audio_patch_open", json!({ "path": rel })).expect("open patch");
    crate::audio_patch_panel::set_layer_name_unwritten(&mut world, 0, "staged");
    let disk = std::str::from_utf8(&before)
        .expect("utf8")
        .replacen("name: \"motor\"", "name: \"disk\"", 1);
    crate::audio_patch_panel::note_patch_disk(&mut world, disk.as_bytes());
    assert!(crate::audio_patch_panel::patch_conflict(&world));
    crate::audio_patch_panel::keep_patch_mine(&mut world);
    assert!(!crate::audio_patch_panel::patch_conflict(&world));
    assert_eq!(std::fs::read(&patch).expect("kept"), before);
    crate::audio_patch_panel::note_patch_disk(&mut world, disk.as_bytes());
    let depth = world.resource::<UndoStack>().undo_depth();
    crate::audio_patch_panel::take_patch_theirs(&mut world);
    assert_eq!(std::fs::read(&patch).expect("taken"), disk.as_bytes());
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    canvas_call(&mut world, "editor.undo", json!({})).expect("undo patch");
    let state = canvas_call(&mut world, "editor.audio_patch_state", json!({})).expect("state");
    assert_eq!(state["layers"][0]["name"], json!("staged"));
    std::fs::remove_dir_all(root).expect("remove fixture");
}

#[test]
fn capture_panel_names_the_dsp_graph_before_a_device_is_required() {
    let (mut world, root) = canvas_project();
    let err =
        canvas_call(&mut world, "editor.capture_panel", json!({ "panel": "nope" })).expect_err("unknown");
    assert!(err.message.contains("dsp_graph"), "{}", err.message);
    assert!(err.message.contains("rig_graph"), "{}", err.message);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

/// A pointer cut follows the drawn quintic, and removing the crossed modulation is one undo.
#[test]
fn kib_editor_graph_interaction_dsp_pointer_cut_is_one_undo() {
    let backward = (egui::pos2(200.0, 100.0), egui::pos2(0.0, 100.0));
    let vertical = (egui::pos2(0.0, 0.0), egui::pos2(0.0, 200.0));
    let fold = [
        egui::pos2(100.0, 120.0),
        egui::pos2(108.0, 120.0),
        egui::pos2(116.0, 120.0),
    ];
    let row = [
        egui::pos2(80.0, 100.0),
        egui::pos2(100.0, 100.0),
        egui::pos2(120.0, 100.0),
    ];
    let wires = [(0, backward.0, backward.1), (7, vertical.0, vertical.1)];
    assert_eq!(
        super::view::modulation_cut_indices(&fold, &wires),
        vec![0],
        "the fold sits on the drawn quintic and misses the vertical wire"
    );
    assert!(
        super::view::modulation_cut_indices(&row, &wires).is_empty(),
        "the straight pin row misses the drawn curve"
    );
    let twins = [(1, backward.0, backward.1), (4, backward.0, backward.1)];
    assert_eq!(
        super::view::modulation_cut_indices(&fold, &twins),
        vec![4, 1],
        "several cuts stay one list, high index first"
    );

    let (mut world, root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    ok(&mut world, "editor.dsp_edit", wind_ops());
    let depth = world.resource::<UndoStack>().undo_depth();
    let changed =
        super::doc::edit_graph_labeled(&mut world, "cut wires", &[super::doc::DspOp::RemoveModulation(1)])
            .expect("cut");
    assert!(changed);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    let label = world
        .resource::<UndoStack>()
        .history()
        .last()
        .map(|entry| entry.description.clone());
    assert_eq!(label.as_deref(), Some("DSP graph: cut wires"));
    let froms = |world: &World| {
        world
            .resource::<DspGraphPanel>()
            .doc()
            .expect("doc")
            .def
            .modulations
            .iter()
            .map(|modulation| modulation.from.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(froms(&world), vec!["wind".to_owned()]);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(froms(&world), vec!["wind".to_owned(), "push".to_owned()]);
    std::fs::remove_dir_all(root).expect("remove fixture");
}

/// Dropping an audio patch adds one patch-parameter modulator and one undo step.
#[test]
fn kib_editor_graph_interaction_dsp_drop_is_one_undo() {
    let (mut world, root) = project();
    ok(&mut world, "editor.dsp_new", json!({}));
    let depth = world.resource::<UndoStack>().undo_depth();
    let changed = super::doc::drop_patch(&mut world, "assets/audio/rover.audiopatch.ron").expect("drop");
    assert!(changed);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    let label = world
        .resource::<UndoStack>()
        .history()
        .last()
        .map(|entry| entry.description.clone());
    assert_eq!(label.as_deref(), Some("DSP graph: add modulator"));
    let modulators = world
        .resource::<DspGraphPanel>()
        .doc()
        .expect("doc")
        .def
        .modulators
        .clone();
    assert_eq!(modulators.len(), 1);
    assert_eq!(modulators[0].name, "patch_audio_rover");
    let source = modulators[0].patch_param.as_ref().expect("patch param");
    assert_eq!(source.patch, "audio/rover");
    assert_eq!(source.parameter, "rpm");

    let again = super::doc::drop_patch(&mut world, "assets/audio/rover.audiopatch.ron").expect("second");
    assert!(again);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 2);
    let names: Vec<String> = world
        .resource::<DspGraphPanel>()
        .doc()
        .expect("doc")
        .def
        .modulators
        .iter()
        .map(|modulator| modulator.name.clone())
        .collect();
    assert_eq!(
        names,
        vec!["patch_audio_rover".to_owned(), "patch_audio_rover_2".to_owned()]
    );
    assert!(crate::command::undo_world(&mut world));
    assert!(crate::command::undo_world(&mut world));
    assert!(
        world
            .resource::<DspGraphPanel>()
            .doc()
            .expect("doc")
            .def
            .modulators
            .is_empty()
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);

    let missing =
        super::doc::drop_patch(&mut world, "assets/audio/missing.audiopatch.ron").expect_err("missing");
    assert_eq!(missing.code, "patch_unreadable");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);

    std::fs::write(
        root.join("assets/audio/empty.audiopatch.ron"),
        r#"(version: 2, name: "empty", parameters: [], layers: [])"#,
    )
    .expect("empty patch");
    let empty =
        super::doc::drop_patch(&mut world, "assets/audio/empty.audiopatch.ron").expect_err("no parameter");
    assert_eq!(empty.code, "no_parameter");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    assert!(
        world
            .resource::<DspGraphPanel>()
            .doc()
            .expect("doc")
            .def
            .modulators
            .is_empty()
    );
    std::fs::remove_dir_all(root).expect("remove fixture");
}
