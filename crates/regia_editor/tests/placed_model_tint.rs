// SPDX-License-Identifier: MPL-2.0
//! The off-screen model stage with per-part placement and tint.
//!
//! Two parts share one box mesh and carry two materials. A part moves by its matrix, another is
//! tinted by a per-instance override, and only the targeted part's pixels change. Matrix and tint
//! edits upload no geometry or material and create no GPU object. Switching the tint off, or
//! rendering a second model through the shared stage, leaves no override behind.

use std::sync::{Arc, Mutex};

use glam::{Mat4, Vec3};
use regia_agent::extension::AgentExtension;
use regia_app::prelude::World;
use regia_editor::asset_viewer::{
    OrbitCamera, PLACED_PART_OBJECT_KEY_BASE, PlacedPart, placed_part_object_key,
    render_placed_part_overrides, render_placed_part_overrides_with, render_placed_parts_scene,
};
use regia_editor::mesh_source::ModelPart;
use regia_editor::preview_scene::PreviewContext;
use regia_render::{CpuMesh, FrameRenderer, LabMaterial, RenderDevice, RenderOverride, frame_path_counters};
use serde_json::{Value, json};

const SIZE: [u32; 2] = [256, 160];
/// Wide enough for every placement below, so the camera never moves between renders.
const BOUNDS: (Vec3, Vec3) = (Vec3::new(-2.6, -1.6, -1.2), Vec3::new(2.6, 1.6, 1.2));
const LEFT: Vec3 = Vec3::new(-1.3, 0.0, 0.0);
const RIGHT: Vec3 = Vec3::new(1.3, 0.0, 0.0);

/// The frame path counters and the shared stage are process-wide: one test renders at a time.
static STAGE: Mutex<()> = Mutex::new(());

fn gpu() -> Option<RenderDevice> {
    match RenderDevice::shared_headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skipped: no headless GPU adapter ({err})");
            None
        }
    }
}

fn part(mesh: &Arc<CpuMesh>, color: [f32; 4]) -> ModelPart {
    ModelPart {
        mesh: mesh.clone(),
        material: Arc::new(LabMaterial {
            base_color: color,
            metallic: 0.0,
            roughness: 0.8,
            ..LabMaterial::default()
        }),
        material_name: "m".into(),
    }
}

fn box_mesh() -> Arc<CpuMesh> {
    let (vertices, indices) = regia_render::box_mesh([0.5, 0.5, 0.5]);
    Arc::new(CpuMesh { vertices, indices })
}

/// Mean RGB over a square window around `center`, as 0..255 floats.
fn mean(image: &egui::ColorImage, center: [f32; 2], radius: i32) -> [f32; 3] {
    let (w, h) = (image.width() as i32, image.height() as i32);
    let (cx, cy) = (center[0].round() as i32, center[1].round() as i32);
    let mut sum = [0.0f32; 3];
    let mut n = 0.0;
    for y in (cy - radius).max(0)..=(cy + radius).min(h - 1) {
        for x in (cx - radius).max(0)..=(cx + radius).min(w - 1) {
            let c = image.pixels[(y * w + x) as usize];
            sum[0] += f32::from(c.r());
            sum[1] += f32::from(c.g());
            sum[2] += f32::from(c.b());
            n += 1.0;
        }
    }
    sum.map(|s| s / n)
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn screen(point: Vec3) -> [f32; 2] {
    let camera = OrbitCamera::framing(BOUNDS, 0.0, 0.0);
    camera
        .project(point, [SIZE[0] as f32, SIZE[1] as f32])
        .expect("in front of the camera")
}

fn render(renderer: &mut FrameRenderer, device: &RenderDevice, parts: &[PlacedPart<'_>]) -> egui::ColorImage {
    render_placed_part_overrides_with(
        renderer,
        device,
        parts,
        BOUNDS,
        0.0,
        0.0,
        SIZE,
        &PreviewContext::default(),
    )
    .expect("off-screen render")
}

struct Pair {
    left: ModelPart,
    right: ModelPart,
}

fn pair() -> Pair {
    let mesh = box_mesh();
    Pair {
        left: part(&mesh, [0.15, 0.45, 0.85, 1.0]),
        right: part(&mesh, [0.55, 0.55, 0.55, 1.0]),
    }
}

#[test]
fn a_moved_part_and_a_tinted_part_change_only_their_own_pixels() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let Pair { left, right } = pair();
    let mut renderer = FrameRenderer::new();
    let at = |p: Vec3| Mat4::from_translation(p);

    let base = render(
        &mut renderer,
        &device,
        &[
            PlacedPart::new(&left, at(LEFT)),
            PlacedPart::new(&right, at(RIGHT)),
        ],
    );
    let (left_home, right_home) = (screen(LEFT), screen(RIGHT));
    let left_color = mean(&base, left_home, 3);
    let right_color = mean(&base, right_home, 3);

    // The left part rises and turns: its old spot shows the stage, its new spot shows the part.
    let raised = LEFT + Vec3::new(0.0, 1.0, 0.0);
    let moved = render(
        &mut renderer,
        &device,
        &[
            PlacedPart::new(&left, at(raised) * Mat4::from_rotation_y(0.7)),
            PlacedPart::new(&right, at(RIGHT)),
        ],
    );
    assert!(
        distance(mean(&moved, left_home, 3), left_color) > 40.0,
        "the part's old spot must change"
    );
    let new_spot = mean(&moved, screen(raised), 3);
    assert!(
        new_spot[2] > new_spot[0] + 30.0,
        "the part's new spot shows its blue material: {new_spot:?}"
    );
    assert!(
        distance(mean(&moved, right_home, 3), right_color) < 3.0,
        "the other part stays put"
    );

    // Tint the right part red; the left part and the right part's material stay as they were.
    let tinted = render(
        &mut renderer,
        &device,
        &[
            PlacedPart::new(&left, at(LEFT)),
            PlacedPart::new(&right, at(RIGHT)).with_override(RenderOverride::tinted([1.0, 0.25, 0.25, 1.0])),
        ],
    );
    let red = mean(&tinted, right_home, 3);
    assert!(
        red[0] > red[1] * 1.6 && red[0] > red[2] * 1.6,
        "red dominates: {red:?}"
    );
    assert!(
        distance(mean(&tinted, left_home, 3), left_color) < 3.0,
        "the untinted part keeps its look"
    );
    assert_eq!(
        right.material.base_color,
        [0.55, 0.55, 0.55, 1.0],
        "the shared material is untouched"
    );
    assert_eq!(Arc::strong_count(&right.material), 1, "no material copy is alive");

    // Tint off: the first frame again, byte for byte.
    let off = render(
        &mut renderer,
        &device,
        &[
            PlacedPart::new(&left, at(LEFT)),
            PlacedPart::new(&right, at(RIGHT)).with_override(RenderOverride::default()),
        ],
    );
    assert_eq!(
        off.pixels, base.pixels,
        "clearing the tint restores the frame exactly"
    );
    assert_eq!(renderer.render_override_count(), 0);
}

#[test]
fn matrix_and_tint_edits_upload_nothing_and_create_no_gpu_objects() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let Pair { left, right } = pair();
    let mut renderer = FrameRenderer::new();
    let frame = |renderer: &mut FrameRenderer, step: f32, tint: Option<[f32; 4]>| {
        let spin = Mat4::from_rotation_y(step * 0.3);
        let lift = Mat4::from_translation(LEFT + Vec3::new(0.0, step * 0.2, 0.0));
        let mut second = PlacedPart::new(&right, Mat4::from_translation(RIGHT) * spin);
        if let Some(color) = tint {
            second = second.with_override(RenderOverride::tinted(color));
        }
        let _ = render(renderer, &device, &[PlacedPart::new(&left, lift * spin), second]);
    };
    // Warm the pipelines and the resident geometry, once with and once without a tint.
    frame(&mut renderer, 0.0, None);
    frame(&mut renderer, 1.0, Some([1.0, 0.4, 0.4, 1.0]));
    frame(&mut renderer, 2.0, None);

    let cache = renderer.cache_stats();
    let before = frame_path_counters();
    for step in 3..11 {
        let tint = (step % 2 == 0).then_some([1.0, 0.2 * (step as f32 / 10.0), 0.9, 1.0]);
        frame(&mut renderer, step as f32, tint);
    }
    let created = frame_path_counters().since(before);
    let after = renderer.cache_stats();
    assert_eq!(after.mesh_uploads, cache.mesh_uploads, "no geometry re-upload");
    assert_eq!(
        after.material_uploads, cache.material_uploads,
        "no material or texture re-upload"
    );
    assert_eq!(after.meshes, cache.meshes, "no new resident mesh");
    // Two parts on one mesh make the same resident set as one part: the mesh is stored once.
    let mut solo = FrameRenderer::new();
    let _ = render(
        &mut solo,
        &device,
        &[PlacedPart::new(&left, Mat4::from_translation(LEFT))],
    );
    assert_eq!(
        cache.meshes,
        solo.cache_stats().meshes,
        "both parts share one resident mesh"
    );
    assert_eq!(
        (created.buffers, created.bind_groups, created.pipelines),
        (0, 0, 0),
        "edits create no GPU buffer, bind group or pipeline"
    );
    assert_eq!(Arc::strong_count(&right.material), 1, "no material copy is alive");
}

#[test]
fn an_override_does_not_outlive_its_call_or_leak_into_another_model() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let Pair { left, right } = pair();
    let scene = PreviewContext::default();
    let at = |p: Vec3| Mat4::from_translation(p);

    // A second model on the shared stage: it reuses the same part slots the first model tints.
    let other_mesh = box_mesh();
    let other = [
        part(&other_mesh, [0.7, 0.2, 0.2, 1.0]),
        part(&other_mesh, [0.2, 0.7, 0.3, 1.0]),
    ];
    let other_placed = [(&other[0], at(LEFT)), (&other[1], at(RIGHT))];
    let before =
        render_placed_parts_scene(&device, &other_placed, BOUNDS, 0.0, 0.0, SIZE, &scene).expect("render");

    // A ghost and a tint through the shared stage.
    let ghosted = render_placed_part_overrides(
        &device,
        &[
            PlacedPart::new(&left, at(LEFT)).with_override(RenderOverride::tinted([1.0, 0.2, 0.2, 1.0])),
            PlacedPart::new(&right, at(RIGHT)).with_override(RenderOverride::ghost(0.35)),
        ],
        BOUNDS,
        0.0,
        0.0,
        SIZE,
        &scene,
    )
    .expect("render");
    let plain = render_placed_part_overrides(
        &device,
        &[
            PlacedPart::new(&left, at(LEFT)),
            PlacedPart::new(&right, at(RIGHT)),
        ],
        BOUNDS,
        0.0,
        0.0,
        SIZE,
        &scene,
    )
    .expect("render");
    // The ghost lets the stage show through: its pixels sit nearer the stage behind the part (the same
    // frame without that part) than the opaque part's.
    let without = render_placed_part_overrides(
        &device,
        &[PlacedPart::new(&left, at(LEFT))],
        BOUNDS,
        0.0,
        0.0,
        SIZE,
        &scene,
    )
    .expect("render");
    let backdrop = mean(&without, screen(RIGHT), 3);
    let (solid, faded) = (mean(&plain, screen(RIGHT), 3), mean(&ghosted, screen(RIGHT), 3));
    assert!(
        distance(faded, backdrop) < distance(solid, backdrop) - 10.0,
        "ghost fades the part"
    );
    assert!(distance(faded, backdrop) > 1.0, "a ghost is still drawn");

    // The legacy call, after the overrides: the same pixels as before, and as a clean stage.
    let after =
        render_placed_parts_scene(&device, &other_placed, BOUNDS, 0.0, 0.0, SIZE, &scene).expect("render");
    assert_eq!(
        after.pixels, before.pixels,
        "the default call is unchanged by earlier overrides"
    );
    let mut clean = FrameRenderer::new();
    let identity: Vec<PlacedPart<'_>> = other_placed
        .iter()
        .map(|(part, model)| PlacedPart::new(part, *model))
        .collect();
    let fresh = render(&mut clean, &device, &identity);
    assert_eq!(
        fresh.pixels, before.pixels,
        "the override entry point at identity equals the legacy call"
    );
}

#[test]
fn part_keys_are_stable_by_slice_position_and_clear_of_the_stage_meshes() {
    assert_eq!(placed_part_object_key(0), PLACED_PART_OBJECT_KEY_BASE);
    assert_eq!(placed_part_object_key(7), PLACED_PART_OBJECT_KEY_BASE + 7);
    // The floor, grid, backdrop and sky keys sit at 0x00ed_17c1..=0x00ed_17c9 and 0xed17_1006.
    let stage = 0x00ed_17c1..=0x00ed_17c9u64;
    let sky = 0xed17_1006u64;
    for index in 0..4096 {
        let key = placed_part_object_key(index);
        assert!(!stage.contains(&key), "part {index} collides with the stage");
        assert_ne!(key, sky, "part {index} collides with the sky");
    }
}

#[test]
fn caller_owned_renderer_has_no_lingering_overrides_after_render() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let Pair { left, right } = pair();
    let mut renderer = FrameRenderer::new();
    let at = |p: Vec3| Mat4::from_translation(p);

    let tinted = render(
        &mut renderer,
        &device,
        &[
            PlacedPart::new(&left, at(LEFT)),
            PlacedPart::new(&right, at(RIGHT)).with_override(RenderOverride::tinted([1.0, 0.25, 0.25, 1.0])),
        ],
    );
    let red = mean(&tinted, screen(RIGHT), 3);
    assert!(
        red[0] > red[1] * 1.6 && red[0] > red[2] * 1.6,
        "red dominates while the override is active: {red:?}"
    );
    assert_eq!(
        renderer.render_override_count(),
        0,
        "overrides must be cleared before returning to the caller"
    );
}

/// Two nodes of one quad mesh each: node 0 "Hood" (blue) at -x, node 1 "Wheel" (grey) at +x, and
/// node 2 "socket_tip", a child of the hood with no mesh (in the default scene, draws nothing).
fn two_node_glb() -> Vec<u8> {
    let quad: [f32; 18] = [
        -0.5, -0.5, 0.0, 0.5, -0.5, 0.0, 0.5, 0.5, 0.0, -0.5, -0.5, 0.0, 0.5, 0.5, 0.0, -0.5, 0.5, 0.0,
    ];
    let bin: Vec<u8> = quad.iter().flat_map(|v| v.to_le_bytes()).collect();
    let json = serde_json::json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0, 1] }],
        "nodes": [
            { "name": "Hood", "mesh": 0, "translation": [-1.3, 0.0, 0.0], "children": [2] },
            { "name": "Wheel", "mesh": 1, "translation": [1.3, 0.0, 0.0] },
            { "name": "socket_tip", "translation": [0.0, 1.0, 0.0] }
        ],
        "materials": [
            { "name": "Paint", "pbrMetallicRoughness": { "baseColorFactor": [0.15, 0.45, 0.85, 1.0] } },
            { "name": "Rubber", "pbrMetallicRoughness": { "baseColorFactor": [0.55, 0.55, 0.55, 1.0] } }
        ],
        "meshes": [
            { "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }] },
            { "primitives": [{ "attributes": { "POSITION": 0 }, "material": 1 }] }
        ],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 6, "type": "VEC3",
            "min": [-0.5, -0.5, 0.0], "max": [0.5, 0.5, 0.0]
        }]
    });
    let mut json_bytes = serde_json::to_vec(&json).expect("fixture json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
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

fn call(world: &mut World, params: Value) -> Result<Value, (String, String)> {
    let extension = world.resource::<AgentExtension>().clone();
    let Some((_, handler)) = extension.method("editor.model_preview") else {
        return Err(("not_registered".into(), String::new()));
    };
    handler(world, &params).map_err(|e| {
        let data = e.data.as_ref();
        let text = |key: &str| {
            data.and_then(|d| d.get(key))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        (text("reason"), e.message.clone())
    })
}

#[test]
fn model_preview_places_and_tints_node_parts_through_the_agent_protocol() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let root = regia_test_utils::unique_temp_dir("model-preview-agent");
    std::fs::create_dir_all(root.join("assets")).expect("assets dir");
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"g\"\n").expect("manifest");
    let glb = root.join("assets/pair.glb");
    let tmp = root.join("assets/pair.glb.tmp");
    std::fs::write(&tmp, two_node_glb()).expect("glb");
    std::fs::rename(&tmp, &glb).expect("glb rename");

    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    world.insert_resource(device);
    regia_editor::agent_ext::install(&mut world);

    let base = json!({ "path": "assets/pair.glb", "width": 160, "height": 120, "pad": 1.5 });
    let with = |placements: Value| {
        let mut params = base.clone();
        params["placements"] = placements;
        params
    };
    let plain = call(&mut world, base.clone()).expect("plain preview");
    assert_eq!(plain["mime"], "image/png");
    assert!(
        plain["png_base64"]
            .as_str()
            .is_some_and(|png| png.starts_with("iVBORw0KGgo")),
        "a PNG"
    );
    let objects = plain["objects"].as_array().expect("objects");
    assert_eq!(objects.len(), 2, "two drawn parts: {plain}");
    assert_eq!(objects[0]["object_key"], json!(placed_part_object_key(0)));
    assert_eq!(objects[1]["object_key"], json!(placed_part_object_key(1)));
    assert_eq!(
        (objects[0]["node"].as_u64(), objects[1]["node"].as_u64()),
        (Some(0), Some(1))
    );
    assert_eq!(objects[1]["placed"], json!(false));

    let identity = call(
        &mut world,
        with(json!([{ "node": 1 }, { "node": 0, "part": 0, "scale": 1 }])),
    )
    .expect("identity placements");
    assert_eq!(
        identity["png_base64"], plain["png_base64"],
        "an identity placement draws as authored"
    );

    let tinted = call(
        &mut world,
        with(json!([{ "node": 1, "tint": [1.0, 0.2, 0.2, 1.0] }])),
    )
    .expect("tint");
    assert_ne!(
        tinted["png_base64"], plain["png_base64"],
        "the tint changes the image"
    );
    assert_eq!(tinted["objects"][1]["placed"], json!(true));
    let echoed: Vec<f64> = tinted["objects"][1]["override"]["tint"]
        .as_array()
        .expect("tint array")
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    // The method stores the tint as f32 and echoes it widened to f64, so the
    // echo equals the f32 input exactly, not the f64 literal.
    assert_eq!(
        echoed,
        [1.0_f32, 0.2, 0.2, 1.0].map(f64::from),
        "the echoed tint is the f32 tint that was applied"
    );
    let moved = call(
        &mut world,
        with(json!([{ "node": 0, "space": "node", "translate": [0.0, 0.9, 0.0], "rotate": [0, 40, 0] }])),
    )
    .expect("move");
    assert_ne!(
        moved["png_base64"], plain["png_base64"],
        "the move changes the image"
    );
    assert_ne!(moved["png_base64"], tinted["png_base64"]);
    let back = call(&mut world, base.clone()).expect("plain again");
    assert_eq!(
        back["png_base64"], plain["png_base64"],
        "nothing is left behind by earlier calls"
    );

    for (placements, reason) in [
        (json!([{ "node": 9 }]), "node_not_in_scene"),
        (json!([{ "node": 2 }]), "node_has_no_geometry"),
        (json!([{ "node": 0, "part": 3 }]), "part_not_in_node"),
        (json!([{ "node": 0, "translate": [1, 2] }]), "placement_invalid"),
        (json!([{ "node": 0, "tint": [2, 0, 0, 1] }]), "placement_invalid"),
        (
            json!([{ "node": 0, "colour": [1, 0, 0, 1] }]),
            "placement_invalid",
        ),
    ] {
        let (got, message) = call(&mut world, with(placements.clone())).expect_err("refused");
        assert_eq!(got, reason, "{placements}: {message}");
    }
    let (got, _) = call(&mut world, json!({ "path": "assets/missing.glb" })).expect_err("refused");
    assert_eq!(got, "model_load_failed");
    let _ = std::fs::remove_dir_all(&root);
}

fn decode_agent_png(reply: &Value) -> egui::ColorImage {
    let encoded = reply["png_base64"].as_str().expect("png_base64 string");
    let bytes = regia_editor::reference::base64_decode(encoded).expect("valid base64");
    let rgba = image::load_from_memory(&bytes).expect("valid PNG").to_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    egui::ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw())
}

fn reply_bounds(reply: &Value) -> (Vec3, Vec3) {
    let vec3 = |key: &str| {
        let arr = reply["bounds"][key].as_array().expect("bounds vec3");
        Vec3::new(
            arr[0].as_f64().expect("x") as f32,
            arr[1].as_f64().expect("y") as f32,
            arr[2].as_f64().expect("z") as f32,
        )
    };
    (vec3("min"), vec3("max"))
}

#[test]
fn model_preview_applies_tint_and_move_to_the_named_node_and_validates_dimensions() {
    let _stage = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let root = regia_test_utils::unique_temp_dir("model-preview-node-order");
    std::fs::create_dir_all(root.join("assets")).expect("assets dir");
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"g\"\n").expect("manifest");
    let glb = root.join("assets/pair.glb");
    let tmp = root.join("assets/pair.glb.tmp");
    std::fs::write(&tmp, two_node_glb()).expect("glb");
    std::fs::rename(&tmp, &glb).expect("glb rename");

    let mut world = World::new();
    world.init_resource::<regia_editor::command::UndoStack>();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    world.insert_resource(device);
    regia_editor::agent_ext::install(&mut world);

    // Front-on view (yaw = 0, pitch = 0): node 0 ("Hood", blue) is at LEFT (-x),
    // node 1 ("Wheel", grey) is at RIGHT (+x). Because the scene has two roots [0, 1],
    // `load_gltf_model_nodes` lists them in reverse bake order [1, 0, 2].
    let base = json!({
        "path": "assets/pair.glb",
        "width": SIZE[0],
        "height": SIZE[1],
        "yaw": 0.0,
        "pitch": 0.0,
        "pad": 1.2,
    });
    let with = |placements: Value| {
        let mut params = base.clone();
        params["placements"] = placements;
        params
    };

    let plain_reply = call(&mut world, base.clone()).expect("plain preview");
    let bounds = reply_bounds(&plain_reply);
    let camera = OrbitCamera::framing(bounds, 0.0, 0.0);
    let project = |p: Vec3| {
        camera
            .project(p, [SIZE[0] as f32, SIZE[1] as f32])
            .expect("in front of camera")
    };
    let (left_px, right_px) = (project(LEFT), project(RIGHT));
    let plain = decode_agent_png(&plain_reply);
    let left_base = mean(&plain, left_px, 3);
    let right_base = mean(&plain, right_px, 3);
    assert!(
        left_base[2] > left_base[0] + 25.0,
        "node 0 (Hood) at LEFT starts blue: {left_base:?}"
    );
    assert!(
        (right_base[0] - right_base[2]).abs() < 20.0,
        "node 1 (Wheel) at RIGHT starts neutral grey: {right_base:?}"
    );

    // Tinting node 1 (Wheel, RIGHT) must turn RIGHT red and leave LEFT (Hood, node 0) unchanged.
    let tinted_reply = call(
        &mut world,
        with(json!([{ "node": 1, "tint": [1.0, 0.2, 0.2, 1.0] }])),
    )
    .expect("tinted preview");
    let tinted = decode_agent_png(&tinted_reply);
    let right_tinted = mean(&tinted, right_px, 3);
    let left_after_tint = mean(&tinted, left_px, 3);
    assert!(
        right_tinted[0] > right_tinted[1] * 1.5 && right_tinted[0] > right_tinted[2] * 1.5,
        "node 1 (RIGHT) must turn red, not node 0: right={right_tinted:?} left={left_after_tint:?}"
    );
    assert!(
        distance(left_after_tint, left_base) < 3.0,
        "node 0 (LEFT) must stay unchanged when node 1 is tinted: {left_after_tint:?} vs {left_base:?}"
    );

    // Lifting node 0 (Hood, LEFT) in node space must move LEFT up and leave RIGHT (Wheel) put.
    let raised = LEFT + Vec3::new(0.0, 1.0, 0.0);
    let moved_reply = call(
        &mut world,
        with(json!([{ "node": 0, "space": "node", "translate": [0.0, 1.0, 0.0] }])),
    )
    .expect("moved preview");
    let moved = decode_agent_png(&moved_reply);
    assert!(
        distance(mean(&moved, left_px, 3), left_base) > 30.0,
        "node 0's old spot at LEFT must clear"
    );
    let raised_color = mean(&moved, project(raised), 3);
    assert!(
        raised_color[2] > raised_color[0] + 25.0,
        "node 0's blue material must appear at its raised spot: {raised_color:?}"
    );
    assert!(
        distance(mean(&moved, right_px, 3), right_base) < 3.0,
        "node 1 (RIGHT) must stay put when node 0 moves"
    );

    // Wrong-typed width/height must be refused, not silently defaulted.
    for bad in [
        json!({ "path": "assets/pair.glb", "width": "wide" }),
        json!({ "path": "assets/pair.glb", "width": -16 }),
        json!({ "path": "assets/pair.glb", "height": 1.5 }),
    ] {
        assert!(
            call(&mut world, bad.clone()).is_err(),
            "bad dimension must be refused: {bad}"
        );
    }

    assert_eq!(
        world.resource::<regia_editor::command::UndoStack>().undo_depth(),
        0,
        "read-only model_preview must never push onto UndoStack"
    );

    let _ = std::fs::remove_dir_all(&root);
}
