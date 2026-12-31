// SPDX-License-Identifier: MPL-2.0
//! Runtime weathering from a glTF to a frame (ADR-16670): `regia cook --ship` cooks a material with
//! `extras.regia_weathering` and `extras.regia_bent_normal`, the sources and the cooked cache are
//! deleted, and the model loads from the pak alone with its scalars, look and both maps, and the
//! wear shows on the half of the quad its mask covers.

use std::path::{Path, PathBuf};
use std::process::Command;

use image::ImageEncoder;
use regia_asset::{AssetServer, AssetServerSettings};
use regia_render::cooked_model::load_cooked_model;

/// A 64×64 RGBA PNG (large enough to block-compress) from `pixel(x, y)`.
fn png(pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64u32 {
        for x in 0..64u32 {
            pixels.extend_from_slice(&pixel(x, y));
        }
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(&pixels, 64, 64, image::ExtendedColorType::Rgba8)
        .expect("png encode");
    out
}

/// Cavity dirt (green) of the whole mask; the dirt scalar is 0, so it never shows.
const CAVITY: u8 = 128;

/// A quad on the XZ plane facing +Y, `panel.gltf` with its buffer and maps beside it: edge wear
/// (red) on the left half of the mask, and a bent normal leaning to +X.
fn write_project(root: &Path) {
    let assets = root.join("assets");
    std::fs::create_dir_all(&assets).expect("assets dir");
    let positions: [[f32; 3]; 4] = [
        [-1.0, 0.0, -1.0],
        [1.0, 0.0, -1.0],
        [1.0, 0.0, 1.0],
        [-1.0, 0.0, 1.0],
    ];
    let uvs: [[f32; 2]; 4] = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let indices: [u16; 6] = [0, 2, 1, 0, 3, 2];
    let mut bin = Vec::new();
    for p in positions {
        p.iter().for_each(|v| bin.extend_from_slice(&v.to_le_bytes()));
    }
    for _ in 0..4 {
        [0.0f32, 1.0, 0.0]
            .iter()
            .for_each(|v| bin.extend_from_slice(&v.to_le_bytes()));
    }
    for uv in uvs {
        uv.iter().for_each(|v| bin.extend_from_slice(&v.to_le_bytes()));
    }
    indices
        .iter()
        .for_each(|i| bin.extend_from_slice(&i.to_le_bytes()));
    assert_eq!(bin.len(), 140);
    let json = r#"{
  "asset": {"version": "2.0"},
  "scene": 0,
  "scenes": [{"nodes": [0]}],
  "nodes": [{"mesh": 0, "name": "Panel"}],
  "meshes": [{"primitives": [{"attributes": {"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}, "indices": 3, "material": 0, "mode": 4}]}],
  "materials": [{"name": "panel",
    "pbrMetallicRoughness": {"baseColorFactor": [0.02, 0.05, 0.2, 1.0], "metallicFactor": 0.0, "roughnessFactor": 0.6},
    "extras": {
      "regia_weathering": {"version": 1, "wear": 1.0, "age": 0.0, "dirt": 0.0,
        "mask": {"index": 0, "texCoord": 0},
        "worn": {"metal_color": [0.9, 0.6, 0.3], "worn_roughness": 0.5}},
      "regia_bent_normal": {"version": 1, "index": 1, "texCoord": 0}}}],
  "textures": [{"source": 0}, {"source": 1}],
  "images": [{"uri": "panel_mask.png"}, {"uri": "panel_bent.png"}],
  "buffers": [{"byteLength": 140, "uri": "panel.bin"}],
  "bufferViews": [
    {"buffer": 0, "byteOffset": 0, "byteLength": 48, "target": 34962},
    {"buffer": 0, "byteOffset": 48, "byteLength": 48, "target": 34962},
    {"buffer": 0, "byteOffset": 96, "byteLength": 32, "target": 34962},
    {"buffer": 0, "byteOffset": 128, "byteLength": 12, "target": 34963}
  ],
  "accessors": [
    {"bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3", "min": [-1, 0, -1], "max": [1, 0, 1]},
    {"bufferView": 1, "componentType": 5126, "count": 4, "type": "VEC3"},
    {"bufferView": 2, "componentType": 5126, "count": 4, "type": "VEC2"},
    {"bufferView": 3, "componentType": 5123, "count": 6, "type": "SCALAR"}
  ]
}"#;
    std::fs::write(assets.join("panel.gltf"), json).expect("gltf");
    std::fs::write(assets.join("panel.bin"), bin).expect("bin");
    let mask = png(|x, _| [if x < 32 { 255 } else { 0 }, CAVITY, 0, 255]);
    std::fs::write(assets.join("panel_mask.png"), mask).expect("mask");
    // (0.5, 0, 0.866) in tangent space.
    let bent = png(|_, _| [191, 128, 238, 255]);
    std::fs::write(assets.join("panel_bent.png"), bent).expect("bent-normal map");
}

fn pak_dir(root: &Path) -> PathBuf {
    root.join("build").join("paks").join("linux")
}

/// Deletes the sources and the cooked cache and moves the paks into `<root>/game/content`.
fn ship_layout(root: &Path) -> PathBuf {
    std::fs::remove_dir_all(root.join("assets")).expect("remove sources");
    std::fs::remove_dir_all(root.join(".regia")).expect("remove cooked cache");
    let game = root.join("game");
    let content = game.join("content");
    std::fs::create_dir_all(&content).expect("content dir");
    for entry in std::fs::read_dir(pak_dir(root)).expect("pak dir").flatten() {
        if entry.path().extension().is_some_and(|e| e == "fpak") {
            std::fs::rename(entry.path(), content.join(entry.file_name())).expect("move pak");
        }
    }
    game
}

#[test]
fn gltf_weathering_cooks_loads_from_the_pak_alone_and_draws() {
    let root = regia_test_utils::unique_temp_dir("weathering_pak");
    write_project(&root);
    let out = Command::new(env!("CARGO_BIN_EXE_regia"))
        .arg("cook")
        .arg("--project")
        .arg(&root)
        .args(["--platform", "linux", "--ship"])
        .env_remove("REGIA_PAK_GPU_MESHES")
        .output()
        .expect("run regia cook");
    assert!(
        out.status.success(),
        "regia cook failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let game = ship_layout(&root);
    let mut server = AssetServer::open(AssetServerSettings {
        project_root: game.clone(),
        platform: "linux".into(),
        content_dir: Some(game.join("content")),
    })
    .expect("open the asset server");
    let gltf = server
        .id_for_path("assets/panel.gltf")
        .expect("the pak's manifest names the glTF");
    let draws = load_cooked_model(&mut server, gltf).expect("the model loads from the pak");
    let material = &draws.materials[0];
    let look = material.weathering;
    assert_eq!((look.wear, look.dirt, look.age), (1.0, 0.0, 0.0));
    assert_eq!(look.worn.metal_color, [0.9, 0.6, 0.3]);
    assert_eq!(look.worn.worn_roughness, 0.5);
    // Both maps survived the cook: the mask in its channels, the bent normal with its lean and a
    // rebuilt Z.
    let texel = |map: &regia_render::LabTexture, x: u32| {
        let i = ((map.height / 2 * map.width + x * map.width / 64) * 4) as usize;
        [map.rgba[i], map.rgba[i + 1], map.rgba[i + 2]]
    };
    let mask = material.weathering_mask.as_ref().expect("the mask");
    let (left, right) = (texel(mask, 8), texel(mask, 56));
    assert!(left[0] > 235, "worn side: {left:?}");
    assert!(right[0] < 20, "unworn side: {right:?}");
    for t in [left, right] {
        assert!(t[1].abs_diff(CAVITY) < 16, "cavity dirt in G: {t:?}");
    }
    let bent = material.bent_normal_map.as_ref().expect("the bent-normal map");
    let lean = texel(bent, 32);
    for (channel, expected) in lean.into_iter().zip([191u8, 128, 238]) {
        assert!(channel.abs_diff(expected) < 8, "bent normal: {lean:?}");
    }
    headless_frames(&draws);
    let _ = std::fs::remove_dir_all(&root);
}

/// Wear changes the masked half of the quad and leaves the other half alone.
fn headless_frames(draws: &regia_render::cooked_model::CookedModelDraws) {
    use regia_render::{DirectionalLightUniform, LabScene, RenderDevice, render_lab_scene};
    let device = RenderDevice::headless().expect("no GPU adapter (install Mesa lavapipe)");
    let render = |materials: Vec<regia_render::LabMaterial>| {
        let scene = LabScene {
            width: 64,
            height: 64,
            eye: [0.0, 2.6, 0.01],
            target: [0.0, 0.0, 0.0],
            fov_y: 50.0_f32.to_radians(),
            near: 0.1,
            far: 20.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: true,
            exposure_ev: 13.0,
            ambient_lux: 0.0,
            double_sided: false,
            post: None,
            // Straight down the view axis (but for the small tilt that keeps it off the eye), so the
            // highlight sits on the quad's center line, across both halves of the mask.
            directional: DirectionalLightUniform::new([0.0, -1.0, 0.1], [1.0, 1.0, 1.0], 20_000.0),
            local_lights: Vec::new(),
            materials,
            meshes: draws.meshes.clone(),
        };
        render_lab_scene(&device, &scene)
            .expect("render the cooked model")
            .pixels
    };
    let with = render(draws.materials.clone());
    let mut plain = draws.materials.clone();
    plain[0].weathering.wear = 0.0;
    let without = render(plain);
    let differing = |range: std::ops::Range<usize>| {
        (0..64)
            .flat_map(|y| range.clone().map(move |x| (y * 64 + x) * 4))
            .filter(|&i| with[i..i + 3] != without[i..i + 3])
            .count()
    };
    // The cook's default forward conversion turns the quad about +Y, so which half of the screen
    // holds the worn half of the mask is the cook's business: one half moves, the other does not.
    let (a, b) = (differing(10..30), differing(36..54));
    let (worn, unworn) = (a.max(b), a.min(b));
    assert!(
        worn > 400,
        "{worn} pixels of the worn half moved ({a} and {b} by screen half)"
    );
    assert!(unworn < worn / 20, "{unworn} pixels of the unworn half moved");
}
