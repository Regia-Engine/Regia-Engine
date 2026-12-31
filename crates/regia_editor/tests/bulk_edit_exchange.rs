// SPDX-License-Identifier: MPL-2.0
//! The Bulk Edit grid's round trip through a spreadsheet, over the agent protocol: an export is
//! edited as text and imported as one undo step, and the answer accounts for every cell.

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::command::UndoStack;
use serde_json::{Value, json};

/// A component with one field of each kind a spreadsheet treats differently.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct Stats {
    hp: f32,
    armor: i32,
    active: bool,
    title: String,
    offset: Vec3,
}

/// Another component, for an import into the wrong grid.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct Other {
    hp: f32,
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_type::<Stats>();
    app.register_type::<Other>();
    app.init_resource::<UndoStack>();
    regia_editor::agent_ext::install(app.world_mut());
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params)
}

fn reason(result: Result<Value, RpcError>) -> String {
    match result {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(error) => error
            .data
            .as_ref()
            .and_then(|data| data.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

/// Values that are easy to damage on the way through text: a fraction with no short decimal form,
/// text with tabs, line breaks and quotes, and text that reads as a number.
fn spawn_rows(world: &mut World) -> Vec<Entity> {
    let titles = ["plain", "a\ttab", "two\nlines \"quoted\"", "012", ""];
    titles
        .iter()
        .enumerate()
        .map(|(i, title)| {
            world
                .spawn(Stats {
                    hp: 0.1 + i as f32 / 3.0,
                    armor: i as i32 - 2,
                    active: i % 2 == 0,
                    title: (*title).to_owned(),
                    offset: Vec3::new(i as f32, 0.7, -1.0e-7),
                })
                .id()
        })
        .collect()
}

fn stats(world: &World, rows: &[Entity]) -> Vec<Stats> {
    rows.iter()
        .map(|entity| world.get::<Stats>(*entity).expect("row has Stats").clone())
        .collect()
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

fn open(world: &mut World, rows: &[Entity], component: &str) {
    let bits: Vec<u64> = rows.iter().map(|e| e.to_bits()).collect();
    call(
        world,
        "editor.bulk_edit_open",
        json!({ "entities": bits, "component": component }),
    )
    .expect("open");
}

fn export(world: &mut World, params: Value) -> String {
    let answer = call(world, "editor.bulk_edit_export", params).expect("export");
    answer["tsv"].as_str().expect("tsv text").to_owned()
}

fn import(world: &mut World, tsv: &str) -> Result<Value, RpcError> {
    call(world, "editor.bulk_edit_import", json!({ "tsv": tsv }))
}

/// Acceptance: importing an unchanged export changes nothing, and says so for every cell.
#[test]
fn an_unchanged_export_imports_as_no_change() {
    let mut app = app();
    let world = app.world_mut();
    let rows = spawn_rows(world);
    open(world, &rows, "Stats");
    let before = stats(world, &rows);
    let depth_before = depth(world);

    let tsv = export(world, json!({}));
    let report = import(world, &tsv).expect("import");

    // Five rows of hp, armor, active, title and the three lanes of offset.
    assert_eq!(report["cells"], json!(35), "{report}");
    assert_eq!(report["unchanged"], json!(35), "{report}");
    for count in ["applied", "skipped", "failed"] {
        assert_eq!(report[count], json!(0), "{count}: {report}");
    }
    assert_eq!(report["changes"], json!([]));
    assert_eq!(report["problems"], json!([]));
    assert_eq!(stats(world, &rows), before);
    assert_eq!(depth(world), depth_before, "no undo step for no change");
    assert_eq!(export(world, json!({})), tsv, "the export is stable");
}

/// Acceptance: an edited export applies its good cells in one undo step, and the report names
/// every applied, skipped and failed cell.
#[test]
fn an_edited_export_applies_in_one_undo_step_with_an_exact_report() {
    let mut app = app();
    let world = app.world_mut();
    let rows = spawn_rows(world);
    open(world, &rows, "Stats");
    let before = stats(world, &rows);
    let depth_before = depth(world);

    let tsv = export(world, json!({ "columns": ["hp", "armor", "active"] }));
    let mut lines: Vec<Vec<String>> = tsv
        .lines()
        .map(|line| line.split('\t').map(str::to_owned).collect())
        .collect();
    assert_eq!(lines.len(), 6, "a header and five rows: {tsv}");
    assert_eq!(lines[0][2..], ["hp", "armor", "active"]);
    lines[1][2] = "42.5".to_owned();
    lines[2][3] = "seven".to_owned();
    lines[3][2] = String::new();
    // Spreadsheets write booleans in capitals: a change on one row, the same value on another.
    lines[4][4] = "TRUE".to_owned();
    lines[5][4] = "TRUE".to_owned();
    // The order of the rows does not matter, nor does the readable name column.
    lines[1][1] = "renamed outside".to_owned();
    lines[1..].reverse();
    lines.push(vec![
        "id:1234567".to_owned(),
        "nobody".to_owned(),
        "1".to_owned(),
        "2".to_owned(),
        "false".to_owned(),
    ]);
    let edited: String = lines.iter().map(|cells| cells.join("\t") + "\r\n").collect();

    let report = import(world, &edited).expect("import");
    assert_eq!(report["cells"], json!(18), "{report}");
    assert_eq!(report["applied"], json!(2), "{report}");
    assert_eq!(report["unchanged"], json!(11), "{report}");
    assert_eq!(report["skipped"], json!(1), "{report}");
    assert_eq!(report["failed"], json!(4), "{report}");

    let changes = report["changes"].as_array().expect("changes");
    let changed: Vec<(&Value, &Value, &Value, &Value)> = changes
        .iter()
        .map(|c| (&c["line"], &c["column"], &c["before"], &c["after"]))
        .collect();
    assert_eq!(
        changed,
        [
            (&json!(3), &json!("active"), &json!("false"), &json!("true")),
            (&json!(6), &json!("hp"), &changes[1]["before"], &json!("42.5")),
        ]
    );
    let problems: Vec<(u64, &str, &str, &str, u64)> = report["problems"]
        .as_array()
        .expect("problems")
        .iter()
        .map(|p| {
            (
                p["line"].as_u64().unwrap_or_default(),
                p["column"].as_str().unwrap_or("-"),
                p["outcome"].as_str().unwrap_or_default(),
                p["code"].as_str().unwrap_or_default(),
                p["cells"].as_u64().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        problems,
        [
            (4, "hp", "skipped", "bulk_edit_blank_cell", 1),
            (5, "armor", "failed", "bulk_edit_bad_value", 1),
            (7, "-", "failed", "bulk_edit_unknown_row", 3),
        ]
    );

    let mut expected = before.clone();
    expected[0].hp = 42.5;
    expected[3].active = true;
    assert_eq!(stats(world, &rows), expected);
    assert_eq!(depth(world), depth_before + 1, "one undo step");
    assert_eq!(report["undo_depth"], json!(depth_before + 1));
    assert!(regia_editor::agent_ext::test_support::undo(world));
    assert_eq!(stats(world, &rows), before, "one undo restores every cell");
    assert_eq!(depth(world), depth_before);
}

/// Text that cannot be matched to the grid as a whole is refused and changes nothing.
#[test]
fn text_that_does_not_belong_to_the_grid_is_refused() {
    let mut app = app();
    let world = app.world_mut();
    let rows = spawn_rows(world);
    let other = world.spawn(Other { hp: 3.0 }).id();
    open(world, &[other], "Other");
    let foreign = export(world, json!({})).replace("3.0", "4.0");
    open(world, &rows, "Stats");
    let before = stats(world, &rows);
    let depth_before = depth(world);

    assert_eq!(reason(import(world, &foreign)), "bulk_edit_wrong_component");
    assert_eq!(reason(import(world, "")), "bulk_edit_bad_header");
    assert_eq!(reason(import(world, "hp\tarmor\n1\t2\n")), "bulk_edit_bad_header");
    let twice = export(world, json!({ "columns": ["hp", "armor"] })).replacen("armor", "hp", 1);
    assert_eq!(reason(import(world, &twice)), "bulk_edit_bad_header");
    assert_eq!(
        reason(call(
            world,
            "editor.bulk_edit_export",
            json!({ "columns": ["mana"] })
        )),
        "bulk_edit_bad_column"
    );
    assert_eq!(stats(world, &rows), before);
    assert_eq!(depth(world), depth_before);
}
