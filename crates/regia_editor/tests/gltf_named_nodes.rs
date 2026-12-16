// SPDX-License-Identifier: MPL-2.0
//! The per-node glTF view ([`load_gltf_model_nodes`]): every node of the default scene keeps its
//! source identity (glTF node index, index path from the scene root, parent, local and world
//! transforms) and its own baked geometry, one part per material, with materials shared across
//! nodes. No `World` is needed. Synthetic GLBs cover two nodes sharing one material, unnamed and
//! duplicate names, nested and mirroring transforms, multi-primitive meshes, sockets and empty
//! nodes, LOD children left out by the filter and the collision-layer option; the assembled view
//! must equal the merged loader's output, and hostile URIs and non-tree hierarchies are refused
//! the way the merged loader refuses them.

use std::path::PathBuf;
use std::sync::Arc;

use regia_core::math::{Mat4, Vec3};
use regia_editor::mesh_source::{
    GltfLoadOptions, LoadedModel, ModelNodeKind, load_gltf_model_nodes, load_gltf_model_with_options,
};
use regia_render::CpuMaterial;
use serde_json::json;

fn f32s(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// Accessor 0: one triangle at z = 0. Accessor 1: one triangle at z = 1. Accessor 2: a quad (two
/// triangles) at z = 0.
///
/// Mesh 0: accessor 0, `Paint`. Mesh 1: accessor 0 `Paint` + accessor 2 `Trim`. Mesh 2: accessor
/// 2, no material. Mesh 3: accessor 1, `Paint`.
fn glb(nodes: serde_json::Value, roots: serde_json::Value) -> Vec<u8> {
    let tri: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    let tri_z1: [f32; 9] = [0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 1.0, 1.0];
    let quad: [f32; 18] = [
        -1.0, -1.0, 0.0, 1.0, -1.0, 0.0, 1.0, 1.0, 0.0, -1.0, -1.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0,
    ];
    let mut bin = Vec::new();
    bin.extend(f32s(&tri));
    bin.extend(f32s(&tri_z1));
    bin.extend(f32s(&quad));
    let json = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": roots }],
        "nodes": nodes,
        "materials": [
            { "name": "Paint", "pbrMetallicRoughness": { "baseColorFactor": [1.0, 0.0, 0.0, 1.0] } },
            { "name": "Trim", "pbrMetallicRoughness": { "baseColorFactor": [0.0, 0.0, 1.0, 1.0] } }
        ],
        "meshes": [
            { "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }] },
            { "primitives": [
                { "attributes": { "POSITION": 0 }, "material": 0 },
                { "attributes": { "POSITION": 2 }, "material": 1 }
            ] },
            { "primitives": [{ "attributes": { "POSITION": 2 } }] },
            { "primitives": [{ "attributes": { "POSITION": 1 }, "material": 0 }] }
        ],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": 36 },
            { "buffer": 0, "byteOffset": 36, "byteLength": 36 },
            { "buffer": 0, "byteOffset": 72, "byteLength": 72 }
        ],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0] },
            { "bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0.0, 0.0, 1.0], "max": [1.0, 1.0, 1.0] },
            { "bufferView": 2, "componentType": 5126, "count": 6, "type": "VEC3", "min": [-1.0, -1.0, 0.0], "max": [1.0, 1.0, 0.0] }
        ]
    });
    pack_glb(&json, bin)
}

fn pack_glb(json: &serde_json::Value, mut bin: Vec<u8>) -> Vec<u8> {
    let mut json_bytes = serde_json::to_vec(json).expect("fixture json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend(b"glTF");
    out.extend(2u32.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend((json_bytes.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(&json_bytes);
    out.extend((bin.len() as u32).to_le_bytes());
    out.extend(b"BIN\0");
    out.extend(&bin);
    out
}

/// ```text
/// Root (+10 x) ─ Wheel (+1 x, mesh 0)
///              ├ Wheel (-1 x, mirrored x, mesh 0)
///              └ <unnamed> (+2 y, mesh 1) ─ socket_muzzle (+5 z)
/// Body_LOD0 (mesh 2) ─ Body_LOD1 (mesh 0) ─ Antenna (+3 y, mesh 3)
///                    ├ collision_body (mesh 2)
///                    └ Pivot (empty)
/// ```
fn vehicle_glb() -> Vec<u8> {
    glb(
        json!([
            { "name": "Root", "translation": [10.0, 0.0, 0.0], "children": [1, 2, 3] },
            { "name": "Wheel", "mesh": 0, "translation": [1.0, 0.0, 0.0] },
            { "name": "Wheel", "mesh": 0, "translation": [-1.0, 0.0, 0.0], "scale": [-1.0, 1.0, 1.0] },
            { "mesh": 1, "translation": [0.0, 2.0, 0.0], "children": [4] },
            { "name": "socket_muzzle", "translation": [0.0, 0.0, 5.0] },
            { "name": "Body_LOD0", "mesh": 2, "children": [6, 7, 8] },
            { "name": "Body_LOD1", "mesh": 0, "children": [9] },
            { "name": "collision_body", "mesh": 2 },
            { "name": "Pivot" },
            { "name": "Antenna", "mesh": 3, "translation": [0.0, 3.0, 0.0] }
        ]),
        json!([0, 5]),
    )
}

fn write_asset(name: &str, bytes: &[u8]) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir("gltf-named-nodes");
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, bytes).expect("write fixture");
    std::fs::rename(&tmp, &path).expect("rename fixture");
    path
}

fn default_material() -> Arc<CpuMaterial> {
    Arc::new(CpuMaterial::default())
}

fn lod0_only(name: &str) -> bool {
    regia_asset_pipeline::parse_lod_name(name).is_none_or(|(_, level)| level == 0)
}

fn positions(part: &regia_editor::mesh_source::ModelPart) -> Vec<[f32; 3]> {
    part.mesh.vertices.iter().map(|v| v.position).collect()
}

fn close(a: Vec3, b: Vec3) -> bool {
    (a - b).abs().max_element() < 1e-5
}

/// Vertex-for-vertex equality of two models: positions, normals, uvs, tangents, colors, indices,
/// material names and bounds.
fn assert_same_model(assembled: &LoadedModel, merged: &LoadedModel) {
    for (label, a, b) in [
        ("parts", &assembled.parts, &merged.parts),
        (
            "collision_parts",
            &assembled.collision_parts,
            &merged.collision_parts,
        ),
    ] {
        assert_eq!(a.len(), b.len(), "{label} count");
        for (pa, pb) in a.iter().zip(b) {
            assert_eq!(pa.material_name, pb.material_name, "{label} material name");
            assert_eq!(
                pa.mesh.indices, pb.mesh.indices,
                "{label} {} indices",
                pa.material_name
            );
            assert_eq!(pa.mesh.vertices.len(), pb.mesh.vertices.len());
            for (va, vb) in pa.mesh.vertices.iter().zip(&pb.mesh.vertices) {
                assert_eq!(va.position, vb.position);
                assert_eq!(va.normal, vb.normal);
                assert_eq!(va.uv, vb.uv);
                assert_eq!(va.tangent, vb.tangent);
                assert_eq!(va.color, vb.color);
            }
        }
    }
    assert_eq!(assembled.aabb_min, merged.aabb_min);
    assert_eq!(assembled.aabb_max, merged.aabb_max);
    assert_eq!(assembled.triangles(), merged.triangles());
    assert_eq!(assembled.vertices(), merged.vertices());
}

#[test]
fn two_named_nodes_sharing_one_material_keep_two_identities_and_their_own_geometry() {
    let path = write_asset(
        "pair.glb",
        &glb(
            json!([
                { "name": "Left", "mesh": 0, "translation": [-2.0, 0.0, 0.0] },
                { "name": "Right", "mesh": 0, "translation": [2.0, 0.0, 0.0] }
            ]),
            json!([0, 1]),
        ),
    );
    let material = default_material();
    let view = load_gltf_model_nodes(&path, &material, &|_| true, GltfLoadOptions::default()).expect("load");
    assert_eq!(view.nodes.len(), 2);
    let left = view.node(0).expect("node 0");
    let right = view.node(1).expect("node 1");
    assert_eq!(left.name.as_deref(), Some("Left"));
    assert_eq!(right.name.as_deref(), Some("Right"));
    assert_eq!(left.kind, ModelNodeKind::Mesh);
    assert_eq!(left.mesh, Some(0));
    assert_eq!(right.mesh, Some(0));
    assert_eq!((left.parts.len(), right.parts.len()), (1, 1));
    assert_eq!(left.triangles(), 1);
    assert_eq!(right.triangles(), 1);
    assert_eq!(left.parts[0].material_index, Some(0));
    assert_eq!(left.parts[0].part.material_name, "Paint");
    assert_eq!(
        positions(&left.parts[0].part),
        vec![[-2.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [-2.0, 1.0, 0.0]]
    );
    assert_eq!(
        positions(&right.parts[0].part),
        vec![[2.0, 0.0, 0.0], [3.0, 0.0, 0.0], [2.0, 1.0, 0.0]]
    );
    // One material payload, shared by both nodes and by the assembled model.
    assert!(Arc::ptr_eq(
        &left.parts[0].part.material,
        &right.parts[0].part.material
    ));
    let (min, max) = left.aabb.expect("left bounds");
    assert!(close(min, Vec3::new(-2.0, 0.0, 0.0)) && close(max, Vec3::new(-1.0, 1.0, 0.0)));
    assert!(close(view.aabb_min, Vec3::new(-2.0, 0.0, 0.0)));
    assert!(close(view.aabb_max, Vec3::new(3.0, 1.0, 0.0)));

    let assembled = view.assemble();
    assert_eq!(assembled.parts.len(), 1, "one material, one merged part");
    assert!(Arc::ptr_eq(
        &assembled.parts[0].material,
        &left.parts[0].part.material
    ));
    let merged = load_gltf_model_with_options(&path, &material, &|_| true, GltfLoadOptions::default())
        .expect("merged");
    assert_same_model(&assembled, &merged);
}

#[test]
fn unnamed_and_duplicate_names_are_keyed_by_index_and_index_path() {
    let path = write_asset("vehicle.glb", &vehicle_glb());
    let view = load_gltf_model_nodes(&path, &default_material(), &|_| true, GltfLoadOptions::default())
        .expect("load");
    assert_eq!(view.nodes.len(), 10, "every scene node is listed");
    assert_eq!(view.roots, vec![0, 5]);

    let wheels: Vec<_> = view.nodes_named("Wheel").collect();
    assert_eq!(wheels.len(), 2, "a duplicate name is two nodes");
    let mut indices: Vec<usize> = wheels.iter().map(|n| n.index).collect();
    indices.sort_unstable();
    assert_eq!(indices, vec![1, 2]);
    assert_eq!(view.node(1).expect("wheel 1").index_path, vec![0, 1]);
    assert_eq!(view.node(2).expect("wheel 2").index_path, vec![0, 2]);
    assert_eq!(view.node(1).expect("wheel 1").name_path, "Root/Wheel");
    assert_eq!(view.node(2).expect("wheel 2").name_path, "Root/Wheel");

    let unnamed = view.node(3).expect("unnamed");
    assert_eq!(unnamed.name, None);
    assert_eq!(unnamed.display_name, "node_3");
    assert_eq!(unnamed.parent, Some(0));
    assert_eq!(unnamed.children, vec![4]);
    assert_eq!(unnamed.index_path, vec![0, 3]);
    assert_eq!(view.node(0).expect("root").children, vec![1, 2, 3]);
    assert_eq!(view.node(0).expect("root").parent, None);
    assert_eq!(view.node(9).expect("antenna").index_path, vec![5, 6, 9]);
    assert_eq!(
        view.node(9).expect("antenna").name_path,
        "Body_LOD0/Body_LOD1/Antenna"
    );
    assert!(view.node(10).is_none());
    // The index list is unique even though names are not.
    let mut seen: Vec<usize> = view.nodes.iter().map(|n| n.index).collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), view.nodes.len());
}

#[test]
fn nested_transforms_bake_parent_then_child() {
    let path = write_asset("vehicle.glb", &vehicle_glb());
    let view = load_gltf_model_nodes(&path, &default_material(), &|_| true, GltfLoadOptions::default())
        .expect("load");
    let unnamed = view.node(3).expect("unnamed");
    assert_eq!(unnamed.local, Mat4::from_translation(Vec3::new(0.0, 2.0, 0.0)));
    assert_eq!(unnamed.world, Mat4::from_translation(Vec3::new(10.0, 2.0, 0.0)));
    // Its Paint triangle sits at Root + node offsets.
    let paint = unnamed
        .parts
        .iter()
        .find(|p| p.material_index == Some(0))
        .expect("paint part");
    assert_eq!(
        positions(&paint.part),
        vec![[10.0, 2.0, 0.0], [11.0, 2.0, 0.0], [10.0, 3.0, 0.0]]
    );
    let socket = view.node(4).expect("socket");
    assert!(close(
        socket.world.transform_point3(Vec3::ZERO),
        Vec3::new(10.0, 2.0, 5.0)
    ));
    // A child of a node the filter skips still composes its parent's transform.
    let antenna = view.node(9).expect("antenna");
    assert!(close(
        antenna.world.transform_point3(Vec3::ZERO),
        Vec3::new(0.0, 3.0, 0.0)
    ));
    assert_eq!(antenna.depth(), 2);
}

#[test]
fn a_mirroring_transform_flips_the_winding_back() {
    let path = write_asset("vehicle.glb", &vehicle_glb());
    let view = load_gltf_model_nodes(&path, &default_material(), &|_| true, GltfLoadOptions::default())
        .expect("load");
    let plain = &view.node(1).expect("wheel 1").parts[0].part;
    let mirrored = &view.node(2).expect("wheel 2").parts[0].part;
    assert_eq!(plain.mesh.indices, vec![0, 1, 2]);
    assert_eq!(
        mirrored.mesh.indices,
        vec![0, 2, 1],
        "negative determinant swaps the winding"
    );
    assert_eq!(
        positions(mirrored),
        vec![[9.0, 0.0, 0.0], [8.0, 0.0, 0.0], [9.0, 1.0, 0.0]]
    );
    // Both still face +z once the winding is restored.
    for part in [plain, mirrored] {
        for v in &part.mesh.vertices {
            assert!(close(Vec3::from_array(v.normal), Vec3::Z), "{:?}", v.normal);
        }
    }
}

#[test]
fn a_multi_primitive_mesh_gives_one_part_per_material() {
    let path = write_asset("vehicle.glb", &vehicle_glb());
    let view = load_gltf_model_nodes(&path, &default_material(), &|_| true, GltfLoadOptions::default())
        .expect("load");
    let unnamed = view.node(3).expect("unnamed");
    let summary: Vec<(Option<usize>, &str, usize)> = unnamed
        .parts
        .iter()
        .map(|p| {
            (
                p.material_index,
                p.part.material_name.as_str(),
                p.part.mesh.indices.len() / 3,
            )
        })
        .collect();
    assert_eq!(summary, vec![(Some(0), "Paint", 1), (Some(1), "Trim", 2)]);
    assert_eq!(unnamed.triangles(), 3);
    assert_eq!(unnamed.vertices(), 9);
    // The no-material primitive of Body_LOD0 takes the default material.
    let body = view.node(5).expect("body");
    assert_eq!(body.parts.len(), 1);
    assert_eq!(body.parts[0].material_index, None);
    assert_eq!(body.parts[0].part.material_name, "default");
    // Paint is one payload across every node that uses it.
    let wheel_paint = &view.node(1).expect("wheel").parts[0].part.material;
    let unnamed_paint = &unnamed.parts[0].part.material;
    assert!(Arc::ptr_eq(wheel_paint, unnamed_paint));
}

#[test]
fn sockets_and_empty_transform_nodes_are_kept_without_geometry() {
    let path = write_asset("vehicle.glb", &vehicle_glb());
    let view = load_gltf_model_nodes(&path, &default_material(), &|_| true, GltfLoadOptions::default())
        .expect("load");
    let sockets: Vec<_> = view.sockets().collect();
    assert_eq!(sockets.len(), 1);
    assert_eq!(sockets[0].index, 4);
    assert_eq!(sockets[0].kind, ModelNodeKind::Socket);
    assert!(sockets[0].parts.is_empty());
    assert_eq!(sockets[0].aabb, None);
    for empty in [0, 8] {
        let node = view.node(empty).expect("empty node");
        assert_eq!(node.kind, ModelNodeKind::Empty, "{}", node.display_name);
        assert_eq!(node.mesh, None);
        assert!(!node.filtered);
        assert!(node.parts.is_empty());
        assert_eq!(node.aabb, None);
    }
}

#[test]
fn lod_children_left_out_by_the_filter_keep_their_identity() {
    let path = write_asset("vehicle.glb", &vehicle_glb());
    let material = default_material();
    let view = load_gltf_model_nodes(&path, &material, &lod0_only, GltfLoadOptions::default()).expect("load");
    let lod1 = view.node(6).expect("lod1");
    assert_eq!(lod1.kind, ModelNodeKind::Mesh);
    assert_eq!(lod1.mesh, Some(0));
    assert!(lod1.filtered, "the filter left its mesh out");
    assert!(lod1.parts.is_empty());
    assert_eq!(lod1.aabb, None);
    // Its child passes the filter and keeps its geometry.
    let antenna = view.node(9).expect("antenna");
    assert!(!antenna.filtered);
    assert_eq!(antenna.triangles(), 1);
    assert_eq!(
        positions(&antenna.parts[0].part),
        vec![[0.0, 3.0, 1.0], [1.0, 3.0, 1.0], [0.0, 4.0, 1.0]]
    );
    let merged = load_gltf_model_with_options(&path, &material, &lod0_only, GltfLoadOptions::default())
        .expect("merged");
    assert_same_model(&view.assemble(), &merged);
    // Without the filter, LOD1 draws too.
    let all = load_gltf_model_nodes(&path, &material, &|_| true, GltfLoadOptions::default()).expect("load");
    assert_eq!(all.node(6).expect("lod1").triangles(), 1);
    assert!(all.triangles() > view.triangles());
}

#[test]
fn collision_nodes_follow_the_collision_layer_option() {
    let path = write_asset("vehicle.glb", &vehicle_glb());
    let material = default_material();
    let dropped =
        load_gltf_model_nodes(&path, &material, &|_| true, GltfLoadOptions::default()).expect("load");
    let hull = dropped.node(7).expect("collision node");
    assert_eq!(hull.kind, ModelNodeKind::Collision);
    assert!(hull.filtered, "collision meshes are dropped by default");
    assert!(hull.parts.is_empty());
    assert!(dropped.assemble().collision_parts.is_empty());

    let options = GltfLoadOptions {
        keep_collision_nodes: true,
    };
    let kept = load_gltf_model_nodes(&path, &material, &|_| true, options).expect("load");
    let hull = kept.node(7).expect("collision node");
    assert!(!hull.filtered);
    assert_eq!(hull.triangles(), 2);
    assert_eq!(hull.parts[0].part.material_name, "collision");
    assert!(Arc::ptr_eq(&hull.parts[0].part.material, &material));
    // A filter that rejects every name still cannot drop a kept collision mesh.
    let filtered = load_gltf_model_nodes(&path, &material, &|_| false, options).expect("load");
    assert_eq!(filtered.node(7).expect("collision").triangles(), 2);
    assert_eq!(filtered.node(5).expect("body").triangles(), 0);
    let assembled = filtered.assemble();
    assert!(assembled.parts.is_empty());
    assert_eq!(assembled.collision_parts.len(), 1);
    let merged = load_gltf_model_with_options(&path, &material, &|_| false, options).expect("merged");
    assert_same_model(&assembled, &merged);
    // With nothing visible, the view's bounds enclose the collision layer, as the merged loader's do.
    assert_eq!(filtered.aabb_min, merged.aabb_min);
    assert_eq!(filtered.aabb_max, merged.aabb_max);
}

#[test]
fn the_assembled_view_matches_the_merged_loader() {
    let path = write_asset("vehicle.glb", &vehicle_glb());
    let material = default_material();
    let keep_all = |_: &str| true;
    let no_wheels = |name: &str| name != "Wheel";
    let filters: [&dyn Fn(&str) -> bool; 3] = [&keep_all, &lod0_only, &no_wheels];
    for filter in filters {
        for keep_collision_nodes in [false, true] {
            let options = GltfLoadOptions { keep_collision_nodes };
            let view = load_gltf_model_nodes(&path, &material, filter, options).expect("view");
            let merged = load_gltf_model_with_options(&path, &material, filter, options).expect("merged");
            let assembled = view.assemble();
            assert_same_model(&assembled, &merged);
            assert_eq!(view.aabb_min, merged.aabb_min);
            assert_eq!(view.aabb_max, merged.aabb_max);
            assert_eq!(view.triangles(), merged.triangles());
            // Assembling shares the nodes' material payloads instead of rebuilding them.
            for part in &assembled.parts {
                let node_part = view
                    .nodes
                    .iter()
                    .flat_map(|n| &n.parts)
                    .find(|p| p.part.material_name == part.material_name)
                    .expect("a node carries this material");
                assert!(Arc::ptr_eq(&node_part.part.material, &part.material));
            }
        }
    }
}

#[test]
fn hostile_uris_and_malformed_hierarchies_are_refused_like_the_merged_loader() {
    let material = default_material();
    let options = GltfLoadOptions::default();
    let mut cases: Vec<(&str, PathBuf)> = Vec::new();

    // A buffer URI that climbs out of the asset folder.
    let dir = regia_test_utils::unique_temp_dir("gltf-named-nodes-hostile");
    let gltf_path = dir.join("hostile.gltf");
    let doc = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "A", "mesh": 0 }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
        "buffers": [{ "byteLength": 36, "uri": "../outside.bin" }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": 36 }],
        "accessors": [{ "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                        "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0] }]
    });
    std::fs::write(&gltf_path, serde_json::to_vec(&doc).expect("json")).expect("write");
    cases.push(("parent-escaping uri", gltf_path));

    // A node with two parents is not a tree (glTF 2.0 § 3.5.3).
    cases.push((
        "two parents",
        write_asset(
            "two-parents.glb",
            &glb(
                json!([
                    { "name": "A", "children": [2] },
                    { "name": "B", "children": [2] },
                    { "name": "C", "mesh": 0 }
                ]),
                json!([0, 1]),
            ),
        ),
    ));
    // A cycle.
    cases.push((
        "cycle",
        write_asset(
            "cycle.glb",
            &glb(
                json!([
                    { "name": "A", "mesh": 0, "children": [1] },
                    { "name": "B", "children": [0] }
                ]),
                json!([0]),
            ),
        ),
    ));
    // Not a glTF at all.
    cases.push(("garbage", write_asset("garbage.glb", b"not a gltf file")));

    for (label, path) in cases {
        let merged = load_gltf_model_with_options(&path, &material, &|_| true, options)
            .expect_err(&format!("{label}: merged loader refuses"));
        let nodes = load_gltf_model_nodes(&path, &material, &|_| true, options)
            .err()
            .unwrap_or_else(|| panic!("{label}: node view refuses"));
        assert_eq!(nodes, merged, "{label}: same error as the merged loader");
    }

    // An empty document is refused with the merged loader's message too.
    let empty = write_asset("empty.glb", &glb(json!([{ "name": "Pivot" }]), json!([0])));
    let merged = load_gltf_model_with_options(&empty, &material, &|_| true, options).expect_err("empty");
    let nodes = load_gltf_model_nodes(&empty, &material, &|_| true, options).expect_err("empty view refused");
    assert_eq!(nodes, merged);
}

#[test]
fn the_agent_method_lists_nodes_with_identity_and_parts() {
    let path = write_asset("agent.glb", &vehicle_glb());
    let (schema, handler) = regia_editor::model_nodes::methods().remove(0);
    assert_eq!(schema.name, "editor.model_nodes");
    assert!(!schema.mutating);
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    regia_editor::mesh_source::register_level_types(app.world_mut());
    let world = app.world_mut();
    let p = path.to_str().expect("utf-8 path");

    let result = handler(world, &json!({ "path": p, "lod": 0, "keep_collision": true })).expect("nodes");
    let nodes = result["nodes"].as_array().expect("nodes array");
    assert_eq!(nodes.len(), 10);
    let wheel = nodes.iter().find(|n| n["index"] == 2).expect("wheel 2");
    assert_eq!(wheel["name"], "Wheel");
    assert_eq!(wheel["index_path"], json!([0, 2]));
    assert_eq!(wheel["parent"], 0);
    assert_eq!(wheel["kind"], "mesh");
    assert_eq!(wheel["mirrored"], true);
    assert_eq!(wheel["parts"][0]["material"], "Paint");
    assert_eq!(wheel["parts"][0]["triangles"], 1);
    assert_eq!(wheel["world"].as_array().expect("matrix").len(), 16);
    assert_eq!(wheel["bounds"]["min"], json!([8.0, 0.0, 0.0]));
    let unnamed = nodes.iter().find(|n| n["index"] == 3).expect("unnamed");
    assert_eq!(unnamed["name"], serde_json::Value::Null);
    assert_eq!(unnamed["display_name"], "node_3");
    let lod1 = nodes.iter().find(|n| n["index"] == 6).expect("lod1");
    assert_eq!(lod1["filtered"], true);
    assert_eq!(lod1["bounds"], serde_json::Value::Null);
    assert_eq!(result["sockets"], json!([4]));
    assert_eq!(result["roots"], json!([0, 5]));
    assert_eq!(result["totals"]["collision_triangles"], 2);
    let merged = load_gltf_model_with_options(
        &path,
        &default_material(),
        &lod0_only,
        GltfLoadOptions {
            keep_collision_nodes: true,
        },
    )
    .expect("merged");
    assert_eq!(result["totals"]["triangles"], merged.triangles());

    // `node` narrows to one subtree.
    let sub = handler(world, &json!({ "path": p, "node": 3 })).expect("subtree");
    let indices: Vec<u64> = sub["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .filter_map(|n| n["index"].as_u64())
        .collect();
    assert_eq!(indices, vec![3, 4]);

    // Bad requests carry a documented reason.
    let reason = |err: regia_agent::protocol::RpcError| {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    assert!(
        handler(world, &json!({}))
            .expect_err("no path")
            .message
            .contains("path")
    );
    let err = handler(world, &json!({ "path": p, "node": 99 })).expect_err("bad node");
    assert_eq!(reason(err).as_deref(), Some("node_not_in_scene"));
    let err = handler(world, &json!({ "path": p, "lod": "high" })).expect_err("bad lod");
    assert!(err.message.contains("lod"));
    let missing = path.with_file_name("missing.glb");
    let missing = missing.to_str().expect("utf-8 path");
    let err = handler(world, &json!({ "path": missing })).expect_err("missing");
    assert_eq!(reason(err).as_deref(), Some("model_load_failed"));
}
