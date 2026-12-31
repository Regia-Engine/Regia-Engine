// SPDX-License-Identifier: MPL-2.0
//! Authored and generated LODs through the real glTF cook and runtime loader.

use std::collections::BTreeMap;

use regia_asset::{AssetId, AssetServer, AssetServerSettings, AssetSource, AssetTypeTag, CookedHeader};
use regia_asset_pipeline::{
    CookOptions, Forward, TextureCookQuality, cook_project, host_platform, import_gltf_path,
    pack_cooked_directory_with,
};
use regia_render::cooked_model::{
    CookedModelLodsOptions, gpu_mesh_file_from_cooked, load_cooked_models, load_cooked_models_all_lods,
    load_cooked_models_all_lods_with,
};
use regia_test_utils::TempDir;
use serde_json::json;

fn project() -> (TempDir, AssetId) {
    project_with_maps(false, false)
}

fn project_with_maps(textured: bool, generate_each_part: bool) -> (TempDir, AssetId) {
    let root = TempDir::new("all-lods-gltf");
    let id = AssetId::new_random();
    let mut bytes = Vec::new();
    let side = 9u32;
    for y in 0..side {
        for x in 0..side {
            for v in [x as f32, y as f32, 0.0] {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    let vertex_bytes = bytes.len();
    for y in 0..side - 1 {
        for x in 0..side - 1 {
            let a = y * side + x;
            for i in [a, a + 1, a + side, a + 1, a + side + 1, a + side] {
                bytes.extend_from_slice(&i.to_le_bytes());
            }
        }
    }
    let index_bytes = bytes.len() - vertex_bytes;
    std::fs::write(root.join("mesh.bin"), &bytes).expect("buffer");
    let mut source = json!({
        "asset": {"version": "2.0"},
        "buffers": [{"uri": "mesh.bin", "byteLength": bytes.len()}],
        "bufferViews": [
            {"buffer": 0, "byteLength": vertex_bytes},
            {"buffer": 0, "byteOffset": vertex_bytes, "byteLength": index_bytes}
        ],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": side * side,
             "type": "VEC3", "min": [0,0,0], "max": [8,8,0]},
            {"bufferView": 1, "componentType": 5125, "count": index_bytes / 4, "type": "SCALAR"}
        ],
        "materials": [
            {"name": "Near", "pbrMetallicRoughness": {"baseColorFactor": [0.8,0.2,0.1,1],
             "metallicFactor": 0.7, "roughnessFactor": 0.25}, "emissiveFactor": [0.1,0.2,0.3]},
            {"name": "Far", "pbrMetallicRoughness": {"baseColorFactor": [0.1,0.3,0.8,0.5],
             "metallicFactor": 0.2, "roughnessFactor": 0.75}, "alphaMode": "MASK",
             "alphaCutoff": 0.3, "doubleSided": true, "emissiveFactor": [0.3,0.2,0.1]}
        ],
        "meshes": [
            {"primitives": [{"attributes": {"POSITION": 0}, "indices": 1, "material": 0}]},
            {"primitives": [{"attributes": {"POSITION": 0}, "indices": 1, "material": 1}]}
        ],
        "nodes": [{"name": "Hull_LOD0", "mesh": 0}, {"name": "Hull_LOD1", "mesh": 1}],
        "scenes": [{"nodes": [0,1]}], "scene": 0
    });
    if textured {
        source["images"] = json!([{ "uri": "near.png" }, { "uri": "far.png" }]);
        source["textures"] = json!([{ "source": 0 }, { "source": 1 }]);
        for (index, (name, pixel)) in [
            ("near.png", [128, 128, 255, 255]),
            ("far.png", [160, 128, 240, 255]),
        ]
        .into_iter()
        .enumerate()
        {
            let file = std::fs::File::create(root.join(name)).expect("image file");
            let mut encoder = png::Encoder::new(file, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("PNG header");
            writer.write_image_data(&pixel.repeat(4)).expect("PNG pixels");
            writer.finish().expect("PNG end");
            let material = &mut source["materials"][index];
            material["pbrMetallicRoughness"]["baseColorTexture"] = json!({ "index": index });
            material["pbrMetallicRoughness"]["metallicRoughnessTexture"] = json!({ "index": index });
            material["normalTexture"] = json!({ "index": index });
            material["occlusionTexture"] = json!({ "index": index });
            material["emissiveTexture"] = json!({ "index": index });
        }
    }
    if generate_each_part {
        // The importer generates chains only on LOD-zero/non-LOD nodes. Use two
        // non-LOD nodes for the generated-chain fixture; the authored-LOD fixture
        // above stays Hull_LOD0/Hull_LOD1, including its pinned legacy bytes.
        source["nodes"][0]["name"] = json!("HullNear");
        source["nodes"][1]["name"] = json!("HullFar");
    }
    let path = root.join("hull.gltf");
    std::fs::write(&path, serde_json::to_vec(&source).expect("json")).expect("gltf");
    let cooked = import_gltf_path(
        &path,
        id,
        Forward::Keep,
        "linux",
        Some("(generate_lods: Some((count: 3, ratios: [1.0, 0.5, 0.25])))"),
        TextureCookQuality::High,
    )
    .expect("cook glTF");
    let cache = regia_asset::cooked_cache_dir(&root, &regia_asset::current_platform());
    std::fs::create_dir_all(&cache).expect("cache");
    for sub in cooked.sub_assets {
        let tag = match sub.type_path.as_str() {
            "regia_asset::CookedMesh" => AssetTypeTag::mesh(),
            "regia_asset::CookedModel" => AssetTypeTag::model(),
            "regia_asset::CookedStandardMaterial" => AssetTypeTag::standard_material(),
            "regia_asset::CookedImage" => AssetTypeTag::image(),
            "regia_asset::CookedTexture" => AssetTypeTag::texture(),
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
        let file = gpu_mesh_file_from_cooked(&file)
            .expect("offline conversion")
            .unwrap_or(file);
        let dest = cache.join(regia_asset::cooked_file_name(sub.id));
        let tmp = dest.with_extension("tmp");
        std::fs::write(&tmp, file).expect("write");
        std::fs::rename(tmp, dest).expect("publish");
    }
    // Prove runtime loading needs only the cache.
    std::fs::remove_file(path).expect("remove glTF");
    std::fs::remove_file(root.join("mesh.bin")).expect("remove buffer");
    if textured {
        std::fs::remove_file(root.join("near.png")).expect("remove near image");
        std::fs::remove_file(root.join("far.png")).expect("remove far image");
    }
    (root, id)
}

fn server(root: &std::path::Path) -> AssetServer {
    AssetServer::open(AssetServerSettings {
        project_root: root.to_path_buf(),
        platform: regia_asset::current_platform(),
        content_dir: None,
    })
    .expect("server")
}

#[test]
fn authored_lods_retain_distinct_complete_materials() {
    let (root, id) = project();
    let models = load_cooked_models_all_lods(&mut server(&root), &[id]).expect("load");
    let model = &models[0];
    assert_eq!(model.parts.len(), 2, "both authored LODs must be retained");
    assert_eq!(model.parts[0].node, "Hull_LOD0");
    assert_eq!(model.parts[1].node, "Hull_LOD1");
    assert_eq!(model.parts[0].authored_lod, 0);
    assert_eq!(model.parts[1].authored_lod, 1);
    assert!(model.parts.iter().all(|part| part.skin.is_none()));
    assert_ne!(model.parts[0].mesh_id, model.parts[1].mesh_id);
    assert_eq!(model.materials.len(), 2);
    assert_ne!(model.material_ids[0], model.material_ids[1]);
    let near = &model.materials[model.parts[0].material];
    let far = &model.materials[model.parts[1].material];
    assert_eq!(near.base_color, [0.8, 0.2, 0.1, 1.0]);
    assert_eq!(far.base_color, [0.1, 0.3, 0.8, 0.5]);
    assert_eq!((near.metallic, near.roughness), (0.7, 0.25));
    assert_eq!((far.metallic, far.roughness), (0.2, 0.75));
    assert_eq!(near.emissive, [0.1, 0.2, 0.3]);
    assert_eq!(far.emissive, [0.3, 0.2, 0.1]);
    assert_eq!(far.alpha_mode, regia_render::ALPHA_MASK);
    assert_eq!(far.alpha_cutoff, 0.3);
    assert!(far.double_sided);
    assert!(!near.double_sided);
}

#[test]
fn generated_index_lods_are_selectable_without_changing_vertices() {
    let (root, id) = project_with_maps(false, true);
    let models = load_cooked_models_all_lods(&mut server(&root), &[id]).expect("load");
    for part in &models[0].parts {
        assert!(part.index_lods.len() >= 2, "real meshopt-generated LODs");
        for pair in part.index_lods.windows(2) {
            assert!(pair[1].index_count < pair[0].index_count);
        }
        for (level, range) in part.index_lods.iter().enumerate() {
            let mesh = part.lab_mesh(level).expect("select level");
            assert_eq!(mesh.indices, part.lod_indices(level).expect("range"));
            assert_eq!(mesh.indices.len(), range.index_count as usize);
            assert_eq!(mesh.material, part.material);
            assert_eq!(
                bytemuck::cast_slice::<_, u8>(&mesh.vertices),
                bytemuck::cast_slice::<_, u8>(&part.vertices)
            );
        }
        assert!(part.lod_indices(part.index_lods.len()).is_none());
        assert!(part.lab_mesh(usize::MAX).is_none());
    }
}

#[test]
fn each_authored_lod_keeps_its_base_normal_orm_and_emissive_maps() {
    let (root, id) = project_with_maps(true, false);
    let models = load_cooked_models_all_lods(&mut server(&root), &[id]).expect("load textures");
    let model = &models[0];
    for (index, pixel) in [[128, 128, 255, 255], [160, 128, 240, 255]].iter().enumerate() {
        let material = &model.materials[model.parts[index].material];
        assert_eq!(material.albedo.as_ref().expect("albedo").rgba, pixel.repeat(4));
        assert_eq!(
            material.normal_map.as_ref().expect("normal").rgba,
            pixel.repeat(4)
        );
        assert_eq!(
            material.emissive_map.as_ref().expect("emissive").rgba,
            pixel.repeat(4)
        );
        assert!(material.occlusion_map.is_some());
        assert!(material.orm_packed);
        assert_eq!(material.normal_scale, 1.0);
        assert!(material.images.albedo.is_some());
        assert!(material.images.normal.is_some());
        assert!(material.images.occlusion.is_some());
        assert!(material.images.emissive.is_some());
    }
}

/// The legacy loader's output for the authored-LOD fixture, field by field. Positions,
/// coverage and materials are exact; generated normals and tangents are checked against
/// their contract with a tolerance, so other platforms' float math and new fields do not
/// break it (this replaced a hash of the `Debug` text).
#[test]
fn legacy_fixture_fields() {
    let (root, id) = project();
    let models = load_cooked_models(&mut server(&root), &[id]).expect("load");
    let draws = &models[0];
    assert_eq!(draws.meshes.len(), 1, "LOD 0 only: Hull_LOD1 is not drawn");
    assert_eq!(draws.materials.len(), 1);
    assert_eq!(draws.texture_bytes, 0);
    let mesh = &draws.meshes[0];
    assert_eq!(mesh.material, 0);
    assert_eq!(mesh.model, regia_render::LabMesh::unskinned().model);
    assert!(mesh.joints.is_empty());
    assert!(mesh.indices.len().is_multiple_of(3));
    assert!(mesh.indices.iter().all(|&i| (i as usize) < mesh.vertices.len()));
    // The cook may reorder vertices; the set of positions is the authored 9 x 9 grid.
    let mut positions: Vec<[i64; 3]> = mesh
        .vertices
        .iter()
        .map(|v| v.position.map(|c| (c * 1.0e4).round() as i64))
        .collect();
    positions.sort_unstable();
    positions.dedup();
    let grid: Vec<[i64; 3]> = (0..9)
        .flat_map(|x| (0..9).map(move |y| [x * 10_000, y * 10_000, 0]))
        .collect();
    assert_eq!(positions, grid);
    // LOD 0 covers the whole 8 x 8 grid once, with no degenerate triangle.
    let mut area = 0.0f64;
    for tri in mesh.indices.as_chunks::<3>().0 {
        let [a, b, c] = tri.map(|i| mesh.vertices[i as usize].position);
        let doubled = f64::from((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]));
        assert!(doubled.abs() > 1.0e-6, "degenerate triangle {tri:?}");
        area += doubled.abs() * 0.5;
    }
    assert!((area - 64.0).abs() < 1.0e-3, "LOD 0 area {area}");
    let z_sign = mesh.vertices[0].normal[2].signum();
    for v in &mesh.vertices {
        let [nx, ny, nz] = v.normal;
        assert!(
            (nz * z_sign - 1.0).abs() < 1.0e-3 && nx.abs() < 1.0e-3 && ny.abs() < 1.0e-3,
            "normal {v:?}"
        );
        let [tx, ty, tz, tw] = v.tangent;
        assert!(
            ((tx * tx + ty * ty + tz * tz).sqrt() - 1.0).abs() < 1.0e-3,
            "unit tangent {v:?}"
        );
        assert!(
            (tx * nx + ty * ny + tz * nz).abs() < 1.0e-3,
            "tangent orthogonal to the normal {v:?}"
        );
        assert!(tw == 1.0 || tw == -1.0, "bitangent sign {v:?}");
        assert_eq!(v.uv, [0.0, 0.0], "the fixture has no UVs");
        assert_eq!(v.color, [1.0; 4], "lab vertices stay white");
        assert_eq!((v.joints, v.weights), ([0; 4], [0.0; 4]), "rigid");
    }
    let near = &draws.materials[0];
    let close = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1.0e-6);
    assert!(
        close(&near.base_color, &[0.8, 0.2, 0.1, 1.0]),
        "{:?}",
        near.base_color
    );
    assert!(close(&[near.metallic, near.roughness], &[0.7, 0.25]));
    assert!(close(&near.emissive, &[0.1, 0.2, 0.3]), "{:?}", near.emissive);
    assert_eq!(near.alpha_mode, regia_render::ALPHA_OPAQUE);
    assert!(!near.double_sided && !near.unlit && !near.orm_packed);
    assert_eq!(near.normal_scale, 0.0, "no normal map");
    assert!(near.albedo.is_none() && near.normal_map.is_none());
    assert!(near.occlusion_map.is_none() && near.emissive_map.is_none());
    assert!(near.compressed.is_none());
    let images = &near.images;
    assert!(
        [
            &images.albedo,
            &images.normal,
            &images.occlusion,
            &images.emissive,
            &images.detail,
            &images.detail_normal,
            &images.aux,
        ]
        .iter()
        .all(|image| image.is_none()),
        "the legacy loader sets no shared image"
    );
}

/// A GLB holding one 9 x 9 grid mesh per node (one material). `colored` adds a `COLOR_0`
/// stream (a GPU-ready pak stores it GPU-ready since ADR-7919, the color in the vertex color
/// slot); `morph` adds one morph target, which keeps the mesh compact even in a pak built with
/// GPU-ready meshes (ADR-7919 (4)).
fn grid_glb(nodes: &[&str], colored: bool, morph: bool) -> Vec<u8> {
    let side = 9u32;
    let mut bin = Vec::new();
    for y in 0..side {
        for x in 0..side {
            for v in [x as f32, y as f32, 0.0] {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    let vertex_bytes = bin.len();
    for y in 0..side - 1 {
        for x in 0..side - 1 {
            let a = y * side + x;
            for i in [a, a + 1, a + side, a + 1, a + side + 1, a + side] {
                bin.extend_from_slice(&i.to_le_bytes());
            }
        }
    }
    let index_bytes = bin.len() - vertex_bytes;
    let mut views = vec![
        json!({"buffer": 0, "byteLength": vertex_bytes}),
        json!({"buffer": 0, "byteOffset": vertex_bytes, "byteLength": index_bytes}),
    ];
    let mut accessors = vec![
        json!({"bufferView": 0, "componentType": 5126, "count": side * side,
               "type": "VEC3", "min": [0,0,0], "max": [8,8,0]}),
        json!({"bufferView": 1, "componentType": 5125, "count": index_bytes / 4, "type": "SCALAR"}),
    ];
    let mut attributes = json!({"POSITION": 0});
    if colored {
        let start = bin.len();
        for i in 0..side * side {
            for c in [0.9f32, (i % 7) as f32 / 7.0, 0.2, 1.0] {
                bin.extend_from_slice(&c.to_le_bytes());
            }
        }
        views.push(json!({"buffer": 0, "byteOffset": start, "byteLength": bin.len() - start}));
        accessors.push(json!({"bufferView": 2, "componentType": 5126, "count": side * side, "type": "VEC4"}));
        attributes["COLOR_0"] = json!(2);
    }
    let mut primitive = json!({"attributes": attributes, "indices": 1, "material": 0});
    if morph {
        let start = bin.len();
        for i in 0..side * side {
            for d in [0.0f32, 0.0, 0.25 * (i % 3) as f32] {
                bin.extend_from_slice(&d.to_le_bytes());
            }
        }
        views.push(json!({"buffer": 0, "byteOffset": start, "byteLength": bin.len() - start}));
        accessors.push(
            json!({"bufferView": views.len() - 1, "componentType": 5126, "count": side * side,
               "type": "VEC3", "min": [0,0,0], "max": [0,0,0.5]}),
        );
        primitive["targets"] = json!([{"POSITION": accessors.len() - 1}]);
    }
    let source = json!({
        "asset": {"version": "2.0"},
        "buffers": [{"byteLength": bin.len()}],
        "bufferViews": views,
        "accessors": accessors,
        "materials": [{"name": "Paint", "pbrMetallicRoughness": {"baseColorFactor": [0.4,0.5,0.6,1]}}],
        "meshes": nodes.iter().map(|_| json!({"primitives": [primitive]})).collect::<Vec<_>>(),
        "nodes": nodes.iter().enumerate().map(|(i, name)| json!({"name": name, "mesh": i})).collect::<Vec<_>>(),
        "scenes": [{"nodes": (0..nodes.len()).collect::<Vec<_>>()}], "scene": 0
    });
    let mut json_bytes = serde_json::to_vec(&source).expect("json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::new();
    for word in [0x4654_6C67u32, 2, total as u32, json_bytes.len() as u32] {
        glb.extend_from_slice(&word.to_le_bytes());
    }
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"BIN\0");
    glb.extend_from_slice(&bin);
    glb
}

/// The real cook, then the real pak writer with and without GPU-ready meshes, then the
/// all-LOD loader from the pak. In the GPU-ready pak every mesh is GPU-ready: the colored mesh
/// (ADR-7919) and, since GPU mesh layout v3, the morphing mesh with its targets in the trailing
/// block (ADR-10080; with layout v2 it stayed compact). Both pak forms give the same vertices, tangents and index
/// LODs as each other and as the legacy loader's LOD 0: `COLOR_0` stays out of the cooked draw
/// (white vertex color) in both loaders and both forms.
#[test]
fn cooked_paks_load_all_lods_with_and_without_gpu_meshes() {
    let root = TempDir::new("all-lods-pak");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    for (name, glb) in [
        ("hull.glb", grid_glb(&["Hull_LOD0", "Hull_LOD1"], false, false)),
        ("tinted.glb", grid_glb(&["Tinted"], true, false)),
        ("morph.glb", grid_glb(&["Morph"], false, true)),
    ] {
        std::fs::write(root.join("assets").join(name), glb).expect("glb");
    }
    let report = cook_project(CookOptions::for_host(root.to_path_buf())).expect("cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let cache = regia_asset::cooked_cache_dir(&root, host_platform());
    let mut loaded = Vec::new();
    for gpu_meshes in [false, true] {
        let content = root.join(if gpu_meshes {
            "content-gpu"
        } else {
            "content-compact"
        });
        pack_cooked_directory_with(&cache, &content, &BTreeMap::new(), true, gpu_meshes).expect("pak");
        let open = || {
            AssetServer::open(AssetServerSettings {
                project_root: root.to_path_buf(),
                platform: host_platform().to_string(),
                content_dir: Some(content.clone()),
            })
            .expect("server")
        };
        let mut server = open();
        assert!(server.has_paks());
        let ids = ["assets/hull.glb", "assets/tinted.glb", "assets/morph.glb"]
            .map(|path| server.id_for_path(path).expect("id"));
        let models = load_cooked_models_all_lods(&mut server, &ids).expect("all LODs from the pak");
        let forms = server.load_forms();
        let expected = if gpu_meshes { (4, 0) } else { (0, 4) };
        assert_eq!(
            (forms.gpu_meshes, forms.compact_meshes),
            expected,
            "gpu_meshes={gpu_meshes}"
        );
        assert_eq!(models[0].parts.len(), 2);
        assert_eq!(
            models[0].parts.iter().map(|p| p.authored_lod).collect::<Vec<_>>(),
            [0, 1]
        );
        assert_eq!(models[1].parts.len(), 1);
        assert_eq!(models[2].parts.len(), 1);
        for part in models.iter().flat_map(|m| &m.parts) {
            assert_eq!(server.source_of(part.mesh_id), AssetSource::Pak("base".into()));
            assert!(part.lod_indices(0).is_some_and(|i| !i.is_empty()));
            assert!(part.skin.is_none(), "these fixtures have no skin");
        }
        let legacy = load_cooked_models(&mut open(), &ids).expect("legacy from the pak");
        for (model, draws) in models.iter().zip(&legacy) {
            let lod0 = &model.parts[0];
            assert_eq!(
                bytemuck::cast_slice::<_, u8>(&lod0.vertices),
                bytemuck::cast_slice::<_, u8>(&draws.meshes[0].vertices),
                "gpu_meshes={gpu_meshes}: the legacy decode's vertices and tangents"
            );
            assert_eq!(lod0.lod_indices(0), Some(draws.meshes[0].indices.as_slice()));
            assert!(
                lod0.vertices.iter().all(|v| v.color == [1.0; 4]),
                "gpu_meshes={gpu_meshes}: COLOR_0 stays out of the cooked draw"
            );
        }
        loaded.push(models);
    }
    for (compact, gpu) in loaded[0].iter().zip(&loaded[1]) {
        for (a, b) in compact.parts.iter().zip(&gpu.parts) {
            assert_eq!(a.mesh_id, b.mesh_id);
            assert_eq!(
                bytemuck::cast_slice::<_, u8>(&a.vertices),
                bytemuck::cast_slice::<_, u8>(&b.vertices)
            );
            assert_eq!(a.indices, b.indices);
            assert_eq!(a.index_lods, b.index_lods);
            assert!(a.skin.is_none() && b.skin.is_none());
        }
    }
}

/// A quad in the compact cooked layout the pipeline writes (two triangles, 16-bit indices).
fn cooked_quad(skin: Option<&regia_asset::CpuSkin>, influences: u8, color: bool) -> regia_asset::CookedMesh {
    let positions = [
        [0.0f32, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.2],
    ];
    let uvs = [[0u16, 0], [0x3C00, 0], [0x3C00, 0x3C00], [0, 0x3800]];
    let mut mesh = regia_asset::CookedMesh {
        aabb_min: [0.0; 3],
        aabb_max: [1.0, 1.0, 0.2],
        bounding_sphere: [0.5, 0.5, 0.1, 0.8],
        stream_positions: Vec::new(),
        stream_normals_tangents: Vec::new(),
        stream_uv0: Vec::new(),
        indices: Vec::new(),
        index_width: regia_asset::CookedIndexWidth::U16,
        vertex_count: 4,
        lods: Vec::new(),
        submeshes: Vec::new(),
        lod_metric: regia_asset::LOD_METRIC_ERROR,
        format_version: regia_asset::COOKED_MESH_FORMAT_VERSION,
        skin: skin.map(|s| s.pack(4).expect("pack skin")),
        stream_color0: Vec::new(),
        morph_targets: Vec::new(),
        skin_influences: influences,
        stream_uv1: Vec::new(),
        deform_weights: Vec::new(),
        stream_curvature: Vec::new(),
    };
    for (p, uv) in positions.iter().zip(uvs) {
        for c in p {
            mesh.stream_positions.extend_from_slice(&c.to_le_bytes());
        }
        let (x, y) = regia_asset::encode_octahedral_normal([0.0, 0.2, 0.98]);
        for w in [x, y, 0i16, -1] {
            mesh.stream_normals_tangents.extend_from_slice(&w.to_le_bytes());
        }
        for h in uv {
            mesh.stream_uv0.extend_from_slice(&h.to_le_bytes());
        }
    }
    for i in [0u16, 1, 2, 0, 2, 3] {
        mesh.indices.extend_from_slice(&i.to_le_bytes());
    }
    if color {
        mesh.stream_color0 = regia_asset::pack_colors_unorm16(&[[0.2, 0.4, 0.6, 1.0]; 4]);
    }
    mesh
}

fn skin4() -> regia_asset::CpuSkin {
    regia_asset::CpuSkin {
        joint_names: vec!["root".into(), "arm".into(), "hand".into()],
        joints: vec![[2, 1, 0, 0]; 4],
        weights: vec![[40_000, 20_000, 5_535, 0]; 4],
        ..Default::default()
    }
}

fn skin8() -> regia_asset::CpuSkin {
    regia_asset::CpuSkin {
        joint_names: vec!["root".into(), "arm".into(), "hand".into()],
        joints: vec![[0, 1, 2, 0]; 4],
        weights: vec![[30_000, 10_000, 5_000, 5_000]; 4],
        joints1: vec![[2, 1, 0, 2]; 4],
        weights1: vec![[10_000, 5_000, 535, 0]; 4],
        ..Default::default()
    }
}

fn wrap_mesh(id: AssetId, payload: &[u8]) -> Vec<u8> {
    let header = CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: AssetTypeTag::mesh().0,
        asset_id: id,
        importer_version: 1,
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    regia_asset::encode_cooked_file(&header, payload).expect("wrap mesh")
}

fn publish(cache: &std::path::Path, id: AssetId, bytes: &[u8]) {
    regia_test_utils::write_atomic(&cache.join(regia_asset::cooked_file_name(id)), bytes).expect("publish");
}

/// Joints and weights on `part` are what [`regia_render::CpuMesh::from_cooked`] writes for `file`.
fn assert_skin_matches_from_cooked(part: &regia_render::cooked_model::CookedModelLodPart, file: &[u8]) {
    let cpu = regia_asset::load_mesh_bytes(file).expect("same bytes").mesh;
    let expect = cpu.skin.as_ref().expect("the file has a skin");
    let skin = part.skin.as_ref().expect("the part keeps the skin");
    assert_eq!(skin.joint_names, expect.joint_names);
    assert_eq!(skin.joints, expect.joints);
    assert_eq!(skin.weights, expect.weights);
    assert_eq!(skin.joints1, expect.joints1);
    assert_eq!(skin.weights1, expect.weights1);
    assert_eq!(skin.eight_influences, expect.eight_influences);
    let render = regia_render::CpuMesh::from_cooked(&cpu).expect("within the joint cap");
    assert_eq!(part.vertices.len(), render.vertices.len());
    for (got, drawn) in part.vertices.iter().zip(&render.vertices) {
        assert_eq!(got.joints, drawn.joints);
        assert_eq!(got.weights, drawn.weights);
        assert_eq!(got.color, [1.0; 4]);
    }
    assert!(part.vertices.iter().any(|v| v.weights != [0.0; 4]));
    let rigid = part.lab_mesh(0).expect("lod 0");
    assert!(rigid.joints.is_empty(), "the helper does not invent a palette");
    assert_eq!(
        bytemuck::cast_slice::<_, u8>(&rigid.vertices),
        bytemuck::cast_slice::<_, u8>(&part.vertices),
        "lab_mesh keeps the skinned vertex bytes"
    );
}

/// A skinned part round-trips joints and weights from the compact skin and from the GPU mesh
/// v3 trailing block. An unskinned part in the same model has `skin: None`.
#[test]
fn skinned_parts_round_trip_joints_and_weights() {
    let root = TempDir::new("all-lods-skin");
    let cache = regia_asset::cooked_cache_dir(&root, &regia_asset::current_platform());
    std::fs::create_dir_all(&cache).expect("cache");
    let gltf = AssetId::new_random();
    let compact4 = AssetId::new_random();
    let compact8 = AssetId::new_random();
    let gpu8 = AssetId::new_random();
    let rigid = AssetId::new_random();
    let file4 = wrap_mesh(
        compact4,
        &cooked_quad(Some(&skin4()), regia_asset::DEFAULT_SKIN_INFLUENCES, true)
            .to_postcard()
            .expect("quad"),
    );
    let file8 = wrap_mesh(
        compact8,
        &cooked_quad(Some(&skin8()), regia_asset::EIGHT_SKIN_INFLUENCES, false)
            .to_postcard()
            .expect("quad"),
    );
    let file_gpu = gpu_mesh_file_from_cooked(&wrap_mesh(
        gpu8,
        &cooked_quad(Some(&skin8()), regia_asset::EIGHT_SKIN_INFLUENCES, true)
            .to_postcard()
            .expect("quad"),
    ))
    .expect("convert")
    .expect("a compact mesh converts");
    let file_rigid = wrap_mesh(
        rigid,
        &cooked_quad(None, regia_asset::DEFAULT_SKIN_INFLUENCES, false)
            .to_postcard()
            .expect("quad"),
    );
    publish(&cache, compact4, &file4);
    publish(&cache, compact8, &file8);
    publish(&cache, gpu8, &file_gpu);
    publish(&cache, rigid, &file_rigid);
    let model = regia_asset::CookedModel {
        version: regia_asset::COOKED_MODEL_VERSION,
        nodes: Vec::new(),
        parts: vec![
            regia_asset::CookedModelPart {
                mesh: compact4,
                material: None,
                node: "Arm".into(),
                node_index: None,
            },
            regia_asset::CookedModelPart {
                mesh: compact8,
                material: None,
                node: "Hand".into(),
                node_index: None,
            },
            regia_asset::CookedModelPart {
                mesh: gpu8,
                material: None,
                node: "HandGpu".into(),
                node_index: None,
            },
            regia_asset::CookedModelPart {
                mesh: rigid,
                material: None,
                node: "Hull".into(),
                node_index: None,
            },
        ],
    };
    let model_bytes = {
        let payload = model.to_postcard().expect("model");
        let header = CookedHeader {
            format_version: regia_asset::COOKED_FORMAT_VERSION,
            type_tag: AssetTypeTag::model().0,
            asset_id: regia_render::cooked_model::model_id(gltf),
            importer_version: 1,
            dependencies: vec![],
            payload_len: payload.len() as u64,
        };
        regia_asset::encode_cooked_file(&header, &payload).expect("wrap model")
    };
    publish(&cache, regia_render::cooked_model::model_id(gltf), &model_bytes);
    let models = load_cooked_models_all_lods(&mut server(&root), &[gltf]).expect("load");
    let parts = &models[0].parts;
    assert_eq!(parts.len(), 4);
    assert_skin_matches_from_cooked(&parts[0], &file4);
    assert!(!parts[0].skin.as_ref().expect("skin").eight_influences);
    assert_eq!(parts[0].skin.as_ref().expect("skin").joints1.len(), 0);
    assert_skin_matches_from_cooked(&parts[1], &file8);
    assert!(parts[1].skin.as_ref().expect("skin").eight_influences);
    assert_eq!(parts[1].skin.as_ref().expect("skin").joints1.len(), 4);
    assert_skin_matches_from_cooked(&parts[2], &file_gpu);
    assert_eq!(
        parts[1].skin, parts[2].skin,
        "compact skin and the v3 trailing block"
    );
    for (compact, gpu) in parts[1].vertices.iter().zip(&parts[2].vertices) {
        assert_eq!(compact.joints, gpu.joints);
        assert_eq!(compact.weights, gpu.weights);
    }
    assert!(parts[3].skin.is_none());
    assert!(
        parts[3]
            .vertices
            .iter()
            .all(|v| v.joints == [0; 4] && v.weights == [0.0; 4])
    );
    assert!(
        parts
            .iter()
            .all(|part| part.vertices.iter().all(|v| v.color == [1.0; 4]))
    );
}

/// A skin [`regia_render::CpuMesh::from_cooked`] refuses is refused here too, not drawn with a
/// truncated palette.
#[test]
fn a_skin_past_the_joint_cap_is_refused() {
    let root = TempDir::new("all-lods-skin-cap");
    let cache = regia_asset::cooked_cache_dir(&root, &regia_asset::current_platform());
    std::fs::create_dir_all(&cache).expect("cache");
    let gltf = AssetId::new_random();
    let mesh_id = AssetId::new_random();
    let skin = regia_asset::CpuSkin {
        joint_names: (0..300).map(|i| format!("j{i}")).collect(),
        joints: vec![[0, 0, 0, 0]; 4],
        weights: vec![[65535, 0, 0, 0]; 4],
        ..Default::default()
    };
    let file = wrap_mesh(
        mesh_id,
        &cooked_quad(Some(&skin), regia_asset::DEFAULT_SKIN_INFLUENCES, false)
            .to_postcard()
            .expect("quad"),
    );
    let cpu = regia_asset::load_mesh_bytes(&file).expect("bytes").mesh;
    assert!(regia_render::CpuMesh::from_cooked(&cpu).is_err());
    publish(&cache, mesh_id, &file);
    let model = regia_asset::CookedModel {
        version: regia_asset::COOKED_MODEL_VERSION,
        nodes: Vec::new(),
        parts: vec![regia_asset::CookedModelPart {
            mesh: mesh_id,
            material: None,
            node: "Crowd".into(),
            node_index: None,
        }],
    };
    let payload = model.to_postcard().expect("model");
    let header = CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: AssetTypeTag::model().0,
        asset_id: regia_render::cooked_model::model_id(gltf),
        importer_version: 1,
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    publish(
        &cache,
        regia_render::cooked_model::model_id(gltf),
        &regia_asset::encode_cooked_file(&header, &payload).expect("wrap"),
    );
    let err = load_cooked_models_all_lods(&mut server(&root), &[gltf]).expect_err("over the cap");
    match err {
        regia_render::cooked_model::CookedModelLodsError::TooManyJoints { id, joints, max } => {
            assert_eq!(id, mesh_id);
            assert_eq!(joints, 300);
            assert_eq!(max, regia_render::MAX_JOINTS_PER_SKIN);
        }
        other => panic!("expected the joint cap, got {other:?}"),
    }
}

/// A GLB with two authored LODs of one skinned, colored, morphing quad: `Clad_LOD0` (material
/// `Clad`) and `Clad_LOD1` (material `CladFar`, used by no other node). The skin lists the child
/// joint `Arm` before its parent `Rig`, so the cook reorders the joints (skeleton order is
/// `Rig`, `Arm`) and remaps every `JOINTS_0` slot. `COLOR_0` is `[x, y, 0.5, 1]` at each corner;
/// the morph target `Dent` (named through `mesh.extras.targetNames`) moves only the `(1, 1)`
/// corner by `+0.5` z. Corners with `y = 1` are bound to `Arm`, corners with `y = 0` to `Rig`.
fn clad_glb() -> Vec<u8> {
    let corners = [
        [0.0f32, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
    ];
    let mut bin = Vec::new();
    let view = |bin: &mut Vec<u8>, bytes: Vec<u8>| {
        let start = bin.len();
        bin.extend_from_slice(&bytes);
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        json!({"buffer": 0, "byteOffset": start, "byteLength": bytes.len()})
    };
    let floats = |values: Vec<f32>| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let positions = view(&mut bin, floats(corners.iter().flatten().copied().collect()));
    let indices = view(
        &mut bin,
        [0u32, 1, 2, 0, 2, 3]
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect(),
    );
    let colors = view(
        &mut bin,
        floats(corners.iter().flat_map(|p| [p[0], p[1], 0.5, 1.0]).collect()),
    );
    // Skin slot 0 is `Arm`, slot 1 is `Rig`.
    let joints = view(
        &mut bin,
        corners
            .iter()
            .flat_map(|p| [if p[1] > 0.5 { 0u16 } else { 1 }, 0, 0, 0])
            .flat_map(u16::to_le_bytes)
            .collect(),
    );
    let weights = view(
        &mut bin,
        floats(corners.iter().flat_map(|_| [1.0, 0.0, 0.0, 0.0]).collect()),
    );
    let dent = view(
        &mut bin,
        floats(
            corners
                .iter()
                .flat_map(|p| [0.0, 0.0, if p[0] > 0.5 && p[1] > 0.5 { 0.5 } else { 0.0 }])
                .collect(),
        ),
    );
    let primitive = |material: u32| {
        json!({"attributes": {"POSITION": 0, "COLOR_0": 2, "JOINTS_0": 3, "WEIGHTS_0": 4},
               "indices": 1, "material": material, "targets": [{"POSITION": 5}]})
    };
    let source = json!({
        "asset": {"version": "2.0"},
        "buffers": [{"byteLength": bin.len()}],
        "bufferViews": [positions, indices, colors, joints, weights, dent],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3",
             "min": [0,0,0], "max": [1,1,0]},
            {"bufferView": 1, "componentType": 5125, "count": 6, "type": "SCALAR"},
            {"bufferView": 2, "componentType": 5126, "count": 4, "type": "VEC4"},
            {"bufferView": 3, "componentType": 5123, "count": 4, "type": "VEC4"},
            {"bufferView": 4, "componentType": 5126, "count": 4, "type": "VEC4"},
            {"bufferView": 5, "componentType": 5126, "count": 4, "type": "VEC3",
             "min": [0,0,0], "max": [0,0,0.5]}
        ],
        "materials": [
            {"name": "Clad", "pbrMetallicRoughness": {"baseColorFactor": [0.4,0.5,0.6,1]}},
            {"name": "CladFar", "pbrMetallicRoughness": {"baseColorFactor": [0.6,0.3,0.2,1]}}
        ],
        "meshes": [
            {"primitives": [primitive(0)], "extras": {"targetNames": ["Dent"]}},
            {"primitives": [primitive(1)], "extras": {"targetNames": ["Dent"]}}
        ],
        "skins": [{"joints": [1, 0]}],
        "nodes": [
            {"name": "Rig", "children": [1]},
            {"name": "Arm", "translation": [0.0, 1.0, 0.0]},
            {"name": "Clad_LOD0", "mesh": 0, "skin": 0},
            {"name": "Clad_LOD1", "mesh": 1, "skin": 0}
        ],
        "scenes": [{"nodes": [0, 2, 3]}], "scene": 0
    });
    let mut json_bytes = serde_json::to_vec(&source).expect("json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::new();
    for word in [0x4654_6C67u32, 2, total as u32, json_bytes.len() as u32] {
        glb.extend_from_slice(&word.to_le_bytes());
    }
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"BIN\0");
    glb.extend_from_slice(&bin);
    glb
}

/// The real cook and pak writer (compact and GPU-ready meshes), then the all-LOD loader with
/// [`CookedModelLodsOptions::lossless`]: the nonwhite `COLOR_0`, the named morph target with its
/// deltas, the LOD-only material and the remapped joint names all arrive together on both
/// forms, identically. The default load of the same pak keeps the white draw and no targets
/// while keeping the skin.
#[test]
fn lossless_load_keeps_colors_morphs_lod_materials_and_joint_names() {
    let root = TempDir::new("all-lods-lossless");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    std::fs::write(root.join("assets").join("clad.glb"), clad_glb()).expect("glb");
    let report = cook_project(CookOptions::for_host(root.to_path_buf())).expect("cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let cache = regia_asset::cooked_cache_dir(&root, host_platform());
    let near = |a: f32, b: f32| (a - b).abs() < 2.0e-3;
    let mut lossless = Vec::new();
    for gpu_meshes in [false, true] {
        let content = root.join(if gpu_meshes {
            "content-gpu"
        } else {
            "content-compact"
        });
        pack_cooked_directory_with(&cache, &content, &BTreeMap::new(), true, gpu_meshes).expect("pak");
        let open = || {
            AssetServer::open(AssetServerSettings {
                project_root: root.to_path_buf(),
                platform: host_platform().to_string(),
                content_dir: Some(content.clone()),
            })
            .expect("server")
        };
        let mut server = open();
        let id = server.id_for_path("assets/clad.glb").expect("id");
        let models = load_cooked_models_all_lods_with(&mut server, &[id], CookedModelLodsOptions::lossless())
            .expect("lossless all LODs");
        let forms = server.load_forms();
        let expected = if gpu_meshes { (2, 0) } else { (0, 2) };
        assert_eq!(
            (forms.gpu_meshes, forms.compact_meshes),
            expected,
            "gpu_meshes={gpu_meshes}: both forms are exercised"
        );
        let model = &models[0];
        assert_eq!(
            model
                .parts
                .iter()
                .map(|p| (p.node.as_str(), p.authored_lod))
                .collect::<Vec<_>>(),
            [("Clad_LOD0", 0), ("Clad_LOD1", 1)]
        );

        // Material table: the LOD 1 material is present and only LOD 1 uses it.
        assert_eq!(model.materials.len(), 2, "gpu_meshes={gpu_meshes}");
        assert_ne!(model.parts[0].material, model.parts[1].material);
        assert_ne!(
            model.material_ids[model.parts[0].material],
            model.material_ids[model.parts[1].material]
        );
        assert_eq!(
            model.materials[model.parts[0].material].base_color,
            [0.4, 0.5, 0.6, 1.0]
        );
        assert_eq!(
            model.materials[model.parts[1].material].base_color,
            [0.6, 0.3, 0.2, 1.0]
        );
        let legacy = load_cooked_models(&mut open(), &[id]).expect("legacy");
        assert_eq!(
            legacy[0].materials.len(),
            1,
            "the LOD 0 loader never sees CladFar: it is LOD-only"
        );

        // The import's forward-axis conversion (a 180 degree yaw about Y) maps a glTF
        // position (x, y, z) to (-x, y, -z); `source` undoes it.
        let source = |p: [f32; 3]| [-p[0], p[1], -p[2]];
        for part in &model.parts {
            let what = format!("gpu_meshes={gpu_meshes} {}", part.node);
            // Joint names in skeleton order, and each corner bound to its joint by name.
            let skin = part.skin.as_ref().expect("skinned");
            assert_eq!(skin.joint_names, ["Rig", "Arm"], "{what}");
            assert_eq!(part.vertices.len(), 4, "{what}");
            for v in &part.vertices {
                let bone = if v.position[1] > 0.5 { "Arm" } else { "Rig" };
                assert_eq!(skin.joint_names[v.joints[0] as usize], bone, "{what}: {v:?}");
                assert!(near(v.weights[0], 1.0), "{what}: {v:?}");
                // Nonwhite COLOR_0 round trip; the color holds the source corner.
                let corner = source(v.position);
                let expected = [corner[0], corner[1], 0.5, 1.0];
                assert!(
                    v.color.iter().zip(expected).all(|(&a, b)| near(a, b)),
                    "{what}: color {:?} at {:?}",
                    v.color,
                    v.position
                );
            }
            // Morph metadata and deltas, validated against the part's vertices.
            assert_eq!(part.morph_targets.len(), 1, "{what}");
            let dent = &part.morph_targets[0];
            assert_eq!(dent.name, "Dent", "{what}");
            assert_eq!(dent.vertex_indices.len(), dent.position_deltas.len(), "{what}");
            let mut moved = 0;
            for (&index, delta) in dent.vertex_indices.iter().zip(&dent.position_deltas) {
                let p = source(part.vertices[index as usize].position);
                let z = if p[0] > 0.5 && p[1] > 0.5 { 0.5 } else { 0.0 };
                // The yaw turns the source +z delta into -z.
                assert!(
                    near(delta[0], 0.0) && near(delta[1], 0.0) && near(delta[2], -z),
                    "{what}: {delta:?} at {p:?}"
                );
                moved += usize::from(z > 0.0);
            }
            assert_eq!(moved, 1, "{what}: the (1, 1) corner is listed");
            let set = part.morph_set().expect("valid targets").expect("one target");
            assert_eq!(set.names(), ["Dent"], "{what}");
            assert_eq!(set.vertex_count() as usize, part.vertices.len(), "{what}");
        }

        // The default load of the same pak: white, no targets, skin and materials unchanged.
        let default = load_cooked_models_all_lods(&mut open(), &[id]).expect("default all LODs");
        for (plain, kept) in default[0].parts.iter().zip(&model.parts) {
            assert!(plain.vertices.iter().all(|v| v.color == [1.0; 4]));
            assert!(plain.morph_targets.is_empty());
            assert!(plain.morph_set().expect("no targets").is_none());
            assert_eq!(plain.skin, kept.skin);
            assert_eq!(plain.indices, kept.indices);
            let positions = |p: &regia_render::cooked_model::CookedModelLodPart| {
                p.vertices
                    .iter()
                    .map(|v| (v.position, v.normal, v.joints))
                    .collect::<Vec<_>>()
            };
            assert_eq!(positions(plain), positions(kept), "only the color differs");
        }
        assert_eq!(default[0].material_ids, model.material_ids);
        lossless.push(models);
    }
    for (compact, gpu) in lossless[0][0].parts.iter().zip(&lossless[1][0].parts) {
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&compact.vertices),
            bytemuck::cast_slice::<_, u8>(&gpu.vertices),
            "{}: compact and GPU-ready forms agree",
            compact.node
        );
        assert_eq!(compact.morph_targets, gpu.morph_targets, "{}", compact.node);
        assert_eq!(compact.skin, gpu.skin, "{}", compact.node);
    }
}
