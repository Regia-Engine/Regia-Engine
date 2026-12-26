// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol acceptance tests for material `real_size_mm` and v7 rendering parity
//! (ADR-15974).

use std::path::PathBuf;
use std::sync::Arc;

use regia_agent::{LocalReply, call_local};
use regia_app::App;
use regia_asset::{MaterialAssetRon, cooked_cache_dir, cooked_file_name, load_material_bytes};
use regia_asset_pipeline::{AssetDatabase, CookOptions, cook_project, host_platform};
use regia_render::{
    CpuMesh, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial, LabVertex, MeshRenderer,
    RenderDevice,
};
use regia_test_utils::serial_gpu::serial_device;
use serde_json::{Value, json};

struct TempProject(PathBuf);

impl TempProject {
    fn new(label: &str) -> Self {
        let dir = regia_test_utils::unique_temp_dir(label);
        std::fs::create_dir_all(dir.join("assets/materials")).expect("materials dir");
        Self(dir)
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, Some("material-real-size-test")) {
        LocalReply::Done(Ok(value)) => value,
        reply => panic!("{method}: {reply:?}"),
    }
}

#[test]
fn material_v8_real_size_round_trips_cook_load_and_agent_get() {
    let project = TempProject::new("mat_real_size_agent");
    let mut authored = MaterialAssetRon::default_standard();
    authored.name = Some("BrickTile".to_string());
    authored.real_size_mm = Some([500.0, 500.0]);
    let mat_path = project.0.join("assets/materials/brick.material.ron");
    std::fs::write(&mat_path, authored.to_ron_string().expect("ron")).expect("write mat");
    let meta = AssetDatabase::load_or_create_meta(&mat_path, "material_ron").expect("meta");

    let platform = host_platform();
    let report = cook_project(CookOptions {
        project_root: project.0.clone(),
        platform: platform.to_string(),
        incremental: false,
    })
    .expect("cook project");
    assert!(report.errors.is_empty(), "cook errors: {:?}", report.errors);

    let cache = cooked_cache_dir(&project.0, platform);
    let cooked_bytes = std::fs::read(cache.join(cooked_file_name(meta.id))).expect("cooked mat");
    let (_, cooked) = load_material_bytes(&cooked_bytes).expect("load cooked material");
    assert_eq!(cooked.authored.real_size_mm, Some([500.0, 500.0]));

    let runtime_mat = LabMaterial::from_authored(&cooked.authored);
    let mut app = App::new();
    let vertices = vec![LabVertex::from_pos_normal_uv([0.0; 3], [0.0, 1.0, 0.0], [0.0; 2]); 3];
    let entity = app
        .world_mut()
        .spawn(MeshRenderer::new(
            Arc::new(CpuMesh {
                vertices,
                indices: vec![0, 1, 2],
            }),
            Arc::new(runtime_mat),
        ))
        .id();

    let got = call(
        &mut app,
        "material.real_size",
        json!({ "entity": entity.to_bits() }),
    );
    assert_eq!(got["real_size_mm"], json!([500.0, 500.0]));
    assert_eq!(got["world_uv_scale"], json!([2.0, 2.0]));

    let updated = call(
        &mut app,
        "material.set_real_size",
        json!({ "entity": entity.to_bits(), "real_size_mm": [250.0, 500.0] }),
    );
    assert_eq!(updated["before"]["real_size_mm"], json!([500.0, 500.0]));
    assert_eq!(updated["after"]["real_size_mm"], json!([250.0, 500.0]));
    assert_eq!(updated["after"]["world_uv_scale"], json!([4.0, 2.0]));

    let cleared = call(
        &mut app,
        "material.set_real_size",
        json!({ "entity": entity.to_bits(), "real_size_mm": Value::Null }),
    );
    assert_eq!(cleared["after"]["real_size_mm"], Value::Null);
    assert_eq!(cleared["after"]["world_uv_scale"], Value::Null);
}

#[test]
fn material_v7_loads_none_and_renders_identically() {
    let v7_ron = r#"(
        format_version: 7,
        name: Some("LegacyV7"),
        shader: standard,
        base: (
            base_color: (0.7, 0.35, 0.2, 1.0),
            metallic: 0.1,
            roughness: 0.45,
            emissive: (0.0, 0.0, 0.0),
            emissive_strength: 1.0,
            orm_packed: true,
            ior: 1.5,
        ),
        render_state: (
            alpha_mode: opaque,
            queue_offset: 0,
            alpha_cutoff: 0.5,
        ),
    )"#;
    let v7 = MaterialAssetRon::from_ron(v7_ron.as_bytes()).expect("parse v7");
    assert_eq!(v7.real_size_mm, None);

    let mut v8_none = v7.clone();
    v8_none.real_size_mm = None;
    let mat_v7 = LabMaterial::from_authored(&v7);
    let mat_v8 = LabMaterial::from_authored(&v8_none);

    let Ok(device) = serial_device() else {
        return;
    };
    let vertices = [
        LabVertex::from_pos_normal_uv([-0.6, -0.6, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
        LabVertex::from_pos_normal_uv([0.6, -0.6, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
        LabVertex::from_pos_normal_uv([0.6, 0.6, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0]),
        LabVertex::from_pos_normal_uv([-0.6, 0.6, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0]),
    ];
    let indices = [0u32, 1, 2, 0, 2, 3];
    let render_one = |mat: &LabMaterial| {
        let mut renderer = FrameRenderer::new();
        let scene = FrameScene {
            width: 64,
            height: 64,
            eye: [0.0, 0.0, 2.0],
            target: [0.0, 0.0, 0.0],
            fov_y: std::f32::consts::FRAC_PI_4,
            near: 0.05,
            far: 20.0,
            depth_prepass: false,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 0.0,
            ambient_lux: 2.0,
            double_sided: true,
            post: None,
            fog: regia_render::FogSettings::default(),
            directional: regia_render::DirectionalLightUniform::new(
                [0.4, -0.8, -0.4],
                [1.0, 0.98, 0.95],
                3.0,
            ),
            local_lights: &[],
            quality: FrameQuality::EDITOR,
            meshes: vec![FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: &vertices,
                indices: &indices,
                material: mat,
                model: [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
                joints: &[],
                receiver_layer: 0,
                shadow: regia_render::ShadowCast::All,
                uv1: &[],
                lod_dither: 0.0,
            }],
        };
        renderer
            .render_offscreen(&device, &scene)
            .expect("offscreen render")
            .pixels
    };

    let px_v7 = render_one(&mat_v7);
    let px_v8 = render_one(&mat_v8);
    assert_eq!(px_v7, px_v8, "v7 and v8-None must render bit-identically");
    let digest = blake3::hash(&px_v7);
    eprintln!("v7_render_blake3={digest}");
}

#[test]
fn material_height16_decodes_renders_and_reports_16bit_via_agent() {
    use regia_asset_pipeline::cook_png_height16_texture;
    use regia_render::CompressedTexture;
    use std::collections::BTreeSet;

    let width = 256u32;
    let height = 256u32;
    let expected: Vec<u16> = (0..(width * height)).map(|i| i as u16).collect();
    let raw_be: Vec<u8> = expected.iter().flat_map(|v| v.to_be_bytes()).collect();
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, width, height);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Sixteen);
        let mut writer = enc.write_header().expect("png header");
        writer.write_image_data(&raw_be).expect("png data");
    }

    let cooked = cook_png_height16_texture(&png_bytes).expect("cook 16-bit height texture");
    let compressed = CompressedTexture::from_cooked(&cooked).expect("parse cooked KTX2");
    assert_eq!(compressed.format, wgpu::TextureFormat::R16Unorm);
    let height16 = compressed.decode_r16().expect("lossless r16 decode");
    assert_eq!((height16.width, height16.height), (width, height));
    let distinct: BTreeSet<u16> = height16.samples.iter().copied().collect();
    assert!(distinct.len() > 256, "distinct values = {}", distinct.len());
    let max_err = height16
        .samples
        .iter()
        .zip(&expected)
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).abs() / 65535.0)
        .fold(0.0f64, f64::max);
    assert!(max_err < 2.0 / 65535.0, "max_err = {max_err}");

    let mut mat = LabMaterial::EMPTY;
    mat.real_size_mm = Some([500.0, 500.0]);
    mat.hard_surface.pom_scale = 0.04;
    mat.hard_surface.pom_min_steps = 4.0;
    mat.hard_surface.pom_max_steps = 16.0;
    mat.height_map_16 = Some(height16);

    // Verify agent material.real_size reports 16-bit height map and world UV scale.
    let mut app = App::new();
    let vertices = vec![LabVertex::from_pos_normal_uv([0.0; 3], [0.0, 1.0, 0.0], [0.0; 2]); 3];
    let entity = app
        .world_mut()
        .spawn(MeshRenderer::new(
            Arc::new(CpuMesh {
                vertices,
                indices: vec![0, 1, 2],
            }),
            Arc::new(mat.clone()),
        ))
        .id();
    let got = call(
        &mut app,
        "material.real_size",
        json!({ "entity": entity.to_bits() }),
    );
    assert_eq!(got["real_size_mm"], json!([500.0, 500.0]));
    assert_eq!(got["world_uv_scale"], json!([2.0, 2.0]));
    assert_eq!(got["height_map"]["present"], true);
    assert_eq!(got["height_map"]["bit_depth"], 16);
    assert_eq!(got["height_map"]["width"], 256);
    assert_eq!(got["height_map"]["height"], 256);

    // Exercise both Rg16Unorm (default) and Rg16Float (fallback when TEXTURE_FORMAT_16BIT_NORM
    // is withheld) GPU upload paths on lavapipe.
    let quad_verts = [
        LabVertex::from_pos_normal_uv([-0.6, -0.6, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
        LabVertex::from_pos_normal_uv([0.6, -0.6, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
        LabVertex::from_pos_normal_uv([0.6, 0.6, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0]),
        LabVertex::from_pos_normal_uv([-0.6, 0.6, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0]),
    ];
    let quad_idx = [0u32, 1, 2, 0, 2, 3];
    let Ok(shared) = serial_device() else {
        return;
    };
    for device_res in [
        Ok((*shared).clone()),
        RenderDevice::headless_withholding(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM),
    ] {
        let Ok(device) = device_res else {
            continue;
        };
        let mut renderer = FrameRenderer::new();
        let mut quality = FrameQuality::EDITOR;
        quality.parallax_occlusion = true;
        let scene = FrameScene {
            width: 32,
            height: 32,
            eye: [0.0, 0.0, 2.0],
            target: [0.0, 0.0, 0.0],
            fov_y: std::f32::consts::FRAC_PI_4,
            near: 0.05,
            far: 20.0,
            depth_prepass: false,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 0.0,
            ambient_lux: 2.0,
            double_sided: true,
            post: None,
            fog: regia_render::FogSettings::default(),
            directional: regia_render::DirectionalLightUniform::new(
                [0.4, -0.8, -0.4],
                [1.0, 0.98, 0.95],
                3.0,
            ),
            local_lights: &[],
            quality,
            meshes: vec![FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: &quad_verts,
                indices: &quad_idx,
                material: &mat,
                model: [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
                joints: &[],
                receiver_layer: 0,
                shadow: regia_render::ShadowCast::All,
                uv1: &[],
                lod_dither: 0.0,
            }],
        };
        let frame = renderer
            .render_offscreen(&device, &scene)
            .expect("16-bit material height map offscreen render");
        assert_eq!(frame.pixels.len(), 32 * 32 * 4);
    }
}
