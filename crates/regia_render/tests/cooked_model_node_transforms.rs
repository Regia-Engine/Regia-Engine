// SPDX-License-Identifier: MPL-2.0
//! The cooked model's node table (cooked model version 2) through the real glTF cook and the
//! runtime loader: a nested, rotated, scaled and mirrored hierarchy keeps each node's local and
//! world transform and its parent, `world == parent.world * local` holds, and
//! [`CookedModelLodsOptions::node_local`] gives back the authored, node-local vertices.

use regia_asset::{AssetId, AssetServer, AssetServerSettings, AssetTypeTag, CookedHeader};
use regia_asset_pipeline::{Forward, TextureCookQuality, import_gltf_path};
use regia_core::glam::{Mat4, Quat, Vec3, Vec4};
use regia_render::cooked_model::{
    CookedModelLods, CookedModelLodsOptions, CookedVertexSpace, load_cooked_models_all_lods_with,
};
use regia_test_utils::TempDir;
use serde_json::json;

/// The quad every mesh node draws, in its own node space: position, UV (glTF V runs down).
const QUAD: [([f32; 3], [f32; 2]); 4] = [
    ([-0.5, -0.5, 0.0], [0.0, 1.0]),
    ([0.5, -0.5, 0.0], [1.0, 1.0]),
    ([0.5, 0.5, 0.0], [1.0, 0.0]),
    ([-0.5, 0.5, 0.0], [0.0, 0.0]),
];

/// The `.meta` import scale, folded into each scene root's cooked `local`.
const IMPORT_SCALE: f32 = 0.5;

fn trs(t: [f32; 3], axis: Vec3, degrees: f32, s: [f32; 3]) -> Mat4 {
    Mat4::from_scale_rotation_translation(
        Vec3::from(s),
        Quat::from_axis_angle(axis.normalize(), degrees.to_radians()),
        Vec3::from(t),
    )
}

fn quat_json(axis: Vec3, degrees: f32) -> serde_json::Value {
    let q = Quat::from_axis_angle(axis.normalize(), degrees.to_radians());
    json!([q.x, q.y, q.z, q.w])
}

/// The authored local transforms, by node index (see [`project`]).
fn authored_locals() -> [Mat4; 6] {
    [
        trs([1.0, 0.0, 2.0], Vec3::Y, 30.0, [2.0, 2.0, 2.0]),
        trs([0.0, 1.0, 0.0], Vec3::X, 40.0, [1.0, 0.5, 1.5]),
        trs([0.0, 0.0, 1.0], Vec3::Z, 60.0, [0.5, 0.75, 0.5]),
        hatch_pivot(),
        Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0)),
        Mat4::IDENTITY,
    ]
}

fn hatch_pivot() -> Mat4 {
    Mat4::from_translation(Vec3::new(0.0, 0.25, -0.75)) * Mat4::from_rotation_x(-90f32.to_radians())
}

/// The matrix the importer puts above every scene root: `Forward::Convert`'s half turn about Y
/// times the import scale.
fn root_matrix() -> Mat4 {
    Mat4::from_rotation_y(std::f32::consts::PI) * Mat4::from_scale(Vec3::splat(IMPORT_SCALE))
}

/// A cooked project whose glTF nests `Chassis > Turret > Barrel` (translated, rotated and
/// non-uniformly scaled at every level), a mesh-less `HatchPivot` (given as a `matrix`) with a
/// mirrored `Hatch` below it, and an identity root `Reference`; every mesh node draws [`QUAD`].
fn project() -> (TempDir, AssetId) {
    let root = TempDir::new("model-node-transforms");
    let id = AssetId::new_random();
    let mut bytes = Vec::new();
    for (p, _) in QUAD {
        p.iter().for_each(|v| bytes.extend_from_slice(&v.to_le_bytes()));
    }
    for _ in QUAD {
        [0f32, 0.0, 1.0]
            .iter()
            .for_each(|v| bytes.extend_from_slice(&v.to_le_bytes()));
    }
    for (_, uv) in QUAD {
        uv.iter().for_each(|v| bytes.extend_from_slice(&v.to_le_bytes()));
    }
    for i in [0u32, 1, 2, 0, 2, 3] {
        bytes.extend_from_slice(&i.to_le_bytes());
    }
    std::fs::write(root.join("rig.bin"), &bytes).expect("buffer");
    let source = json!({
        "asset": {"version": "2.0"},
        "buffers": [{"uri": "rig.bin", "byteLength": bytes.len()}],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": 48},
            {"buffer": 0, "byteOffset": 48, "byteLength": 48},
            {"buffer": 0, "byteOffset": 96, "byteLength": 32},
            {"buffer": 0, "byteOffset": 128, "byteLength": 24}
        ],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3",
             "min": [-0.5, -0.5, 0.0], "max": [0.5, 0.5, 0.0]},
            {"bufferView": 1, "componentType": 5126, "count": 4, "type": "VEC3"},
            {"bufferView": 2, "componentType": 5126, "count": 4, "type": "VEC2"},
            {"bufferView": 3, "componentType": 5125, "count": 6, "type": "SCALAR"}
        ],
        "meshes": [{"name": "Quad", "primitives": [
            {"attributes": {"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}, "indices": 3}
        ]}],
        "nodes": [
            {"name": "Chassis", "children": [1, 3], "translation": [1.0, 0.0, 2.0],
             "rotation": quat_json(Vec3::Y, 30.0), "scale": [2.0, 2.0, 2.0]},
            {"name": "Turret", "children": [2], "translation": [0.0, 1.0, 0.0],
             "rotation": quat_json(Vec3::X, 40.0), "scale": [1.0, 0.5, 1.5]},
            {"name": "Barrel", "mesh": 0, "translation": [0.0, 0.0, 1.0],
             "rotation": quat_json(Vec3::Z, 60.0), "scale": [0.5, 0.75, 0.5]},
            {"name": "HatchPivot", "children": [4], "matrix": hatch_pivot().to_cols_array()},
            {"name": "Hatch", "mesh": 0, "scale": [-1.0, 1.0, 1.0]},
            {"name": "Reference", "mesh": 0}
        ],
        "scenes": [{"nodes": [0, 5]}], "scene": 0
    });
    let path = root.join("rig.gltf");
    std::fs::write(&path, serde_json::to_vec(&source).expect("json")).expect("gltf");
    let settings = format!("(scale: {IMPORT_SCALE})");
    let cooked = import_gltf_path(
        &path,
        id,
        Forward::Convert,
        "linux",
        Some(settings.as_str()),
        TextureCookQuality::High,
    )
    .expect("cook glTF");
    let cache = regia_asset::cooked_cache_dir(&root, &regia_asset::current_platform());
    std::fs::create_dir_all(&cache).expect("cache");
    for sub in cooked.sub_assets {
        let tag = match sub.type_path.as_str() {
            "regia_asset::CookedMesh" => AssetTypeTag::mesh(),
            "regia_asset::CookedModel" => AssetTypeTag::model(),
            _ => continue,
        };
        let header = CookedHeader {
            format_version: regia_asset::COOKED_FORMAT_VERSION,
            type_tag: tag.0,
            asset_id: sub.id,
            importer_version: 1,
            dependencies: sub.dependencies,
            payload_len: sub.payload.len() as u64,
        };
        let file = regia_asset::encode_cooked_file(&header, &sub.payload).expect("wrap");
        std::fs::write(cache.join(regia_asset::cooked_file_name(sub.id)), file).expect("write");
    }
    // The runtime reads only the cache.
    std::fs::remove_file(path).expect("remove glTF");
    std::fs::remove_file(root.join("rig.bin")).expect("remove buffer");
    (root, id)
}

fn load(root: &std::path::Path, id: AssetId, node_local: bool) -> CookedModelLods {
    let mut server = AssetServer::open(AssetServerSettings {
        project_root: root.to_path_buf(),
        platform: regia_asset::current_platform(),
        content_dir: None,
    })
    .expect("server");
    let options = CookedModelLodsOptions {
        node_local,
        ..CookedModelLodsOptions::default()
    };
    let mut models = load_cooked_models_all_lods_with(&mut server, &[id], options).expect("load");
    assert_eq!(models.len(), 1);
    models.remove(0)
}

fn assert_mat_near(got: Mat4, want: Mat4, what: &str) {
    let scale = want.to_cols_array().iter().fold(1.0f32, |m, v| m.max(v.abs()));
    let worst = (got - want)
        .to_cols_array()
        .iter()
        .fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(
        worst <= 1e-5 * scale,
        "{what}: off by {worst}\n got  {got:?}\n want {want:?}"
    );
}

fn assert_vec_near(got: Vec3, want: Vec3, tolerance: f32, what: &str) {
    assert!(
        (got - want).length() <= tolerance,
        "{what}: got {got:?}, want {want:?}"
    );
}

/// The [`QUAD`] corner whose UV is `uv` (the cook may reorder vertices).
fn corner(uv: [f32; 2]) -> Vec3 {
    let (p, _) = QUAD
        .iter()
        .min_by(|a, b| {
            let d = |c: [f32; 2]| (c[0] - uv[0]).abs() + (c[1] - uv[1]).abs();
            d(a.1).total_cmp(&d(b.1))
        })
        .expect("corner");
    Vec3::from(*p)
}

#[test]
fn nested_rotated_scaled_node_worlds_round_trip_through_cook_and_loader() {
    let (root, id) = project();
    let model = load(&root, id, false);

    let names: Vec<&str> = model.nodes.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(
        names,
        ["Chassis", "Turret", "Barrel", "HatchPivot", "Hatch", "Reference"],
        "every node, mesh-less pivots included, parents first"
    );
    let parents: Vec<Option<usize>> = model.nodes.iter().map(|n| n.parent).collect();
    assert_eq!(parents, [None, Some(0), Some(1), Some(0), Some(3), None]);

    // The cooked locals are the authored ones (a root's takes the axis turn and import scale),
    // and the worlds compose them independently of the cook.
    let authored = authored_locals();
    let mut want_worlds = [Mat4::IDENTITY; 6];
    for (i, node) in model.nodes.iter().enumerate() {
        let want_local = match node.parent {
            None => root_matrix() * authored[i],
            Some(_) => authored[i],
        };
        assert_mat_near(node.local, want_local, &format!("{} local", node.name));
        want_worlds[i] = match node.parent {
            None => want_local,
            Some(p) => want_worlds[p] * want_local,
        };
        assert_mat_near(node.world, want_worlds[i], &format!("{} world", node.name));
        // The round trip a consumer relies on: parent world times local is the world.
        let composed = node
            .parent
            .map_or(node.local, |p| model.nodes[p].world * node.local);
        assert_mat_near(
            composed,
            node.world,
            &format!("{} parent.world * local", node.name),
        );
    }

    // Parts carry their node's transforms and parent; without the opt-in the vertices are still
    // model space, the node's world baked in.
    let part_nodes: Vec<&str> = model.parts.iter().map(|p| p.node.as_str()).collect();
    assert_eq!(part_nodes, ["Barrel", "Hatch", "Reference"]);
    for part in &model.parts {
        let n = part.node_index.expect("a v2 model names each part's node");
        let node = &model.nodes[n];
        assert_eq!(node.name, part.node);
        assert_eq!(
            (part.local, part.world, part.parent),
            (node.local, node.world, node.parent)
        );
        assert_eq!(part.vertex_space, CookedVertexSpace::Model);
        assert_eq!(part.vertices.len(), 4);
        for v in &part.vertices {
            let want = node.world.transform_point3(corner(v.uv));
            assert_vec_near(
                Vec3::from(v.position),
                want,
                2e-3,
                &format!("{} baked vertex", part.node),
            );
        }
    }
    assert_eq!(model.parts[0].parent, Some(1), "Barrel's parent is Turret");
    assert_eq!(model.parts[2].parent, None, "Reference is a scene root");
}

#[test]
fn node_local_load_gives_back_the_authored_vertices() {
    let (root, id) = project();
    let baked = load(&root, id, false);
    let local = load(&root, id, true);
    assert_eq!(
        local.nodes, baked.nodes,
        "the option changes vertices, not the graph"
    );
    // The identity root's node space is the authored space; its MikkTSpace tangent frame is the
    // reference for the nested ones.
    let reference = &local.parts[2];
    assert_eq!(reference.node, "Reference");
    for (part, model_part) in local.parts.iter().zip(&baked.parts) {
        assert_eq!(part.vertex_space, CookedVertexSpace::Node, "{}", part.node);
        assert_eq!((part.world, part.local), (model_part.world, model_part.local));
        assert_eq!(part.indices, model_part.indices);
        for (v, m) in part.vertices.iter().zip(&model_part.vertices) {
            // Vertices stay node-local: the authored quad, whatever the nesting above it.
            assert_vec_near(
                Vec3::from(v.position),
                corner(v.uv),
                2e-3,
                &format!("{} position", part.node),
            );
            assert_vec_near(
                Vec3::from(v.normal),
                Vec3::Z,
                2e-3,
                &format!("{} normal", part.node),
            );
            let r = reference
                .vertices
                .iter()
                .find(|r| r.uv == v.uv)
                .expect("reference corner");
            let t = Vec4::from(v.tangent);
            assert_vec_near(
                t.truncate(),
                Vec4::from(r.tangent).truncate(),
                2e-3,
                &format!("{} tangent", part.node),
            );
            assert_eq!(t.w, r.tangent[3], "{} handedness (Hatch is mirrored)", part.node);
            // And the world puts them back where the model-space load has them.
            assert_vec_near(
                part.world.transform_point3(Vec3::from(v.position)),
                Vec3::from(m.position),
                2e-3,
                &format!("{} world * node-local", part.node),
            );
        }
    }
    let hatch = &local.parts[1];
    assert!(hatch.world.determinant() < 0.0, "the Hatch fixture mirrors");
}
