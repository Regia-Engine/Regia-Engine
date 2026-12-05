// SPDX-License-Identifier: MPL-2.0
//! ADR-10217 (editor items deferred for design, E-04): a headless smoke of each built item through
//! the editor's agent methods, the way an agent drives them. The Problems panel is captured offscreen
//! with a problem and after its fix (not a golden: the captures must decode, have the asked size and
//! differ); without a Vulkan adapter (`F0011`, `editor_headless`) the capture step says so and the
//! answers are still checked.

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::level_io;
use regia_editor::selection::Selection;
use regia_editor::viewport::EditorCamera;
use serde_json::{Value, json};

fn edit_app(root: &std::path::Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>()
        .init_resource::<regia_editor::anim::AnimEditor>();
    let open = level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

/// Calls an editor agent method by name; an error answers its `data.reason` (else `data.code`).
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, (String, Value)> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        let data = e.data.clone().unwrap_or(Value::Null);
        let code = data
            .get("reason")
            .or_else(|| data.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned);
        (code, data)
    })
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params.clone())
        .unwrap_or_else(|(code, data)| panic!("{method} {params}: {code} {data}"))
}

fn capture_problems(world: &mut World) -> Option<Value> {
    match call(
        world,
        "editor.capture_panel",
        json!({ "panel": "problems", "width": 900, "height": 600 }),
    ) {
        Ok(shot) => Some(shot),
        Err((code, data)) if code == "F0011" || code == "editor_headless" => {
            eprintln!("no Vulkan adapter, Problems panel not captured: {data}");
            None
        }
        Err((code, data)) => panic!("capture problems: {code} {data}"),
    }
}

/// (6) An animation graph with an unconnected input is listed in the Problems panel with its node,
/// the link opens it, and fixing the graph clears the row; the panel's capture shows the row.
/// (2) The Logic Graph's F9 is a palette command. (5) The Audio module lists the mix time. (4) Each
/// project setting names its default policy.
#[test]
fn deferred_design_items_answer_over_the_agent() {
    let root = regia_test_utils::unique_temp_dir("editor-deferred-design");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::write(
        root.join("Regia.toml"),
        "[project]\nname='Demo'\nid='com.example.demo'\n[platforms.android]\nmin_sdk=31\n",
    )
    .expect("manifest");
    let mut app = edit_app(&root);
    let world = app.world_mut();

    // (6) Animation graph problems.
    ok(world, "editor.anim_open", json!({ "create": true }));
    ok(world, "editor.anim_param", json!({ "name": "Alpha" }));
    let blend = ok(
        world,
        "editor.anim_add_node",
        json!({ "kind": "blend", "data": { "alpha_param": "Alpha" } }),
    )["node"]
        .as_u64()
        .expect("blend");
    let a = ok(
        world,
        "editor.anim_add_node",
        json!({ "kind": "clip", "data": { "clip": "Walk" } }),
    )["node"]
        .as_u64()
        .expect("clip");
    ok(world, "editor.anim_connect", json!({ "child": blend }));
    ok(
        world,
        "editor.anim_connect",
        json!({ "child": a, "parent": blend, "slot": "a" }),
    );
    let listed = ok(world, "editor.problems_panel", json!({}));
    let rows = listed["anim_graph"].as_array().expect("anim_graph");
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["code"], "compile_error");
    assert_eq!(rows[0]["node"], blend);
    let opened = ok(world, "editor.problems_panel", json!({ "open_anim_problem": 0 }));
    assert_eq!(opened["opened_anim_problem"]["node"], blend);
    let (code, _) =
        call(world, "editor.problems_panel", json!({ "open_anim_problem": 3 })).expect_err("no row 3");
    assert_eq!(code, "anim_problem_missing");
    let broken_shot = capture_problems(world);
    let b = ok(
        world,
        "editor.anim_add_node",
        json!({ "kind": "clip", "data": { "clip": "Run" } }),
    )["node"]
        .as_u64()
        .expect("clip");
    ok(
        world,
        "editor.anim_connect",
        json!({ "child": b, "parent": blend, "slot": "b" }),
    );
    let listed = ok(world, "editor.problems_panel", json!({}));
    assert_eq!(listed["anim_graph"], json!([]), "{listed}");
    if let Some(broken) = broken_shot {
        let fixed = capture_problems(world).expect("a second capture");
        for shot in [&broken, &fixed] {
            assert_eq!(shot["mime"], "image/png");
            assert_eq!(shot["width"], 900);
            assert_eq!(shot["height"], 600);
        }
        assert_ne!(
            broken["png_base64"], fixed["png_base64"],
            "the problem row is drawn"
        );
    }

    // (2) F9 as a command: listed with its shortcut, and it runs (no graph open: it says so).
    let listed = ok(
        world,
        "editor.command",
        json!({ "query": "Toggle the breakpoint", "limit": 50 }),
    );
    let row = listed["commands"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == "logic.toggle_breakpoint"))
        .unwrap_or_else(|| panic!("listed: {listed}"))
        .clone();
    assert_eq!(row["shortcut"], "F9", "{row}");
    let ran = ok(
        world,
        "editor.command",
        json!({ "run": "logic.toggle_breakpoint" }),
    );
    assert_eq!(ran["ran"]["id"], "logic.toggle_breakpoint", "{ran}");
    assert!(
        ran["ran"]["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{ran}"
    );

    // (5) The Audio module has the mix time metric.
    let audio = ok(
        world,
        "editor.profiler_modules",
        json!({ "module": "audio", "metric": "mix_load" }),
    );
    assert_eq!(audio["chart"]["metric"], "mix_load", "{audio}");

    // (4) Default policies.
    let settings = ok(world, "editor.project_settings_get", json!({}));
    let policy = |key: &str| {
        settings["settings"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["key"] == key))
            .map(|r| r["default_policy"].clone())
            .unwrap_or_else(|| panic!("{key}: {settings}"))
    };
    assert_eq!(policy("project.name"), "identity");
    assert_eq!(policy("platforms.android.min_sdk"), "unset");
    let _ = std::fs::remove_dir_all(&root);
}
