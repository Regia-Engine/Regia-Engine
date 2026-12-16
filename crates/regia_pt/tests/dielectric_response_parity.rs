// SPDX-License-Identifier: MPL-2.0
//! The authored dielectric specular (`KHR_materials_specular`) and sheen (`KHR_materials_sheen`)
//! against the path tracer under one controlled sun: the forward pass's direct term equals the
//! tracer's `direct` AOV on a sphere grid, per pixel on average. Both renderers take the response
//! from `shading_models.wgsl` and `pbr_brdf.wgsl`, so the check holds the two mirrors together.

use regia_core::glam::{Mat4, Vec3};
use regia_pt::extract::{ExtractOptions, from_frame};
use regia_pt::{Aov, PathTracer, PtSettings, PtSky};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    PostSettings, RenderDevice, ShadowCast, SheenFactors, SpecularFactors,
};

const COLS: usize = 5;
const ROWS: usize = 3;

/// Specular factors and colours across, then fabric sheen, then a metal that must ignore the
/// dielectric block.
fn grid() -> Vec<LabMaterial> {
    let specular = [
        SpecularFactors {
            factor: 0.0,
            ..SpecularFactors::DEFAULT
        },
        SpecularFactors {
            factor: 0.4,
            ..SpecularFactors::DEFAULT
        },
        SpecularFactors::DEFAULT,
        SpecularFactors {
            factor: 2.0,
            ..SpecularFactors::DEFAULT
        },
        SpecularFactors {
            color: [1.0, 0.45, 0.2],
            ..SpecularFactors::DEFAULT
        },
    ];
    let mut materials = Vec::new();
    for row in 0..ROWS {
        for (col, spec) in specular.iter().enumerate() {
            let mut m = LabMaterial {
                base_color: [0.2, 0.3, 0.7, 1.0],
                roughness: [0.2, 0.35, 0.5, 0.7, 0.9][col],
                ..LabMaterial::EMPTY
            };
            match row {
                0 => m.specular = *spec,
                1 => {
                    m.base_color = [0.35, 0.1, 0.12, 1.0];
                    m.roughness = 0.8;
                    m.sheen = SheenFactors {
                        color: [0.2 + 0.2 * col as f32, 0.6, 0.5],
                        roughness: 0.2 + 0.15 * col as f32,
                        map_unsampled: false,
                    };
                }
                _ => {
                    m.base_color = [1.0, 0.78, 0.34, 1.0];
                    m.metallic = 1.0;
                    m.specular = *spec;
                }
            }
            materials.push(m);
        }
    }
    materials
}

#[test]
fn forward_direct_equals_pt_direct_for_authored_specular_and_sheen() {
    let device = RenderDevice::shared_headless().expect("headless device");
    let (verts, idx) = regia_render::uv_sphere(1.0, 64, 32);
    let materials = grid();
    let meshes: Vec<FrameMesh<'_>> = materials
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let (row, col) = ((i / COLS) as f32, (i % COLS) as f32);
            FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 100 + i as u64,
                object_key: 200 + i as u64,
                vertices: &verts,
                indices: &idx,
                material: m,
                model: Mat4::from_translation(Vec3::new((col - 2.0) * 2.6, (1.0 - row) * 2.6, 0.0))
                    .to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::All,
                uv1: &[],
                lod_dither: 0.0,
            }
        })
        .collect();
    let post = PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        taa: false,
        ..PostSettings::default()
    };
    let scene = FrameScene {
        width: 160,
        height: 96,
        eye: [0.0, 0.0, 16.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.62,
        near: 0.1,
        far: 100.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 13.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(&post),
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([-0.35, -0.5, -0.8], [1.0, 0.98, 0.95], 20_000.0),
        local_lights: &[],
        quality: FrameQuality {
            specular_aa: false,
            ..FrameQuality::LAB
        },
        meshes,
    };
    let mut renderer = FrameRenderer::new();
    renderer.request_hdr_capture();
    renderer.render_offscreen(&device, &scene).expect("forward frame");
    let hdr = renderer
        .take_hdr_capture(&device)
        .expect("hdr readback")
        .expect("the post stack ran, so the HDR copy exists");

    let pt_scene = from_frame(
        &scene,
        &ExtractOptions {
            sky: Some(PtSky::None),
            ..ExtractOptions::default()
        },
    );
    let tracer = PathTracer::new(&device).expect("compile");
    let settings = PtSettings {
        spp: 1,
        max_bounces: 1,
        jitter: false,
        ..PtSettings::default()
    };
    let img = tracer.render(&pt_scene, &settings).expect("trace");

    let (w, h) = (scene.width as usize, scene.height as usize);
    let lum = |c: [f32; 3]| 0.2126 * f64::from(c[0]) + 0.7152 * f64::from(c[1]) + 0.0722 * f64::from(c[2]);
    let lit: Vec<f64> = img.direct.iter().map(|c| lum(*c)).filter(|v| *v > 0.0).collect();
    let floor = 0.01 * lit.iter().sum::<f64>() / lit.len().max(1) as f64;
    // Per grid cell: the sphere sits `(col - 2) * 2.6` m and `(1 - row) * 2.6` m from the centre.
    let mut worst = 0.0f64;
    for row in 0..ROWS {
        for col in 0..COLS {
            let (mut rel_sum, mut n) = (0.0f64, 0usize);
            for y in 1..h - 1 {
                for x in 1..w - 1 {
                    let i = y * w + x;
                    let inside = [i, i - 1, i + 1, i - w, i + w]
                        .iter()
                        .all(|&j| img.depth[j] > 0.0);
                    if !inside || img.shadow[i] < 0.5 {
                        continue;
                    }
                    let (cx, cy) = (
                        w as f32 * 0.5 + (col as f32 - 2.0) * 2.6 / 16.0 * (h as f32 * 0.5) / (0.31f32).tan(),
                        h as f32 * 0.5 - (1.0 - row as f32) * 2.6 / 16.0 * (h as f32 * 0.5) / (0.31f32).tan(),
                    );
                    if (x as f32 - cx).abs() > 14.0 || (y as f32 - cy).abs() > 14.0 {
                        continue;
                    }
                    let p = lum(img.direct[i]);
                    if p < floor {
                        continue;
                    }
                    rel_sum += (lum(hdr.rgb[i]) - p).abs() / p;
                    n += 1;
                }
            }
            assert!(n > 30, "row {row} col {col}: {n} compared pixels");
            let mre = rel_sum / n as f64;
            eprintln!("row {row} col {col}: {n} px, mean relative error {mre:.5}");
            worst = worst.max(mre);
        }
    }
    assert!(worst < 0.01, "worst per-sphere mean relative error {worst}");
    assert!(img.mean(Aov::Sky)[0] == 0.0);
}
