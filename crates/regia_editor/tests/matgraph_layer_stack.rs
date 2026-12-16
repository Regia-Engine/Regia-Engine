// SPDX-License-Identifier: MPL-2.0
//! End-to-end acceptance tests for material layer stacks (MAT-10, spec 80 § 14, ADR-14904):
//! listing layers and blends, adding/removing/reordering entries, base-layer protection,
//! parameter overrides, undo/redo, save/reload round-trip, and live preview pixel checks.

use std::path::PathBuf;

use regia_ecs::prelude::*;
use regia_matgraph::{MaterialGraph, MaterialLayer, Node, ParamDecl, ParamValue};
use serde_json::{Value, json};

use regia_editor::agent_ext::EditorProject;
use regia_editor::command::UndoStack;
use regia_editor::matgraph_editor::agent;

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = agent::methods()
        .into_iter()
        .find(|(s, _)| s.name == method)
        .unwrap_or_else(|| panic!("no method {method}"));
    handler(world, &params)
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|e| panic!("{method}: {} ({:?})", e.message, e.data))
}

fn err_code(world: &mut World, method: &str, params: Value) -> String {
    let error = call(world, method, params)
        .err()
        .unwrap_or_else(|| panic!("{method} must fail"));
    error
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn write_layer(dir: &std::path::Path, rel: &str, layer: &MaterialLayer) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("layer parent dir");
    }
    let text = layer.to_ron().expect("layer ron");
    std::fs::write(&path, text).expect("write layer");
}

fn flat_color_layer(name: &str, rgb: [f32; 3]) -> MaterialLayer {
    let mut layer = MaterialLayer::new(name);
    layer.params.push(ParamDecl::new("tint", ParamValue::Color(rgb)));
    layer
        .nodes
        .insert("tint".to_string(), Node::Param("tint".to_string()));
    layer.nodes.insert("r".to_string(), Node::Float(0.6));
    layer.output.base_color = Some("tint".to_string());
    layer.output.roughness = Some("r".to_string());
    layer
}

fn setup_project(label: &str) -> (PathBuf, World) {
    let root = regia_test_utils::unique_temp_dir(label);
    let mat_dir = root.join("assets/materials");
    std::fs::create_dir_all(&mat_dir).expect("materials dir");

    write_layer(
        &root,
        "assets/materials/red.matlayer.ron",
        &flat_color_layer("red", [0.9, 0.05, 0.05]),
    );
    write_layer(
        &root,
        "assets/materials/blue.matlayer.ron",
        &flat_color_layer("blue", [0.05, 0.1, 0.9]),
    );
    write_layer(
        &root,
        "assets/materials/green.matlayer.ron",
        &flat_color_layer("green", [0.05, 0.85, 0.1]),
    );

    // A blend function whose alpha is 1 on up-facing normals (world normal Y > 0.5).
    let up_blend = r#"(
        format_version: 6,
        name: "up_facing",
        category: "Blends",
        description: "Mask for upward-facing surfaces",
        inputs: [],
        nodes: {
            "wn": WorldNormal,
            "wy": Swizzle(input: "wn", channels: "y"),
            "e0": Float(0.45),
            "e1": Float(0.55),
            "a": Smoothstep(edge0: "e0", edge1: "e1", x: "wy"),
        },
        outputs: { "alpha": "a" },
    )"#;
    std::fs::write(root.join("assets/materials/up_blend.matfunc.ron"), up_blend).expect("write blend");

    let mut graph = MaterialGraph::new("layered_demo");
    graph.shading.unlit = true;
    std::fs::write(
        root.join("assets/materials/layered.matgraph.ron"),
        graph.to_ron().expect("graph ron"),
    )
    .expect("write graph");

    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    (root, world)
}

#[test]
fn mat10_layer_stack_list_reorder_undo_and_roundtrip() {
    let (root, mut world) = setup_project("mat10_roundtrip");

    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/materials/layered.matgraph.ron" }),
    );

    // Add base layer (entry 0), then two upper layers.
    let add0 = ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({
            "op": "add",
            "name": "base",
            "layer": "assets/materials/red.matlayer.ron",
        }),
    );
    assert_eq!(add0["ok"], json!(true));

    let add1 = ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({
            "op": "add",
            "name": "top_blue",
            "layer": "assets/materials/blue.matlayer.ron",
            "blend": "assets/materials/up_blend.matfunc.ron",
        }),
    );
    assert_eq!(add1["ok"], json!(true));
    assert_eq!(add1["permutation_changed"], json!(true));

    let add2 = ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({
            "op": "add",
            "name": "top_green",
            "layer": "assets/materials/green.matlayer.ron",
        }),
    );
    assert_eq!(add2["ok"], json!(true));

    // Read back stack state.
    let state = ok(&mut world, "editor.matgraph_stack_get", json!({}));
    assert_eq!(state["layers"].as_array().expect("layers").len(), 3);
    assert_eq!(state["layers"][0]["name"], json!("base"));
    assert_eq!(state["layers"][1]["name"], json!("top_blue"));
    assert_eq!(
        state["layers"][1]["blend"],
        json!("assets/materials/up_blend.matfunc.ron")
    );
    assert_eq!(state["layers"][2]["name"], json!("top_green"));

    // Base layer cannot be moved or disabled.
    assert_eq!(
        err_code(
            &mut world,
            "editor.matgraph_stack_edit",
            json!({ "op": "move", "entry": 0, "to": 1 })
        ),
        "matgraph_layer_refused"
    );
    assert_eq!(
        err_code(
            &mut world,
            "editor.matgraph_stack_edit",
            json!({ "op": "move", "entry": 1, "to": 0 })
        ),
        "matgraph_layer_refused"
    );
    assert_eq!(
        err_code(
            &mut world,
            "editor.matgraph_stack_edit",
            json!({ "op": "set", "entry": 0, "enabled": false })
        ),
        "matgraph_layer_refused"
    );

    // Reorder upper entries: swap 2 -> 1.
    let moved = ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({ "op": "move", "entry": 2, "to": 1 }),
    );
    assert_eq!(moved["ok"], json!(true));
    let after_move = ok(&mut world, "editor.matgraph_stack_get", json!({}));
    assert_eq!(after_move["layers"][1]["name"], json!("top_green"));
    assert_eq!(after_move["layers"][2]["name"], json!("top_blue"));

    // Undo reverts the reorder in one step on the global UndoStack.
    let mut stack = world.remove_resource::<UndoStack>().expect("undo stack");
    assert!(stack.undo(&mut world));
    world.insert_resource(stack);
    let after_undo = ok(&mut world, "editor.matgraph_stack_get", json!({}));
    assert_eq!(after_undo["layers"][1]["name"], json!("top_blue"));
    assert_eq!(after_undo["layers"][2]["name"], json!("top_green"));

    // Save, reopen, and verify exact round-trip.
    ok(&mut world, "editor.matgraph_save", json!({}));
    let saved_text =
        std::fs::read_to_string(root.join("assets/materials/layered.matgraph.ron")).expect("read saved");
    let reloaded = MaterialGraph::from_ron(&saved_text).expect("parse saved");
    assert_eq!(reloaded.layers.len(), 3);
    assert_eq!(reloaded.layers[0].name, "base");
    assert_eq!(reloaded.layers[1].name, "top_blue");
    assert_eq!(reloaded.layers[2].name, "top_green");

    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/materials/layered.matgraph.ron" }),
    );
    let read_back = ok(&mut world, "editor.matgraph_stack_get", json!({}));
    assert_eq!(read_back["layers"], after_undo["layers"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn mat10_layer_stack_limit_eight_and_instance_override_keeps_shader_key() {
    let (root, mut world) = setup_project("mat10_limits_inst");

    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/materials/layered.matgraph.ron" }),
    );
    for i in 0..8 {
        let res = ok(
            &mut world,
            "editor.matgraph_stack_edit",
            json!({
                "op": "add",
                "name": format!("coat_{i}"),
                "layer": "assets/materials/red.matlayer.ron",
            }),
        );
        assert_eq!(res["ok"], json!(true));
    }
    // 9th entry refused at the 8-entry limit.
    assert_eq!(
        err_code(
            &mut world,
            "editor.matgraph_stack_edit",
            json!({
                "op": "add",
                "name": "coat_8",
                "layer": "assets/materials/red.matlayer.ron",
            })
        ),
        "matgraph_layer_refused"
    );

    // Parameter override on an entry keeps the same compiled shader key (permutation_changed == false).
    let param_edit = ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({
            "op": "set",
            "entry": 0,
            "set_param": { "name": "tint", "value": { "Color": [0.2, 0.7, 0.3] } },
        }),
    );
    assert_eq!(param_edit["ok"], json!(true));
    assert_eq!(param_edit["permutation_changed"], json!(false));

    // Save parent graph, open an instance of it, and override a scoped layer parameter.
    ok(&mut world, "editor.matgraph_save", json!({}));
    let parent_compile = ok(&mut world, "editor.matgraph_compile", json!({}));
    assert_eq!(parent_compile["ok"], json!(true));

    ok(
        &mut world,
        "editor.matgraph_instance_open",
        json!({
            "path": "assets/materials/layered_inst.matinst.ron",
            "create": true,
            "parent": "assets/materials/layered.matgraph.ron",
        }),
    );
    // Structural edit on an instance is refused with matgraph_read_only.
    assert_eq!(
        err_code(
            &mut world,
            "editor.matgraph_stack_edit",
            json!({
                "op": "add",
                "name": "extra",
                "layer": "assets/materials/blue.matlayer.ron",
            })
        ),
        "matgraph_read_only"
    );
    // Parameter override on an instance succeeds and preserves the parent's shader key.
    let inst_set = ok(
        &mut world,
        "editor.matgraph_instance_set",
        json!({
            "param": "layer_coat_0__tint",
            "value": [0.1, 0.9, 0.4],
        }),
    );
    assert_eq!(inst_set["ok"], json!(true));
    let inst_compile = ok(&mut world, "editor.matgraph_compile", json!({}));
    assert_eq!(inst_compile["ok"], json!(true));
    assert_eq!(
        inst_compile["key"], parent_compile["key"],
        "instance layer parameter override must share the parent's compiled shader key"
    );

    let _ = std::fs::remove_dir_all(&root);
}

fn preview_center_rgb(world: &mut World, params: Value) -> [u8; 3] {
    let ans = ok(world, "editor.matgraph_preview", params);
    let arr = ans["center_rgb"].as_array().expect("center_rgb array");
    [
        arr[0].as_u64().expect("r") as u8,
        arr[1].as_u64().expect("g") as u8,
        arr[2].as_u64().expect("b") as u8,
    ]
}

#[test]
fn mat10_layer_stack_preview_cube_hide_replace_overrides_solo_and_mask() {
    let (root, mut world) = setup_project("mat10_preview_pixels");

    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/materials/layered.matgraph.ron" }),
    );
    ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({ "op": "add", "name": "base", "layer": "assets/materials/red.matlayer.ron" }),
    );
    ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({
            "op": "add",
            "name": "top_blue",
            "layer": "assets/materials/blue.matlayer.ron",
            "blend": "assets/materials/up_blend.matfunc.ron",
        }),
    );

    // AC-1: top of cube (normal +Y) is blue; side of cube (normal +Z) is red.
    let top_probe = call(
        &mut world,
        "editor.matgraph_preview",
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": 1.4, "yaw": 0.0 }),
    );
    let top_ans = match top_probe {
        Ok(v) => v,
        Err(err)
            if err
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                == Some("F0011") =>
        {
            eprintln!(
                "skip mat10_layer_stack_preview_cube_hide_replace_overrides_solo_and_mask: no GPU adapter"
            );
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        Err(err) => panic!("editor.matgraph_preview: {} ({:?})", err.message, err.data),
    };
    let top_arr = top_ans["center_rgb"].as_array().expect("center_rgb array");
    let top_rgb = [
        top_arr[0].as_u64().expect("r") as u8,
        top_arr[1].as_u64().expect("g") as u8,
        top_arr[2].as_u64().expect("b") as u8,
    ];
    let side_rgb = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": -0.25, "yaw": 0.0 }),
    );
    assert!(
        top_rgb[2] > 140 && top_rgb[2] > top_rgb[0].saturating_mul(2),
        "cube top should render blue: {top_rgb:?}"
    );
    assert!(
        side_rgb[0] > 140 && side_rgb[0] > side_rgb[2].saturating_mul(2),
        "cube side should render red: {side_rgb:?}"
    );

    // AC-2: hiding entry 1 makes top red; re-showing restores blue.
    ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({ "op": "set", "entry": 1, "enabled": false }),
    );
    let hidden_top = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": 1.4, "yaw": 0.0 }),
    );
    assert!(
        hidden_top[0] > 140 && hidden_top[0] > hidden_top[2].saturating_mul(2),
        "hiding entry 1 should render cube top red: {hidden_top:?}"
    );
    ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({ "op": "set", "entry": 1, "enabled": true }),
    );
    let restored_top = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": 1.4, "yaw": 0.0 }),
    );
    assert!(
        restored_top[2] > 140 && restored_top[2] > restored_top[0].saturating_mul(2),
        "re-showing entry 1 should restore blue top: {restored_top:?}"
    );

    // AC-8: solo preview of entry 1 renders blue on side too; mask preview of entry 1 is white on top, black on side.
    let solo_side = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": -0.25, "yaw": 0.0, "solo": 1 }),
    );
    assert!(
        solo_side[2] > 140 && solo_side[2] > solo_side[0].saturating_mul(2),
        "solo entry 1 should render blue everywhere: {solo_side:?}"
    );
    let mask_top = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": 1.4, "yaw": 0.0, "mask": 1 }),
    );
    let mask_side = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": -0.25, "yaw": 0.0, "mask": 1 }),
    );
    assert!(
        mask_top[0] > 200 && mask_top[1] > 200 && mask_top[2] > 200,
        "mask preview on cube top should be white: {mask_top:?}"
    );
    assert!(
        mask_side[0] < 30 && mask_side[1] < 30 && mask_side[2] < 30,
        "mask preview on cube side should be black: {mask_side:?}"
    );
    // Mutual exclusion of solo and mask.
    assert_eq!(
        err_code(
            &mut world,
            "editor.matgraph_preview",
            json!({ "solo": 0, "mask": 1 })
        ),
        "matgraph_layer_preview_invalid"
    );

    // AC-3 & AC-5: adding an unblended green entry replaces everything below it;
    // adding an unblended tinted red-asset entry above it and reordering swaps winner.
    ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({ "op": "add", "name": "coat_green", "layer": "assets/materials/green.matlayer.ron" }),
    );
    let green_side = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": -0.25, "yaw": 0.0 }),
    );
    assert!(
        green_side[1] > 140 && green_side[1] > green_side[0].saturating_mul(2),
        "unblended green entry should replace cube side: {green_side:?}"
    );

    // AC-4: same asset (`red.matlayer.ron`) with a distinct tint override (cyan) above green.
    ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({
            "op": "add",
            "name": "coat_override",
            "layer": "assets/materials/red.matlayer.ron",
            "param_overrides": { "tint": { "Color": [0.05, 0.85, 0.9] } },
        }),
    );
    let cyan_side = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": -0.25, "yaw": 0.0 }),
    );
    assert!(
        cyan_side[1] > 140 && cyan_side[2] > 140 && cyan_side[0] < 100,
        "overridden red asset should render cyan: {cyan_side:?}"
    );

    // Reorder coat_override (3) below coat_green (2) -> green wins on overlap.
    ok(
        &mut world,
        "editor.matgraph_stack_edit",
        json!({ "op": "move", "entry": 3, "to": 2 }),
    );
    let after_reorder = preview_center_rgb(
        &mut world,
        json!({ "width": 96, "height": 96, "shape": "cube", "pitch": -0.25, "yaw": 0.0 }),
    );
    assert!(
        after_reorder[1] > 140 && after_reorder[2] < 110,
        "reordering green above cyan should make green win: {after_reorder:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `editor.matgraph_stack_reset` clears an instance's overrides of one entry's layer parameters,
/// then of every entry, each as one undo step; it is refused on a graph tab and past the stack.
#[test]
fn mat10_stack_reset_clears_instance_layer_overrides_in_one_step() {
    let (root, mut world) = setup_project("mat10_stack_reset");
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/materials/layered.matgraph.ron" }),
    );
    for (name, layer) in [("base", "red"), ("coat", "blue")] {
        ok(
            &mut world,
            "editor.matgraph_stack_edit",
            json!({ "op": "add", "name": name, "layer": format!("assets/materials/{layer}.matlayer.ron") }),
        );
    }
    assert_eq!(
        err_code(&mut world, "editor.matgraph_stack_reset", json!({})),
        "matgraph_layer_refused",
        "a graph tab has no instance overrides"
    );
    ok(&mut world, "editor.matgraph_save", json!({}));
    ok(
        &mut world,
        "editor.matgraph_instance_open",
        json!({
            "path": "assets/materials/layered_inst.matinst.ron",
            "create": true,
            "parent": "assets/materials/layered.matgraph.ron",
        }),
    );
    for param in ["layer_base__tint", "layer_coat__tint"] {
        ok(
            &mut world,
            "editor.matgraph_instance_set",
            json!({ "param": param, "value": [0.1, 0.9, 0.4] }),
        );
    }
    let overrides = |world: &mut World| -> Vec<String> {
        let got = ok(world, "editor.matgraph_stack_get", json!({}));
        let mut keys: Vec<String> = got["instance_overrides"]["params"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    };
    assert_eq!(overrides(&mut world), ["layer_base__tint", "layer_coat__tint"]);
    assert_eq!(
        err_code(&mut world, "editor.matgraph_stack_reset", json!({ "entry": 2 })),
        "matgraph_layer_refused"
    );
    let depth = world.resource::<UndoStack>().undo_depth();
    let one = ok(&mut world, "editor.matgraph_stack_reset", json!({ "entry": 1 }));
    assert_eq!(one["cleared"], json!(["layer_coat__tint"]));
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth + 1,
        "one undo step"
    );
    assert_eq!(overrides(&mut world), ["layer_base__tint"]);
    let all = ok(&mut world, "editor.matgraph_stack_reset", json!({}));
    assert_eq!(all["cleared"], json!(["layer_base__tint"]));
    assert!(overrides(&mut world).is_empty());
    regia_editor::command::undo_world(&mut world);
    assert_eq!(
        overrides(&mut world),
        ["layer_base__tint"],
        "undo restores the cleared override"
    );
    let _ = std::fs::remove_dir_all(&root);
}
