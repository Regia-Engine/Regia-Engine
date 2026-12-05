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
