// SPDX-License-Identifier: MPL-2.0
//! The runtime's `spawn_model` and the editor's `spawn_gltf_hierarchy` give one glTF file the same
//! entity tree: names, parents, local transforms, and the parts each node draws. The top-level nodes
//! differ by one half turn about +Y: the cook turns glTF's +Z front to the engine's -Z forward
//! (`docs/formats/gltf-conventions.md`), and the editor's spawn applies no axis conversion.

use std::collections::BTreeMap;
use std::f32::consts::{FRAC_PI_4, PI};

use regia_asset::{AssetServer, AssetServerSettings};
use regia_asset_pipeline::{CookOptions, cook_project, host_platform};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_editor::gltf_hierarchy::{GltfSpawnOptions, spawn_gltf_hierarchy};
use regia_framework::model_spawn::{ModelLoads, ModelSpawnPlugin, ModelStatus, SpawnModelExt};
use regia_render::{MaterialLabel, MeshRenderer};
use regia_scene::prelude::{Name, Transform};
use regia_test_utils::TempDir;
use serde_json::json;

fn f32s(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// `Base ─ Turret (yaw 90°) ─ Barrel (two materials, scale 2) ─ socket_muzzle`, and `Crate` with a
/// mesh and a tilt beside them.
fn turret_glb() -> Vec<u8> {
    let mut bin = f32s(&[-0.4, -0.4, 0.0, 0.4, -0.4, 0.0, 0.0, 0.4, 0.0]);
    bin.extend(f32s(&[-0.4, -0.4, 0.2, 0.4, -0.4, 0.2, 0.0, 0.4, 0.2]));
    let quarter = [FRAC_PI_4.sin(), FRAC_PI_4.cos()];
    let source = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0, 4] }],
        "nodes": [
            { "name": "Base", "children": [1] },
            { "name": "Turret", "translation": [0.0, 1.0, 0.0],
              "rotation": [0.0, quarter[0], 0.0, quarter[1]], "children": [2] },
            { "name": "Barrel", "translation": [0.0, 0.0, 1.0], "scale": [2.0, 2.0, 2.0],
              "mesh": 0, "children": [3] },
            { "name": "socket_muzzle", "translation": [0.0, 0.0, 0.5] },
            { "name": "Crate", "translation": [-2.0, 0.5, 0.0],
              "rotation": [quarter[0], 0.0, 0.0, quarter[1]], "mesh": 1 }
        ],
        "meshes": [
            { "primitives": [
                { "attributes": { "POSITION": 0 }, "material": 0 },
                { "attributes": { "POSITION": 1 }, "material": 1 }
            ] },
            { "primitives": [{ "attributes": { "POSITION": 0 }, "material": 1 }] }
        ],
        "materials": [
            { "name": "RedMetal", "pbrMetallicRoughness": { "baseColorFactor": [0.9, 0.05, 0.05, 1.0] } },
            { "name": "WhitePaint", "pbrMetallicRoughness": { "baseColorFactor": [0.9, 0.9, 0.9, 1.0] } }
        ],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": 36 },
            { "buffer": 0, "byteOffset": 36, "byteLength": 36 }
        ],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
              "min": [-0.4, -0.4, 0.0], "max": [0.4, 0.4, 0.0] },
            { "bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3",
              "min": [-0.4, -0.4, 0.2], "max": [0.4, 0.4, 0.2] }
        ]
    });
    let mut text = serde_json::to_vec(&source).expect("json");
    while !text.len().is_multiple_of(4) {
        text.push(b' ');
    }
    let total = (12 + 8 + text.len() + 8 + bin.len()) as u32;
    let mut out = b"glTF".to_vec();
    out.extend(2u32.to_le_bytes());
    out.extend(total.to_le_bytes());
    out.extend((text.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(text);
    out.extend((bin.len() as u32).to_le_bytes());
    out.extend(b"BIN\0");
    out.extend(bin);
    out
}

/// What one entity of the tree is: its parent's path, its transform, and what it draws.
#[derive(Debug)]
struct Row {
    local: Transform,
    material: Option<String>,
    /// Sorted vertex positions of the part, in the entity's space.
    positions: Vec<[f32; 3]>,
}

/// Every entity under `root` by its path of names (`Base/Turret/Barrel`).
fn tree(world: &World, root: Entity) -> BTreeMap<String, Row> {
    let mut rows = BTreeMap::new();
    let mut open = vec![(root, String::new())];
    while let Some((entity, path)) = open.pop() {
        for child in world.get::<Children>(entity).into_iter().flat_map(|c| c.iter()) {
            let name = world.get::<Name>(child).expect("every node has a name").as_str();
            let path = if path.is_empty() {
                name.to_string()
            } else {
                format!("{path}/{name}")
            };
            let mut positions: Vec<[f32; 3]> = world
                .get::<MeshRenderer>(child)
                .map(|renderer| renderer.mesh.vertices.iter().map(|v| v.position).collect())
                .unwrap_or_default();
            positions.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
            let row = Row {
                local: *world.get::<Transform>(child).expect("a transform"),
                material: world.get::<MaterialLabel>(child).map(|label| label.0.clone()),
                positions,
            };
            assert!(rows.insert(path.clone(), row).is_none(), "two entities at {path}");
            open.push((child, path));
        }
    }
    rows
}

#[test]
fn spawn_model_matches_the_editor_hierarchy() {
    let root_dir = TempDir::new("spawn-model-editor-match");
    std::fs::create_dir_all(root_dir.join("assets")).expect("assets");
    let source = root_dir.join("assets/turret.glb");
    std::fs::write(&source, turret_glb()).expect("glb");
    let report = cook_project(CookOptions::for_host(root_dir.to_path_buf())).expect("cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let server = AssetServer::open(AssetServerSettings {
        project_root: root_dir.to_path_buf(),
        platform: host_platform().to_string(),
        content_dir: None,
    })
    .expect("server");

    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.add_plugins(ModelSpawnPlugin);
    regia_editor::mesh_source::register_level_types(app.world_mut());
    app.insert_resource(server);
    let editor = spawn_gltf_hierarchy(app.world_mut(), &source, &GltfSpawnOptions::default())
        .expect("the editor's spawn")
        .root;
    let runtime = app.world_mut().spawn_model("turret.glb", Transform::IDENTITY);
    app.update();
    while app.world().resource::<ModelLoads>().in_flight() > 0 {
        std::thread::yield_now();
        app.update();
    }
    assert_eq!(app.world().get::<ModelStatus>(runtime), Some(&ModelStatus::Ready));

    let (editor, runtime) = (tree(app.world(), editor), tree(app.world(), runtime));
    let paths = |rows: &BTreeMap<String, Row>| rows.keys().cloned().collect::<Vec<_>>();
    assert_eq!(paths(&runtime), paths(&editor), "names and parents");
    assert!(
        editor.contains_key("Base/Turret/Barrel/socket_muzzle"),
        "{editor:?}"
    );
    assert_eq!(editor.values().filter(|row| !row.positions.is_empty()).count(), 3);
    let turn = Quat::from_rotation_y(PI);
    for (path, want) in &editor {
        let have = &runtime[path];
        let local = if path.contains('/') {
            want.local
        } else {
            Transform {
                translation: turn * want.local.translation,
                rotation: turn * want.local.rotation,
                scale: want.local.scale,
            }
        };
        assert!(
            have.local.translation.distance(local.translation) < 1e-4
                && have.local.rotation.angle_between(local.rotation) < 1e-3
                && have.local.scale.distance(local.scale) < 1e-4,
            "{path}: {:?} is not {local:?}",
            have.local
        );
        assert_eq!(have.material, want.material, "{path}: material");
        assert_eq!(have.positions.len(), want.positions.len(), "{path}: vertices");
        for (&a, &b) in have.positions.iter().zip(&want.positions) {
            assert!(
                Vec3::from(a).distance(Vec3::from(b)) < 1e-3,
                "{path}: vertex {a:?} is not {b:?}"
            );
        }
    }
}
