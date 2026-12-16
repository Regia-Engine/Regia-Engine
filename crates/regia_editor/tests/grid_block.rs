// SPDX-License-Identifier: MPL-2.0
//! Grid-block blockout: push and pull cubes on a grid, undo them, and bake the group.

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_editor::blockout::{BlockoutBrush, BrushOp, BrushShape};
use regia_editor::command::UndoStack;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

fn app(root: &std::path::Path) -> regia_app::App {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let world = app.world_mut();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    regia_editor::agent_ext::install(world);
    app
}

fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method("editor.grid_block")
        .expect("editor.grid_block is registered");
    handler(world, &params)
}

fn code(err: &RpcError) -> &str {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

fn undo(world: &mut World) -> Value {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method("editor.undo")
        .expect("editor.undo is registered");
    handler(world, &json!({})).expect("undo")
}

fn redo(world: &mut World) -> Value {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method("editor.redo")
        .expect("editor.redo is registered");
    handler(world, &json!({})).expect("redo")
}

/// World translations of box brushes in `group`, sorted by X then Y then Z.
fn centers(world: &mut World, group: &str) -> Vec<[f32; 3]> {
    let mut rows: Vec<[f32; 3]> = world
        .query::<(&BlockoutBrush, &Transform)>()
        .iter(world)
        .filter(|(brush, _)| brush.group == group)
        .map(|(brush, transform)| {
            assert_eq!(brush.shape, BrushShape::Box);
            assert_eq!(brush.op, BrushOp::Add);
            assert_eq!(brush.steps, 1);
            transform.translation.to_array()
        })
        .collect();
    rows.sort_by(|a, b| {
        a[0].total_cmp(&b[0])
            .then(a[1].total_cmp(&b[1]))
            .then(a[2].total_cmp(&b[2]))
    });
    rows
}

fn glb_index_count(bytes: &[u8]) -> usize {
    assert!(bytes.len() >= 20, "glb header");
    assert_eq!(&bytes[0..4], b"glTF");
    let chunk_len = u32::from_le_bytes(bytes[12..16].try_into().expect("chunk length")) as usize;
    let chunk_type = u32::from_le_bytes(bytes[16..20].try_into().expect("chunk type"));
    assert_eq!(chunk_type, 0x4e4f_534a, "JSON chunk");
    let end = 20 + chunk_len;
    assert!(bytes.len() >= end, "json chunk");
    let doc: Value = serde_json::from_slice(&bytes[20..end]).expect("glb json");
    let accessor = doc["meshes"][0]["primitives"][0]["indices"]
        .as_u64()
        .expect("indices accessor") as usize;
    doc["accessors"][accessor]["count"].as_u64().expect("index count") as usize
}

#[test]
fn grid_block_push_pull_undo_and_blockout_bake() {
    let root = regia_test_utils::unique_temp_dir("grid-block-bake");
    let mut app = app(&root);
    let world = app.world_mut();

    let status = call(
        world,
        json!({"op":"plane","plane":"xz","step":1.0,"offset":0,"group":"Room"}),
    )
    .expect("plane");
    assert_eq!(status["plane"], "xz");
    assert_eq!(status["group"], "Room");
    assert_eq!(status["undo_depth"], 0);
    assert_eq!(depth(world), 0, "plane and cursor stay off the undo stack");

    let pushed = call(world, json!({"op":"push","cell":[0,0,0],"dir":"+k","count":2})).expect("push");
    assert_eq!(pushed["op"], "push");
    assert_eq!(pushed["cells"], json!([[0, 0, 0], [0, 0, 1]]));
    assert_eq!(pushed["centers"], json!([[0.5, 0.5, 0.5], [0.5, 1.5, 0.5]]));
    assert_eq!(pushed["undo_depth"], 1);
    assert_eq!(depth(world), 1);
    assert_eq!(centers(world, "Room"), vec![[0.5, 0.5, 0.5], [0.5, 1.5, 0.5]]);

    let undone = undo(world);
    assert_eq!(undone["undone"], true);
    assert_eq!(depth(world), 0);
    assert!(centers(world, "Room").is_empty());
    let redone = redo(world);
    assert_eq!(redone["redone"], true);
    assert_eq!(depth(world), 1);
    assert_eq!(centers(world, "Room"), vec![[0.5, 0.5, 0.5], [0.5, 1.5, 0.5]]);

    let pulled = call(world, json!({"op":"pull","cell":[0,0,1],"count":1})).expect("pull");
    assert_eq!(pulled["op"], "pull");
    assert_eq!(pulled["undo_depth"], 2);
    assert_eq!(depth(world), 2);
    assert_eq!(centers(world, "Room"), vec![[0.5, 0.5, 0.5]]);
    assert_eq!(undo(world)["undone"], true);
    assert_eq!(depth(world), 1);
    assert_eq!(centers(world, "Room"), vec![[0.5, 0.5, 0.5], [0.5, 1.5, 0.5]]);

    let ray = call(
        world,
        json!({
            "op": "push",
            "count": 1,
            "ray_origin": [0.5, 5.0, 0.5],
            "ray_dir": [0.0, -1.0, 0.0]
        }),
    )
    .expect("ray push");
    assert_eq!(ray["cells"], json!([[0, 0, 2]]));
    assert_eq!(ray["centers"], json!([[0.5, 2.5, 0.5]]));
    assert_eq!(depth(world), 2);
    assert_eq!(
        centers(world, "Room"),
        vec![[0.5, 0.5, 0.5], [0.5, 1.5, 0.5], [0.5, 2.5, 0.5]]
    );

    let before = centers(world, "Room");
    let occupied = call(world, json!({"op":"push","cell":[0,0,0],"count":1})).expect_err("occupied");
    assert_eq!(code(&occupied), "grid_block_occupied");
    assert_eq!(depth(world), 2);
    assert_eq!(centers(world, "Room"), before);

    let empty = call(world, json!({"op":"pull","cell":[5,5,5],"count":1})).expect_err("empty");
    assert_eq!(code(&empty), "grid_block_empty");
    assert_eq!(depth(world), 2);
    assert_eq!(centers(world, "Room"), before);

    let wall = call(
        world,
        json!({
            "op": "push",
            "plane": "xy",
            "offset": 3,
            "step": 2.0,
            "group": "Wall",
            "cell": [1, 0, 0],
            "dir": "+i",
            "count": 1
        }),
    )
    .expect("wall");
    assert_eq!(wall["centers"], json!([[3.0, 1.0, 7.0]]));
    assert_eq!(depth(world), 3);
    let wall_rows: Vec<_> = world
        .query::<(&BlockoutBrush, &Transform)>()
        .iter(world)
        .filter(|(brush, _)| brush.group == "Wall")
        .map(|(brush, transform)| (transform.translation.to_array(), brush.size.to_array()))
        .collect();
    assert_eq!(wall_rows, vec![([3.0, 1.0, 7.0], [2.0, 2.0, 2.0])]);

    let depth_before_view = depth(world);
    call(world, json!({"op":"plane","plane":"xz"})).expect("plane again");
    call(world, json!({"op":"cursor","step":1.0,"offset":0})).expect("cursor");
    assert_eq!(
        depth(world),
        depth_before_view,
        "view edits do not grow undo depth"
    );

    let bad = call(world, json!({"op":"nope"})).expect_err("params");
    assert_eq!(code(&bad), "grid_block_params");
    let invalid = call(world, json!({"op":"cursor","group":"  "})).expect_err("group");
    assert_eq!(code(&invalid), "grid_block_invalid");
    let limited = call(world, json!({"op":"cursor","count":0})).expect_err("count");
    assert_eq!(code(&limited), "grid_block_limit");
    let miss = call(
        world,
        json!({"op":"push","ray_origin":[0.0,5.0,0.0],"ray_dir":[1.0,0.0,0.0]}),
    )
    .expect_err("miss");
    assert_eq!(code(&miss), "grid_block_miss");
    assert_eq!(depth(world), depth_before_view);
    assert_eq!(centers(world, "Room").len(), 3);

    regia_editor::blockout::bake(world, "Room", Some("assets/grid-room.glb"), false).expect("bake");
    regia_editor::blockout::wait_for_worker(world);
    regia_editor::blockout::tick(world);
    assert!(centers(world, "Room").is_empty(), "bake removes the group");
    assert_eq!(centers(world, "Wall").len(), 1, "other groups stay");
    assert_eq!(depth(world), depth_before_view + 1);
    let bytes = std::fs::read(root.join("assets/grid-room.glb")).expect("published asset");
    let triangles = glb_index_count(&bytes);
    assert!(
        triangles >= 3 && triangles.is_multiple_of(3),
        "triangles {triangles}"
    );
    assert_eq!(undo(world)["undone"], true);
    assert_eq!(centers(world, "Room").len(), 3, "undo restores the brushes");
    assert!(
        root.join("assets/grid-room.glb").is_file(),
        "undo keeps the asset"
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Push blocks is a normal button: focus and Space place one cube, and undo removes it.
#[test]
fn grid_block_push_button_is_keyboard_reachable_at_both_ui_scales() {
    for scale in [1.0, 1.75] {
        let root = regia_test_utils::unique_temp_dir("grid-block-keys");
        let mut app = app(&root);
        let world = app.world_mut();
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(scale);
        let screen = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(480.0, 2400.0),
            )),
            ..Default::default()
        };
        let mut id = egui::Id::NULL;
        let mut output = ctx.run_ui(screen.clone(), |ui| {
            let (_toast, push_id) = regia_editor::grid_block::controls(ui, world);
            id = push_id;
        });
        output.textures_delta.clear();
        assert_ne!(id, egui::Id::NULL, "scale {scale}");
        ctx.memory_mut(|memory| memory.request_focus(id));
        let mut keyed = screen;
        keyed.events.push(egui::Event::Key {
            key: egui::Key::Space,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut output = ctx.run_ui(keyed, |ui| {
            let (_toast, _push_id) = regia_editor::grid_block::controls(ui, world);
        });
        output.textures_delta.clear();
        assert_eq!(centers(world, "Grid"), vec![[0.5, 0.5, 0.5]], "scale {scale}");
        assert_eq!(depth(world), 1, "scale {scale}");
        assert_eq!(undo(world)["undone"], true, "scale {scale}");
        assert!(centers(world, "Grid").is_empty(), "scale {scale}");
        assert_eq!(depth(world), 0, "scale {scale}");
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
