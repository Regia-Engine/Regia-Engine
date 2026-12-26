// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests of the Utility AI editor: the agent methods drive the same
//! document, undo stack and save path as the panel.

use super::*;
use regia_agent::protocol::RpcError;
use regia_ai::BbValue;
use regia_app::prelude::{App, MinimalPlugins};
use serde_json::{Value, json};

/// A `.utility.ron` fixture: two actions, a logistic and a quadratic curve.
const GUARD: &str = r#"(
    format_version: 1,
    seed: 7,
    actions: [
        (
            name: "attack",
            considerations: [
                (key: "health", min: 0.0, max: 100.0),
                (key: "enemy_distance", min: 0.0, max: 50.0, curve: (kind: Quadratic, exponent: 2.0)),
            ],
            weight: 1.0,
        ),
        (
            name: "flee",
            considerations: [
                (key: "threat", min: 0.0, max: 100.0, curve: (kind: Logistic, exponent: 4.0, x_shift: 0.5)),
            ],
        ),
    ],
)
"#;

/// A `.detutility.ron` fixture: three inputs, two options, one multiplier.
const SKIRMISH: &str = r#"(
    format_version: 1,
    name: "skirmish",
    inputs: [(name: "threat"), (name: "ammo"), (name: "distance")],
    options: [
        (
            name: "hold",
            considerations: [
                (input: "threat", curve: (kind: InverseQuadratic)),
                (input: "ammo", curve: (kind: Linear, m: 1.0), multiplier: true),
            ],
        ),
        (
            name: "advance",
            min_score: 0.1,
            considerations: [
                (input: "distance", curve: (kind: Logistic, m: 8.0, k: 0.5), weight: 2.0),
                (input: "threat", curve: (kind: Band, b: 0.3, c: 0.2)),
            ],
        ),
    ],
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

fn fixture(label: &str, name: &str, text: &str) -> (PathBuf, PathBuf) {
    let dir = regia_test_utils::unique_temp_dir(label);
    let file = dir.join("ai").join(name);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
    std::fs::write(&file, text).expect("writes the fixture");
    (dir, file)
}

fn doc(world: &World) -> UtilityDoc {
    world
        .resource::<UtilityEditor>()
        .doc
        .clone()
        .expect("a document is open")
}

/// Acceptance: open a fixture, change a weight and a curve, save, reload, equal; undo restores the
/// opened document. Both formats.
#[test]
fn utility_editor_open_edit_save_round_trip() {
    for (name, text, ops) in [
        (
            "guard.utility.ron",
            GUARD,
            json!([
                { "op": "set_option", "option": 0, "weight": 0.75 },
                { "op": "set_curve", "option": 1, "consideration": 0, "kind": "Quadratic", "exponent": 3.0 },
            ]),
        ),
        (
            "skirmish.detutility.ron",
            SKIRMISH,
            json!([
                { "op": "set_consideration", "option": 1, "consideration": 0, "weight": 0.5 },
                { "op": "set_curve", "option": 0, "consideration": 0, "kind": "Plateau", "k": 0.4 },
            ]),
        ),
    ] {
        let (dir, file) = fixture("utility-editor-round-trip", name, text);
        let mut world = edit_world();
        let opened = ok(
            &mut world,
            "editor.utility_open",
            json!({ "path": file.display().to_string() }),
        );
        assert_eq!(opened["valid"], true, "{name}: {opened}");
        assert_eq!(opened["options"], 2);
        let original = doc(&world);

        let out = ok(
            &mut world,
            "editor.utility_edit",
            json!({ "label": "tune", "ops": ops }),
        );
        assert_eq!(out["valid"], true, "{name}: {out}");
        let state = ok(&mut world, "editor.utility_state", json!({}));
        assert_eq!(state["dirty"], true);
        match name {
            "guard.utility.ron" => {
                assert_eq!(state["options"][0]["weight"], json!(0.75));
                assert_eq!(
                    state["options"][1]["considerations"][0]["curve"]["kind"],
                    "Quadratic"
                );
                assert_eq!(
                    state["options"][1]["considerations"][0]["curve"]["exponent"],
                    json!(3.0)
                );
            }
            _ => {
                assert_eq!(state["options"][1]["considerations"][0]["weight"], json!(0.5));
                assert_eq!(
                    state["options"][0]["considerations"][0]["curve"]["kind"],
                    "Plateau"
                );
            }
        }
        let edited = doc(&world);
        assert_ne!(edited, original);

        ok(&mut world, "editor.utility_save", json!({}));
        assert_eq!(ok(&mut world, "editor.utility_state", json!({}))["dirty"], false);

        // A fresh editor reads the file back to an equal document, with the same canonical text.
        let mut fresh = edit_world();
        ok(
            &mut fresh,
            "editor.utility_open",
            json!({ "path": file.display().to_string() }),
        );
        assert_eq!(doc(&fresh), edited, "{name}: reload equals the saved document");
        let saved_text = std::fs::read_to_string(&file).expect("saved");
        assert_eq!(
            ok(&mut fresh, "editor.utility_state", json!({ "ron": true }))["ron"],
            json!(saved_text)
        );
        // The runtime loads what the editor wrote.
        match name {
            "guard.utility.ron" => {
                regia_ai::Reasoner::from_ron(&saved_text).expect("the runtime loads the saved file");
            }
            _ => {
                regia_ai::det::UtilityCatalogue::from_ron_str(&saved_text).expect("the runtime loads it");
            }
        }

        // One undo reverts the batch (both ops).
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(doc(&world), original, "{name}: undo restores the opened document");
        assert!(crate::command::redo_world(&mut world));
        assert_eq!(doc(&world), edited);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Acceptance: an edit the runtime would refuse is refused with `invalid_asset` (and the runtime's
/// code), changes nothing and adds no undo step; ops that do not fit are `bad_op`.
#[test]
fn invalid_edit_is_refused_with_invalid_asset() {
    let (dir, file) = fixture("utility-editor-invalid", "guard.utility.ron", GUARD);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    let before = doc(&world);
    let depth = world.resource::<UndoStack>().undo_depth();

    // min == max: the runtime's `bad_range`.
    let err = call(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_consideration", "option": 0, "consideration": 0, "min": 100.0 }] }),
    )
    .expect_err("a degenerate range is refused");
    assert_eq!(reason(&err), "invalid_asset");
    assert_eq!(code(&err), "bad_range");
    // A negative weight: `bad_value`; a duplicate name: `duplicate_name`.
    for (op, expected) in [
        (
            json!({ "op": "set_option", "option": 1, "weight": -1.0 }),
            "bad_value",
        ),
        (
            json!({ "op": "set_option", "option": 1, "name": "attack" }),
            "duplicate_name",
        ),
        (json!({ "op": "remove_option", "option": 0 }), ""),
    ] {
        let result = call(&mut world, "editor.utility_edit", json!({ "ops": [op.clone()] }));
        if expected.is_empty() {
            // Removing one of two actions keeps the document valid; undo it again below.
            result.expect("a valid edit goes through");
            assert!(crate::command::undo_world(&mut world));
            continue;
        }
        let err = result.expect_err("refused");
        assert_eq!(reason(&err), "invalid_asset", "{op}");
        assert_eq!(code(&err), expected, "{op}");
    }
    // A batch is all or nothing: a valid op before a breaking one does not land either.
    let err = call(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [
            { "op": "set_option", "option": 0, "weight": 0.5 },
            { "op": "remove_option", "option": 0 },
            { "op": "remove_option", "option": 0 },
        ] }),
    )
    .expect_err("an empty definition is refused");
    assert_eq!(reason(&err), "invalid_asset");
    assert_eq!(code(&err), "empty");
    assert_eq!(doc(&world), before, "nothing changed");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth, "no undo step");

    // Ops that do not fit the document are `bad_op`.
    for op in [
        json!({ "op": "nope" }),
        json!({ "op": "set_option", "option": 9, "weight": 1.0 }),
        json!({ "op": "set_option", "option": 0, "min_score": 0.1 }),
        json!({ "op": "add_input", "name": "x" }),
        json!({ "op": "set_curve", "option": 0, "consideration": 0, "kind": "Band" }),
        json!({ "op": "set_curve", "option": 0, "consideration": 0, "m": 1.0 }),
    ] {
        let err =
            call(&mut world, "editor.utility_edit", json!({ "ops": [op.clone()] })).expect_err("bad op");
        assert_eq!(reason(&err), "bad_op", "{op}");
    }
    assert_eq!(doc(&world), before);

    // The lockstep catalogue: an unknown input and a NaN are its own codes.
    let (det_dir, det_file) = fixture("utility-editor-invalid-det", "skirmish.detutility.ron", SKIRMISH);
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": det_file.display().to_string() }),
    );
    let err = call(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_consideration", "option": 0, "consideration": 0, "input": "morale" }] }),
    )
    .expect_err("unknown input");
    assert_eq!(reason(&err), "invalid_asset");
    assert_eq!(code(&err), "det_utility_unknown_input");
    let err = call(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "remove_input", "name": "ammo" }] }),
    )
    .expect_err("an input still read");
    assert_eq!(code(&err), "det_utility_unknown_input");
    // Renaming an input renames what reads it: still valid.
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "rename_input", "name": "ammo", "to": "rounds" }] }),
    );
    let state = ok(&mut world, "editor.utility_state", json!({}));
    assert_eq!(state["valid"], true);
    assert_eq!(state["options"][0]["considerations"][1]["input"], "rounds");

    // A file that opens with an error takes edits (so it can be repaired) but does not save.
    let broken = GUARD.replace(
        "min: 0.0, max: 100.0),\n                (key: \"enemy",
        "min: 5.0, max: 5.0),\n                (key: \"enemy",
    );
    assert_ne!(broken, GUARD);
    let (broken_dir, broken_file) = fixture("utility-editor-broken", "broken.utility.ron", &broken);
    let opened = ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": broken_file.display().to_string() }),
    );
    assert_eq!(opened["valid"], false);
    assert_eq!(opened["issue"]["code"], "bad_range");
    assert_eq!(opened["issue"]["option"], 0);
    assert_eq!(opened["issue"]["consideration"], 0);
    let err = call(&mut world, "editor.utility_save", json!({})).expect_err("invalid");
    assert_eq!(reason(&err), "invalid_asset");
    assert_eq!(code(&err), "bad_range");
    let fixed = ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_consideration", "option": 0, "consideration": 0, "max": 10.0 }] }),
    );
    assert_eq!(fixed["valid"], true);
    ok(&mut world, "editor.utility_save", json!({}));

    // Wrong suffix and nothing open.
    let err = call(
        &mut world,
        "editor.utility_save",
        json!({ "path": det_file.display().to_string() }),
    )
    .expect_err("other kind");
    assert_eq!(reason(&err), "save_failed");
    let err = call(&mut edit_world(), "editor.utility_state", json!({})).expect_err("nothing open");
    assert_eq!(reason(&err), "not_open");
    let err = call(
        &mut world,
        "editor.utility_open",
        json!({ "path": "assets/ai/x.bt.ron" }),
    )
    .expect_err("suffix");
    assert_eq!(reason(&err), "bad_path");
    for d in [dir, det_dir, broken_dir] {
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// Acceptance: the plotted samples are the runtime curve's values at the same x, bit for bit, for
/// every curve kind of both formats (the editor never re-implements a curve).
#[test]
fn curve_plot_samples_match_the_runtime_curve() {
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "create": true, "kind": "utility" }),
    );
    let mut b_ops = Vec::new();
    for (i, kind) in UTILITY_CURVE_KINDS.iter().enumerate() {
        b_ops.push(json!({ "op": "add_consideration", "option": 0, "input": format!("k{i}") }));
        let mut op = json!({ "op": "set_curve", "option": 0, "consideration": i + 1, "kind": kind,
            "slope": 0.8, "exponent": 3.0, "x_shift": 0.1, "y_shift": 0.05 });
        if *kind == "Piecewise" {
            op["points"] = json!([[0.0, 0.0], [0.3, 0.7], [1.0, 0.2]]);
        }
        b_ops.push(op);
    }
    ok(&mut world, "editor.utility_edit", json!({ "ops": b_ops }));
    let state = ok(&mut world, "editor.utility_state", json!({ "samples": 33 }));
    let UtilityDoc::Utility(def) = doc(&world) else {
        panic!("a .utility.ron document");
    };
    let considerations = &def.actions[0].considerations;
    assert_eq!(considerations.len(), UTILITY_CURVE_KINDS.len() + 1);
    for (c, consideration) in considerations.iter().enumerate() {
        let runtime = consideration.curve.clone();
        let plot = state["options"][0]["considerations"][c]["plot"]
            .as_array()
            .expect("a plot");
        assert_eq!(plot.len(), 33);
        for (i, point) in plot.iter().enumerate() {
            let x = point[0].as_f64().expect("x") as f32;
            let y = point[1].as_f64().expect("y") as f32;
            assert_eq!(x.to_bits(), sample_x(i, 33).to_bits());
            assert_eq!(
                y.to_bits(),
                runtime.evaluate(x).to_bits(),
                "kind {:?} at x {x}",
                runtime.kind
            );
        }
        // The panel draws the same samples.
        let drawn = curve_samples(CurveRef::Utility(&consideration.curve), PLOT_SAMPLES);
        for [x, y] in drawn {
            assert_eq!(y.to_bits(), runtime.evaluate(x).to_bits());
        }
    }

    ok(
        &mut world,
        "editor.utility_open",
        json!({ "create": true, "kind": "det_utility" }),
    );
    let mut d_ops = Vec::new();
    for (i, kind) in DET_CURVE_KINDS.iter().enumerate() {
        d_ops.push(json!({ "op": "add_consideration", "option": 0 }));
        d_ops.push(
            json!({ "op": "set_curve", "option": 0, "consideration": i + 1, "kind": kind,
            "m": 6.0, "k": 0.4, "b": 0.6, "c": 0.25 }),
        );
    }
    ok(&mut world, "editor.utility_edit", json!({ "ops": d_ops }));
    let state = ok(&mut world, "editor.utility_state", json!({ "samples": 17 }));
    let UtilityDoc::DetUtility(file) = doc(&world) else {
        panic!("a .detutility.ron document");
    };
    let considerations = &file.options[0].considerations;
    assert_eq!(considerations.len(), DET_CURVE_KINDS.len() + 1);
    for (c, consideration) in considerations.iter().enumerate() {
        let runtime = regia_ai::det::ResponseCurve::from(consideration.curve);
        let plot = state["options"][0]["considerations"][c]["plot"]
            .as_array()
            .expect("a plot");
        assert_eq!(plot.len(), 17);
        for point in plot {
            let x = point[0].as_f64().expect("x") as f32;
            let y = point[1].as_f64().expect("y") as f32;
            assert_eq!(
                y.to_bits(),
                runtime.evaluate(x).to_bits(),
                "kind {:?} at x {x}",
                runtime.kind
            );
        }
    }
    let err = call(&mut world, "editor.utility_state", json!({ "samples": 1 })).expect_err("too few");
    assert_eq!(reason(&err), "bad_op");
}

/// A play world with one utility reasoner running `def` from the asset path `path`.
fn play_world(def: &UtilityAiDef, path: &str, board: &[(&str, f32)]) -> (App, Entity) {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, regia_ai::UtilityPlugin));
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut()
        .resource_mut::<UtilityDefs>()
        .insert(path, def.clone())
        .expect("a valid definition");
    let mut blackboard = Blackboard::new();
    for (key, value) in board {
        blackboard.insert(*key, *value);
    }
    let mut reasoner = UtilityReasoner::from_path(path);
    reasoner.interval_ticks = 1;
    let agent = app.world_mut().spawn((reasoner, blackboard)).id();
    (app, agent)
}

/// Acceptance (`.utility.ron` half): with the game playing, the panel shows the watched reasoner's
/// last decision and what it would pick now, per action score and per consideration input -> output
/// with the winner, equal to what the running reasoner reports; saving the document hands the new
/// definition to the running agents.
#[test]
fn live_explain_shows_the_last_decision() {
    let (dir, file) = fixture("utility-editor-live", "guard.utility.ron", GUARD);
    let def = UtilityAiDef::from_ron(GUARD).expect("fixture");
    let (mut play, agent) = play_world(
        &def,
        "ai/guard.utility.ron",
        &[("health", 80.0), ("enemy_distance", 40.0), ("threat", 30.0)],
    );
    for _ in 0..3 {
        play.update();
    }
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    pump_world(&mut world, Some(play.world_mut()));

    let reasoner = play.world().get::<UtilityReasoner>(agent).expect("reasoner");
    let last = reasoner.last_report().cloned().expect("a decision was taken");
    assert!(reasoner.decisions >= 1);
    let editor = world.resource::<UtilityEditor>();
    assert_eq!(editor.agents, vec![agent.to_bits()]);
    let live = editor.live.clone().expect("a live view while playing");
    assert_eq!(live.entity, agent.to_bits());
    assert!(live.matches_document, "the running definition is the open file");
    assert_eq!(live.last_decision.as_ref(), Some(&last));
    assert_eq!(live.current_action, reasoner.current_action);
    let board = play.world().get::<Blackboard>(agent).expect("board");
    let now = play.world().resource::<UtilityClock>().now();
    assert_eq!(live.explain, reasoner.explain(board, now));

    // The agent surface answers the same decision: per action score, per consideration input -> output.
    let state = ok(&mut world, "editor.utility_state", json!({}));
    let winner = last.selected.clone().expect("a winner");
    assert_eq!(state["live"]["last_decision"]["selected"], json!(winner));
    assert_eq!(state["live"]["current_action"], json!(winner));
    let actions = state["live"]["last_decision"]["actions"]
        .as_array()
        .expect("actions");
    assert_eq!(actions.len(), 2);
    for (row, score) in actions.iter().zip(&last.actions) {
        assert_eq!(row["name"], json!(score.name));
        assert_eq!(row["score"].as_f64().map(|s| s as f32), Some(score.score));
        for (c, cons) in row["considerations"]
            .as_array()
            .expect("cons")
            .iter()
            .zip(&score.considerations)
        {
            assert_eq!(c["key"], json!(cons.key));
            assert_eq!(c["raw_input"].as_f64().map(|v| v as f32), Some(cons.raw_input));
            assert_eq!(
                c["curve_output"].as_f64().map(|v| v as f32),
                Some(cons.curve_output)
            );
        }
    }
    // The panel's rows are the report's.
    let rows = report_preview(&last);
    assert_eq!(rows.winner.as_deref(), Some(winner.as_str()));
    assert_eq!(rows.options[0].considerations[0].0, "health");

    // Tuning: zero the winner's weight, save, and the running agent switches on the next steps.
    let winner_index = def.actions.iter().position(|a| a.name == winner).expect("index");
    let other = def.actions[1 - winner_index].name.clone();
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_option", "option": winner_index, "weight": 0.0 }] }),
    );
    let generation = play.world().get::<UtilityReasoner>(agent).expect("r").generation;
    ok(&mut world, "editor.utility_save", json!({}));
    pump_world(&mut world, Some(play.world_mut()));
    assert_eq!(
        world.resource::<UtilityEditor>().pushed,
        vec!["ai/guard.utility.ron".to_string()]
    );
    for _ in 0..3 {
        play.update();
    }
    pump_world(&mut world, Some(play.world_mut()));
    let reasoner = play.world().get::<UtilityReasoner>(agent).expect("reasoner");
    assert!(
        reasoner.generation > generation,
        "the saved definition was applied"
    );
    assert_eq!(reasoner.current_action, other);
    let live = world.resource::<UtilityEditor>().live.clone().expect("live");
    assert!(live.matches_document);
    assert_eq!(live.last_decision.and_then(|r| r.selected), Some(other.clone()));
    // The blackboard key the reasoner publishes follows.
    assert_eq!(
        play.world().get::<Blackboard>(agent).and_then(|b| b
            .values
            .get(regia_ai::utility_ecs::DEFAULT_UTILITY_ACTION_KEY)
            .cloned()),
        Some(BbValue::String(other))
    );

    // Play stops: the live view clears.
    pump_world(&mut world, None);
    assert!(world.resource::<UtilityEditor>().live.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The preview scores typed-in inputs through the runtime: the `.utility.ron` winner is
/// `Reasoner::explain`'s, the `.detutility.ron` winner `ArgMaxIdx`'s over `score_idx`.
#[test]
fn preview_scores_typed_inputs_through_the_runtime() {
    let def = UtilityAiDef::from_ron(GUARD).expect("fixture");
    let doc = UtilityDoc::Utility(def.clone());
    let inputs = vec![
        ("health".to_string(), 20.0),
        ("enemy_distance".to_string(), 10.0),
        ("threat".to_string(), 90.0),
    ];
    let p = preview(&doc, &inputs).expect("valid");
    let mut board = Blackboard::new();
    for (k, v) in &inputs {
        board.insert(k.clone(), *v);
    }
    let expected = regia_ai::Reasoner::new(&def).expect("valid").explain(&board, 0.0);
    assert_eq!(p, report_preview(&expected));
    assert_eq!(preview_inputs(&doc), vec!["enemy_distance", "health", "threat"]);

    let det = UtilityDoc::parse(UtilityKind::DetUtility, SKIRMISH).expect("fixture");
    let catalogue = regia_ai::det::UtilityCatalogue::from_ron_str(SKIRMISH).expect("fixture");
    for values in [[0.9_f32, 0.1, 0.2], [0.1, 0.9, 0.6], [0.5, 0.5, 0.5]] {
        let named: Vec<(String, f32)> = ["threat", "ammo", "distance"]
            .iter()
            .zip(values)
            .map(|(n, v)| ((*n).to_string(), v))
            .collect();
        let p = preview(&det, &named).expect("valid");
        let mut scores = Vec::new();
        regia_ai::det::score_options_idx(&catalogue, &values, |_| true, |_| 1.0, &mut scores);
        let mut decision = None;
        regia_ai::det::ArgMaxIdx.commit(&mut decision, &scores);
        assert_eq!(
            p.winner.as_deref(),
            decision.and_then(|i| catalogue.option_name(i))
        );
        for (row, (_, score)) in p.options.iter().zip(&scores) {
            assert_eq!(row.score.to_bits(), score.to_bits());
        }
    }
}

/// egui may run the panel's UI more than once per frame: the panel draws headless in every state,
/// and the preview is computed at most once per frame and only when something changed.
#[test]
fn the_panel_draws_headless_and_previews_once_per_frame() {
    let ctx = egui::Context::default();
    let mut world = edit_world();
    let frame = |world: &mut World| -> usize {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 900.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| panel::utility_editor_panel(ui, world));
        output.textures_delta.clear();
        ctx.tessellate(output.shapes, output.pixels_per_point).len()
    };
    assert!(frame(&mut world) > 0, "nothing open");
    let (dir, file) = fixture("utility-editor-draw", "guard.utility.ron", GUARD);
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    world.resource_mut::<UtilityEditor>().selected = Some(1);
    assert!(frame(&mut world) > 0, "a document with a selection");
    let (dir2, det_file) = fixture("utility-editor-draw-det", "skirmish.detutility.ron", SKIRMISH);
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": det_file.display().to_string() }),
    );
    world.resource_mut::<UtilityEditor>().selected = Some(1);
    for _ in 0..3 {
        assert!(frame(&mut world) > 0, "a catalogue");
    }
    let runs = world.resource::<UtilityEditor>().ui.preview_runs;
    // The guard document's first frame and the catalogue's first frame; the two repeat frames reuse it.
    assert_eq!(runs, 2, "at most once per frame and only on change");
    // A play session with a reasoner draws the live section.
    let def = UtilityAiDef::from_ron(GUARD).expect("fixture");
    let (mut play, _) = play_world(&def, "ai/guard.utility.ron", &[("health", 50.0)]);
    play.update();
    play.update();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    pump_world(&mut world, Some(play.world_mut()));
    assert!(frame(&mut world) > 0, "while playing");
    for d in [dir, dir2] {
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn method_names_are_unique_and_namespaced() {
    let names: Vec<&str> = agent::methods().iter().map(|(s, _)| s.name).collect();
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len());
    assert!(names.iter().all(|n| n.starts_with("editor.utility_")));
    assert_eq!(names.len(), 4);
}

#[test]
fn kinds_come_from_the_suffix() {
    assert_eq!(
        UtilityKind::of_path("a/b.utility.ron"),
        Some(UtilityKind::Utility)
    );
    assert_eq!(
        UtilityKind::of_path("a/b.detutility.ron"),
        Some(UtilityKind::DetUtility)
    );
    assert_eq!(
        UtilityKind::of_path("a/b.DETUTILITY.RON"),
        Some(UtilityKind::DetUtility)
    );
    assert_eq!(UtilityKind::of_path("a/b.bt.ron"), None);
    // A new document starts valid in both formats.
    for kind in [UtilityKind::Utility, UtilityKind::DetUtility] {
        assert_eq!(UtilityDoc::starter(kind).issue(), None, "{kind:?}");
    }
}

/// Autosave keeps an unsaved document, invalid ones too, and Restore reopens it unsaved.
#[test]
fn autosave_snapshots_an_unsaved_document_and_restore_reopens_it() {
    let provider = autosave::PROVIDER;
    for (name, text, op) in [
        (
            "guard.utility.ron",
            GUARD,
            json!({ "op": "set_option", "option": 1, "momentum": 0.25 }),
        ),
        (
            "skirmish.detutility.ron",
            SKIRMISH,
            json!({ "op": "add_input", "name": "morale" }),
        ),
    ] {
        let (dir, file) = fixture("utility-editor-autosave", name, text);
        let mut world = edit_world();
        ok(
            &mut world,
            "editor.utility_open",
            json!({ "path": file.display().to_string() }),
        );
        assert!(
            (provider.dirty)(&world).is_empty(),
            "{name}: a just-opened file is clean"
        );
        ok(&mut world, "editor.utility_edit", json!({ "ops": [op] }));
        let snapshots = (provider.snapshot)(&world);
        assert_eq!(snapshots.len(), 1, "{name}");
        let mut fresh = edit_world();
        (provider.restore)(&mut fresh, &snapshots[0].key, &snapshots[0].bytes).expect("restores");
        assert_eq!(
            doc(&fresh),
            doc(&world),
            "{name}: the recovered document is the edited one"
        );
        let editor = fresh.resource::<UtilityEditor>();
        assert!(editor.dirty(), "{name}: recovered, not saved");
        assert_eq!(editor.path.as_deref(), Some(file.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }
    // An invalid document is kept too (the save would refuse it).
    let mut world = edit_world();
    ok(&mut world, "editor.utility_open", json!({ "create": true }));
    world.resource_mut::<UtilityEditor>().doc = Some(UtilityDoc::Utility(UtilityAiDef::default()));
    let snapshots = (provider.snapshot)(&world);
    assert_eq!(snapshots.len(), 1);
    let mut fresh = edit_world();
    (provider.restore)(&mut fresh, &snapshots[0].key, &snapshots[0].bytes).expect("restores");
    assert_eq!(doc(&fresh).issue().map(|i| i.code), Some("empty".to_string()));
}

fn file_bytes(path: &std::path::Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// A hand-authored catalogue: a comment, omitted defaults, and option order `hold` then `advance`
/// (alphabetical order would put `advance` first; that order is the tie break).
fn commented_skirmish() -> String {
    format!("// hold before advance: the tie order is sim state\n{SKIRMISH}")
}

/// Review: fields the panel does not edit, and option/consideration/input order, survive a save.
#[test]
fn review_unshown_fields_and_order_survive_a_save() {
    let text = r#"(
    format_version: 1,
    description: "keep-this-description",
    seed: 99,
    actions: [
        (
            name: "attack",
            considerations: [
                (
                    key: "health",
                    min: 0.0,
                    max: 1.0,
                    curve: (
                        kind: Piecewise,
                        points: [(x: 0.0, y: 0.0), (x: 0.2, y: 1.0), (x: 1.0, y: 0.4)],
                    ),
                ),
            ],
            cooldown: 1.5,
            momentum: 0.25,
        ),
    ],
)
"#;
    let (dir, file) = fixture("utility-review-unshown", "guard.utility.ron", text);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_curve", "option": 0, "consideration": 0, "slope": 0.5 }] }),
    );
    ok(&mut world, "editor.utility_save", json!({}));
    let saved = std::fs::read_to_string(&file).expect("saved");
    let UtilityDoc::Utility(def) = UtilityDoc::parse(UtilityKind::Utility, &saved).expect("reloads") else {
        panic!("a .utility.ron");
    };
    assert_eq!(def.description, "keep-this-description");
    assert_eq!(def.seed, 99, "seed is hidden while selection is Best");
    assert_eq!(def.actions[0].cooldown, 1.5);
    assert_eq!(def.actions[0].momentum, 0.25);
    assert_eq!(def.actions[0].considerations[0].curve.slope, 0.5);
    let points: Vec<(f32, f32)> = def.actions[0].considerations[0]
        .curve
        .points
        .iter()
        .map(|p| (p.x, p.y))
        .collect();
    assert_eq!(
        points,
        vec![(0.0, 0.0), (0.2, 1.0), (1.0, 0.4)],
        "piecewise points are not on the panel; a slope edit must keep them"
    );

    let (det_dir, det_file) = fixture("utility-review-order", "skirmish.detutility.ron", SKIRMISH);
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": det_file.display().to_string() }),
    );
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_description", "text": "renamed-catalogue" }] }),
    );
    ok(&mut world, "editor.utility_save", json!({}));
    let saved = std::fs::read_to_string(&det_file).expect("saved");
    let UtilityDoc::DetUtility(file_doc) =
        UtilityDoc::parse(UtilityKind::DetUtility, &saved).expect("reloads")
    else {
        panic!("a .detutility.ron");
    };
    assert_eq!(file_doc.name, "renamed-catalogue");
    assert_eq!(
        file_doc
            .inputs
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        ["threat", "ammo", "distance"],
        "input index is the sim's input-slice order"
    );
    assert_eq!(file_doc.options[0].name, "hold");
    assert_eq!(file_doc.options[1].name, "advance");
    assert_eq!(
        file_doc.options[0]
            .considerations
            .iter()
            .map(|c| c.input.as_str())
            .collect::<Vec<_>>(),
        ["threat", "ammo"]
    );
    assert!(file_doc.options[0].considerations[1].multiplier);
    assert_eq!(file_doc.options[1].min_score, 0.1);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&det_dir);
}

/// Review: saving a file the panel did not edit must write the same bytes back.
#[test]
fn review_untouched_save_keeps_the_file_bytes() {
    let text = commented_skirmish();
    let (dir, file) = fixture("utility-review-bytes", "skirmish.detutility.ron", &text);
    let original = file_bytes(&file);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    assert!(!world.resource::<UtilityEditor>().dirty(), "open is not an edit");
    ok(&mut world, "editor.utility_save", json!({}));
    let written = file_bytes(&file);
    let wrote = String::from_utf8_lossy(&written).into_owned();
    let original_len = original.len();
    assert_eq!(
        written, original,
        "untouched save rewrote a frozen .detutility.ron\n--- wrote ---\n{wrote}\n--- original ended at {original_len} bytes ---"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Review: the writer is stable, so a second save of what this editor just wrote matches the first.
#[test]
fn review_a_second_save_matches_the_first() {
    let (dir, file) = fixture("utility-review-second", "skirmish.detutility.ron", SKIRMISH);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    ok(&mut world, "editor.utility_save", json!({}));
    let first = file_bytes(&file);
    ok(&mut world, "editor.utility_save", json!({}));
    assert_eq!(
        file_bytes(&file),
        first,
        "two saves of an unchanged document differ"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Review: a `.utility.ron` typo field the serde struct ignores must still be in the file after Save.
#[test]
fn review_utility_unknown_field_survives_an_untouched_save() {
    let text = r#"(
    format_version: 1,
    description: "keep-this-description",
    seed: 99,
    actions: [(name: "attack", weigth: 2.0, considerations: [(key: "health", min: 0.0, max: 1.0)])],
)
"#;
    let (dir, file) = fixture("utility-review-unknown", "guard.utility.ron", text);
    let mut world = edit_world();
    let opened = ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    assert_eq!(opened["valid"], true, "{opened}");
    ok(&mut world, "editor.utility_save", json!({}));
    let saved = std::fs::read_to_string(&file).expect("saved");
    assert!(
        saved.contains("keep-this-description"),
        "description was dropped: {saved}"
    );
    assert!(
        saved.contains("weigth"),
        "untouched save dropped the unknown field `weigth` (the panel shows weight 1 and never warns): {saved}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Review: undo after a save puts the previous bytes back on disk.
#[test]
fn review_undo_after_save_restores_the_file_bytes() {
    let text = commented_skirmish();
    let (dir, file) = fixture("utility-review-undo", "skirmish.detutility.ron", &text);
    let original = file_bytes(&file);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    let opened = doc(&world);
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_consideration", "option": 1, "consideration": 0, "weight": 9.0 }] }),
    );
    ok(&mut world, "editor.utility_save", json!({}));
    assert_ne!(file_bytes(&file), original, "the save did not change the file");
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(doc(&world), opened, "undo restores the in-memory document");
    assert_eq!(
        file_bytes(&file),
        original,
        "undo after save left the edited catalogue on disk"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same catalogue with the options swapped, so a silent overwrite changes the tie order.
const SWAPPED_SKIRMISH: &str = r#"(
    format_version: 1,
    name: "external-order",
    inputs: [(name: "threat"), (name: "ammo"), (name: "distance")],
    options: [
        (
            name: "advance",
            min_score: 0.1,
            considerations: [
                (input: "distance", curve: (kind: Logistic, m: 8.0, k: 0.5), weight: 2.0),
                (input: "threat", curve: (kind: Band, b: 0.3, c: 0.2)),
            ],
        ),
        (
            name: "hold",
            considerations: [
                (input: "threat", curve: (kind: InverseQuadratic)),
                (input: "ammo", curve: (kind: Linear, m: 1.0), multiplier: true),
            ],
        ),
    ],
)
"#;

/// Review: a file that changes on disk while the panel is open is not overwritten without a choice.
#[test]
fn review_an_external_edit_is_not_overwritten_without_a_choice() {
    // Clean document: Save is enabled, and the file was replaced underneath.
    let (dir, file) = fixture(
        "utility-review-external-clean",
        "skirmish.detutility.ron",
        SKIRMISH,
    );
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    std::fs::write(&file, SWAPPED_SKIRMISH).expect("external edit");
    let outcome = call(&mut world, "editor.utility_save", json!({}));
    let on_disk = std::fs::read_to_string(&file).expect("disk");
    assert!(
        outcome.is_err() || on_disk.contains("external-order"),
        "clean Save overwrote a catalogue that changed on disk (tie order advance then hold): {on_disk}"
    );
    assert!(
        world
            .resource::<UtilityEditor>()
            .doc
            .as_ref()
            .is_some_and(|d| d.option_name(0) == Some("hold")),
        "the panel's copy of the file was dropped"
    );

    // Dirty document: the panel's edit and the disk edit must both still exist.
    let (dir2, file2) = fixture(
        "utility-review-external-dirty",
        "skirmish.detutility.ron",
        SKIRMISH,
    );
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file2.display().to_string() }),
    );
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_description", "text": "panel-edit" }] }),
    );
    assert!(world.resource::<UtilityEditor>().dirty());
    std::fs::write(&file2, SWAPPED_SKIRMISH).expect("external edit");
    let outcome = call(&mut world, "editor.utility_save", json!({}));
    let on_disk = std::fs::read_to_string(&file2).expect("disk");
    let panel_kept = world
        .resource::<UtilityEditor>()
        .doc
        .as_ref()
        .is_some_and(|d| matches!(d, UtilityDoc::DetUtility(file) if file.name == "panel-edit"));
    assert!(panel_kept, "the unsaved panel edit was dropped");
    assert!(
        outcome.is_err() || on_disk.contains("external-order"),
        "Save all / Save wrote the panel over the disk catalogue with no conflict: {on_disk}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

fn refuse(world: &mut World, ops: &[UtilityOp], code_expect: &str) {
    let before = doc(world);
    let depth = world.resource::<UndoStack>().undo_depth();
    let err = edit(world, "bad", None, ops).expect_err("the runtime refuses this edit");
    assert_eq!(err.reason, "invalid_asset");
    assert_eq!(err.code.as_deref(), Some(code_expect));
    assert_eq!(doc(world), before, "a refused edit changed the document");
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth,
        "a refused edit pushed undo"
    );
}

/// Review: NaN, infinity, an empty name, a duplicate name and an unknown input are not written.
///
/// Weight 0 is legal in both formats (a `.utility.ron` action weight of 0 disables it; a
/// `.detutility.ron` weight only has to be finite), so this test expects that edit to land.
#[test]
fn review_invalid_edits_are_refused_and_not_written() {
    let (dir, file) = fixture("utility-review-invalid", "guard.utility.ron", GUARD);
    let original = file_bytes(&file);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    refuse(
        &mut world,
        &[UtilityOp::SetCurve {
            option: 0,
            consideration: 0,
            kind: None,
            slope: Some(f32::NAN),
            exponent: None,
            x_shift: None,
            y_shift: None,
            points: None,
            m: None,
            k: None,
            b: None,
            c: None,
        }],
        "bad_curve",
    );
    refuse(
        &mut world,
        &[UtilityOp::SetCurve {
            option: 0,
            consideration: 0,
            kind: None,
            slope: Some(f32::INFINITY),
            exponent: None,
            x_shift: None,
            y_shift: None,
            points: None,
            m: None,
            k: None,
            b: None,
            c: None,
        }],
        "bad_curve",
    );
    let err = call(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_option", "option": 0, "name": "" }] }),
    )
    .expect_err("empty name");
    assert_eq!(reason(&err), "invalid_asset");
    assert_eq!(code(&err), "empty_name");
    let err = call(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_option", "option": 1, "name": "attack" }] }),
    )
    .expect_err("duplicate");
    assert_eq!(code(&err), "duplicate_name");
    assert_eq!(file_bytes(&file), original, "a refused edit wrote the file");

    edit(
        &mut world,
        "disable",
        None,
        &[UtilityOp::SetOption {
            option: 0,
            name: None,
            weight: Some(0.0),
            cooldown: None,
            momentum: None,
            min_score: None,
        }],
    )
    .expect("weight 0 disables a .utility.ron action; the format allows it");
    assert!(doc(&world).issue().is_none());

    let (det_dir, det_file) = fixture("utility-review-invalid-det", "skirmish.detutility.ron", SKIRMISH);
    let det_original = file_bytes(&det_file);
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": det_file.display().to_string() }),
    );
    refuse(
        &mut world,
        &[UtilityOp::SetCurve {
            option: 0,
            consideration: 0,
            kind: None,
            slope: None,
            exponent: None,
            x_shift: None,
            y_shift: None,
            points: None,
            m: Some(f32::NAN),
            k: None,
            b: None,
            c: None,
        }],
        "det_utility_non_finite",
    );
    refuse(
        &mut world,
        &[UtilityOp::SetCurve {
            option: 0,
            consideration: 0,
            kind: None,
            slope: None,
            exponent: None,
            x_shift: None,
            y_shift: None,
            points: None,
            m: Some(f32::NEG_INFINITY),
            k: None,
            b: None,
            c: None,
        }],
        "det_utility_non_finite",
    );
    refuse(
        &mut world,
        &[UtilityOp::SetOption {
            option: 0,
            name: Some(String::new()),
            weight: None,
            cooldown: None,
            momentum: None,
            min_score: None,
        }],
        "det_utility_bad_name",
    );
    refuse(
        &mut world,
        &[UtilityOp::SetOption {
            option: 1,
            name: Some("hold".into()),
            weight: None,
            cooldown: None,
            momentum: None,
            min_score: None,
        }],
        "det_utility_duplicate_name",
    );
    refuse(
        &mut world,
        &[UtilityOp::SetConsideration {
            option: 0,
            consideration: 0,
            input: Some("morale".into()),
            min: None,
            max: None,
            weight: None,
            multiplier: None,
        }],
        "det_utility_unknown_input",
    );
    edit(
        &mut world,
        "zero",
        None,
        &[UtilityOp::SetConsideration {
            option: 1,
            consideration: 0,
            input: None,
            min: None,
            max: None,
            weight: Some(0.0),
            multiplier: None,
        }],
    )
    .expect("a finite weight of 0 is legal on a .detutility.ron consideration");
    assert_eq!(
        file_bytes(&det_file),
        det_original,
        "a refused catalogue edit wrote the file"
    );

    let broken = r#"(
    format_version: 1,
    name: "x",
    nope: 1,
    inputs: [(name: "need")],
    options: [(name: "idle", considerations: [(input: "need", curve: (kind: Linear, m: 1.0))])],
)
"#;
    let (bad_dir, bad_file) = fixture("utility-review-unknown-det", "bad.detutility.ron", broken);
    let bad_original = file_bytes(&bad_file);
    let err = call(
        &mut world,
        "editor.utility_open",
        json!({ "path": bad_file.display().to_string() }),
    )
    .expect_err("unknown field");
    assert_eq!(reason(&err), "open_failed");
    assert_eq!(code(&err), "det_utility_parse");
    assert_eq!(file_bytes(&bad_file), bad_original);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&det_dir);
    let _ = std::fs::remove_dir_all(&bad_dir);
}

/// Review: degenerate curves (zero band, flat plateau, duplicate piecewise x, NaN, a logit of
/// exponent 0) sample and tessellate. The plot must not panic.
#[test]
fn review_degenerate_curves_plot_without_panicking() {
    let mut utility = UtilityAiDef::from_ron(GUARD).expect("fixture");
    utility.actions[0].considerations[0].curve.kind = regia_ai::CurveKind::Logit;
    utility.actions[0].considerations[0].curve.exponent = 0.0;
    utility.actions[0].considerations[0].curve.slope = 1.0;
    utility.actions[0].considerations[1].curve.kind = regia_ai::CurveKind::Piecewise;
    utility.actions[0].considerations[1].curve.points = vec![
        regia_ai::CurvePoint { x: 0.5, y: 0.0 },
        regia_ai::CurvePoint { x: 0.5, y: 1.0 },
    ];
    utility.actions[1].considerations[0].curve.points.clear();
    utility.actions[1].considerations[0].curve.kind = regia_ai::CurveKind::Piecewise;
    utility.actions[1].considerations[0].curve.slope = f32::NAN;

    let mut det = UtilityDoc::parse(UtilityKind::DetUtility, SKIRMISH).expect("fixture");
    let UtilityDoc::DetUtility(file) = &mut det else {
        panic!("catalogue");
    };
    file.options[0].considerations[0].curve = regia_ai::det::CurveFile {
        kind: regia_ai::det::CurveKind::Band,
        m: f32::NAN,
        k: 0.0,
        b: 0.5,
        c: 0.0,
    };
    file.options[0].considerations[1].curve = regia_ai::det::CurveFile {
        kind: regia_ai::det::CurveKind::Plateau,
        m: f32::INFINITY,
        k: 0.0,
        b: 0.0,
        c: -1.0,
    };
    file.options[1].considerations[0].curve = regia_ai::det::CurveFile {
        kind: regia_ai::det::CurveKind::Logistic,
        m: 1.0e20,
        k: f32::NEG_INFINITY,
        b: 0.0,
        c: 0.0,
    };
    file.options[1].considerations[1].curve = regia_ai::det::CurveFile {
        kind: regia_ai::det::CurveKind::Linear,
        m: 0.0,
        k: f32::NAN,
        b: f32::NAN,
        c: f32::NAN,
    };
    for (option, consideration) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        let curve = det.curve(option, consideration).expect("curve");
        let samples = curve_samples(curve, PLOT_SAMPLES);
        assert_eq!(samples.len(), PLOT_SAMPLES);
        for [x, _] in samples {
            assert!(x.is_finite());
        }
    }

    let ctx = egui::Context::default();
    let mut world = edit_world();
    // The panel inserts this on draw; the test sets the document first.
    world.insert_resource(UtilityEditor::default());
    let draw = |world: &mut World| {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 900.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| panel::utility_editor_panel(ui, world));
        output.textures_delta.clear();
        ctx.tessellate(output.shapes, output.pixels_per_point).len()
    };
    world.resource_mut::<UtilityEditor>().doc = Some(UtilityDoc::Utility(utility));
    world.resource_mut::<UtilityEditor>().selected = Some(0);
    assert!(draw(&mut world) > 0, "degenerate .utility.ron curves");
    world.resource_mut::<UtilityEditor>().selected = Some(1);
    assert!(draw(&mut world) > 0, "empty piecewise and a NaN slope");
    world.resource_mut::<UtilityEditor>().doc = Some(det);
    world.resource_mut::<UtilityEditor>().selected = Some(0);
    assert!(draw(&mut world) > 0, "NaN band and a zero plateau");
    world.resource_mut::<UtilityEditor>().selected = Some(1);
    assert!(draw(&mut world) > 0, "non-finite logistic and linear");
}

/// ADR-8691 (finding A): a `.utility.ron` field the format does not know is named at open and in
/// the state; an untouched Save keeps it, an edit's Save is refused (`unknown_field`, naming it)
/// and writes nothing, and `drop_unknown_fields` writes the canonical text without it.
#[test]
fn fix_unknown_field_is_named_and_refuses_a_rewriting_save() {
    let text = r#"(
    format_version: 1,
    seed: 99,
    actions: [(name: "attack", weigth: 2.0, considerations: [(key: "health", min: 0.0, max: 1.0)])],
)
"#;
    let (dir, file) = fixture("utility-fix-unknown", "guard.utility.ron", text);
    let mut world = edit_world();
    let opened = ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    assert_eq!(opened["unknown_fields"], json!(["actions[0].weigth"]), "{opened}");
    let state = ok(&mut world, "editor.utility_state", json!({}));
    assert_eq!(state["unknown_fields"], json!(["actions[0].weigth"]));
    // An untouched save keeps the file as it is.
    let out = ok(&mut world, "editor.utility_save", json!({}));
    assert_eq!(out["wrote"], false, "{out}");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), text);

    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_seed", "seed": 5 }] }),
    );
    let err = call(&mut world, "editor.utility_save", json!({})).expect_err("refused");
    assert_eq!(reason(&err), "unknown_field");
    assert!(err.message.contains("weigth"), "{}", err.message);
    assert_eq!(
        std::fs::read_to_string(&file).expect("read"),
        text,
        "nothing was written"
    );
    assert!(world.resource::<UtilityEditor>().dirty(), "the edit is kept");

    let out = ok(
        &mut world,
        "editor.utility_save",
        json!({ "drop_unknown_fields": true }),
    );
    assert_eq!(out["wrote"], true);
    let saved = std::fs::read_to_string(&file).expect("read");
    assert!(!saved.contains("weigth"), "{saved}");
    assert!(saved.contains("seed: 5"), "{saved}");
    assert!(world.resource::<UtilityEditor>().unknown_fields().is_empty());

    // A file with only known fields (every field spelled out, or defaults omitted) has none.
    let (clean_dir, clean) = fixture("utility-fix-known", "guard.utility.ron", GUARD);
    let opened = ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": clean.display().to_string() }),
    );
    assert_eq!(opened["unknown_fields"], json!([]), "{opened}");
    let canonical = doc(&world).to_canonical().expect("valid");
    std::fs::write(&clean, &canonical).expect("canonical");
    let opened = ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": clean.display().to_string() }),
    );
    assert_eq!(opened["unknown_fields"], json!([]), "{opened}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&clean_dir);
}

/// ADR-8691 (finding A): Save as of an unchanged document copies the file's bytes (comment and
/// omitted defaults kept) and adds no undo step.
#[test]
fn fix_save_as_of_an_untouched_document_copies_the_file_bytes() {
    let text = commented_skirmish();
    let (dir, file) = fixture("utility-fix-save-as", "skirmish.detutility.ron", &text);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    let copy = dir.join("ai").join("copy.detutility.ron");
    let out = ok(
        &mut world,
        "editor.utility_save",
        json!({ "path": copy.display().to_string() }),
    );
    assert_eq!(out["wrote"], true);
    assert_eq!(file_bytes(&copy), text.as_bytes());
    assert_eq!(
        world.resource::<UtilityEditor>().path.as_deref(),
        Some(copy.as_path())
    );
    assert!(!world.resource::<UtilityEditor>().dirty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// ADR-8691 (finding C): the watcher's change of the open file reloads a clean document; with
/// unsaved edits it keeps them and raises the prompt, Save is refused `disk_changed`, and Keep mine
/// (`overwrite`) writes the panel's text; undo of that save puts the other author's bytes back.
#[test]
fn fix_watcher_reloads_a_clean_document_and_prompts_a_dirty_one() {
    let (dir, file) = fixture("utility-fix-watch", "skirmish.detutility.ron", SKIRMISH);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    // The editor's own untouched state: a change event without a byte change does nothing.
    let revision = world.resource::<UtilityEditor>().revision;
    on_file_changed(&mut world, &file);
    assert_eq!(world.resource::<UtilityEditor>().revision, revision);

    // Clean: reload.
    std::fs::write(&file, SWAPPED_SKIRMISH).expect("external edit");
    assert_eq!(
        ok(&mut world, "editor.utility_state", json!({}))["disk_changed"],
        true
    );
    on_file_changed(&mut world, &file);
    assert_eq!(doc(&world).option_name(0), Some("advance"), "reloaded");
    let state = ok(&mut world, "editor.utility_state", json!({}));
    assert_eq!(state["dirty"], false);
    assert_eq!(state["disk_changed"], false);
    assert_eq!(state["disk_conflict"], false);

    // Dirty: prompt, keep the edit, refuse Save.
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_description", "text": "panel-edit" }] }),
    );
    std::fs::write(&file, SKIRMISH).expect("second external edit");
    on_file_changed(&mut world, &file);
    let state = ok(&mut world, "editor.utility_state", json!({}));
    assert_eq!(state["disk_conflict"], true, "{state}");
    assert_eq!(state["description"], "panel-edit", "the unsaved edit is kept");
    let err = call(&mut world, "editor.utility_save", json!({})).expect_err("conflict");
    assert_eq!(reason(&err), "disk_changed");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), SKIRMISH);

    // Keep mine.
    let out = ok(&mut world, "editor.utility_save", json!({ "overwrite": true }));
    assert_eq!(out["wrote"], true);
    let mine = std::fs::read_to_string(&file).expect("read");
    assert!(mine.contains("panel-edit"), "{mine}");
    let state = ok(&mut world, "editor.utility_state", json!({}));
    assert_eq!(state["disk_conflict"], false);
    assert_eq!(state["dirty"], false);
    // The editor's own write is not an external change.
    let revision = world.resource::<UtilityEditor>().revision;
    on_file_changed(&mut world, &file);
    assert_eq!(world.resource::<UtilityEditor>().revision, revision);
    assert!(!world.resource::<UtilityEditor>().disk_conflict());

    // Undo of the overwrite restores the bytes it replaced (the other author's).
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), SKIRMISH);
    let _ = std::fs::remove_dir_all(&dir);
}

/// ADR-8691 (finding C): Save all (the document provider's save hook) refuses a file that changed
/// on disk and keeps both the file and the unsaved edit.
#[test]
fn fix_save_all_refuses_a_file_that_changed_on_disk() {
    let (dir, file) = fixture("utility-fix-save-all", "skirmish.detutility.ron", SKIRMISH);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_description", "text": "panel-edit" }] }),
    );
    std::fs::write(&file, SWAPPED_SKIRMISH).expect("external edit");
    let key = crate::doc_autosave::DocKey::new(autosave::KIND, Some(file.as_path()));
    let err = autosave::save(&mut world, &key).expect_err("Save all refuses");
    assert!(err.starts_with("disk_changed"), "{err}");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), SWAPPED_SKIRMISH);
    assert!(world.resource::<UtilityEditor>().dirty());
    assert!(world.resource::<UtilityEditor>().disk_conflict());
    let _ = std::fs::remove_dir_all(&dir);
}

/// ADR-8691 (finding B): undo of a saved edit puts the previous file bytes back and hands the
/// restored `.utility.ron` to the running agents; redo writes the saved bytes and hands that back.
#[test]
fn fix_undo_and_redo_of_a_save_move_the_file_and_the_running_agents() {
    let text = format!("// guard tuning\n{GUARD}");
    let (dir, file) = fixture("utility-fix-undo-push", "guard.utility.ron", &text);
    let def = UtilityAiDef::from_ron(GUARD).expect("fixture");
    let (mut play, agent) = play_world(&def, "ai/guard.utility.ron", &[("health", 80.0)]);
    play.update();
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_option", "option": 0, "weight": 0.25 }] }),
    );
    ok(&mut world, "editor.utility_save", json!({}));
    let saved = file_bytes(&file);
    pump_world(&mut world, Some(play.world_mut()));
    for _ in 0..3 {
        play.update();
    }
    let running = |play: &App| {
        play.world()
            .get::<UtilityReasoner>(agent)
            .and_then(UtilityReasoner::reasoner)
            .map(|r| r.def().actions[0].weight)
    };
    assert_eq!(running(&play), Some(0.25));

    assert!(
        crate::command::undo_world(&mut world),
        "one undo: the edit and its save"
    );
    assert_eq!(file_bytes(&file), text.as_bytes(), "undo restored the file bytes");
    assert!(
        !world.resource::<UtilityEditor>().dirty(),
        "the document matches the file again"
    );
    pump_world(&mut world, Some(play.world_mut()));
    for _ in 0..3 {
        play.update();
    }
    assert_eq!(
        running(&play),
        Some(1.0),
        "the running agents got the restored definition"
    );

    assert!(crate::command::redo_world(&mut world));
    assert_eq!(file_bytes(&file), saved, "redo wrote the saved bytes again");
    assert!(!world.resource::<UtilityEditor>().dirty());
    pump_world(&mut world, Some(play.world_mut()));
    for _ in 0..3 {
        play.update();
    }
    assert_eq!(running(&play), Some(0.25));
    let _ = std::fs::remove_dir_all(&dir);
}

/// ADR-8691 (finding B): undo after the file changed on disk since the save does not write over the
/// other author's bytes; it says so and raises the prompt.
#[test]
fn fix_undo_of_a_save_keeps_a_file_that_changed_since() {
    let (dir, file) = fixture("utility-fix-undo-conflict", "skirmish.detutility.ron", SKIRMISH);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_description", "text": "panel-edit" }] }),
    );
    ok(&mut world, "editor.utility_save", json!({}));
    std::fs::write(&file, SWAPPED_SKIRMISH).expect("external edit");
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), SWAPPED_SKIRMISH);
    let editor = world.resource::<UtilityEditor>();
    assert!(editor.disk_conflict());
    assert!(editor.toast.contains("did not restore"), "{}", editor.toast);
    let _ = std::fs::remove_dir_all(&dir);
}

/// ADR-8691 (finding B): undo of an edit saved as a new file returns the editor to the original
/// file, clean, and leaves the new file in place; redo makes the new file the document's again
/// without rewriting it.
#[test]
fn fix_undo_of_a_save_as_returns_to_the_original_file() {
    let (dir, file) = fixture("utility-fix-undo-save-as", "skirmish.detutility.ron", SKIRMISH);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    let opened = doc(&world);
    ok(
        &mut world,
        "editor.utility_edit",
        json!({ "ops": [{ "op": "set_description", "text": "copy" }] }),
    );
    let copy = dir.join("ai").join("copy.detutility.ron");
    ok(
        &mut world,
        "editor.utility_save",
        json!({ "path": copy.display().to_string() }),
    );
    let copied = file_bytes(&copy);
    assert!(crate::command::undo_world(&mut world));
    let editor = world.resource::<UtilityEditor>();
    assert_eq!(editor.path.as_deref(), Some(file.as_path()));
    assert_eq!(editor.doc.as_ref(), Some(&opened));
    assert!(!editor.dirty(), "back on the original file, unchanged");
    assert!(!editor.disk_changed());
    assert_eq!(std::fs::read_to_string(&file).expect("read"), SKIRMISH);
    assert_eq!(file_bytes(&copy), copied, "the created file stays");

    assert!(crate::command::redo_world(&mut world));
    let editor = world.resource::<UtilityEditor>();
    assert_eq!(editor.path.as_deref(), Some(copy.as_path()));
    assert!(!editor.dirty());
    assert!(!editor.disk_conflict(), "{}", editor.toast);
    assert_eq!(file_bytes(&copy), copied);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Piecewise points are added, moved, deleted and refused when x is not strictly increasing.
/// A refused edit leaves the document and the undo stack alone. Preview still scores, and undo
/// restores the points from before the add.
#[test]
fn kib_editor_utility_authoring_piecewise_add_move_delete_invalid_preview_undo() {
    let base = [[0.0, 0.0], [0.5, 1.0], [1.0, 0.0]];
    let added = apply_piecewise_edit(&base, PiecewiseEdit::Add).expect("add");
    assert_eq!(added.len(), 4);
    assert!(added[3][0] > added[2][0]);
    let moved = apply_piecewise_edit(
        &base,
        PiecewiseEdit::Set {
            index: 1,
            x: 0.4,
            y: 0.25,
        },
    )
    .expect("move the point inside its neighbors");
    assert_eq!(moved[1], [0.4, 0.25]);
    assert_eq!(
        apply_piecewise_edit(
            &base,
            PiecewiseEdit::Set {
                index: 1,
                x: 1.5,
                y: 0.2,
            },
        ),
        Err(PiecewiseEditError::InvalidOrder)
    );
    assert_eq!(
        apply_piecewise_edit(&[[0.0, 0.0], [1.0, 1.0]], PiecewiseEdit::Delete { index: 0 }),
        Err(PiecewiseEditError::TooFew)
    );
    assert_eq!(
        apply_piecewise_edit(&[], PiecewiseEdit::Add).expect("repair an empty curve"),
        vec![[0.0, 0.0], [1.0, 1.0]]
    );
    assert_eq!(
        apply_piecewise_edit(
            &[[0.0, 0.0], [1.0, 1.0], [0.5, 0.5]],
            PiecewiseEdit::Move { index: 2, to: 1 },
        )
        .expect("move a point into increasing order"),
        vec![[0.0, 0.0], [0.5, 0.5], [1.0, 1.0]]
    );
    assert_eq!(
        apply_piecewise_edit(&base, PiecewiseEdit::Move { index: 0, to: 2 }),
        Err(PiecewiseEditError::InvalidOrder)
    );
    assert_eq!(
        apply_piecewise_edit(
            &base,
            PiecewiseEdit::Set {
                index: 0,
                x: f32::NAN,
                y: 0.0,
            },
        ),
        Err(PiecewiseEditError::NonFinite)
    );

    let (dir, file) = fixture("utility-kib-piecewise", "guard.utility.ron", GUARD);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    let before = ok(&mut world, "editor.utility_state", json!({}));
    assert_eq!(before["piecewise_controls"], json!([]));
    let revision = before["revision"].as_u64().expect("revision");
    ok(
        &mut world,
        "editor.utility_edit",
        json!({
            "ops": [{
                "op": "set_curve",
                "option": 0,
                "consideration": 0,
                "kind": "Piecewise",
                "points": base,
            }]
        }),
    );
    let listed = ok(&mut world, "editor.utility_state", json!({}));
    assert_eq!(listed["piecewise_controls"][0]["option"], 0);
    assert_eq!(listed["piecewise_controls"][0]["points"], json!(base));
    ok(
        &mut world,
        "editor.utility_edit",
        json!({
            "ops": [{
                "op": "set_curve",
                "option": 0,
                "consideration": 0,
                "points": added,
            }]
        }),
    );
    let scored = ok(
        &mut world,
        "editor.utility_state",
        json!({ "preview": { "health": 40.0, "enemy_distance": 10.0, "threat": 80.0 } }),
    );
    assert!(
        scored["preview"]["options"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{scored}"
    );
    assert!(crate::command::undo_world(&mut world));
    let restored = ok(&mut world, "editor.utility_state", json!({}));
    assert_eq!(restored["piecewise_controls"][0]["points"], json!(base));
    let refused = call(
        &mut world,
        "editor.utility_edit",
        json!({
            "ops": [{
                "op": "set_curve",
                "option": 0,
                "consideration": 0,
                "points": [[1.0, 0.0], [0.0, 1.0]],
            }]
        }),
    )
    .expect_err("decreasing x");
    assert_eq!(reason(&refused), "invalid_asset");
    assert_eq!(
        world.resource::<UtilityEditor>().revision,
        restored["revision"]
            .as_u64()
            .expect("the state reports a revision")
    );
    assert!(world.resource::<UtilityEditor>().revision > revision);

    world.resource_mut::<UtilityEditor>().selected = Some(0);
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1100.0, 900.0),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| panel::utility_editor_panel(ui, &mut world));
    output.textures_delta.clear();
    assert!(!ctx.tessellate(output.shapes, output.pixels_per_point).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `.detutility.ron` live section is the catalogue explain of the typed inputs, including the
/// default zeros when the caller has not passed a preview.
#[test]
fn kib_editor_utility_authoring_catalogue_live() {
    let (dir, file) = fixture("utility-kib-catalogue-live", "skirmish.detutility.ron", SKIRMISH);
    let mut world = edit_world();
    ok(
        &mut world,
        "editor.utility_open",
        json!({ "path": file.display().to_string() }),
    );
    let state = ok(&mut world, "editor.utility_state", json!({}));
    assert!(
        state["catalogue_live"]["options"]
            .as_array()
            .is_some_and(|rows| rows.len() >= 2)
    );
    let row = &state["catalogue_live"]["options"][0]["considerations"][0];
    assert!(row.get("input").is_some(), "{row}");
    assert_eq!(row["raw"], json!(0.0));
    assert!(row.get("output").is_some(), "{row}");
    assert_eq!(state["piecewise_controls"], json!([]));
    let scored = ok(
        &mut world,
        "editor.utility_state",
        json!({ "preview": { "threat": 0.25, "ammo": 0.5, "distance": 0.75 } }),
    );
    let threat = scored["catalogue_live"]["options"]
        .as_array()
        .expect("options")
        .iter()
        .flat_map(|option| option["considerations"].as_array().into_iter().flatten())
        .find(|row| row["input"] == "threat")
        .expect("threat row");
    let raw = threat["raw"].as_f64().expect("raw");
    assert!((raw - 0.25).abs() < 1.0e-5, "{raw}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Canonical catalogue bytes have no CR, CRLF input writes the same text as LF input, an unknown
/// field is refused, and the editor saves the runtime writer's text.
#[test]
fn kib_editor_utility_authoring_catalogue_bytes_match_across_endings() {
    let catalogue = regia_ai::det::UtilityCatalogue::from_ron_str(SKIRMISH).expect("fixture");
    let lf = catalogue.to_ron();
    assert!(!lf.contains('\r'), "{lf}");
    assert_eq!(catalogue.to_ron(), lf);
    let crlf = SKIRMISH.replace('\n', "\r\n");
    let from_crlf = regia_ai::det::UtilityCatalogue::from_ron_str(&crlf).expect("CRLF input");
    assert_eq!(from_crlf.to_ron(), lf);
    let unknown = SKIRMISH.replacen("name: \"skirmish\"", "name: \"skirmish\", extra: 1", 1);
    assert!(regia_ai::det::UtilityCatalogue::from_ron_str(&unknown).is_err());
    let doc = UtilityDoc::parse(UtilityKind::DetUtility, SKIRMISH).expect("doc");
    assert_eq!(doc.to_canonical().expect("canonical"), lf);
    let from_crlf_doc = UtilityDoc::parse(UtilityKind::DetUtility, &crlf).expect("crlf doc");
    assert_eq!(from_crlf_doc.to_canonical().expect("canonical"), lf);
}
