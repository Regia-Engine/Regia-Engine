// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for material `real_size_mm` glTF import and 16-bit height-map cooking
//! (ADR-15974).

use std::collections::BTreeSet;
use std::path::PathBuf;

use image::ImageEncoder as _;
use regia_asset::{
    AssetId, CookedStandardMaterial, HardSurfaceParams, MaterialAssetRon, ParallaxParams, TextureSlot,
    cooked_cache_dir, cooked_file_name, load_texture_bytes,
};
use regia_asset_pipeline::{
    AssetDatabase, CookOptions, Forward, TextureCookQuality, cook_project, host_platform,
    import_gltf_glb_bytes,
};

struct TempProject(PathBuf);

impl TempProject {
    fn new(label: &str) -> Self {
        let dir = regia_test_utils::unique_temp_dir(label);
        std::fs::create_dir_all(dir.join("assets")).expect("assets dir");
        Self(dir)
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_triangle_glb_with_material_extras(extras_json: &str) -> Vec<u8> {
    let mut bin = Vec::new();
    for p in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        for c in p {
            bin.extend_from_slice(&c.to_le_bytes());
        }
    }
    let idx_offset = bin.len();
    for i in [0u32, 1, 2] {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let json = format!(
        r#"{{
  "asset": {{ "version": "2.0" }},
  "scene": 0,
  "scenes": [{{ "nodes": [0] }}],
  "nodes": [{{ "name": "Tile", "mesh": 0 }}],
  "meshes": [{{
    "name": "TileMesh",
    "primitives": [{{
      "attributes": {{ "POSITION": 0 }},
      "indices": 1,
      "material": 0
    }}]
  }}],
  "materials": [{{
    "name": "Brick",
    "pbrMetallicRoughness": {{
      "baseColorFactor": [0.8, 0.4, 0.3, 1.0],
      "metallicFactor": 0.0,
      "roughnessFactor": 0.6
    }},
    "extras": {extras_json}
  }}],
  "accessors": [
    {{
      "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
      "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]
    }},
    {{
      "bufferView": 1, "componentType": 5125, "count": 3, "type": "SCALAR"
    }}
  ],
  "bufferViews": [
    {{ "buffer": 0, "byteOffset": 0, "byteLength": 36 }},
    {{ "buffer": 0, "byteOffset": {idx_offset}, "byteLength": 12 }}
  ],
  "buffers": [{{ "byteLength": {} }}]
}}"#,
        bin.len()
    );

    let mut json_bytes = json.into_bytes();
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"BIN\0");
    glb.extend_from_slice(&bin);
    glb
}

fn encode_l16_ramp_png() -> (Vec<u8>, Vec<u16>) {
    let width = 256u32;
    let height = 256u32;
    let samples: Vec<u16> = (0..(width * height)).map(|i| i as u16).collect();
    // `image::codecs::png::PngEncoder::write_image` takes native-endian 16-bit samples and
    // converts them to PNG big-endian network byte order internally.
    let raw_ne: Vec<u8> = samples.iter().flat_map(|v| v.to_ne_bytes()).collect();
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&raw_ne, width, height, image::ExtendedColorType::L16)
        .expect("encode 16-bit grayscale PNG");
    (png, samples)
}

#[test]
fn gltf_material_extras_real_size_mm_imports_into_cooked_material() {
    let glb = build_triangle_glb_with_material_extras(r#"{ "real_size_mm": [500.0, 500.0] }"#);
    let result = import_gltf_glb_bytes(
        &glb,
        AssetId::new_random(),
        Forward::Convert,
        host_platform(),
        TextureCookQuality::High,
    )
    .expect("import glb");

    let mat_sub = result
        .sub_assets
        .iter()
        .find(|s| s.type_path == "regia_asset::CookedStandardMaterial")
        .expect("cooked material sub-asset");
    let cooked = CookedStandardMaterial::from_postcard(&mat_sub.payload).expect("decode material");
    assert_eq!(cooked.authored.real_size_mm, Some([500.0, 500.0]));
}

#[test]
fn height16_png_ramp_cooks_to_16bit_material_height_texture() {
    let project = TempProject::new("height16_ramp");
    let tex_dir = project.0.join("assets/textures");
    let mat_dir = project.0.join("assets/materials");
    std::fs::create_dir_all(&tex_dir).expect("tex dir");
    std::fs::create_dir_all(&mat_dir).expect("mat dir");

    let (png_bytes, expected_samples) = encode_l16_ramp_png();
    let height_path = tex_dir.join("ramp_height.png");
    std::fs::write(&height_path, &png_bytes).expect("write ramp png");
    let height_meta = AssetDatabase::load_or_create_meta(&height_path, "png").expect("height meta");

    let mut mat = MaterialAssetRon::default_standard();
    mat.name = Some("RampMaterial".to_string());
    mat.real_size_mm = Some([500.0, 500.0]);
    mat.hard_surface = Some(HardSurfaceParams {
        parallax: Some(ParallaxParams {
            height_map: Some(TextureSlot::Asset(height_meta.id)),
            scale: 0.04,
            min_steps: 4,
            max_steps: 16,
        }),
        ..HardSurfaceParams::default()
    });
    let mat_path = mat_dir.join("ramp.material.ron");
    std::fs::write(&mat_path, mat.to_ron_string().expect("ron")).expect("write material");

    let platform = host_platform();
    let report = cook_project(CookOptions {
        project_root: project.0.clone(),
        platform: platform.to_string(),
        incremental: false,
    })
    .expect("cook project");
    assert!(report.errors.is_empty(), "cook errors: {:?}", report.errors);

    let cache = cooked_cache_dir(&project.0, platform);
    let cooked_height_bytes =
        std::fs::read(cache.join(cooked_file_name(height_meta.id))).expect("cooked height file");
    let (_, tex) = load_texture_bytes(&cooked_height_bytes)
        .expect("material 16-bit height map must cook to a CookedTexture");

    let reader = ktx2::Reader::new(&tex.ktx2[..]).expect("parse ktx2");
    assert_eq!(
        reader.header().format,
        Some(ktx2::Format::R16_UNORM),
        "16-bit height map must cook to R16_UNORM KTX2"
    );
    let level0 = reader.levels().next().expect("mip 0");
    assert_eq!(level0.data.len(), expected_samples.len() * 2);

    let mut distinct = BTreeSet::new();
    let mut max_error = 0.0f64;
    for (chunk, &expected) in level0.data.as_chunks::<2>().0.iter().zip(&expected_samples) {
        let decoded = u16::from_le_bytes(*chunk);
        distinct.insert(decoded);
        let err = (f64::from(decoded) - f64::from(expected)).abs() / 65535.0;
        if err > max_error {
            max_error = err;
        }
    }
    assert!(
        distinct.len() > 256,
        "expected > 256 distinct 16-bit height values, got {}",
        distinct.len()
    );
    assert!(
        max_error < 2.0 / 65535.0,
        "expected max decode error < 2/65535, got {max_error}"
    );
}

#[test]
fn uv_scale_helper_500mm_material_tiles_twice_on_1m_world_plane() {
    let scale = regia_asset::real_size_mm_to_uv_scale([500.0, 500.0])
        .expect("500 mm tile produces a valid world UV scale");
    assert_eq!(scale, [2.0, 2.0]);
    // On a 1.0 m x 1.0 m world-aligned plane, world_pos.xz * scale spans [0, 2] x [0, 2]:
    let plane_extent_m = [1.0f32, 1.0f32];
    let tiles = [plane_extent_m[0] * scale[0], plane_extent_m[1] * scale[1]];
    assert_eq!(tiles, [2.0, 2.0]);

    let mut mat = MaterialAssetRon::default_standard();
    mat.real_size_mm = Some([500.0, 500.0]);
    assert_eq!(mat.world_uv_scale(), Some([2.0, 2.0]));
}

#[test]
fn unreferenced_16bit_png_still_cooks_as_terrain_heightfield() {
    let project = TempProject::new("height16_standalone_terrain");
    let tex_dir = project.0.join("assets/terrain");
    std::fs::create_dir_all(&tex_dir).expect("terrain dir");

    let (png_bytes, _) = encode_l16_ramp_png();
    let hf_path = tex_dir.join("ridge_height.png");
    std::fs::write(&hf_path, &png_bytes).expect("write terrain png");
    let hf_meta = AssetDatabase::load_or_create_meta(&hf_path, "png").expect("hf meta");

    let platform = host_platform();
    let report = cook_project(CookOptions {
        project_root: project.0.clone(),
        platform: platform.to_string(),
        incremental: false,
    })
    .expect("cook project");
    assert!(report.errors.is_empty(), "cook errors: {:?}", report.errors);

    let cache = cooked_cache_dir(&project.0, platform);
    let cooked_bytes = std::fs::read(cache.join(cooked_file_name(hf_meta.id))).expect("cooked heightfield");
    let (_, hf) = regia_asset::load_heightfield_bytes(&cooked_bytes)
        .expect("unreferenced 16-bit PNG must remain a Heightfield");
    assert_eq!(hf.width, 256);
    assert_eq!(hf.height, 256);
    assert_eq!(hf.samples.len(), 256 * 256);
}
