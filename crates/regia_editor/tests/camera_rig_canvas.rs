// SPDX-License-Identifier: MPL-2.0
//! Ordered camera canvas protocol acceptance without a GPU or golden image.

use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use regia_editor::camera_panel::CameraPanel;
use regia_framework::camera::director::CameraHooks;
use regia_framework::camera::driver::CameraAssets;
use serde_json::{Value, json};

fn world() -> World {
    let mut world = World::new();
    let mut assets = CameraAssets::default();
    assets.insert(
        regia_editor::camera_panel::edit::new_asset("canvas"),
        None,
        &CameraHooks::default(),
    );
    world.insert_resource(assets);
    world.insert_resource(CameraHooks::default());
    world.insert_resource(CameraPanel::default());
    world.resource_mut::<CameraPanel>().selected_asset = Some("canvas".into());
    regia_editor::agent_ext::install(&mut world);
    world
}

fn call(world: &mut World, name: &str, params: Value) -> Value {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(name)
        .unwrap_or_else(|| panic!("registered method {name}"));
    handler(world, &params).unwrap_or_else(|error| panic!("{name}: {error:?}"))
}

#[test]
fn log_15_camera_canvas_projects_editable_nodes_and_starts_preview_paused() {
    let mut world = world();
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(graph["asset"], "canvas");
    assert_eq!(graph["revision"], 1);
    assert_eq!(graph["nodes"].as_array().expect("nodes").len(), 4);
    assert_eq!(graph["nodes"][0]["kind"], "Pivot");
    assert_eq!(graph["view"]["ready"], false);
    assert!(graph["nodes"][0]["rect"].is_null());
    assert_eq!(graph["preview"]["tick"], 0);
    assert_eq!(graph["preview"]["running"], false);
    let unchanged = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(unchanged["counters"], graph["counters"], "cached projection");
}

fn guarded(graph: &Value, mut params: Value) -> Value {
    params["session"] = graph["session"].clone();
    params["revision"] = graph["revision"].clone();
    params
}

fn try_call(world: &mut World, name: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(name)
        .unwrap_or_else(|| panic!("registered {name}"));
    handler(world, &params).map_err(|error| {
        error
            .data
            .as_ref()
            .and_then(|d| d["reason"].as_str())
            .unwrap_or(&error.message)
            .to_owned()
    })
}

fn draw(world: &mut World) {
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    let context = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1100.0, 1400.0),
        )),
        ..Default::default()
    };
    let mut output = context.run_ui(raw, |ui| regia_editor::camera_panel::camera_panel(ui, world));
    output.textures_delta.clear();
}

#[test]
fn log_15_camera_canvas_edits_use_global_undo_and_layout_stays_out_of_history() {
    let mut world = world();
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    let view = call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({ "op":"set_position", "rig":"follow", "path":[2], "position":[300.0, 120.0] }),
        ),
    );
    assert_eq!(view["changed"], false);
    assert_eq!(view["revision"], graph["revision"]);
    assert!(!world.contains_resource::<regia_editor::command::UndoStack>());
    let edit = call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"asset_edit", "edit":{"op":"add_node", "rig":"follow", "kind":"Group"}}),
        ),
    );
    assert_eq!(edit["changed"], true);
    assert_eq!(edit["revision"], 2);
    assert_eq!(
        world.resource::<regia_editor::command::UndoStack>().undo_depth(),
        1
    );
    assert_eq!(
        try_call(
            &mut world,
            "editor.camera_canvas_edit",
            guarded(&graph, json!({"op":"reset_layout", "rig":"follow"}))
        )
        .expect_err("stale"),
        "camera_canvas_stale_revision"
    );
    assert!(regia_editor::command::undo_world(&mut world));
    let undo = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(undo["nodes"].as_array().expect("nodes").len(), 4);
    assert_eq!(undo["revision"], 3);
    assert!(regia_editor::command::redo_world(&mut world));
    let redo = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(redo["revision"], 4);
    assert_eq!(redo["nodes"].as_array().expect("nodes").len(), 5);
}

#[test]
fn log_15_camera_canvas_moves_subtrees_with_pre_edit_slots_and_refuses_cycles() {
    let mut world = world();
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"asset_edit", "edit":{"op":"add_node", "rig":"follow", "kind":"Group"}}),
        ),
    );
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    let moved = call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"move_subtree", "rig":"follow", "path":[2], "parent":[4], "index":0}),
        ),
    );
    assert_eq!(
        moved["selected_path"],
        json!([3, 0]),
        "destination parent follows removal"
    );
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    let before = world.resource::<CameraAssets>().working("canvas").cloned();
    let depth = world.resource::<regia_editor::command::UndoStack>().undo_depth();
    let error = try_call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"move_subtree", "rig":"follow", "path":[3], "parent":[3,0], "index":0}),
        ),
    )
    .expect_err("cycle");
    assert_eq!(error, "camera_canvas_cycle");
    assert_eq!(
        world.resource::<CameraAssets>().working("canvas"),
        before.as_ref()
    );
    assert_eq!(
        world.resource::<regia_editor::command::UndoStack>().undo_depth(),
        depth
    );
    let graph_after = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(graph_after["revision"], graph["revision"]);
    assert!(regia_editor::command::undo_world(&mut world));
    assert_eq!(
        world
            .resource::<CameraAssets>()
            .working("canvas")
            .expect("asset")
            .rigs[0]
            .root
            .len(),
        5
    );
}

#[test]
fn log_15_camera_canvas_preview_is_fixed_step_repeatable_and_does_not_edit_assets() {
    let mut world = world();
    draw(&mut world);
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(graph["view"]["ready"], true);
    let before = world.resource::<CameraAssets>().working("canvas").cloned();
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset", "seed":42})),
    );
    let first = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"step", "steps":600})),
    );
    assert_eq!(first["tick"], 600);
    assert_eq!(first["running"], false);
    assert_eq!(first["pose"]["fov_deg"], 70.0);
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset", "seed":42})),
    );
    let second = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"step", "steps":600})),
    );
    assert_eq!(first["pose"], second["pose"]);
    assert_eq!(first["trace"], second["trace"]);
    assert_eq!(
        world.resource::<CameraAssets>().working("canvas"),
        before.as_ref()
    );
    assert!(!world.contains_resource::<regia_editor::command::UndoStack>());
    for steps in [0, 601] {
        assert_eq!(
            try_call(
                &mut world,
                "editor.camera_canvas_preview",
                guarded(&graph, json!({"op":"step", "steps":steps}))
            )
            .expect_err("invalid bound"),
            "camera_canvas_bad_value"
        );
    }
}

#[test]
fn log_15_camera_canvas_projects_all_existing_node_kinds_and_collapsed_children() {
    let mut world = world();
    let mut asset = regia_editor::camera_panel::edit::new_asset("canvas");
    asset.rigs[0].root = regia_editor::camera_panel::edit::NODE_KINDS
        .iter()
        .map(|kind| regia_editor::camera_panel::edit::new_node(&asset, kind).expect("kind"))
        .collect();
    let group = asset.rigs[0]
        .root
        .iter()
        .position(|node| matches!(node, regia_framework::camera::asset::Node::Group { .. }))
        .expect("group");
    if let regia_framework::camera::asset::Node::Group { nodes, .. } = &mut asset.rigs[0].root[group] {
        nodes.push(regia_framework::camera::asset::Node::Fov {
            degrees: regia_framework::camera::asset::Value::Literal(42.0),
        });
    }
    world
        .resource_mut::<CameraAssets>()
        .edit("canvas", |current| *current = asset);
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(graph["nodes"].as_array().expect("nodes").len(), 17);
    for kind in regia_editor::camera_panel::edit::NODE_KINDS {
        assert!(
            graph["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .any(|node| node["kind"] == *kind),
            "{kind}"
        );
    }
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"set_collapsed", "rig":"follow", "path":[group], "collapsed":true}),
        ),
    );
    let collapsed = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(collapsed["revision"], graph["revision"]);
    assert_eq!(
        collapsed["nodes"].as_array().expect("nodes").len(),
        17,
        "collapse never removes semantic nodes"
    );
    let child = collapsed["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|node| node["path"] == json!([group, 0]))
        .expect("child");
    assert!(child["rect"].is_null());
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&graph, json!({"op":"frame", "rig":"follow", "path":[group, 0]})),
    );
    let framed = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(
        framed["nodes"]
            .as_array()
            .expect("nodes")
            .iter()
            .find(|node| node["path"] == json!([group]))
            .expect("container")["collapsed"],
        false
    );
}

#[test]
fn log_15_camera_canvas_invalid_preview_keeps_last_good_pose_and_does_no_steps() {
    let mut world = world();
    draw(&mut world);
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset"})),
    );
    let evaluated = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"step", "steps":2})),
    );
    let mut asset = world
        .resource::<CameraAssets>()
        .working("canvas")
        .cloned()
        .expect("asset");
    asset.director = regia_framework::camera::asset::DirectorDef::Hook("missing_preview_hook".into());
    world
        .resource_mut::<CameraAssets>()
        .edit("canvas", |current| *current = asset);
    let stale = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(stale["preview"]["stale"], true);
    assert_eq!(stale["preview"]["pose"], evaluated["pose"]);
    assert_eq!(stale["preview"]["tick"], evaluated["tick"]);
    assert!(stale["preview"]["trace"].as_array().expect("trace").is_empty());
    assert_eq!(
        try_call(
            &mut world,
            "editor.camera_canvas_preview",
            guarded(&stale, json!({"op":"reset"}))
        )
        .expect_err("hook"),
        "camera_canvas_preview_unavailable"
    );
    assert_eq!(
        try_call(
            &mut world,
            "editor.camera_canvas_preview",
            guarded(&stale, json!({"op":"step", "steps":1}))
        )
        .expect_err("hook"),
        "camera_canvas_preview_unavailable"
    );
    let after = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(
        after["counters"]["evaluation_steps"],
        stale["counters"]["evaluation_steps"]
    );
}

#[test]
fn log_15_camera_canvas_subtree_layout_follows_move_undo_and_redo() {
    let mut world = world();
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"set_position", "rig":"follow", "path":[1], "position":[321.0,123.0]}),
        ),
    );
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"move_subtree", "rig":"follow", "path":[1], "parent":[], "index":4}),
        ),
    );
    let moved = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(moved["nodes"][3]["position"], json!([321.0, 123.0]));
    assert_eq!(moved["selected_path"], json!([3]));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&moved, json!({"op":"asset_edit", "edit":{"op":"undo"}})),
    );
    let undone = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(undone["nodes"][1]["position"], json!([321.0, 123.0]));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&undone, json!({"op":"asset_edit", "edit":{"op":"redo"}})),
    );
    let redone = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(redone["nodes"][3]["position"], json!([321.0, 123.0]));
}

#[test]
fn log_15_camera_canvas_bad_view_commands_are_atomic_and_hidden_preview_does_not_run() {
    let mut world = world();
    draw(&mut world);
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    for params in [
        json!({"op":"set_position", "rig":"follow", "path":[0], "position":[1e50,0.0]}),
        json!({"op":"set_collapsed", "rig":"follow", "path":[0], "collapsed":true}),
        json!({"op":"select", "rig":"follow", "path":[99]}),
        json!({"op":"reset_layout", "rig":"follow", "unexpected":true}),
    ] {
        assert!(try_call(&mut world, "editor.camera_canvas_edit", guarded(&graph, params)).is_err());
        let after = call(&mut world, "editor.camera_canvas_get", json!({}));
        assert_eq!(after["revision"], graph["revision"]);
        assert_eq!(after["view"], graph["view"]);
        assert_eq!(after["nodes"], graph["nodes"]);
    }
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset"})),
    );
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"run"})),
    );
    regia_editor::camera_panel::pump(&mut world, None);
    regia_editor::camera_panel::pump(&mut world, None);
    let hidden = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(hidden["preview"]["running"], false);
    assert_eq!(hidden["preview"]["tick"], 0);
    assert_eq!(hidden["view"]["ready"], false);
    assert_eq!(
        try_call(
            &mut world,
            "editor.camera_canvas_preview",
            guarded(&hidden, json!({"op":"step", "steps":1}))
        )
        .expect_err("hidden"),
        "camera_canvas_preview_unavailable"
    );
}

#[test]
fn log_15_camera_canvas_no_op_move_keeps_revision_selection_and_layout() {
    let mut world = world();
    let initial = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&initial, json!({"op":"select", "rig":"follow", "path":[0]})),
    );
    let before = call(&mut world, "editor.camera_canvas_get", json!({}));
    for index in [1, 2] {
        let result = call(
            &mut world,
            "editor.camera_canvas_edit",
            guarded(
                &before,
                json!({"op":"move_subtree", "rig":"follow", "path":[1], "parent":[], "index":index}),
            ),
        );
        assert_eq!(result["changed"], false);
        let after = call(&mut world, "editor.camera_canvas_get", json!({}));
        assert_eq!(after, before);
        assert!(!world.contains_resource::<regia_editor::command::UndoStack>());
    }
}

fn key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: Some(key),
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn input_frame(
    context: &egui::Context,
    world: &mut World,
    events: Vec<egui::Event>,
) -> egui::accesskit::TreeUpdate {
    context.enable_accesskit();
    let mut output = context.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 1400.0),
            )),
            events,
            ..Default::default()
        },
        |ui| regia_editor::camera_panel::camera_panel(ui, world),
    );
    output.textures_delta.clear();
    output
        .platform_output
        .accesskit_update
        .take()
        .expect("accessible UI")
}

fn tab_to(context: &egui::Context, world: &mut World, name: &str) {
    let mut names = Vec::new();
    for _ in 0..160 {
        input_frame(context, world, vec![key(egui::Key::Tab)]);
        let update = input_frame(context, world, vec![]);
        let focused = update
            .nodes
            .iter()
            .find(|(id, _)| *id == update.focus)
            .and_then(|(_, node)| node.label());
        if focused == Some(name) {
            return;
        }
        names.push(focused.unwrap_or_default().to_owned());
    }
    panic!("Keyboard never reached {name}: {names:?}");
}

#[test]
fn log_15_camera_canvas_keyboard_palette_and_nested_insertion_use_global_undo() {
    let mut world = world();
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    let context = egui::Context::default();
    input_frame(&context, &mut world, vec![]);
    tab_to(&context, &mut world, "Add camera node…");
    input_frame(&context, &mut world, vec![key(egui::Key::Space)]);
    input_frame(&context, &mut world, vec![]);
    input_frame(&context, &mut world, vec![egui::Event::Text("Group".into())]);
    input_frame(&context, &mut world, vec![key(egui::Key::Enter)]);
    input_frame(&context, &mut world, vec![]);
    let asset = world.resource::<CameraAssets>().working("canvas").expect("asset");
    assert!(matches!(
        asset.rigs[0].root[0],
        regia_framework::camera::asset::Node::Group { .. }
    ));
    assert_eq!(
        world.resource::<regia_editor::command::UndoStack>().undo_depth(),
        1
    );
    tab_to(&context, &mut world, "Add inside");
    input_frame(&context, &mut world, vec![key(egui::Key::Space)]);
    input_frame(&context, &mut world, vec![]);
    let asset = world.resource::<CameraAssets>().working("canvas").expect("asset");
    assert_eq!(
        asset.rigs[0].root[0].children().len(),
        1,
        "keyboard inserts into the selected container"
    );
    assert_eq!(
        world.resource::<regia_editor::command::UndoStack>().undo_depth(),
        2
    );
    assert!(regia_editor::command::undo_world(&mut world));
    assert!(
        world
            .resource::<CameraAssets>()
            .working("canvas")
            .expect("asset")
            .rigs[0]
            .root[0]
            .children()
            .is_empty()
    );
}

#[test]
fn log_15_camera_canvas_pointer_selection_and_escape_palette_leave_history_clean() {
    let mut world = world();
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    let context = egui::Context::default();
    input_frame(&context, &mut world, vec![]);
    input_frame(&context, &mut world, vec![]);
    let update = input_frame(&context, &mut world, vec![]);
    let bounds = update
        .nodes
        .iter()
        .find(|(_, node)| node.label() == Some("Pivot · 0"))
        .and_then(|(_, node)| node.bounds())
        .expect("named canvas header with measured bounds");
    let position = egui::pos2(
        ((bounds.x0 + bounds.x1) * 0.5) as f32,
        ((bounds.y0 + bounds.y1) * 0.5) as f32,
    );
    let geometry = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert!(
        geometry["view"]["rect"]
            .as_array()
            .expect("canvas bounds")
            .iter()
            .all(Value::is_number)
    );
    let rect = geometry["nodes"][0]["rect"].as_array().expect("card bounds");
    let rect = egui::Rect::from_min_size(
        egui::pos2(
            rect[0].as_f64().expect("x") as f32,
            rect[1].as_f64().expect("y") as f32,
        ),
        egui::vec2(
            rect[2].as_f64().expect("width") as f32,
            rect[3].as_f64().expect("height") as f32,
        ),
    );
    assert!(
        rect.contains(position),
        "accessible header belongs to its displayed card"
    );
    input_frame(
        &context,
        &mut world,
        vec![
            egui::Event::PointerMoved(position),
            egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    input_frame(
        &context,
        &mut world,
        vec![egui::Event::PointerButton {
            pos: position,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(graph["selected_path"], json!([0]));
    let before = world.resource::<CameraAssets>().working("canvas").cloned();
    tab_to(&context, &mut world, "Add camera node…");
    input_frame(&context, &mut world, vec![key(egui::Key::Space)]);
    input_frame(&context, &mut world, vec![egui::Event::Text("Group".into())]);
    input_frame(&context, &mut world, vec![key(egui::Key::Escape)]);
    input_frame(&context, &mut world, vec![]);
    assert_eq!(
        world.resource::<CameraAssets>().working("canvas"),
        before.as_ref()
    );
    assert!(!world.contains_resource::<regia_editor::command::UndoStack>());
}

#[test]
fn log_15_camera_canvas_retains_each_rig_layout_until_reset() {
    let mut world = world();
    let initial = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &initial,
            json!({"op":"asset_edit", "edit":{"op":"add_rig", "name":"second"}}),
        ),
    );
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"set_position", "rig":"follow", "path":[0], "position":[70.0,80.0]}),
        ),
    );
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"set_position", "rig":"second", "path":[0], "position":[170.0,180.0]}),
        ),
    );
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&graph, json!({"op":"select", "rig":"follow"})),
    );
    let first = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(first["nodes"][0]["position"], json!([70.0, 80.0]));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&graph, json!({"op":"select", "rig":"second"})),
    );
    let second = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(second["nodes"][0]["position"], json!([170.0, 180.0]));
    assert_eq!(second["revision"], graph["revision"]);
    assert_eq!(
        world.resource::<regia_editor::command::UndoStack>().undo_depth(),
        1
    );
}

#[test]
fn log_15_camera_canvas_clipboard_pastes_into_the_displayed_rig() {
    let mut world = world();
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"asset_edit", "edit":{"op":"add_rig", "name":"second"}}),
        ),
    );
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&graph, json!({"op":"select", "rig":"follow", "path":[0]})),
    );
    let copied = call(
        &mut world,
        "editor.graph_clipboard",
        json!({"kind":"camera", "action":"copy"}),
    );
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&graph, json!({"op":"select", "rig":"second", "path":[0]})),
    );
    call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.graph_clipboard",
        json!({"kind":"camera", "action":"paste", "text":copied["text"], "at":[0.0,0.0]}),
    );
    let asset = world.resource::<CameraAssets>().working("canvas").expect("asset");
    assert_eq!(asset.rigs[0].root.len(), 4);
    assert_eq!(asset.rigs[1].root.len(), 2);
    assert!(regia_editor::command::undo_world(&mut world));
    assert_eq!(
        world
            .resource::<CameraAssets>()
            .working("canvas")
            .expect("asset")
            .rigs[1]
            .root
            .len(),
        1
    );
}

#[test]
fn log_15_camera_canvas_preview_uses_a_frozen_target_until_refresh() {
    let mut world = world();
    let transform = regia_scene::Transform::from_translation(regia_core::math::Vec3::new(1.0, 2.0, 3.0));
    let target = world
        .spawn((
            transform,
            regia_scene::GlobalTransform(transform.compute_affine()),
        ))
        .id();
    let mut selection = regia_editor::selection::Selection::default();
    selection.select(target, regia_editor::selection::SelectMode::Replace);
    world.insert_resource(selection);
    draw(&mut world);
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset"})),
    );
    world
        .get_mut::<regia_scene::Transform>(target)
        .expect("target")
        .translation = regia_core::math::Vec3::new(10.0, 20.0, 30.0);
    world
        .get_mut::<regia_scene::GlobalTransform>(target)
        .expect("global pose")
        .0 = regia_scene::Transform::from_translation(regia_core::math::Vec3::new(10.0, 20.0, 30.0))
        .compute_affine();
    let frozen = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"step", "steps":1})),
    );
    assert_eq!(frozen["pose"]["position"], json!([1.0, 3.5, 7.0]));
    assert_eq!(
        world
            .get::<regia_scene::Transform>(target)
            .expect("edit target")
            .translation,
        regia_core::math::Vec3::new(10.0, 20.0, 30.0)
    );
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"refresh_scene"})),
    );
    let refreshed = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"step", "steps":1})),
    );
    assert_eq!(refreshed["pose"]["position"], json!([10.0, 21.5, 34.0]));
    assert!(!world.contains_resource::<regia_editor::command::UndoStack>());
}

#[test]
fn log_15_camera_canvas_measures_256_node_projection_and_preview() {
    use regia_framework::camera::asset::{Condition, Node, TargetRef, Value as NodeValue};
    let mut world = world();
    let mut asset = regia_editor::camera_panel::edit::new_asset("canvas");
    let mut pivot = asset.rigs[0].root[0].clone();
    if let Node::Pivot { target, .. } = &mut pivot {
        *target = TargetRef::Point([0.0; 3]);
    }
    let boom = asset.rigs[0].root[2].clone();
    let collision = regia_editor::camera_panel::edit::new_node(&asset, "Collision").expect("collision");
    asset.rigs[0].root = (0..251)
        .map(|_| Node::Fov {
            degrees: NodeValue::Literal(70.0),
        })
        .collect();
    asset.rigs[0].root.push(Node::Group {
        enabled: NodeValue::Literal(true),
        nodes: vec![Node::When {
            cond: Condition::Elapsed(0.0),
            nodes: vec![pivot],
        }],
    });
    asset.rigs[0].root.extend([boom, collision]);
    world
        .resource_mut::<CameraAssets>()
        .edit("canvas", |current| *current = asset);
    let mut projection_us = Vec::new();
    for sample in 0usize..32 {
        world.resource_mut::<CameraAssets>().edit("canvas", |current| {
            current.rigs[0].root[0] = Node::Fov {
                degrees: NodeValue::Literal(if sample.is_multiple_of(2) { 70.0 } else { 71.0 }),
            }
        });
        let started = std::time::Instant::now();
        let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
        projection_us.push(started.elapsed().as_secs_f64() * 1_000_000.0);
        assert_eq!(graph["nodes"].as_array().expect("nodes").len(), 256);
    }
    draw(&mut world);
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset"})),
    );
    let mut preview_us = Vec::new();
    for _ in 0..32 {
        let started = std::time::Instant::now();
        call(
            &mut world,
            "editor.camera_canvas_preview",
            guarded(&graph, json!({"op":"step", "steps":1})),
        );
        preview_us.push(started.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let after = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(after["preview"]["tick"], 32);
    assert!(!world.contains_resource::<regia_editor::command::UndoStack>());
    projection_us.sort_by(f64::total_cmp);
    preview_us.sort_by(f64::total_cmp);
    let p95 = (projection_us.len() * 95).div_ceil(100) - 1;
    println!(
        "camera_canvas_measurement profile={} nodes=256 collision_nodes=1 samples=32 projection_agent_us_p50={:.3} projection_agent_us_p95={:.3} preview_agent_us_p50={:.3} preview_agent_us_p95={:.3}",
        if cfg!(debug_assertions) { "test" } else { "release" },
        projection_us[16],
        projection_us[p95],
        preview_us[16],
        preview_us[p95]
    );
}

#[test]
fn log_15_camera_canvas_nested_moves_round_trip_through_global_history() {
    let mut world = world();
    for kind in ["Group", "When", "Group"] {
        let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
        call(
            &mut world,
            "editor.camera_canvas_edit",
            guarded(
                &graph,
                json!({"op":"asset_edit", "edit":{"op":"add_node", "rig":"follow", "kind":kind}}),
            ),
        );
    }
    let original = world
        .resource::<CameraAssets>()
        .working("canvas")
        .cloned()
        .expect("original");
    let base_depth = world.resource::<regia_editor::command::UndoStack>().undo_depth();
    let mut committed = 0;
    for step in 0usize..48 {
        let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
        let nodes = graph["nodes"].as_array().expect("nodes");
        let paths: Vec<Value> = nodes.iter().map(|node| node["path"].clone()).collect();
        let mut parents = vec![json!([])];
        parents.extend(
            nodes
                .iter()
                .filter(|node| node["kind"] == "Group" || node["kind"] == "When")
                .map(|node| node["path"].clone()),
        );
        let source = &paths[(step * 5 + 3) % paths.len()];
        let parent = &parents[step % parents.len()];
        let parent_path: Vec<usize> = parent
            .as_array()
            .expect("parent")
            .iter()
            .map(|v| v.as_u64().expect("index") as usize)
            .collect();
        let before = world
            .resource::<CameraAssets>()
            .working("canvas")
            .cloned()
            .expect("before");
        let rig = &before.rigs[0];
        let count = if parent_path.is_empty() {
            rig.root.len()
        } else {
            regia_editor::camera_graph::node_at(rig, &parent_path)
                .expect("container")
                .children()
                .len()
        };
        let request = guarded(
            &graph,
            json!({"op":"move_subtree", "rig":"follow", "path":source, "parent":parent, "index":step % (count + 1)}),
        );
        let extension = world.resource::<AgentExtension>().clone();
        let (_, handler) = extension.method("editor.camera_canvas_edit").expect("edit route");
        match handler(&mut world, &request) {
            Ok(reply) => committed += usize::from(reply["changed"].as_bool().expect("changed")),
            Err(error) => {
                assert_eq!(error.data.expect("reason")["reason"], "camera_canvas_cycle");
                assert_eq!(world.resource::<CameraAssets>().working("canvas"), Some(&before));
            }
        }
        assert_eq!(
            world.resource::<regia_editor::command::UndoStack>().undo_depth(),
            base_depth + committed
        );
    }
    assert!(committed > 0);
    let edited = world
        .resource::<CameraAssets>()
        .working("canvas")
        .cloned()
        .expect("edited");
    for _ in 0..committed {
        assert!(regia_editor::command::undo_world(&mut world));
    }
    assert_eq!(
        world.resource::<CameraAssets>().working("canvas"),
        Some(&original)
    );
    for _ in 0..committed {
        assert!(regia_editor::command::redo_world(&mut world));
    }
    assert_eq!(world.resource::<CameraAssets>().working("canvas"), Some(&edited));
}

#[test]
fn log_15_camera_canvas_preview_accepts_all_declared_variable_types_without_dirtying() {
    use regia_framework::camera::asset::{VarDef, VarValue};
    let mut world = world();
    world.resource_mut::<CameraAssets>().edit("canvas", |asset| {
        for (name, default) in [
            ("flag", VarValue::Bool(false)),
            ("amount", VarValue::Float(0.0)),
            ("offset", VarValue::Vec3([0.0; 3])),
            ("angles", VarValue::YawPitch(0.0, 0.0)),
        ] {
            asset.variables.push(VarDef {
                name: name.into(),
                default,
                local_only: true,
            });
        }
    });
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset"})),
    );
    let before = world.resource::<CameraAssets>().working("canvas").cloned();
    for (name, value) in [
        ("flag", json!(true)),
        ("amount", json!(2.0)),
        ("offset", json!([1.0, 2.0, 3.0])),
        ("angles", json!({"yaw":0.5,"pitch":-0.25})),
    ] {
        let result = call(
            &mut world,
            "editor.camera_canvas_preview",
            guarded(&graph, json!({"op":"set_var","name":name,"value":value})),
        );
        assert_eq!(result["tick"], 0);
        assert_eq!(result["source_revision"], graph["revision"]);
        assert_eq!(result["overrides"]["variables"][name], value);
    }
    assert_eq!(
        world.resource::<CameraAssets>().working("canvas"),
        before.as_ref()
    );
    let refreshed = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"refresh_scene"})),
    );
    assert_eq!(
        refreshed["overrides"]["variables"]["angles"],
        json!({"yaw":0.5,"pitch":-0.25})
    );
    assert_eq!(refreshed["tick"], 0);
    let reset = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset"})),
    );
    assert_eq!(reset["overrides"]["variables"], json!({}));
    assert!(!world.contains_resource::<regia_editor::command::UndoStack>());
}

#[test]
fn log_15_camera_canvas_live_mode_never_attaches_another_drivers_trace() {
    let mut world = world();
    world.insert_resource(regia_editor::pie::PieStatus {
        mode: Some(regia_editor::pie::PlayMode::Playing),
        ..Default::default()
    });
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    {
        let mut panel = world.resource_mut::<CameraPanel>();
        panel.source = regia_editor::gameplay_panel::LiveSource::Play;
        panel.play_framework = true;
        panel.drivers = [first, second]
            .into_iter()
            .map(|entity| regia_editor::camera_panel::DriverRow {
                entity,
                name: format!("driver-{}", entity.to_bits()),
                asset: "canvas".into(),
                enabled: true,
                bound: true,
                primary: Some("follow".into()),
            })
            .collect();
        panel.live = Some(json!({"asset":"canvas", "entity":first.to_bits(), "pose":{"position":[1,2,3]}}));
    }
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    let second_mode = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(
            &graph,
            json!({"op":"mode","value":"live_driver","entity":second.to_bits()}),
        ),
    );
    assert!(second_mode["live"].is_null());
    let snapshot = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert!(snapshot["preview"]["live"].is_null());
    assert!(snapshot["preview"]["trace"].as_array().expect("trace").is_empty());
    let first_mode = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(
            &graph,
            json!({"op":"mode","value":"live_driver","entity":first.to_bits()}),
        ),
    );
    assert_eq!(first_mode["live"]["entity"], first.to_bits());
    let before = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(
        try_call(
            &mut world,
            "editor.camera_canvas_preview",
            guarded(&graph, json!({"op":"step","steps":1}))
        )
        .expect_err("live mode refuses evaluation"),
        "camera_canvas_preview_unavailable"
    );
    let after = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(before["counters"], after["counters"]);
    world.resource_mut::<CameraPanel>().source = regia_editor::gameplay_panel::LiveSource::Edit;
    let stopped = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert!(stopped["preview"]["live"].is_null());
    assert_eq!(
        try_call(
            &mut world,
            "editor.camera_canvas_preview",
            guarded(
                &graph,
                json!({"op":"mode", "value":"live_driver", "entity":first.to_bits()})
            )
        )
        .expect_err("edit-world driver cannot be bound as play"),
        "camera_canvas_preview_unavailable"
    );
    world.resource_mut::<CameraPanel>().source = regia_editor::gameplay_panel::LiveSource::Play;
    let restarted = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert!(
        restarted["preview"]["live"].is_null(),
        "a new play session needs explicit driver selection"
    );
}

#[test]
fn log_15_camera_canvas_transition_overview_opens_the_existing_form_without_editing() {
    let mut world = world();
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(&graph, json!({"op":"asset_edit", "edit":{"op":"add_transition"}})),
    );
    let before = world.resource::<CameraAssets>().working("canvas").cloned();
    let depth = world.resource::<regia_editor::command::UndoStack>().undo_depth();
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    let context = egui::Context::default();
    input_frame(&context, &mut world, vec![]);
    tab_to(&context, &mut world, "Transitions");
    input_frame(&context, &mut world, vec![key(egui::Key::Space)]);
    input_frame(&context, &mut world, vec![]);
    tab_to(&context, &mut world, "any to any, smooth");
    input_frame(&context, &mut world, vec![key(egui::Key::Space)]);
    let update = input_frame(&context, &mut world, vec![]);
    assert!(
        update
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some("shared #0"))
    );
    assert_eq!(
        world.resource::<CameraAssets>().working("canvas"),
        before.as_ref()
    );
    assert_eq!(
        world.resource::<regia_editor::command::UndoStack>().undo_depth(),
        depth
    );
}

#[test]
fn log_15_camera_canvas_typed_node_edits_remap_layout_and_restore_it_on_undo() {
    let mut world = world();
    let initial = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &initial,
            json!({"op":"set_position", "rig":"follow", "path":[2], "position":[701.0,802.0]}),
        ),
    );
    for (edit, path) in [
        (
            json!({"op":"add_node", "rig":"follow", "kind":"Fov", "index":1}),
            3usize,
        ),
        (json!({"op":"duplicate_node", "rig":"follow", "node":[0]}), 4),
        (json!({"op":"remove_node", "rig":"follow", "node":[1]}), 3),
        (json!({"op":"move_node", "rig":"follow", "node":[3], "to":0}), 0),
    ] {
        let before = call(&mut world, "editor.camera_canvas_get", json!({}));
        call(
            &mut world,
            "editor.camera_canvas_edit",
            guarded(&before, json!({"op":"asset_edit", "edit":edit})),
        );
        let after = call(&mut world, "editor.camera_canvas_get", json!({}));
        let node = after["nodes"]
            .as_array()
            .expect("nodes")
            .iter()
            .find(|node| node["path"] == json!([path]))
            .expect("retained node");
        assert_eq!(
            node["position"],
            json!([701.0, 802.0]),
            "layout follows existing node: {edit}"
        );
        assert!(regia_editor::command::undo_world(&mut world));
        let undo = call(&mut world, "editor.camera_canvas_get", json!({}));
        let positions = |graph: &Value| {
            graph["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .map(|node| (node["path"].clone(), node["position"].clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(positions(&undo), positions(&before));
        assert!(regia_editor::command::redo_world(&mut world));
        let redo = call(&mut world, "editor.camera_canvas_get", json!({}));
        assert_eq!(positions(&redo), positions(&after));
    }
}

#[test]
fn log_15_camera_canvas_run_advances_once_per_visible_update_and_pauses_when_hidden() {
    let mut world = world();
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    let context = egui::Context::default();
    input_frame(&context, &mut world, vec![]);
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset"})),
    );
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"run"})),
    );
    for tick in 1..=5 {
        input_frame(&context, &mut world, vec![]);
        let snapshot = call(&mut world, "editor.camera_canvas_get", json!({}));
        assert_eq!(snapshot["preview"]["tick"], tick);
        assert_eq!(snapshot["counters"]["evaluation_steps"], tick);
    }
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"pause"})),
    );
    input_frame(&context, &mut world, vec![]);
    let paused = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(paused["preview"]["tick"], 5);
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"run"})),
    );
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Asset;
    regia_editor::camera_panel::pump(&mut world, None);
    let hidden = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(hidden["preview"]["running"], false);
    assert_eq!(hidden["counters"], paused["counters"]);
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    input_frame(&context, &mut world, vec![]);
    let reopened = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(reopened["preview"]["running"], false);
    assert_eq!(reopened["counters"]["evaluation_steps"], 5);
}

#[test]
fn log_15_camera_canvas_preview_reports_missing_named_scene_targets() {
    let mut world = world();
    world.resource_mut::<CameraAssets>().edit("canvas", |asset| {
        if let regia_framework::camera::asset::Node::Pivot { target, .. } = &mut asset.rigs[0].root[0] {
            *target = regia_framework::camera::asset::TargetRef::Entity("MissingPreviewTarget".into());
        } else {
            panic!("fixture starts with Pivot");
        }
    });
    draw(&mut world);
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"reset"})),
    );
    let result = call(
        &mut world,
        "editor.camera_canvas_preview",
        guarded(&graph, json!({"op":"step","steps":1})),
    );
    assert!(
        result["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|diagnostic| diagnostic
                .as_str()
                .is_some_and(|message| message.contains("MissingPreviewTarget")))
    );
    assert_eq!(result["tick"], 1);
}

/// Draws the Graph tab in a fresh context of `size` physical pixels at `scale`, as the offscreen
/// capture does, for `passes` frames.
fn draw_scaled(world: &mut World, size: [f32; 2], scale: f32, passes: usize) {
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    let context = egui::Context::default();
    context.set_pixels_per_point(scale);
    for _ in 0..passes {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(size[0] / scale, size[1] / scale),
            )),
            ..Default::default()
        };
        let mut output = context.run_ui(raw, |ui| regia_editor::camera_panel::camera_panel(ui, world));
        output.textures_delta.clear();
    }
}

#[test]
fn log_15_camera_canvas_measures_every_card_inside_the_view_at_each_ui_scale() {
    let mut world = world();
    for scale in [1.0_f32, 1.5, 2.0, 1.0] {
        draw_scaled(&mut world, [1500.0, 1800.0], scale, 3);
        let snapshot = call(&mut world, "editor.camera_canvas_get", json!({}));
        assert_eq!(snapshot["view"]["ready"], true, "scale {scale}");
        assert_eq!(snapshot["view"]["pixels_per_point"], scale);
        let view: Vec<f32> = serde_json::from_value(snapshot["view"]["rect"].clone()).expect("view rect");
        let nodes = snapshot["nodes"].as_array().expect("cards");
        assert!(!nodes.is_empty());
        for node in nodes {
            let rect: Vec<f32> = serde_json::from_value(node["rect"].clone()).unwrap_or_else(|_| {
                panic!(
                    "scale {scale}: card {} has no measured rect: {snapshot}",
                    node["path"]
                )
            });
            assert!(
                rect[0] < view[0] + view[2]
                    && rect[0] + rect[2] > view[0]
                    && rect[1] < view[1] + view[3]
                    && rect[1] + rect[3] > view[1],
                "scale {scale}: card {} at {rect:?} lies outside the view {view:?}",
                node["path"]
            );
        }
    }
}

/// A snapshot rectangle `[x, y, width, height]` as an egui rect, or None when it is null.
fn rect_of(value: &Value) -> Option<egui::Rect> {
    let rect: [f32; 4] = serde_json::from_value(value.clone()).ok()?;
    Some(egui::Rect::from_min_size(
        egui::pos2(rect[0], rect[1]),
        egui::vec2(rect[2], rect[3]),
    ))
}

/// Every card's measured rect, in snapshot order.
fn card_rects(snapshot: &Value) -> Vec<egui::Rect> {
    snapshot["nodes"]
        .as_array()
        .expect("cards")
        .iter()
        .map(|node| {
            rect_of(&node["rect"]).unwrap_or_else(|| panic!("card {} has no rect: {snapshot}", node["path"]))
        })
        .collect()
}

fn same_rect(a: egui::Rect, b: egui::Rect) -> bool {
    (a.min - b.min).length() <= 0.5 && (a.max - b.max).length() <= 0.5
}

#[test]
fn log_15_camera_canvas_fits_cards_centered_at_a_readable_zoom_at_each_ui_scale() {
    let mut world = world();
    for scale in [1.0_f32, 1.5, 2.0] {
        draw_scaled(&mut world, [1500.0, 1800.0], scale, 3);
        let snapshot = call(&mut world, "editor.camera_canvas_get", json!({}));
        let view = rect_of(&snapshot["view"]["rect"]).expect("view rect");
        let rects = card_rects(&snapshot);
        let positions: Vec<[f32; 2]> = snapshot["nodes"]
            .as_array()
            .expect("cards")
            .iter()
            .map(|node| serde_json::from_value(node["position"].clone()).expect("graph position"))
            .collect();
        let far = (1..positions.len())
            .max_by(|a, b| {
                (positions[*a][1] - positions[0][1])
                    .abs()
                    .total_cmp(&(positions[*b][1] - positions[0][1]).abs())
            })
            .expect("more than one card");
        let zoom = (rects[far].min.y - rects[0].min.y) / (positions[far][1] - positions[0][1]);
        assert!(
            zoom >= 0.75 - 1e-3,
            "scale {scale}: cards drawn at zoom {zoom}, below the readable minimum: {snapshot}"
        );
        let bounds = rects
            .iter()
            .fold(egui::Rect::NOTHING, |all, rect| all.union(*rect));
        assert!(
            (bounds.center().x - view.center().x).abs() <= 2.0,
            "scale {scale}: cards {bounds:?} are not centered across the view {view:?}"
        );
        if bounds.height() <= view.height() - 24.0 {
            assert!(
                (bounds.center().y - view.center().y).abs() <= 2.0,
                "scale {scale}: cards {bounds:?} are not centered down the view {view:?}"
            );
        } else {
            assert!(
                bounds.min.y >= view.min.y,
                "scale {scale}: a tall rig starts at the view's top {view:?}, not above it: {bounds:?}"
            );
        }
    }
}

#[test]
fn log_15_camera_canvas_keeps_a_user_zoom_through_a_semantic_edit() {
    let mut world = world();
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    let context = egui::Context::default();
    for _ in 0..3 {
        input_frame(&context, &mut world, vec![]);
    }
    let fitted = call(&mut world, "editor.camera_canvas_get", json!({}));
    let view = rect_of(&fitted["view"]["rect"]).expect("view rect");
    let background = egui::pos2(view.min.x + 20.0, view.center().y);
    input_frame(&context, &mut world, vec![egui::Event::PointerMoved(background)]);
    input_frame(&context, &mut world, vec![egui::Event::Zoom(1.25)]);
    input_frame(&context, &mut world, vec![]);
    let zoomed = call(&mut world, "editor.camera_canvas_get", json!({}));
    let pivot = card_rects(&zoomed)[0];
    assert!(
        !same_rect(pivot, card_rects(&fitted)[0]),
        "the zoom moved the cards: {zoomed}"
    );
    let edit = call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &zoomed,
            json!({"op":"asset_edit", "edit":{"op":"add_node", "rig":"follow", "kind":"Group"}}),
        ),
    );
    assert_eq!(edit["changed"], true);
    for _ in 0..3 {
        input_frame(&context, &mut world, vec![]);
    }
    let edited = call(&mut world, "editor.camera_canvas_get", json!({}));
    let node = edited["nodes"]
        .as_array()
        .expect("cards")
        .iter()
        .find(|node| node["kind"] == "Pivot")
        .expect("pivot card");
    assert_eq!(node["position"], zoomed["nodes"][0]["position"]);
    let after = rect_of(&node["rect"]).expect("pivot rect");
    assert!(
        same_rect(after, pivot),
        "the edit refit the zoomed view: {pivot:?} became {after:?}"
    );
    input_frame(&context, &mut world, vec![key(egui::Key::Escape)]);
    input_frame(&context, &mut world, vec![]);
    let escaped = call(&mut world, "editor.camera_canvas_get", json!({}));
    let node = escaped["nodes"]
        .as_array()
        .expect("cards")
        .iter()
        .find(|node| node["kind"] == "Pivot")
        .expect("pivot card");
    assert!(
        same_rect(rect_of(&node["rect"]).expect("pivot rect"), pivot),
        "a later redraw kept the zoomed view: {escaped}"
    );
}

#[test]
fn log_15_camera_canvas_escape_cancels_a_card_drag_without_history() {
    let mut world = world();
    world.resource_mut::<CameraPanel>().tab = regia_editor::camera_panel::CameraTab::Graph;
    let context = egui::Context::default();
    input_frame(&context, &mut world, vec![]);
    input_frame(&context, &mut world, vec![]);
    let update = input_frame(&context, &mut world, vec![]);
    let bounds = update
        .nodes
        .iter()
        .find(|(_, node)| node.label() == Some("Pivot · 0"))
        .and_then(|(_, node)| node.bounds())
        .expect("named canvas header with measured bounds");
    let grab = egui::pos2(
        ((bounds.x0 + bounds.x1) * 0.5) as f32,
        ((bounds.y0 + bounds.y1) * 0.5) as f32,
    );
    let before = call(&mut world, "editor.camera_canvas_get", json!({}));
    let asset = world.resource::<CameraAssets>().working("canvas").cloned();
    input_frame(
        &context,
        &mut world,
        vec![
            egui::Event::PointerMoved(grab),
            egui::Event::PointerButton {
                pos: grab,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let end = grab + egui::vec2(80.0, 60.0);
    input_frame(
        &context,
        &mut world,
        vec![egui::Event::PointerMoved(grab + egui::vec2(40.0, 30.0))],
    );
    input_frame(&context, &mut world, vec![egui::Event::PointerMoved(end)]);
    let dragging = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_ne!(
        dragging["nodes"][0]["position"], before["nodes"][0]["position"],
        "the pointer drag moved the card"
    );
    input_frame(&context, &mut world, vec![key(egui::Key::Escape)]);
    input_frame(
        &context,
        &mut world,
        vec![egui::Event::PointerButton {
            pos: end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    input_frame(&context, &mut world, vec![]);
    let after = call(&mut world, "editor.camera_canvas_get", json!({}));
    for (old, new) in before["nodes"]
        .as_array()
        .expect("cards")
        .iter()
        .zip(after["nodes"].as_array().expect("cards"))
    {
        assert_eq!(old["position"], new["position"], "Escape restores the draft");
    }
    for (old, new) in card_rects(&before).into_iter().zip(card_rects(&after)) {
        assert!(
            same_rect(old, new),
            "Escape restores the displayed card {old:?}, not {new:?}"
        );
    }
    assert_eq!(after["revision"], before["revision"]);
    assert_eq!(world.resource::<CameraAssets>().working("canvas"), asset.as_ref());
    assert!(!world.contains_resource::<regia_editor::command::UndoStack>());
}

#[test]
fn log_15_camera_canvas_reports_floated_window_geometry_after_each_move() {
    let mut world = world();
    draw_scaled(&mut world, [1100.0, 1400.0], 1.0, 2);
    let docked = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(docked["view"]["ready"], true);
    assert!(docked["view"]["window"].is_null());
    world.insert_resource(regia_editor::os_windows::OsWindowStatus {
        supported: true,
        os_mode: true,
        windows: vec![regia_editor::os_windows::FloatedWindow {
            serial: 7,
            tabs: vec![regia_editor::shell::Panel::Cameras],
            os_window: true,
        }],
    });
    let floating = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(floating["view"]["window"], 7);
    assert_eq!(
        floating["view"]["ready"], false,
        "a new window invalidates geometry"
    );
    assert!(floating["view"]["rect"].is_null());
    assert!(
        floating["nodes"]
            .as_array()
            .expect("cards")
            .iter()
            .all(|node| node["rect"].is_null())
    );
    draw_scaled(&mut world, [800.0, 1000.0], 1.0, 2);
    let floated = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert_eq!(floated["view"]["window"], 7);
    assert_eq!(floated["view"]["ready"], true);
    let view = rect_of(&floated["view"]["rect"]).expect("view rect");
    assert!(
        view.max.x <= 800.0 + 0.5,
        "view {view:?} lies in the floated window"
    );
    for rect in card_rects(&floated) {
        assert!(
            view.intersects(rect),
            "card {rect:?} lies outside the floated view {view:?}"
        );
    }
    world
        .resource_mut::<regia_editor::os_windows::OsWindowStatus>()
        .windows[0]
        .os_window = false;
    let in_window = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert!(
        in_window["view"]["window"].is_null(),
        "an in-window float reports the main window"
    );
    assert_eq!(in_window["view"]["ready"], false);
    draw_scaled(&mut world, [1100.0, 1400.0], 1.0, 2);
    let redrawn = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert!(redrawn["view"]["window"].is_null());
    assert_eq!(redrawn["view"]["ready"], true);
}

#[test]
fn log_15_camera_canvas_nested_cards_never_overlap_their_parent() {
    let mut world = world();
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"asset_edit", "edit":{"op":"add_node", "rig":"follow", "kind":"Group"}}),
        ),
    );
    let graph = call(&mut world, "editor.camera_canvas_get", json!({}));
    let group = graph["nodes"]
        .as_array()
        .expect("cards")
        .iter()
        .find(|node| node["kind"] == "Group")
        .expect("group card")["path"]
        .clone();
    call(
        &mut world,
        "editor.camera_canvas_edit",
        guarded(
            &graph,
            json!({"op":"asset_edit", "edit":{"op":"add_node", "rig":"follow", "parent":group, "kind":"Group"}}),
        ),
    );
    draw_scaled(&mut world, [1500.0, 1800.0], 1.0, 3);
    let snapshot = call(&mut world, "editor.camera_canvas_get", json!({}));
    assert!(
        snapshot["nodes"]
            .as_array()
            .expect("cards")
            .iter()
            .any(|node| node["path"].as_array().is_some_and(|path| path.len() == 2)),
        "the group holds a nested card: {snapshot}"
    );
    let rects = card_rects(&snapshot);
    for (i, a) in rects.iter().enumerate() {
        for b in &rects[i + 1..] {
            assert!(
                !a.shrink(1.0).intersects(b.shrink(1.0)),
                "cards {a:?} and {b:?} overlap: {snapshot}"
            );
        }
    }
}
