// SPDX-License-Identifier: MPL-2.0
//! `collision_*` nodes are collision hulls, not render meshes (ADR-1622): the
//! editor's glTF loaders leave them undrawn, as the cook always has. A generated GLB with a
//! visible `Hull` triangle and a two-triangle `collision_hull_0` child is loaded through the
//! merged-mesh path and the hierarchy spawn; the collision triangles must not reach a renderer
//! unless `show_collision` asks for them, in the loader, the spawn and the pane renderer.

use std::path::PathBuf;
use std::sync::Arc;

use regia_editor::gltf_hierarchy::{GltfCollisionNode, GltfSpawnOptions, spawn_gltf_hierarchy};
use regia_editor::mesh_source::{
    GltfLoadOptions, load_gltf_model, load_gltf_model_filtered, load_gltf_model_with_options,
};
use regia_render::{CpuMaterial, MeshRenderer};
use serde_json::json;

fn f32s(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// `Hull` (one triangle) ─ `collision_hull_0` (two triangles), plus an empty `collision_marker`.
fn fixture_glb() -> Vec<u8> {
    fixture_with_nodes(
        json!([
            { "name": "Hull", "mesh": 0, "children": [1] },
            { "name": "collision_hull_0", "mesh": 1 },
            { "name": "collision_marker" }
        ]),
        json!([0, 2]),
    )
}

fn collision_only_glb() -> Vec<u8> {
    fixture_with_nodes(
        json!([
            { "name": "collision_parent", "mesh": 0, "children": [1],
              "translation": [10.0, 2.0, 3.0], "scale": [2.0, 3.0, 1.0] },
            { "name": "collision_child", "mesh": 1, "translation": [1.0, 0.0, 2.0] }
        ]),
        json!([0]),
    )
}

fn fixture_with_nodes(nodes: serde_json::Value, roots: serde_json::Value) -> Vec<u8> {
    let hull: [f32; 9] = [-0.5, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 1.0, 0.0];
    let hull_collision: [f32; 18] = [
        -1.0, -1.0, 0.0, 1.0, -1.0, 0.0, 1.0, 1.0, 0.0, -1.0, -1.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0,
    ];
    let mut bin = Vec::new();
    bin.extend(f32s(&hull));
    bin.extend(f32s(&hull_collision));
    let json = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": roots }],
        "nodes": nodes,
        "meshes": [
            { "primitives": [{ "attributes": { "POSITION": 0 } }] },
            { "primitives": [{ "attributes": { "POSITION": 1 } }] }
        ],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": 36 },
            { "buffer": 0, "byteOffset": 36, "byteLength": 72 }
        ],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [-0.5, 0.0, 0.0], "max": [0.5, 1.0, 0.0] },
            { "bufferView": 1, "componentType": 5126, "count": 6, "type": "VEC3", "min": [-1.0, -1.0, 0.0], "max": [1.0, 1.0, 0.0] }
        ]
    });
    let mut json_bytes = serde_json::to_vec(&json).expect("fixture json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total);
    glb.extend(b"glTF");
    glb.extend(2u32.to_le_bytes());
    glb.extend((total as u32).to_le_bytes());
    glb.extend((json_bytes.len() as u32).to_le_bytes());
    glb.extend(b"JSON");
    glb.extend(&json_bytes);
    glb.extend((bin.len() as u32).to_le_bytes());
    glb.extend(b"BIN\0");
    glb.extend(&bin);
    glb
}

fn write_fixture() -> PathBuf {
    write_glb(fixture_glb())
}

fn write_glb(bytes: Vec<u8>) -> PathBuf {
    write_asset("hull.glb", bytes)
}

fn write_asset(name: &str, bytes: Vec<u8>) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir("gltf-collision-nodes");
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, bytes).expect("write fixture");
    std::fs::rename(&tmp, &path).expect("rename fixture");
    path
}

fn new_world() -> regia_app::App {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    regia_editor::mesh_source::register_level_types(app.world_mut());
    app
}

#[test]
fn the_merged_mesh_loader_leaves_collision_hulls_out() {
    let path = write_fixture();
    let material = Arc::new(CpuMaterial::default());
    let model = load_gltf_model(&path, &material).expect("load");
    assert_eq!(model.triangles(), 1, "only Hull's triangle is drawn");
    assert_eq!(model.vertices(), 3);
    // A filter that keeps every node still cannot bring a collision hull back.
    let all = load_gltf_model_filtered(&path, &material, &|_| true).expect("load");
    assert_eq!(all.triangles(), 1);
    // The filter still applies to the other nodes: without Hull, nothing is left to draw.
    assert!(load_gltf_model_filtered(&path, &material, &|name| name != "Hull").is_err());
}

#[test]
fn the_hierarchy_spawn_keeps_collision_nodes_but_does_not_draw_them() {
    let path = write_fixture();
    let mut app = new_world();
    let world = app.world_mut();
    let spawned = spawn_gltf_hierarchy(world, &path, &GltfSpawnOptions::default()).expect("spawn");
    let report = &spawned.report;
    assert_eq!(report.nodes, 3, "every node keeps its entity");
    assert_eq!(report.mesh_entities, 1, "only Hull draws");
    assert_eq!(report.triangles, 1, "collision triangles are not counted");
    assert_eq!(report.collision_nodes, 2);
    assert_eq!(report.hidden_collision_meshes, 1);

    let collision = spawned.node("collision_hull_0").expect("collision node");
    assert!(collision.is_collision);
    assert_eq!(collision.triangles, 0);
    assert!(collision.materials.is_empty());
    assert!(world.get::<GltfCollisionNode>(collision.entity).is_some());
    assert!(world.get::<MeshRenderer>(collision.entity).is_none(), "not drawn");
    let parent = spawned.entity("Hull").expect("Hull");
    assert_eq!(collision.parent, Some(parent), "still parented under its body");
    assert!(world.get::<MeshRenderer>(parent).is_some());
    assert!(world.get::<GltfCollisionNode>(parent).is_none());

    let marker = spawned.node("collision_marker").expect("marker");
    assert!(marker.is_collision);
    assert!(world.get::<GltfCollisionNode>(marker.entity).is_some());

    let mut renderers = world.query::<&MeshRenderer>();
    assert_eq!(renderers.iter(world).count(), 1);
}

#[test]
fn show_collision_draws_the_hulls_for_debugging() {
    let path = write_fixture();
    let mut app = new_world();
    let world = app.world_mut();
    let opts = GltfSpawnOptions {
        show_collision: true,
        ..GltfSpawnOptions::default()
    };
    let spawned = spawn_gltf_hierarchy(world, &path, &opts).expect("spawn");
    assert_eq!(spawned.report.mesh_entities, 2);
    assert_eq!(spawned.report.triangles, 3);
    assert_eq!(spawned.report.collision_nodes, 2);
    assert_eq!(spawned.report.hidden_collision_meshes, 0);
    let collision = spawned.node("collision_hull_0").expect("collision node");
    assert_eq!(collision.triangles, 2);
    assert!(world.get::<MeshRenderer>(collision.entity).is_some());
    assert!(
        world.get::<GltfCollisionNode>(collision.entity).is_some(),
        "the marker stays, so tools can still tell hulls apart"
    );
}

#[test]
fn the_default_options_drop_collision_hulls_like_before() {
    let path = write_fixture();
    let material = Arc::new(CpuMaterial::default());
    assert!(!GltfLoadOptions::default().keep_collision_nodes);
    let plain = load_gltf_model(&path, &material).expect("load");
    let optioned =
        load_gltf_model_with_options(&path, &material, &|_| true, GltfLoadOptions::default()).expect("load");
    assert!(plain.collision_parts.is_empty());
    assert!(optioned.collision_parts.is_empty());
    assert_eq!(optioned.triangles(), plain.triangles());
    assert_eq!(optioned.vertices(), plain.vertices());
    assert_eq!(optioned.aabb_min, plain.aabb_min);
    assert_eq!(optioned.aabb_max, plain.aabb_max);
}

#[test]
fn keep_collision_nodes_marks_the_layer_and_leaves_the_drawn_parts_alone() {
    let path = write_fixture();
    let material = Arc::new(CpuMaterial::default());
    let plain = load_gltf_model(&path, &material).expect("load");
    let options = GltfLoadOptions {
        keep_collision_nodes: true,
    };
    let kept = load_gltf_model_with_options(&path, &material, &|_| true, options).expect("load");
    // The drawn side is identical: a renderer that draws `parts` sees no change.
    assert_eq!(kept.parts.len(), plain.parts.len());
    for (kept_part, plain_part) in kept.parts.iter().zip(&plain.parts) {
        assert_eq!(kept_part.mesh.indices, plain_part.mesh.indices);
        assert_eq!(kept_part.material_name, plain_part.material_name);
        let positions = |part: &regia_editor::mesh_source::ModelPart| {
            part.mesh.vertices.iter().map(|v| v.position).collect::<Vec<_>>()
        };
        assert_eq!(positions(kept_part), positions(plain_part));
    }
    assert_eq!(kept.triangles(), 1);
    assert_eq!(kept.vertices(), 3);
    assert_eq!(kept.aabb_min, plain.aabb_min);
    assert_eq!(kept.aabb_max, plain.aabb_max);
    // The collision layer holds the two hull triangles, as its own part.
    assert_eq!(kept.collision_parts.len(), 1);
    let layer = &kept.collision_parts[0];
    assert_eq!(layer.mesh.indices.len() / 3, 2);
    assert_eq!(layer.mesh.vertices.len(), 6);
    assert_eq!(layer.material_name, "collision");
    // The filter does not apply to the layer; it still applies to the drawn side.
    let hidden = load_gltf_model_with_options(&path, &material, &|name| name != "Hull", options);
    let hidden = hidden.expect("the retained collision layer is content");
    assert!(hidden.parts.is_empty());
    assert_eq!(hidden.triangles(), 0);
    assert_eq!(hidden.vertices(), 0);
    assert_eq!(hidden.collision_parts[0].mesh.indices.len(), 6);
    assert_eq!(hidden.aabb_min.to_array(), [-1.0, -1.0, 0.0]);
    assert_eq!(hidden.aabb_max.to_array(), [1.0, 1.0, 0.0]);
}

#[test]
fn the_collision_layer_agent_call_reports_the_hulls() {
    let path = write_fixture();
    let mut app = new_world();
    let world = app.world_mut();
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.collision_layer")
        .expect("registered");
    let value = handler(world, &json!({ "path": path.to_string_lossy() })).expect("call");
    assert_eq!(value["has_collision"], true);
    assert_eq!(value["collision_triangles"], 2);
    assert_eq!(value["collision_vertices"], 6);
    assert_eq!(value["render_triangles"], 1);
    assert_eq!(value["collision_bounds"]["min"], json!([-1.0, -1.0, 0.0]));
    assert_eq!(value["collision_bounds"]["max"], json!([1.0, 1.0, 0.0]));
    let missing = handler(world, &json!({ "path": "no/such.glb" }));
    assert!(missing.is_err());
}

#[test]
fn collision_only_content_uses_transformed_hull_bounds_without_visible_parts() {
    let path = write_glb(collision_only_glb());
    let material = Arc::new(CpuMaterial::default());
    let model = load_gltf_model_with_options(
        &path,
        &material,
        &|_| false,
        GltfLoadOptions {
            keep_collision_nodes: true,
        },
    )
    .expect("retained hulls are content even when the visible filter rejects all names");
    assert!(model.parts.is_empty());
    assert_eq!(model.triangles(), 0);
    assert_eq!(model.vertices(), 0);
    assert_eq!(model.collision_parts.len(), 1);
    let hull = &model.collision_parts[0];
    assert_eq!(hull.mesh.indices.len(), 9);
    assert_eq!(hull.mesh.vertices.len(), 9);
    assert_eq!(hull.material_name, "collision");
    assert!(Arc::ptr_eq(&hull.material, &material));
    assert_eq!(model.aabb_min.to_array(), [9.0, -1.0, 3.0]);
    assert_eq!(model.aabb_max.to_array(), [14.0, 5.0, 5.0]);
    let error = load_gltf_model(&path, &material).expect_err("default still drops hulls");
    assert!(error.contains("no triangles in the default scene"), "{error}");
}

#[test]
fn empty_and_fully_filtered_content_still_fail_and_unnamed_nodes_stay_visible() {
    let material = Arc::new(CpuMaterial::default());
    let empty = write_asset(
        "empty.gltf",
        serde_json::to_vec(&json!({
            "asset": { "version": "2.0" }, "scene": 0, "scenes": [{ "nodes": [] }]
        }))
        .expect("empty document"),
    );
    let marker = write_glb(fixture_with_nodes(
        json!([{ "name": "collision_marker" }]),
        json!([0]),
    ));
    // Neither the node nor its mesh has a name; node_0 remains the filter identity.
    let unnamed = write_glb(fixture_with_nodes(json!([{ "mesh": 0 }]), json!([0])));
    for keep_collision_nodes in [false, true] {
        let options = GltfLoadOptions { keep_collision_nodes };
        for path in [&empty, &marker, &unnamed] {
            let error = load_gltf_model_with_options(path, &material, &|_| false, options)
                .expect_err("nothing retained");
            assert!(error.contains("no triangles in the default scene"), "{error}");
            assert!(error.contains(path.to_str().expect("fixture path")), "{error}");
        }
        let model = load_gltf_model_with_options(&unnamed, &material, &|name| name == "node_0", options)
            .expect("unnamed mesh stays visible");
        assert_eq!(model.parts.len(), 1);
        assert_eq!(model.triangles(), 1);
        assert_eq!(model.vertices(), 3);
        assert!(model.collision_parts.is_empty());
        assert_eq!(model.aabb_min.to_array(), [-0.5, 0.0, 0.0]);
        assert_eq!(model.aabb_max.to_array(), [0.5, 1.0, 0.0]);
    }
}

#[test]
fn collision_only_layer_is_reported_through_the_agent_dispatcher() {
    use regia_agent::protocol::Request;
    use regia_agent::server::Inbound;

    let path = write_glb(collision_only_glb());
    let mut app = regia_app::App::new();
    app.add_plugins(regia_app::MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(path.parent().expect("fixture directory").to_path_buf()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    regia_editor::agent_ext::install(app.world_mut());
    app.finish_plugins();
    let (inbox, requests) = crossbeam_channel::unbounded();
    app.insert_resource(regia_agent::AgentInbox(requests));
    let (reply, answer) = crossbeam_channel::bounded(1);
    inbox
        .send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: "editor.collision_layer".into(),
                params: json!({ "path": "hull.glb" }),
            },
            reply,
        })
        .expect("inbox");
    app.update();
    let response = answer.try_recv().expect("one fixed dispatcher update");
    assert!(response.error.is_none(), "{:?}", response.error);
    let value = response.result.expect("collision layer response");
    assert_eq!(value["has_collision"], true);
    assert_eq!(value["collision_triangles"], 3);
    assert_eq!(value["collision_vertices"], 9);
    assert_eq!(value["render_triangles"], 0);
    assert_eq!(value["collision_bounds"]["min"], json!([9.0, -1.0, 3.0]));
    assert_eq!(value["collision_bounds"]["max"], json!([14.0, 5.0, 5.0]));
    assert_eq!(
        app.world_mut().query::<&MeshRenderer>().iter(app.world()).count(),
        0
    );
}

/// Pixels of a pane's id buffer that name `entity`.
fn id_pixels_of(frame: &regia_editor::render::PaneFrame, entity: regia_ecs::prelude::Entity) -> usize {
    let ids = frame.ids.as_ref().expect("the pane rendered its id buffer");
    (0..ids.height)
        .flat_map(|y| (0..ids.width).map(move |x| (x, y)))
        .filter(|&(x, y)| ids.at(x, y).is_some_and(|(hit, _)| hit == entity))
        .count()
}

/// The pane renderer (lavapipe) draws a `GltfCollisionNode` only when the overlay is on: by
/// default the hull's node is spawned and marked but reaches neither the shaded frame's mesh
/// list nor the id buffer; with `show_collision` it does, and the drawn body is unchanged.
#[test]
fn the_pane_renderer_skips_marked_collision_nodes_unless_the_overlay_is_on() {
    use regia_editor::render::{PaneRequest, render_pane};
    use regia_editor::viewport::EditorCamera;
    use regia_editor::views::ViewKind;

    let device = match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    };
    let path = write_fixture();
    // Looking down -Z at the XY plane the fixture lies in: the 2 m hull quad fills the middle
    // of the frame, the 1 m body triangle sits on its upper half.
    let request = PaneRequest {
        pane: 0,
        kind: ViewKind::Perspective,
        camera: EditorCamera {
            target: regia_core::math::Vec3::ZERO,
            distance: 4.0,
            yaw: 0.0,
            pitch: 0.0,
            ..EditorCamera::default()
        },
        width: 160,
        height: 120,
        ids: true,
        warm_frames: 0,
        debug_view: regia_render::DebugViewMode::Lit,
        reference: None,
    };
    let mut drawn = Vec::new();
    for show_collision in [false, true] {
        let mut app = new_world();
        app.world_mut().insert_resource(request.camera.clone());
        app.world_mut().insert_resource(device.clone());
        let world = app.world_mut();
        let opts = GltfSpawnOptions {
            show_collision,
            ..GltfSpawnOptions::default()
        };
        let spawned = spawn_gltf_hierarchy(world, &path, &opts).expect("spawn");
        let hull = spawned.node("collision_hull_0").expect("collision node").entity;
        let body = spawned.entity("Hull").expect("Hull");
        assert!(
            world.get::<GltfCollisionNode>(hull).is_some(),
            "marked either way"
        );
        let frame = render_pane(&device, world, &request).expect("pane");
        drawn.push((
            frame.info.meshes,
            id_pixels_of(&frame, body),
            id_pixels_of(&frame, hull),
        ));
    }
    let (off, on) = (drawn[0], drawn[1]);
    assert_eq!(off.0, 1, "overlay off: only the body is drawn");
    assert!(off.1 > 0, "the body is in view");
    assert_eq!(off.2, 0, "overlay off: no pixel of the hull");
    assert_eq!(on.0, 2, "overlay on: the hull is drawn too");
    assert!(
        on.2 > off.1,
        "overlay on: the 2 m hull covers more than the body did: {on:?}"
    );
    // The body sits in the hull's plane, so where they overlap the depth test may give the
    // pixel to either: the body never gains pixels from the overlay.
    assert!(on.1 <= off.1, "{off:?} {on:?}");
}
