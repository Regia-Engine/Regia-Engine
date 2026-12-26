// SPDX-License-Identifier: MPL-2.0
//! Runtime 1001-based multi-tile (UDIM) material sampling on the GPU (`regia_render::uv_tiles`,
//! ADR-16593, KIR-445).
//!
//! Renders an unlit multi-tile material carrying distinct textures on tiles 1001 (red) and 1002
//! (blue) across three quads in UV tiles 1001, 1002 and out-of-bounds 1003, verifying that GPU
//! sampling resolves each tile independently without cross-tile bleeding and matches the CPU
//! reference sampler (`UvTileSet::sample_slot_srgb_u8` / `sample_atlas_srgb_u8`).

use regia_render::uv_tiles::{UvTileSet, UvTileSlot, sample_atlas_srgb_u8};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabTexture,
    LabVertex, RenderDevice,
};

const W: u32 = 128;
const H: u32 = 96;

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn solid_tile(size: u32, rgba: [u8; 4]) -> LabTexture {
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for _ in 0..(size * size) {
        out.extend_from_slice(&rgba);
    }
    LabTexture {
        width: size,
        height: size,
        rgba: out,
    }
}

fn quad_at_uv(x0: f32, x1: f32, u0: f32, u1: f32) -> LabMesh {
    let y0 = -0.8f32;
    let y1 = 0.8f32;
    let corners = [
        ([x0, y0, 0.0], [u0, 0.9]),
        ([x1, y0, 0.0], [u1, 0.9]),
        ([x1, y1, 0.0], [u1, 0.1]),
        ([x0, y1, 0.0], [u0, 0.1]),
    ];
    LabMesh {
        vertices: corners
            .iter()
            .map(|&(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    }
}

fn sample_pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * W + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

#[test]
fn kib_editor_model_uv_runtime_gpu_samples_tiles_1001_1002_and_matches_cpu() {
    let tile_1001_rgb = [224u8, 28, 28, 255];
    let tile_1002_rgb = [28u8, 64, 224, 255];

    let mut tiles = UvTileSet::new();
    tiles
        .insert_albedo(1001, solid_tile(8, tile_1001_rgb))
        .expect("insert 1001");
    tiles
        .insert_albedo(1002, solid_tile(8, tile_1002_rgb))
        .expect("insert 1002");

    let mut mat = LabMaterial {
        base_color: [1.0; 4],
        unlit: true,
        double_sided: true,
        ..LabMaterial::default()
    };
    let grid = tiles.apply_to_material(&mut mat).expect("apply multi-tile");
    let atlas = mat.albedo.as_ref().expect("packed atlas").clone();

    // Three side-by-side quads spanning tile 1001 (left), tile 1002 (center), and missing tile 1003 (right).
    let q_1001 = quad_at_uv(-2.1, -0.75, 0.05, 0.95);
    let q_1002 = quad_at_uv(-0.65, 0.65, 1.05, 1.95);
    let q_1003 = quad_at_uv(0.75, 2.1, 2.05, 2.95);

    let scene = LabScene {
        width: W,
        height: H,
        eye: [0.0, 0.0, 4.5],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0, 1.0, 1.0], 10_000.0),
        local_lights: Vec::new(),
        materials: vec![mat],
        meshes: vec![q_1001, q_1002, q_1003],
    };

    let device = device();
    let frame = scene.as_frame_scene_with_quality(FrameQuality::LAB);
    let mut renderer = FrameRenderer::new();
    let pixels = renderer.render_offscreen(&device, &frame).expect("render").pixels;

    let cy = H / 2;
    let p_1001 = sample_pixel(&pixels, W / 5, cy);
    let p_1002 = sample_pixel(&pixels, W / 2, cy);
    let p_1003 = sample_pixel(&pixels, (4 * W) / 5, cy);

    let cpu_1001 = tiles.sample_slot_srgb_u8(UvTileSlot::Albedo, [0.5, 0.5]);
    let cpu_1002 = tiles.sample_slot_srgb_u8(UvTileSlot::Albedo, [1.5, 0.5]);
    let cpu_1003 = tiles.sample_slot_srgb_u8(UvTileSlot::Albedo, [2.5, 0.5]);
    assert_eq!(
        cpu_1001,
        sample_atlas_srgb_u8(&atlas, grid, UvTileSlot::Albedo, [0.5, 0.5])
    );
    assert_eq!(
        cpu_1002,
        sample_atlas_srgb_u8(&atlas, grid, UvTileSlot::Albedo, [1.5, 0.5])
    );
    assert_eq!(
        cpu_1003,
        sample_atlas_srgb_u8(&atlas, grid, UvTileSlot::Albedo, [2.5, 0.5])
    );

    // The unlit forward path without post encodes linear samples with `utils.wgsl::encode_srgb`
    // (`pow(linear, 1.0 / 2.2)`). Match GPU readback against CPU linear sampling encoded with the
    // same transfer curve to +/-2 LSB.
    let encode_forward = |uv: [f32; 2]| -> [u8; 3] {
        let lin = tiles.sample_slot_linear(UvTileSlot::Albedo, uv);
        [
            (lin[0].max(0.0).powf(1.0 / 2.2) * 255.0).round() as u8,
            (lin[1].max(0.0).powf(1.0 / 2.2) * 255.0).round() as u8,
            (lin[2].max(0.0).powf(1.0 / 2.2) * 255.0).round() as u8,
        ]
    };
    let expect_1001 = encode_forward([0.5, 0.5]);
    let expect_1002 = encode_forward([1.5, 0.5]);
    let expect_1003 = encode_forward([2.5, 0.5]);

    for ch in 0..3 {
        assert!(
            (i32::from(p_1001[ch]) - i32::from(expect_1001[ch])).abs() <= 2,
            "tile 1001 channel {ch}: gpu={p_1001:?}, expected={expect_1001:?}"
        );
        assert!(
            (i32::from(p_1002[ch]) - i32::from(expect_1002[ch])).abs() <= 2,
            "tile 1002 channel {ch}: gpu={p_1002:?}, expected={expect_1002:?}"
        );
        assert!(
            (i32::from(p_1003[ch]) - i32::from(expect_1003[ch])).abs() <= 2,
            "tile 1003 fallback channel {ch}: gpu={p_1003:?}, expected={expect_1003:?}"
        );
    }
    assert!(
        p_1001[0] > 180 && p_1001[2] < 60,
        "tile 1001 must render red: {p_1001:?}"
    );
    assert!(
        p_1002[2] > 180 && p_1002[0] < 60,
        "tile 1002 must render blue: {p_1002:?}"
    );
    assert!(
        p_1003[0] > 240 && p_1003[1] > 240 && p_1003[2] > 240,
        "tile 1003 out-of-bounds must render neutral white fallback: {p_1003:?}"
    );
}
