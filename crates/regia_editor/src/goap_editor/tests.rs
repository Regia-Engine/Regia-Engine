// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests of the GOAP editor: the agent methods drive the same document,
//! undo stack and save path as the panel, and the preview is the runtime planner's answer.

use super::*;
use regia_agent::protocol::RpcError;
use regia_ai::goap::WorldState;
use serde_json::{Value, json};

/// A `.goap.ron` fixture: the woodcutter with an integer stock of wood.
const WOODCUTTER: &str = r#"(
    format_version: 1,
    name: "woodcutter",
    facts: [
        (name: "has_axe", kind: Bool),
        (name: "axe_available", kind: Bool),
        (name: "wood", kind: Int),
        (name: "has_table", kind: Bool),
    ],
    actions: [
        (name: "pick_up_axe", cost: 1.0, requires: [Is("axe_available", true)], effects: [Set("has_axe", true)], leaf: Some("game::PickUpAxe")),
        (name: "chop", cost: 2.0, requires: [Is("has_axe", true)], effects: [Add("wood", 2)], leaf: Some("game::Chop")),
        (name: "gather_sticks", cost: 3.0, effects: [Add("wood", 1)]),
        (name: "craft_table", cost: 1.0, requires: [Int("wood", Ge, 2)], effects: [Set("has_table", true), Add("wood", -2)]),
    ],
    goals: [(name: "table", priority: 1.0, conditions: [Is("has_table", true)])],
)
"#;

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = agent::methods()
        .into_iter()
        .find(|(s, _)| s.name == method)
        .unwrap_or_else(|| panic!("no method {method}"));
    handler(world, &params)
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|e| panic!("{method}: {} {:?}", e.message, e.data))
}

fn reason(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d["reason"].as_str())
        .unwrap_or("")
        .to_string()
}

fn code(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d["code"].as_str())
        .unwrap_or("")
        .to_string()
}

fn edit_world() -> World {
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world
}

fn fixture(label: &str, text: &str) -> (PathBuf, PathBuf) {
    let dir = regia_test_utils::unique_temp_dir(label);
    let file = dir.join("ai").join("woodcutter.goap.ron");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
    std::fs::write(&file, text).expect("writes the fixture");
    (dir, file)
}

fn doc(world: &World) -> GoapDef {
    world
        .resource::<GoapEditor>()
        .doc
        .clone()
        .expect("a document is open")
}

/// Acceptance: open a fixture, add a fact, an action with chips and a goal, preview a plan from a
/// typed state (the runtime planner's answer), save, reload equal; undo restores the opened document
/// and redo re-applies.
#[test]
fn goap_editor_open_edit_preview_save_round_trip() {
    let (dir, file) = fixture("goap-editor-round-trip", WOODCUTTER);
    let mut world = edit_world();
    let opened = ok(
        &mut world,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    );
    assert_eq!(opened["valid"], true, "{opened}");
    assert_eq!(
        (
            opened["facts"].clone(),
            opened["actions"].clone(),
            opened["goals"].clone()
        ),
        (json!(4), json!(4), json!(1))
    );
    let original = doc(&world);

    // The state lists chips.
    let state = ok(&mut world, "editor.goap_state", json!({}));
    assert_eq!(state["actions"][3]["requires"][0]["label"], "wood >= 2");
    assert_eq!(state["actions"][3]["effects"][1]["label"], "wood -= 2");
    assert_eq!(state["actions"][0]["leaf"], "game::PickUpAxe");

    // The preview is the runtime planner's answer for the typed state.
    let preview = ok(
        &mut world,
        "editor.goap_preview",
        json!({ "start": { "axe_available": true } }),
    );
    let asset = original.compile_asset().expect("compiles");
    let start = WorldState::new().with(asset.facts().bool_index("axe_available").expect("fact"), true);
    let goal = &asset.goal("table").expect("goal").goal;
    let plan = asset
        .planner()
        .plan(
            &start,
            goal,
            &regia_ai::goap::PlanOptions {
                use_cache: false,
                ..Default::default()
            },
        )
        .expect("plan");
    let names: Vec<&str> = plan.action_names().collect();
    assert_eq!(names, ["pick_up_axe", "chop", "craft_table"]);
    assert_eq!(preview["goal"], "table");
    assert_eq!(
        preview["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .map(|s| s["name"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        names
    );
    assert_eq!(preview["total_cost"], json!(plan.total_cost()));
    assert_eq!(preview["steps"][1]["leaf"], "game::Chop");
    // Without the axe the sticks route wins.
    let sticks = ok(&mut world, "editor.goap_preview", json!({ "start": {} }));
    assert_eq!(sticks["steps"].as_array().map(Vec::len), Some(3), "{sticks}");
    assert_eq!(sticks["steps"][0]["name"], "gather_sticks");

    // One edit: a fact, an action with a precondition and an effect, a goal with a weighted condition.
    let edited = ok(
        &mut world,
        "editor.goap_edit",
        json!({ "label": "add a sawmill", "ops": [
            { "op": "add_fact", "name": "has_saw", "kind": "bool" },
            { "op": "add_action", "name": "saw_planks", "cost": 0.5 },
            { "op": "add_precondition", "action": 4, "fact": "has_saw", "value": true },
            { "op": "add_precondition", "action": 4, "fact": "wood", "cmp": "gt", "value": 0 },
            { "op": "add_effect", "action": 4, "fact": "wood", "value": 3, "add": true },
            { "op": "set_action", "action": 4, "leaf": "game::Saw" },
            { "op": "add_goal", "name": "stockpile", "priority": 0.5 },
            { "op": "add_condition", "goal": 1, "fact": "wood", "cmp": "ge", "value": 10 },
            { "op": "set_weight", "goal": 1, "fact": "wood", "weight": 2.0 },
        ], "select_action": 4 }),
    );
    assert_eq!(edited["valid"], true, "{edited}");
    assert_eq!(edited["selected_action"], 4);
    let changed = doc(&world);
    assert_eq!(
        changed.actions[4].requires[1],
        GoapCondDef::Int("wood".into(), GoapCmp::Gt, 0)
    );
    assert_eq!(
        changed.actions[4].effects[0],
        GoapEffectDef::Add("wood".into(), 3)
    );
    assert_eq!(changed.goals[1].weights.get("wood"), Some(&2.0));

    // Save, then a fresh editor reads an equal document; the runtime loads the file.
    let saved = ok(&mut world, "editor.goap_save", json!({}));
    assert_eq!(saved["path"], file.display().to_string());
    let text = std::fs::read_to_string(&file).expect("saved");
    assert_eq!(GoapDef::from_ron(&text).expect("the runtime loads it"), changed);
    let mut fresh = edit_world();
    ok(
        &mut fresh,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    );
    assert_eq!(doc(&fresh), changed);
    assert!(!fresh.resource::<GoapEditor>().dirty());
    let ron = ok(&mut fresh, "editor.goap_state", json!({ "ron": true }));
    assert_eq!(ron["ron"], json!(text), "the canonical text is what was saved");

    // One undo step restores the opened document; redo re-applies.
    crate::command::undo_world(&mut world);
    assert_eq!(doc(&world), original);
    crate::command::redo_world(&mut world);
    assert_eq!(doc(&world), changed);

    // Rename a fact: every condition, effect and weight follows.
    ok(
        &mut world,
        "editor.goap_edit",
        json!({ "ops": [{ "op": "rename_fact", "name": "wood", "to": "logs" }] }),
    );
    let renamed = doc(&world);
    assert_eq!(
        renamed.actions[3].requires[0],
        GoapCondDef::Int("logs".into(), GoapCmp::Ge, 2)
    );
    assert!(renamed.goals[1].weights.contains_key("logs"));
    assert!(issue(&renamed).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_goap_edits_are_refused_with_named_reasons() {
    let (dir, file) = fixture("goap-editor-refused", WOODCUTTER);
    let mut world = edit_world();
    let err = call(&mut world, "editor.goap_state", json!({})).expect_err("nothing open");
    assert_eq!(reason(&err), "not_open");
    let err = call(
        &mut world,
        "editor.goap_edit",
        json!({ "ops": [{ "op": "set_name", "text": "x" }] }),
    )
    .expect_err("nothing open");
    assert_eq!(reason(&err), "not_open");
    ok(
        &mut world,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    );
    let revision = world.resource::<GoapEditor>().revision;
    let undo_len = world.resource::<UndoStack>().next_undo();

    for (ops, want_reason, want_code) in [
        (
            json!([{ "op": "add_precondition", "action": 0, "fact": "ghost", "value": true }]),
            "unknown_fact",
            "F0002",
        ),
        (
            json!([{ "op": "set_weight", "goal": 0, "fact": "ghost", "weight": 2.0 }]),
            "unknown_fact",
            "F0002",
        ),
        (
            json!([{ "op": "add_precondition", "action": 9, "fact": "wood", "value": 1 }]),
            "bad_op",
            "F0002",
        ),
        (
            json!([{ "op": "add_precondition", "action": 0, "fact": "wood", "value": true }]),
            "bad_op",
            "F0002",
        ),
        (
            json!([{ "op": "add_precondition", "action": 0, "fact": "has_axe", "cmp": "ge", "value": true }]),
            "bad_op",
            "F0002",
        ),
        (
            json!([{ "op": "add_effect", "action": 0, "fact": "has_axe", "value": true, "add": true }]),
            "bad_op",
            "F0002",
        ),
        (
            json!([{ "op": "add_fact", "name": "x", "kind": "float" }]),
            "bad_op",
            "F0002",
        ),
        (json!([{ "op": "frobnicate" }]), "bad_op", "F0002"),
        (
            json!([{ "op": "set_action", "action": 0, "cost": -1.0 }]),
            "invalid_asset",
            "bad_cost",
        ),
        (
            json!([{ "op": "set_action", "action": 1, "name": "pick_up_axe" }]),
            "invalid_asset",
            "duplicate_name",
        ),
        (
            json!([{ "op": "remove_fact", "name": "wood" }]),
            "invalid_asset",
            "unknown_fact",
        ),
        (
            json!([{ "op": "set_fact_kind", "name": "wood", "kind": "bool" }]),
            "invalid_asset",
            "fact_kind_mismatch",
        ),
        (
            json!([{ "op": "add_fact", "name": "has_axe", "kind": "bool" }]),
            "invalid_asset",
            "duplicate_name",
        ),
        // All or nothing: the first op is fine, the second is refused, nothing changes.
        (
            json!([{ "op": "set_name", "text": "changed" }, { "op": "set_goal", "goal": 0, "priority": 0.0 }, { "op": "remove_action", "action": 99 }]),
            "bad_op",
            "F0002",
        ),
    ] {
        let err = call(&mut world, "editor.goap_edit", json!({ "ops": ops })).expect_err("refused");
        assert_eq!(reason(&err), want_reason, "{ops}: {}", err.message);
        assert_eq!(code(&err), want_code, "{ops}");
        assert_eq!(
            world.resource::<GoapEditor>().revision,
            revision,
            "{ops}: nothing changed"
        );
    }
    assert_eq!(
        world.resource::<UndoStack>().next_undo(),
        undo_len,
        "no undo step"
    );
    assert_eq!(doc(&world).name, "woodcutter");

    // Preview refusals.
    let err = call(
        &mut world,
        "editor.goap_preview",
        json!({ "start": { "ghost": 1 } }),
    )
    .expect_err("unknown");
    assert_eq!(reason(&err), "unknown_fact");
    let err = call(&mut world, "editor.goap_preview", json!({ "goal": "nope" })).expect_err("unknown goal");
    assert_eq!(reason(&err), "bad_op");
    let err = call(&mut world, "editor.goap_preview", json!({ "max_nodes": 0 })).expect_err("budget");
    assert_eq!(reason(&err), "bad_op");
    let tight = ok(&mut world, "editor.goap_preview", json!({ "max_nodes": 1 }));
    assert_eq!(tight["error"], "limit_reached");

    // A file opened invalid takes edits; save refuses it until fixed.
    let broken = WOODCUTTER.replace("cost: 3.0", "cost: -3.0");
    std::fs::write(&file, &broken).expect("write");
    ok(
        &mut world,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    );
    let state = ok(&mut world, "editor.goap_state", json!({}));
    assert_eq!(state["valid"], false);
    assert_eq!(state["issue"]["code"], "bad_cost");
    assert_eq!(state["issue"]["section"], "action");
    assert_eq!(state["issue"]["index"], 2);
    let err = call(&mut world, "editor.goap_save", json!({})).expect_err("invalid");
    assert_eq!(
        (reason(&err), code(&err)),
        ("invalid_asset".to_string(), "bad_cost".to_string())
    );
    let err = call(&mut world, "editor.goap_preview", json!({})).expect_err("invalid");
    assert_eq!(reason(&err), "invalid_asset");
    ok(
        &mut world,
        "editor.goap_edit",
        json!({ "ops": [{ "op": "set_action", "action": 2, "cost": 3.0 }] }),
    );
    ok(&mut world, "editor.goap_save", json!({}));

    // Paths: a wrong suffix, a missing file, an unparseable file, a save to a non-goap path.
    let err = call(
        &mut world,
        "editor.goap_open",
        json!({ "path": "assets/ai/x.bt.ron" }),
    )
    .expect_err("suffix");
    assert_eq!(reason(&err), "bad_path");
    let err = call(&mut world, "editor.goap_open", json!({})).expect_err("no path");
    assert_eq!(reason(&err), "missing_param");
    let missing = dir.join("ai/none.goap.ron");
    let err = call(
        &mut world,
        "editor.goap_open",
        json!({ "path": missing.display().to_string() }),
    )
    .expect_err("missing");
    assert_eq!(code(&err), "F0003");
    std::fs::write(&file, "( not ron").expect("write");
    let err = call(
        &mut world,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    )
    .expect_err("parse");
    assert_eq!(
        (reason(&err), code(&err)),
        ("open_failed".to_string(), "parse".to_string())
    );
    let mut editor = GoapEditor::default();
    editor.new_document(None);
    assert_eq!(editor.save(None).map_err(|(r, _)| r), Err("save_failed"));
    assert_eq!(
        editor.save(Some(&dir.join("x.txt"))).map_err(|(r, _)| r),
        Err("save_failed")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_panel_draws_headless_and_previews_once_per_frame() {
    let ctx = egui::Context::default();
    let mut world = edit_world();
    let frame = |world: &mut World| -> usize {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 1400.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| panel::goap_editor_panel(ui, world));
        output.textures_delta.clear();
        ctx.tessellate(output.shapes, output.pixels_per_point).len()
    };
    assert!(frame(&mut world) > 0, "nothing open");
    let (dir, file) = fixture("goap-editor-draw", WOODCUTTER);
    ok(
        &mut world,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    );
    ok(
        &mut world,
        "editor.goap_edit",
        json!({ "select_action": 3, "select_goal": 0 }),
    );
    for _ in 0..3 {
        assert!(frame(&mut world) > 0, "a document with a selection");
    }
    assert_eq!(
        world.resource::<GoapEditor>().ui.preview_runs,
        1,
        "planned once, reused on repeat frames"
    );
    let planned = world.resource::<GoapEditor>().ui.preview.clone();
    let steps = planned
        .and_then(Result::ok)
        .map(|p| p.steps.iter().map(|s| s.name.clone()).collect::<Vec<_>>());
    assert_eq!(
        steps.as_deref(),
        Some(
            &[
                "gather_sticks".to_string(),
                "gather_sticks".to_string(),
                "craft_table".to_string()
            ][..]
        ),
        "the default start state plans the sticks route"
    );
    // An edit moves the revision: the next frame plans again.
    ok(
        &mut world,
        "editor.goap_edit",
        json!({ "ops": [{ "op": "set_action", "action": 2, "cost": 30.0 }] }),
    );
    frame(&mut world);
    assert_eq!(world.resource::<GoapEditor>().ui.preview_runs, 2);
    // An invalid document draws its issue and plans nothing.
    std::fs::write(
        &file,
        WOODCUTTER.replace("cost: 1.0, requires: [Int", "cost: NaN, requires: [Int"),
    )
    .expect("write");
    ok(
        &mut world,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    );
    assert!(frame(&mut world) > 0, "an invalid document");
    assert_eq!(world.resource::<GoapEditor>().ui.preview_runs, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A save while the game plays reaches the running agents on that file: they rebind and replan on the
/// next fixed step, with the new plan.
#[test]
fn a_save_while_playing_replans_the_running_agents() {
    use regia_ai::goap_ecs::{GoapPlugin, GoapStats, GoapStatus};
    use regia_app::prelude::{App, MinimalPlugins};
    let (dir, file) = fixture("goap-editor-push", WOODCUTTER);
    let mut play = App::new();
    play.add_plugins((MinimalPlugins, GoapPlugin));
    regia_app::enable_fixed_step(&mut play, 60.0);
    let def = GoapDef::from_ron(WOODCUTTER).expect("fixture");
    play.world_mut()
        .resource_mut::<regia_ai::goap_asset::GoapDefs>()
        .insert("ai/woodcutter.goap.ron", def)
        .expect("valid");
    let mut board = regia_ai::Blackboard::new();
    board.insert("axe_available", true);
    let agent = play
        .world_mut()
        .spawn((
            regia_ai::GoapAgent::from_path("ai/woodcutter.goap.ron", ""),
            board,
        ))
        .id();
    let steps = |play: &mut App, n: u64| {
        let goal = play.world().resource::<GoapStats>().tick + n;
        for _ in 0..(n + 2) * 64 {
            if play.world().resource::<GoapStats>().tick >= goal {
                return;
            }
            play.update();
        }
        panic!("no fixed steps");
    };
    steps(&mut play, 3);
    let plan = |play: &App| {
        play.world()
            .get::<GoapStatus>(agent)
            .expect("status")
            .steps
            .clone()
    };
    assert_eq!(plan(&play), ["pick_up_axe", "chop", "craft_table"]);

    let mut world = edit_world();
    ok(
        &mut world,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    );
    // Chopping now costs more than gathering sticks twice.
    ok(
        &mut world,
        "editor.goap_edit",
        json!({ "ops": [{ "op": "set_action", "action": 1, "cost": 20.0 }] }),
    );
    // No play world: nothing to push, and the save stays pending.
    pump_world(&mut world, None);
    ok(&mut world, "editor.goap_save", json!({}));
    pump_world(&mut world, Some(play.world_mut()));
    assert_eq!(world.resource::<GoapEditor>().pushed, ["ai/woodcutter.goap.ron"]);
    assert_eq!(
        ok(&mut world, "editor.goap_state", json!({}))["pushed"],
        json!(["ai/woodcutter.goap.ron"])
    );
    steps(&mut play, 3);
    assert_eq!(
        play.world()
            .get::<regia_ai::GoapAgent>(agent)
            .expect("agent")
            .generation(),
        2
    );
    assert_eq!(plan(&play), ["gather_sticks", "gather_sticks", "craft_table"]);
    // A second pump without a save pushes nothing.
    pump_world(&mut world, Some(play.world_mut()));
    steps(&mut play, 1);
    assert_eq!(
        play.world()
            .get::<regia_ai::GoapAgent>(agent)
            .expect("agent")
            .generation(),
        2
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn method_names_are_unique_and_namespaced() {
    let names: Vec<&str> = agent::methods().iter().map(|(s, _)| s.name).collect();
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len());
    assert!(names.iter().all(|n| n.starts_with("editor.goap_")));
    assert_eq!(names.len(), 5);
    assert!(starter().validate().is_ok(), "the starter is valid");
    assert!(is_goap_path("assets/ai/X.GOAP.RON"));
    assert!(!is_goap_path("assets/ai/x.goap.ron.bak"));
}

/// While the game plays, `editor.goap_state` lists each running agent. Stopping play clears the list.
/// A pump that did not just save still reports the agents and does not push a definition.
#[test]
fn kib_editor_utility_authoring_goap_live() {
    use regia_ai::goap_ecs::GoapPlugin;
    use regia_app::prelude::{App, MinimalPlugins};
    let (dir, file) = fixture("goap-kib-live", WOODCUTTER);
    let mut play = App::new();
    play.add_plugins((MinimalPlugins, GoapPlugin));
    regia_app::enable_fixed_step(&mut play, 60.0);
    let def = GoapDef::from_ron(WOODCUTTER).expect("fixture");
    play.world_mut()
        .resource_mut::<regia_ai::goap_asset::GoapDefs>()
        .insert("ai/woodcutter.goap.ron", def)
        .expect("valid");
    let mut board = regia_ai::Blackboard::new();
    board.insert("axe_available", true);
    let _agent = play
        .world_mut()
        .spawn((
            regia_ai::GoapAgent::from_path("ai/woodcutter.goap.ron", ""),
            board,
        ))
        .id();
    let goal = play.world().resource::<regia_ai::goap_ecs::GoapStats>().tick + 3;
    for _ in 0..3 * 64 + 8 {
        if play.world().resource::<regia_ai::goap_ecs::GoapStats>().tick >= goal {
            break;
        }
        play.update();
    }
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.goap_open",
        json!({ "path": file.display().to_string() }),
    );
    pump_world(&mut world, Some(play.world_mut()));
    let state = ok(&mut world, "editor.goap_state", json!({}));
    let live = state["live"].as_array().expect("live");
    assert_eq!(live.len(), 1, "{state}");
    assert_eq!(live[0]["path"], "ai/woodcutter.goap.ron");
    assert!(live[0].get("action").is_some());
    assert!(live[0]["steps"].is_array(), "{live:?}");
    assert!(state["pushed"].as_array().is_some_and(|rows| rows.is_empty()));
    pump_world(&mut world, None);
    let stopped = ok(&mut world, "editor.goap_state", json!({}));
    assert_eq!(stopped["live"], json!([]));
    let _ = std::fs::remove_dir_all(&dir);
}
