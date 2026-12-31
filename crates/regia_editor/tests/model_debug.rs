// SPDX-License-Identifier: MPL-2.0
//! Off-screen model stage debug views and truthful loaded-map reporting.
//!
//! Covers:
//! 1. A loaded GLB with base-color, normal and AO maps plus an unsupported (16-bit) image:
//!    reports each requested slot, actual bound status and decoded dimensions, never calling a
//!    JSON reference a successful binding, and composes compatibly with `ModelReport`.
//! 2. Off-screen stage rendering in `TexelDensity`, `UvChecker` and `Normals` modes: a stretched
//!    UV patch changes density classification, `UvChecker` changes shading and responds to tile
//!    size, and a non-flat normal map changes the `Normals` view relative to geometric normals.
//! 3. Default lit preview stays byte-identical, debug state never leaks through the shared
//!    renderer to a later lit call, empty and collision-only models are handled, normal-map
//!    failures are reported truthfully, and `editor.model_preview` exposes both `debug_view` and
//!    `loaded_maps`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use glam::{Mat4, Vec3};
use regia_agent::extension::AgentExtension;
use regia_app::prelude::World;
use regia_editor::asset_viewer::{
    OrbitCamera, PlacedPart, is_stage_debug_view_supported, render_model, render_model_debug,
    render_placed_part_overrides, render_placed_part_overrides_debug,
    render_placed_part_overrides_debug_with, render_placed_part_overrides_with,
};
use regia_editor::mesh_source::{
    GltfLoadOptions, LoadedMapReport, LoadedMapStatus, ModelPart, load_gltf_model_nodes,
    load_gltf_model_with_report,
};
use regia_editor::model_report::{MapSlot, ModelClass, ModelReport};
use regia_editor::preview_scene::PreviewContext;
use regia_render::{
    CpuMaterial, CpuMesh, DebugViewMode, FrameRenderer, LabMaterial, LabVertex, RenderDevice,
};
use serde_json::{Value, json};

const SIZE: [u32; 2] = [256, 160];

/// Process-wide stage renderer serialization across tests in this binary.
static STAGE: Mutex<()> = Mutex::new(());

fn gpu() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture parent dir");
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).expect("write temp fixture");
    std::fs::rename(&tmp, path).expect("rename temp fixture");
}

fn png_rgba8(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            raw.extend_from_slice(&pixel(x, y));
        }
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png8 header");
        writer.write_image_data(&raw).expect("png8 data");
    }
    out
}

/// A 16-bit RGBA PNG: valid glTF PNG decoded as `Format::R16G16B16A16`, which the viewer loader's
/// 8-bit `gltf_image_rgba` path intentionally does not bind.
fn png_rgba16(width: u32, height: u32, fill: [u16; 4]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width * height * 8) as usize);
    for _ in 0..(width * height) {
        for channel in fill {
            raw.extend_from_slice(&channel.to_be_bytes());
        }
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Sixteen);
        let mut writer = encoder.write_header().expect("png16 header");
        writer.write_image_data(&raw).expect("png16 data");
    }
    out
}

fn pack_glb(json: &Value, bin: &[u8]) -> Vec<u8> {
    let mut json_bytes = serde_json::to_vec(json).expect("glb json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let mut padded_bin = bin.to_vec();
    while !padded_bin.len().is_multiple_of(4) {
        padded_bin.push(0);
    }
    let total = 12 + 8 + json_bytes.len() + 8 + padded_bin.len();
    let mut glb = Vec::with_capacity(total);
    glb.extend(b"glTF");
    glb.extend(2u32.to_le_bytes());
    glb.extend((total as u32).to_le_bytes());
    glb.extend((json_bytes.len() as u32).to_le_bytes());
    glb.extend(b"JSON");
    glb.extend(&json_bytes);
    glb.extend((padded_bin.len() as u32).to_le_bytes());
    glb.extend(b"BIN\0");
    glb.extend(&padded_bin);
    glb
}

fn push_view(bytes: &[u8], bin: &mut Vec<u8>) -> (usize, usize) {
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let offset = bin.len();
    bin.extend_from_slice(bytes);
    (offset, bytes.len())
}

fn f32s(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// Builds a front-facing quad GLB (`z = 0`, normal `+Z`, tangent `+X`) with optional base-color,
/// normal, occlusion, and emissive images.
fn quad_glb_with_maps(
    base_png: Option<&[u8]>,
    normal_png: Option<&[u8]>,
    ao_png: Option<&[u8]>,
    emissive_png: Option<&[u8]>,
) -> Vec<u8> {
    let positions = f32s(&[-1.0, -1.0, 0.0, 1.0, -1.0, 0.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0]);
    let normals = f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0]);
    let uvs = f32s(&[0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0]);
    let tangents = f32s(&[
        1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0,
    ]);
    let indices: Vec<u8> = [0u16, 1, 2, 0, 2, 3]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();

    let mut bin = Vec::new();
    let (pos_off, pos_len) = push_view(&positions, &mut bin);
    let (nrm_off, nrm_len) = push_view(&normals, &mut bin);
    let (uv_off, uv_len) = push_view(&uvs, &mut bin);
    let (tan_off, tan_len) = push_view(&tangents, &mut bin);
    let (idx_off, idx_len) = push_view(&indices, &mut bin);

    let mut buffer_views = vec![
        json!({ "buffer": 0, "byteOffset": pos_off, "byteLength": pos_len }),
        json!({ "buffer": 0, "byteOffset": nrm_off, "byteLength": nrm_len }),
        json!({ "buffer": 0, "byteOffset": uv_off, "byteLength": uv_len }),
        json!({ "buffer": 0, "byteOffset": tan_off, "byteLength": tan_len }),
        json!({ "buffer": 0, "byteOffset": idx_off, "byteLength": idx_len }),
    ];
    let mut images = Vec::new();
    let mut textures = Vec::new();
    let mut add_image = |bytes: &[u8]| -> usize {
        let (off, len) = push_view(bytes, &mut bin);
        let bv = buffer_views.len();
        buffer_views.push(json!({ "buffer": 0, "byteOffset": off, "byteLength": len }));
        let img = images.len();
        images.push(json!({ "bufferView": bv, "mimeType": "image/png" }));
        let tex = textures.len();
        textures.push(json!({ "source": img }));
        tex
    };

    let mut pbr = json!({
        "baseColorFactor": [1.0, 1.0, 1.0, 1.0],
        "metallicFactor": 0.0,
        "roughnessFactor": 0.7
    });
    if let Some(bytes) = base_png {
        let tex = add_image(bytes);
        pbr["baseColorTexture"] = json!({ "index": tex });
    }
    let mut mat = json!({
        "name": "Panel",
        "pbrMetallicRoughness": pbr,
        "doubleSided": true
    });
    if let Some(bytes) = normal_png {
        let tex = add_image(bytes);
        mat["normalTexture"] = json!({ "index": tex });
    }
    if let Some(bytes) = ao_png {
        let tex = add_image(bytes);
        mat["occlusionTexture"] = json!({ "index": tex });
    }
    if let Some(bytes) = emissive_png {
        let tex = add_image(bytes);
        mat["emissiveTexture"] = json!({ "index": tex });
        mat["emissiveFactor"] = json!([1.0, 1.0, 1.0]);
    }

    let mut root = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "Quad", "mesh": 0 }],
        "materials": [mat],
        "meshes": [{
            "primitives": [{
                "attributes": {
                    "POSITION": 0,
                    "NORMAL": 1,
                    "TEXCOORD_0": 2,
                    "TANGENT": 3
                },
                "indices": 4,
                "material": 0
            }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": buffer_views,
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3", "min": [-1.0, -1.0, 0.0], "max": [1.0, 1.0, 0.0] },
            { "bufferView": 1, "componentType": 5126, "count": 4, "type": "VEC3" },
            { "bufferView": 2, "componentType": 5126, "count": 4, "type": "VEC2" },
            { "bufferView": 3, "componentType": 5126, "count": 4, "type": "VEC4" },
            { "bufferView": 4, "componentType": 5123, "count": 6, "type": "SCALAR" }
        ]
    });
    if !images.is_empty() {
        root["images"] = Value::Array(images);
        root["textures"] = Value::Array(textures);
    }
    pack_glb(&root, &bin)
}

/// A GLB with only an empty transform node (no meshes, no triangles).
fn empty_glb() -> Vec<u8> {
    let root = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "EmptyRoot" }]
    });
    pack_glb(&root, &[])
}

/// A GLB containing only a `collision_hull` mesh node (and a document material on it, which the
/// collision layer never binds).
fn collision_only_glb() -> Vec<u8> {
    let positions = f32s(&[-0.5, -0.5, 0.0, 0.5, -0.5, 0.0, 0.5, 0.5, 0.0]);
    let base_png = png_rgba8(8, 8, |_, _| [180, 180, 180, 255]);
    let mut bin = Vec::new();
    let (pos_off, pos_len) = push_view(&positions, &mut bin);
    let (img_off, img_len) = push_view(&base_png, &mut bin);
    let root = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "collision_hull", "mesh": 0 }],
        "materials": [{
            "name": "UnusedProxyMat",
            "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } }
        }],
        "textures": [{ "source": 0 }],
        "images": [{ "bufferView": 1, "mimeType": "image/png" }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }] }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": pos_off, "byteLength": pos_len },
            { "buffer": 0, "byteOffset": img_off, "byteLength": img_len }
        ],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
            "min": [-0.5, -0.5, 0.0], "max": [0.5, 0.5, 0.0]
        }]
    });
    pack_glb(&root, &bin)
}

fn find_slot(maps: &[LoadedMapReport], slot: MapSlot) -> &LoadedMapReport {
    maps.iter()
        .find(|m| m.slot == slot)
        .unwrap_or_else(|| panic!("missing slot {slot:?} in {maps:?}"))
}

fn facing_quad(x_center: f32, uv_extent: f32) -> CpuMesh {
    let v = |dx: f32, dy: f32, u: f32, w: f32| LabVertex {
        position: [x_center + dx, dy, 0.0],
        normal: [0.0, 0.0, 1.0],
        uv: [u * uv_extent, w * uv_extent],
        tangent: [1.0, 0.0, 0.0, 1.0],
        color: [1.0; 4],
        joints: [0; 4],
        weights: [0.0; 4],
    };
    CpuMesh {
        vertices: vec![
            v(-0.7, -0.7, 0.0, 0.0),
            v(0.7, -0.7, 1.0, 0.0),
            v(0.7, 0.7, 1.0, 1.0),
            v(-0.7, 0.7, 0.0, 1.0),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    }
}

fn count_pixels(image: &egui::ColorImage, pred: impl Fn(&egui::Color32) -> bool) -> usize {
    image.pixels.iter().filter(|p| pred(p)).count()
}

fn is_blue(p: &egui::Color32) -> bool {
    p.b() > 190 && p.r() < 120 && p.g() < 170
}

fn is_green(p: &egui::Color32) -> bool {
    p.g() > 170 && p.r() < 120 && p.b() < 130
}

fn is_red(p: &egui::Color32) -> bool {
    p.r() > 190 && p.g() < 120 && p.b() < 110
}

fn mean_rgb(image: &egui::ColorImage, center: [f32; 2], radius: i32) -> [f32; 3] {
    let (w, h) = (image.width() as i32, image.height() as i32);
    let (cx, cy) = (center[0].round() as i32, center[1].round() as i32);
    let mut sum = [0.0f32; 3];
    let mut n = 0.0f32;
    for y in (cy - radius).max(0)..=(cy + radius).min(h - 1) {
        for x in (cx - radius).max(0)..=(cx + radius).min(w - 1) {
            let c = image.pixels[(y * w + x) as usize];
            sum[0] += f32::from(c.r());
            sum[1] += f32::from(c.g());
            sum[2] += f32::from(c.b());
            n += 1.0;
        }
    }
    sum.map(|s| s / n.max(1.0))
}

fn rgb_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn call_preview(world: &mut World, params: Value) -> Result<Value, (String, String)> {
    let extension = world.resource::<AgentExtension>().clone();
    let Some((_, handler)) = extension.method("editor.model_preview") else {
        return Err(("not_registered".into(), String::new()));
    };
    handler(world, &params).map_err(|e| {
        let reason = e
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        (reason, e.message)
    })
}

fn agent_world(root: &Path, device: RenderDevice) -> World {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    world.insert_resource(device);
    regia_editor::agent_ext::install(&mut world);
    world
}

fn make_temp_project(label: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(root.join("assets")).expect("assets dir");
    write_atomic(&root.join("Regia.toml"), b"[project]\nname = \"viewer\"\n");
    root
}

/// Acceptance 1: GLB with base, normal and AO maps plus one unsupported 16-bit image.
/// Reports each requested slot, actual bound status and decoded dimensions; never calls a JSON
/// reference a successful binding; composes compatibly with `ModelReport`.
#[test]
fn loaded_map_report_distinguishes_bound_maps_from_unsupported_json_references() {
    let root = make_temp_project("model-debug-maps");
    let base_png = png_rgba8(16, 8, |_, _| [200, 120, 80, 255]);
    // Non-flat tangent-space normal tilted strongly toward +X.
    let normal_png = png_rgba8(8, 8, |_, _| [245, 128, 175, 255]);
    let ao_png = png_rgba8(4, 4, |_, _| [180, 180, 180, 255]);
    // 16-bit PNG: valid glTF JSON image, but unsupported by the 8-bit viewer loader.
    let unsupported_emissive = png_rgba16(12, 12, [65535, 32768, 0, 65535]);
    let glb_path = root.join("assets/maps.glb");
    write_atomic(
        &glb_path,
        &quad_glb_with_maps(
            Some(&base_png),
            Some(&normal_png),
            Some(&ao_png),
            Some(&unsupported_emissive),
        ),
    );

    let default_mat = Arc::new(CpuMaterial::default());
    let (model, maps) =
        load_gltf_model_with_report(&glb_path, &default_mat, &|_| true, GltfLoadOptions::default())
            .expect("load model with report");
    assert_eq!(model.parts.len(), 1);
    assert_eq!(maps.len(), 5, "all five slots reported for one material");

    let base = find_slot(&maps, MapSlot::BaseColor);
    assert!(base.requested && base.bound && base.used);
    assert_eq!(base.status, LoadedMapStatus::Bound);
    assert_eq!(base.size, Some((16, 8)));
    assert_eq!(base.reason, None);

    let normal = find_slot(&maps, MapSlot::Normal);
    assert!(normal.requested && normal.bound && normal.used);
    assert_eq!(normal.status, LoadedMapStatus::Bound);
    assert_eq!(normal.size, Some((8, 8)));
    assert_eq!(normal.reason, None);

    let orm = find_slot(&maps, MapSlot::Orm);
    assert!(!orm.requested && !orm.bound);
    assert_eq!(orm.status, LoadedMapStatus::Unassigned);
    assert_eq!(orm.size, None);
    assert_eq!(orm.reason, None);

    let ao = find_slot(&maps, MapSlot::Occlusion);
    assert!(ao.requested && ao.bound && ao.used);
    assert_eq!(ao.status, LoadedMapStatus::Bound);
    assert_eq!(ao.size, Some((4, 4)));
    assert_eq!(ao.reason, None);

    // The unsupported 16-bit emissive image is requested in JSON, NOT bound by the loader.
    let emissive = find_slot(&maps, MapSlot::Emissive);
    assert!(emissive.requested, "JSON requested emissive");
    assert!(!emissive.bound, "JSON reference must not be called bound");
    assert_eq!(emissive.status, LoadedMapStatus::Unsupported);
    assert_eq!(emissive.size, None, "unbound slot has no bound dimensions");
    assert_eq!(emissive.reason.as_deref(), Some("unsupported_image_format"));
    assert!(emissive.is_failure());
    assert!(model.parts[0].material.emissive_map.is_none());

    // The per-node loader produces the exact same loaded-map report.
    let nodes = load_gltf_model_nodes(&glb_path, &default_mat, &|_| true, GltfLoadOptions::default())
        .expect("load nodes");
    assert_eq!(nodes.loaded_maps(), maps.as_slice());

    // Compatible composition with `ModelReport`: source report still sees JSON assignment, while
    // composed resolution surfaces the mismatch truthfully.
    let source_report = ModelReport::from_file(&glb_path, ModelClass::Prop).expect("model report");
    let composed = source_report.compose_loaded_maps(&maps);
    let emissive_cmp = composed
        .iter()
        .find(|row| row.slot == MapSlot::Emissive)
        .expect("emissive row");
    assert!(emissive_cmp.source_bound);
    assert!(!emissive_cmp.loader_bound);
    assert!(emissive_cmp.mismatched());
    assert_eq!(emissive_cmp.status, LoadedMapStatus::Unsupported);
    assert_eq!(emissive_cmp.reason.as_deref(), Some("unsupported_image_format"));

    let _ = std::fs::remove_dir_all(&root);
}

/// Acceptance 2: Off-screen stage renders in TexelDensity, UvChecker and Normals modes.
/// A stretched UV patch changes density classification; a non-flat normal map changes the Normals
/// view relative to geometric normals.
#[test]
fn offscreen_stage_renders_texel_density_uv_checker_and_shading_normals() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = gpu();
    let root = make_temp_project("model-debug-modes");

    // --- Texel density + UV checker with a deliberately stretched UV patch ---
    // Three 1.4 m quads side by side with UV extents 0.25 (stretched -> under), 0.5 (within),
    // and 1.0 (dense -> over). With no albedo texture, assumed size is 1024 px, so densities are
    // 1024 * uv / 1.4 = 183, 366, 731 px/m.
    let grey = Arc::new(LabMaterial {
        base_color: [0.6, 0.6, 0.6, 1.0],
        double_sided: true,
        ..LabMaterial::default()
    });
    let parts: Vec<ModelPart> = [(-1.7_f32, 0.25_f32), (0.0, 0.5), (1.7, 1.0)]
        .into_iter()
        .map(|(x, uv)| ModelPart {
            mesh: Arc::new(facing_quad(x, uv)),
            material: Arc::clone(&grey),
            material_name: "Panel".into(),
        })
        .collect();
    let bounds = (Vec3::new(-2.4, -0.7, -0.1), Vec3::new(2.4, 0.7, 0.1));

    let lit = render_model(&device, &parts, bounds, 0.0, 0.0, SIZE).expect("lit");
    let density = render_model_debug(
        &device,
        &parts,
        bounds,
        0.0,
        0.0,
        SIZE,
        DebugViewMode::TexelDensity {
            target_px_per_m: 366.0,
            tolerance: 0.1,
        },
    )
    .expect("texel density");
    let (b, g, r) = (
        count_pixels(&density, is_blue),
        count_pixels(&density, is_green),
        count_pixels(&density, is_red),
    );
    assert!(
        b > 400 && g > 400 && r > 400,
        "under/within/over classes must all show (b={b}, g={g}, r={r})"
    );

    // Stretch the middle quad's UVs (0.5 -> 0.15): its classification moves from green to blue.
    let mut stretched = parts.clone();
    stretched[1].mesh = Arc::new(facing_quad(0.0, 0.15));
    let density_stretched = render_model_debug(
        &device,
        &stretched,
        bounds,
        0.0,
        0.0,
        SIZE,
        DebugViewMode::TexelDensity {
            target_px_per_m: 366.0,
            tolerance: 0.1,
        },
    )
    .expect("stretched density");
    assert!(
        count_pixels(&density_stretched, is_blue) > b + 300,
        "stretching the middle patch increases blue (under) pixels"
    );
    assert!(
        count_pixels(&density_stretched, is_green) < g / 2,
        "stretching the middle patch drops green (within) pixels"
    );

    // UV checker changes shading and responds to tile size.
    let fine = render_model_debug(
        &device,
        &parts,
        bounds,
        0.0,
        0.0,
        SIZE,
        DebugViewMode::UvChecker { tile_m: 0.1 },
    )
    .expect("uv checker fine");
    let coarse = render_model_debug(
        &device,
        &parts,
        bounds,
        0.0,
        0.0,
        SIZE,
        DebugViewMode::UvChecker { tile_m: 0.4 },
    )
    .expect("uv checker coarse");
    assert_ne!(fine.pixels, lit.pixels, "uv checker replaces lit shading");
    assert_ne!(fine.pixels, coarse.pixels, "tile_m changes checker pattern");

    // --- Normals-only mode: non-flat normal map distinguishes shading normals from geometric ---
    let base_png = png_rgba8(8, 8, |_, _| [180, 180, 180, 255]);
    // Strong tangent-space tilt (+X, +Y, +Z) so shading normal differs clearly from +Z.
    let tilted_normal_png = png_rgba8(8, 8, |_, _| [250, 220, 145, 255]);
    let flat_glb = root.join("assets/flat.glb");
    let bumped_glb = root.join("assets/bumped.glb");
    write_atomic(&flat_glb, &quad_glb_with_maps(Some(&base_png), None, None, None));
    write_atomic(
        &bumped_glb,
        &quad_glb_with_maps(Some(&base_png), Some(&tilted_normal_png), None, None),
    );

    let default_mat = Arc::new(CpuMaterial::default());
    let (flat_model, _) =
        load_gltf_model_with_report(&flat_glb, &default_mat, &|_| true, GltfLoadOptions::default())
            .expect("flat");
    let (bumped_model, bumped_maps) =
        load_gltf_model_with_report(&bumped_glb, &default_mat, &|_| true, GltfLoadOptions::default())
            .expect("bumped");
    assert!(find_slot(&bumped_maps, MapSlot::Normal).bound);

    let q_bounds = (flat_model.aabb_min, flat_model.aabb_max);
    let flat_normals = render_model_debug(
        &device,
        &flat_model.parts,
        q_bounds,
        0.0,
        0.0,
        SIZE,
        DebugViewMode::Normals,
    )
    .expect("flat normals");
    let bumped_normals = render_model_debug(
        &device,
        &bumped_model.parts,
        q_bounds,
        0.0,
        0.0,
        SIZE,
        DebugViewMode::Normals,
    )
    .expect("bumped normals");
    let center = OrbitCamera::framing(q_bounds, 0.0, 0.0)
        .project(Vec3::ZERO, [SIZE[0] as f32, SIZE[1] as f32])
        .expect("center projected");
    let flat_rgb = mean_rgb(&flat_normals, center, 8);
    let bumped_rgb = mean_rgb(&bumped_normals, center, 8);
    assert!(
        rgb_distance(flat_rgb, bumped_rgb) > 25.0,
        "non-flat normal map must shift shading normals vs geometric normals: flat={flat_rgb:?} bumped={bumped_rgb:?}"
    );
    // In normals mode, +X tilt shifts R higher relative to flat (+Z -> R~0.5 -> ~188 sRGB).
    assert!(
        bumped_rgb[0] > flat_rgb[0] + 15.0,
        "positive-X normal map raises red channel: flat={flat_rgb:?} bumped={bumped_rgb:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Acceptance 3: Default lit preview remains byte-identical, debug mode cannot leak through the
/// shared renderer to a later lit call, empty and collision-only models are handled, and
/// normal-map failure is reported truthfully.
#[test]
fn lit_is_byte_identical_no_debug_leak_and_edge_cases_and_normal_failure() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = gpu();
    let root = make_temp_project("model-debug-edge");
    let default_mat = Arc::new(CpuMaterial::default());

    // 1. Default lit preview byte-identical before and after every debug mode on the shared stage.
    let base_png = png_rgba8(8, 8, |_, _| [160, 180, 210, 255]);
    let tilted_normal_png = png_rgba8(8, 8, |_, _| [250, 220, 145, 255]);
    let ok_glb = root.join("assets/ok.glb");
    write_atomic(
        &ok_glb,
        &quad_glb_with_maps(Some(&base_png), Some(&tilted_normal_png), None, None),
    );
    let (ok_model, _) =
        load_gltf_model_with_report(&ok_glb, &default_mat, &|_| true, GltfLoadOptions::default())
            .expect("ok model");
    let bounds = (ok_model.aabb_min, ok_model.aabb_max);
    let scene = PreviewContext::default();
    let placed: Vec<PlacedPart<'_>> = ok_model
        .parts
        .iter()
        .map(|part| PlacedPart::new(part, Mat4::IDENTITY))
        .collect();

    let lit_before = render_model(&device, &ok_model.parts, bounds, 0.4, 0.25, SIZE).expect("lit before");
    let lit_explicit = render_model_debug(
        &device,
        &ok_model.parts,
        bounds,
        0.4,
        0.25,
        SIZE,
        DebugViewMode::Lit,
    )
    .expect("lit explicit");
    assert_eq!(
        lit_before.pixels, lit_explicit.pixels,
        "explicit Lit debug mode is byte-identical to render_model"
    );

    // Run several debug modes on the shared stage, then verify a plain lit call is byte-identical.
    for mode in [
        DebugViewMode::Normals,
        DebugViewMode::UvChecker { tile_m: 0.2 },
        DebugViewMode::TexelDensity {
            target_px_per_m: 512.0,
            tolerance: 0.1,
        },
        DebugViewMode::MaterialId,
        DebugViewMode::Wireframe,
    ] {
        assert!(is_stage_debug_view_supported(mode));
        let dbg = render_placed_part_overrides_debug(&device, &placed, bounds, 0.4, 0.25, SIZE, &scene, mode)
            .expect("debug render");
        assert_ne!(dbg.pixels, lit_before.pixels, "mode {mode:?} changes image");
        let lit_after =
            render_model(&device, &ok_model.parts, bounds, 0.4, 0.25, SIZE).expect("lit after debug");
        assert_eq!(
            lit_after.pixels, lit_before.pixels,
            "mode {mode:?} must not leak through the shared renderer"
        );
    }

    // Caller-owned renderer also resets lights_views after a debug call.
    let mut own = FrameRenderer::new();
    let _ = render_placed_part_overrides_debug_with(
        &mut own,
        &device,
        &placed,
        bounds,
        0.4,
        0.25,
        SIZE,
        &scene,
        DebugViewMode::Normals,
    )
    .expect("own normals");
    assert_eq!(
        own.lights_views_uniform(),
        regia_render::LightsViews::default().uniform(),
        "caller-owned renderer must not retain debug view_mode after call"
    );

    // 2. Normal-map failure reporting (16-bit normal map fails to bind; normals view is flat).
    let bad_normal_16 = png_rgba16(8, 8, [65000, 56000, 37000, 65535]);
    let bad_nrm_glb = root.join("assets/bad_normal.glb");
    let no_nrm_glb = root.join("assets/no_normal.glb");
    write_atomic(
        &bad_nrm_glb,
        &quad_glb_with_maps(Some(&base_png), Some(&bad_normal_16), None, None),
    );
    write_atomic(
        &no_nrm_glb,
        &quad_glb_with_maps(Some(&base_png), None, None, None),
    );
    let (bad_model, bad_maps) =
        load_gltf_model_with_report(&bad_nrm_glb, &default_mat, &|_| true, GltfLoadOptions::default())
            .expect("bad normal glb loads");
    let bad_nrm_slot = find_slot(&bad_maps, MapSlot::Normal);
    assert!(bad_nrm_slot.requested);
    assert!(!bad_nrm_slot.bound);
    assert!(bad_nrm_slot.is_normal_failure());
    assert_eq!(bad_nrm_slot.status, LoadedMapStatus::Unsupported);
    assert_eq!(bad_nrm_slot.size, None);
    assert_eq!(bad_nrm_slot.reason.as_deref(), Some("unsupported_image_format"));
    assert!(bad_model.parts[0].material.normal_map.is_none());
    let (no_nrm_model, _) =
        load_gltf_model_with_report(&no_nrm_glb, &default_mat, &|_| true, GltfLoadOptions::default())
            .expect("no normal glb loads");
    let bad_nrm_img = render_model_debug(
        &device,
        &bad_model.parts,
        bounds,
        0.0,
        0.0,
        SIZE,
        DebugViewMode::Normals,
    )
    .expect("bad normal render");
    let no_nrm_img = render_model_debug(
        &device,
        &no_nrm_model.parts,
        bounds,
        0.0,
        0.0,
        SIZE,
        DebugViewMode::Normals,
    )
    .expect("no normal render");
    assert_eq!(
        bad_nrm_img.pixels, no_nrm_img.pixels,
        "failed normal map renders flat geometric normals, identical to no normal map"
    );

    // 3. Empty model and collision-only model.
    let empty_path = root.join("assets/empty.glb");
    let collision_path = root.join("assets/collision_only.glb");
    write_atomic(&empty_path, &empty_glb());
    write_atomic(&collision_path, &collision_only_glb());

    assert!(
        load_gltf_model_with_report(&empty_path, &default_mat, &|_| true, GltfLoadOptions::default())
            .is_err(),
        "empty GLB has no triangles"
    );
    let empty_report = ModelReport::from_file(&empty_path, ModelClass::Prop).expect("empty report");
    assert!(empty_report.compose_loaded_maps(&[]).is_empty());

    assert!(
        load_gltf_model_with_report(
            &collision_path,
            &default_mat,
            &|_| true,
            GltfLoadOptions::default()
        )
        .is_err(),
        "collision-only GLB is refused when keep_collision_nodes is false"
    );
    let (coll_model, coll_maps) = load_gltf_model_with_report(
        &collision_path,
        &default_mat,
        &|_| true,
        GltfLoadOptions {
            keep_collision_nodes: true,
        },
    )
    .expect("collision-only GLB loads with keep_collision_nodes");
    assert!(coll_model.parts.is_empty());
    assert!(!coll_model.collision_parts.is_empty());
    let coll_base = find_slot(&coll_maps, MapSlot::BaseColor);
    assert!(!coll_base.used && !coll_base.bound);
    // Rendering an empty visible parts slice in debug modes succeeds and does not leak state.
    let empty_bounds = (coll_model.aabb_min, coll_model.aabb_max);
    for mode in [
        DebugViewMode::Lit,
        DebugViewMode::Normals,
        DebugViewMode::UvChecker { tile_m: 0.25 },
        DebugViewMode::TexelDensity {
            target_px_per_m: 512.0,
            tolerance: 0.1,
        },
    ] {
        let img = render_model_debug(&device, &coll_model.parts, empty_bounds, 0.0, 0.0, SIZE, mode)
            .expect("empty visible parts render");
        assert_eq!([img.width() as u32, img.height() as u32], SIZE);
    }
    let lit_final =
        render_placed_part_overrides(&device, &placed, bounds, 0.4, 0.25, SIZE, &scene).expect("final lit");
    assert_eq!(lit_final.pixels, lit_before.pixels);

    let _ = std::fs::remove_dir_all(&root);
}

fn quad_part(uv_extent: f32) -> ModelPart {
    ModelPart {
        mesh: Arc::new(facing_quad(0.0, uv_extent)),
        material: Arc::new(CpuMaterial::default()),
        material_name: "quad".to_string(),
    }
}

const QUAD_BOUNDS: (Vec3, Vec3) = (Vec3::new(-0.7, -0.7, -0.1), Vec3::new(0.7, 0.7, 0.1));

fn render_own(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    part: &ModelPart,
    yaw: f32,
    mode: DebugViewMode,
) -> egui::ColorImage {
    render_placed_part_overrides_debug_with(
        renderer,
        device,
        &[PlacedPart::new(part, Mat4::IDENTITY)],
        QUAD_BOUNDS,
        yaw,
        0.2,
        SIZE,
        &PreviewContext::default(),
        mode,
    )
    .expect("stage render")
}

/// A surface debug twin (UV checker, texel density, material id) is resident across calls: once
/// warm, orbiting the stage in the same mode uploads no geometry. A later model whose same-size
/// twin may take a dropped twin's address still draws its own twin, not the stale buffer.
#[test]
fn debug_twins_stay_resident_across_calls_and_never_alias_a_dropped_twin() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = gpu();
    for mode in [
        DebugViewMode::UvChecker { tile_m: 0.0 },
        DebugViewMode::TexelDensity {
            target_px_per_m: 512.0,
            tolerance: 0.1,
        },
        DebugViewMode::MaterialId,
    ] {
        let part = quad_part(1.0);
        let mut own = FrameRenderer::new();
        // Warm pipelines, the stage meshes and the twin.
        let _ = render_own(&mut own, &device, &part, 0.0, mode);
        let _ = render_own(&mut own, &device, &part, 0.1, mode);
        let warm = own.cache_stats();
        for step in 2..6 {
            let _ = render_own(&mut own, &device, &part, step as f32 * 0.1, mode);
        }
        let after = own.cache_stats();
        assert_eq!(
            after.mesh_uploads, warm.mesh_uploads,
            "{mode:?}: an unchanged debug twin uploads no geometry on later calls"
        );
        assert_eq!(after.meshes, warm.meshes, "{mode:?}: no new resident mesh");
    }

    // Stale-buffer guard: draw one quad's checker twin, drop the model, then draw a quad with the
    // same byte size but four times the UV extent on the same renderer. It must match a fresh
    // renderer's image of the second quad, not the first quad's resident twin.
    let mode = DebugViewMode::UvChecker { tile_m: 0.0 };
    let mut own = FrameRenderer::new();
    let first = quad_part(1.0);
    let first_image = render_own(&mut own, &device, &first, 0.0, mode);
    drop(first);
    let second = quad_part(4.0);
    let second_image = render_own(&mut own, &device, &second, 0.0, mode);
    let mut fresh = FrameRenderer::new();
    let second_fresh = render_own(&mut fresh, &device, &second, 0.0, mode);
    assert_ne!(
        first_image.pixels, second_fresh.pixels,
        "the two checker scales draw differently"
    );
    assert_eq!(
        second_image.pixels, second_fresh.pixels,
        "the second model draws its own twin, not the dropped model's resident buffer"
    );
}

/// `DebugViewMode::Lit` leaves a caller-owned renderer's gizmos in place, as
/// `render_placed_part_overrides_with` always has; a non-lit mode resets them to none.
#[test]
fn lit_keeps_caller_gizmos_and_non_lit_modes_reset_them() {
    use regia_render::gizmos::{GizmoBatch, GizmoFrame, GizmoLineConfig, GizmoSegment};
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = gpu();
    let part = quad_part(1.0);
    let placed = [PlacedPart::new(&part, Mat4::IDENTITY)];
    let scene = PreviewContext::default();
    let lit = |renderer: &mut FrameRenderer| {
        render_placed_part_overrides_with(renderer, &device, &placed, QUAD_BOUNDS, 0.0, 0.2, SIZE, &scene)
            .expect("lit render")
    };
    let mut own = FrameRenderer::new();
    let clean = lit(&mut own);

    let red = [1.0, 0.0, 0.0, 1.0];
    let line = GizmoFrame {
        batches: vec![GizmoBatch {
            world_from_local: Mat4::IDENTITY,
            line: GizmoLineConfig {
                width: 8.0,
                ..GizmoLineConfig::default()
            },
            depth_bias: 0.0,
            on_top: true,
            segments: Arc::from(vec![GizmoSegment {
                a: [-0.6, 0.0, 0.2],
                b: [0.6, 0.0, 0.2],
                color_a: red,
                color_b: red,
            }]),
            joints: Arc::from(Vec::new()),
        }],
        labels: Vec::new(),
    };
    own.set_gizmos(Some(Arc::new(line)));
    let with_gizmo = lit(&mut own);
    assert_ne!(
        with_gizmo.pixels, clean.pixels,
        "a lit stage render keeps the caller's gizmos"
    );
    let again = lit(&mut own);
    assert_eq!(again.pixels, with_gizmo.pixels, "lit renders are repeatable");

    let _ = render_own(&mut own, &device, &part, 0.0, DebugViewMode::Normals);
    let after_debug = lit(&mut own);
    assert_eq!(
        after_debug.pixels, clean.pixels,
        "a non-lit render resets gizmos and views to the lit defaults"
    );
}

/// Agent surface: `editor.model_preview` exposes `debug_view` selection and `loaded_maps`, keeps
/// default lit output byte-identical, refuses unsupported debug views with a documented reason,
/// and never leaks debug mode across calls.
#[test]
fn model_preview_agent_exposes_debug_view_and_loaded_maps() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = gpu();
    let root = make_temp_project("model-debug-agent");
    let base_png = png_rgba8(16, 8, |_, _| [190, 140, 100, 255]);
    let normal_png = png_rgba8(8, 8, |_, _| [245, 210, 150, 255]);
    let ao_png = png_rgba8(4, 4, |_, _| [200, 200, 200, 255]);
    let unsupported_emissive = png_rgba16(12, 12, [65535, 0, 0, 65535]);
    write_atomic(
        &root.join("assets/panel.glb"),
        &quad_glb_with_maps(
            Some(&base_png),
            Some(&normal_png),
            Some(&ao_png),
            Some(&unsupported_emissive),
        ),
    );
    write_atomic(&root.join("assets/empty.glb"), &empty_glb());
    write_atomic(&root.join("assets/collision.glb"), &collision_only_glb());

    let mut world = agent_world(&root, device);

    let plain = call_preview(
        &mut world,
        json!({ "path": "assets/panel.glb", "width": 160, "height": 120, "yaw": 0.0, "pitch": 0.0 }),
    )
    .expect("plain preview");
    assert_eq!(plain["debug_view"], "lit");

    let loaded_maps = plain["loaded_maps"].as_array().expect("loaded_maps array");
    assert_eq!(loaded_maps.len(), 5);
    let slot_row = |slot: &str| {
        loaded_maps
            .iter()
            .find(|m| m["slot"] == slot)
            .unwrap_or_else(|| panic!("missing {slot} in {loaded_maps:?}"))
    };
    assert_eq!(slot_row("base_color")["bound"], json!(true));
    assert_eq!(slot_row("base_color")["size"], json!([16, 8]));
    assert_eq!(slot_row("normal")["bound"], json!(true));
    assert_eq!(slot_row("normal")["size"], json!([8, 8]));
    assert_eq!(slot_row("occlusion")["bound"], json!(true));
    assert_eq!(slot_row("occlusion")["size"], json!([4, 4]));
    assert_eq!(slot_row("orm")["requested"], json!(false));
    assert_eq!(slot_row("orm")["bound"], json!(false));
    assert_eq!(slot_row("emissive")["requested"], json!(true));
    assert_eq!(slot_row("emissive")["bound"], json!(false));
    assert_eq!(slot_row("emissive")["status"], json!("unsupported"));
    assert_eq!(slot_row("emissive")["size"], json!(null));
    assert_eq!(slot_row("emissive")["reason"], json!("unsupported_image_format"));

    // Explicit `lit` is byte-identical to omitted `debug_view`.
    let explicit_lit = call_preview(
        &mut world,
        json!({ "path": "assets/panel.glb", "width": 160, "height": 120, "yaw": 0.0, "pitch": 0.0, "debug_view": "lit" }),
    )
    .expect("explicit lit");
    assert_eq!(explicit_lit["png_base64"], plain["png_base64"]);

    // Debug views render and differ from lit.
    for (name, extra) in [
        (
            "texel_density",
            json!({ "target_px_per_m": 512.0, "tolerance": 0.1 }),
        ),
        ("uv_checker", json!({ "tile_m": 0.25 })),
        ("normals", json!({})),
    ] {
        let mut params = json!({
            "path": "assets/panel.glb",
            "width": 160,
            "height": 120,
            "yaw": 0.0,
            "pitch": 0.0,
            "debug_view": name,
        });
        for (k, v) in extra.as_object().expect("extra object") {
            params[k] = v.clone();
        }
        let reply = call_preview(&mut world, params).expect(name);
        assert_eq!(reply["debug_view"], json!(name));
        assert_ne!(
            reply["png_base64"], plain["png_base64"],
            "{name} differs from lit"
        );
        assert_eq!(reply["loaded_maps"], plain["loaded_maps"]);
    }

    // No leak back to lit.
    let lit_again = call_preview(
        &mut world,
        json!({ "path": "assets/panel.glb", "width": 160, "height": 120, "yaw": 0.0, "pitch": 0.0 }),
    )
    .expect("lit again");
    assert_eq!(lit_again["png_base64"], plain["png_base64"]);

    // Unsupported/unknown debug views are refused with `debug_view_unsupported`.
    for bad in ["unknown_mode", "cloud_shadow_map", "lightmap_only"] {
        let (reason, _) = call_preview(
            &mut world,
            json!({ "path": "assets/panel.glb", "debug_view": bad }),
        )
        .expect_err("refused");
        assert_eq!(reason, "debug_view_unsupported", "{bad}");
    }

    // A GLB without triangles returns `model_load_failed`; one with only a hull shows the hull.
    let (reason, _) = call_preview(&mut world, json!({ "path": "assets/empty.glb" })).expect_err("refused");
    assert_eq!(reason, "model_load_failed");
    let hull = call_preview(&mut world, json!({ "path": "assets/collision.glb" })).expect("hull preview");
    assert!(hull["png_base64"].as_str().is_some_and(|png| !png.is_empty()));
    assert_eq!(
        hull["objects"].as_array().map(Vec::len),
        Some(1),
        "{}",
        hull["objects"]
    );

    let _ = std::fs::remove_dir_all(&root);
}
