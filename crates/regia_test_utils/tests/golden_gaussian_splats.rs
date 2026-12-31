// SPDX-License-Identifier: MPL-2.0
//! Golden for the Gaussian splat pass (ADR-15477): the synthetic 10,000-splat capture of
//! `regia_render/tests/gaussian_splats.rs`, drawn through the whole frame (projection, spherical
//! harmonics, radix order, tile raster, HDR composite, tone map) over an opaque plate that covers
//! the left half and hides the splats behind it.
//!
//! Ignored until the image is blessed on the lavapipe reference, so a run lists it as `ignored, no
//! baseline`. Run with `--ignored` it fails at the compare while the PNG is missing.
//! `REGIA_SPLAT_EVIDENCE_DIR` names a directory to leave the candidate frame in.
//!
//! ```text
//! REGIA_BLESS=1 cargo test -p regia_test_utils --test golden_gaussian_splats -- --ignored
//! ```

use std::sync::Arc;

use regia_asset::gaussian_splats::{GaussianSplat, SplatAsset};
use regia_render::gaussian_splats::{SplatScene, SplatSettings};
use regia_render::{
    DirectionalLightUniform, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex, PostSettings,
    RenderDevice,
};
use regia_test_utils::golden::{
    DEFAULT_SSIM_THRESHOLD, GoldenGuard, compare_rgba8_to_png_on, golden_path, guard_golden,
};
use regia_test_utils::scenes::{GOLDEN_HEIGHT, GOLDEN_WIDTH};

const SPLATS: u32 = 10_000;

/// The degree-3 capture the CPU/GPU comparison in `regia_render` uses.
fn capture() -> SplatAsset {
    let splats = (0..SPLATS as usize)
        .map(|i| {
            let mut splat = GaussianSplat {
                position: [
                    ((i * 73 % 997) as f32 / 997.0 - 0.5) * 7.0,
                    ((i * 47 % 991) as f32 / 991.0 - 0.5) * 5.0,
                    -1.0 - (i % 101) as f32 * 0.06,
                ],
                scale: [
                    0.025 + (i % 7) as f32 * 0.005,
                    0.018 + (i % 5) as f32 * 0.003,
                    0.022,
                ],
                rotation: glam::Quat::from_rotation_y(i as f32 * 0.07).to_array(),
                opacity: 0.1 + (i % 4) as f32 * 0.1,
                ..Default::default()
            };
            for (j, sh) in splat.sh.iter_mut().enumerate() {
                *sh = [
                    ((i + j) % 13) as f32 * 0.02,
                    ((i + 2 * j) % 11) as f32 * 0.03,
                    -(((i + 3 * j) % 7) as f32) * 0.02,
                ];
            }
            splat
        })
        .collect();
    SplatAsset::new(3, splats).expect("the synthetic capture is valid")
}

/// The capture's camera, and the opaque plate at the depth where it splits the capture in two.
fn scene() -> LabScene {
    let corner = |x: f32, y: f32| LabVertex::from_pos_normal_uv([x, y, -2.44], [0.0, 0.0, 1.0], [0.0, 0.0]);
    LabScene {
        width: GOLDEN_WIDTH,
        height: GOLDEN_HEIGHT,
        eye: [0.0, 0.0, 0.0],
        target: [0.0, 0.0, -1.0],
        fov_y: 1.1,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 0.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.05, 0.12, 0.35, 1.0],
            unlit: true,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: vec![
                corner(-4.0, -4.0),
                corner(0.0, -4.0),
                corner(0.0, 4.0),
                corner(-4.0, 4.0),
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

/// The capture over the plate, against its reference.
#[test]
#[ignore = "no baseline: golden not blessed yet; bless on the lavapipe reference, then remove the ignore"]
fn golden_gaussian_splats() {
    let device = RenderDevice::headless().expect("headless device");
    let lab = scene();
    let frame = lab.as_frame_scene();
    let mut renderer = FrameRenderer::new();
    let plate = renderer
        .render_offscreen(&device, &frame)
        .expect("plate frame")
        .pixels;
    renderer.set_gaussian_splats(SplatScene {
        asset: Some(Arc::new(capture())),
        settings: SplatSettings {
            max_splats: SPLATS,
            ..Default::default()
        },
    });
    let pixels = renderer
        .render_offscreen(&device, &frame)
        .expect("splat frame")
        .pixels;
    assert_eq!(renderer.gaussian_splat_stats().count, SPLATS);
    assert!(pixels != plate, "the capture must reach the tone-mapped frame");
    if let Ok(dir) = std::env::var("REGIA_SPLAT_EVIDENCE_DIR") {
        let path = std::path::Path::new(&dir).join("gaussian_splats.png");
        image::RgbaImage::from_raw(GOLDEN_WIDTH, GOLDEN_HEIGHT, pixels.clone())
            .expect("frame size")
            .save(&path)
            .expect("write evidence");
    }
    guard_golden(
        &pixels,
        GOLDEN_WIDTH,
        GOLDEN_HEIGHT,
        "gaussian_splats",
        GoldenGuard {
            min_lum: 15.0,
            max_lum: 200.0,
            max_white_pct: 5.0,
            max_black_pct: 60.0,
            min_object_pct: 50.0,
        },
    );
    compare_rgba8_to_png_on(
        &device.adapter.get_info(),
        &pixels,
        GOLDEN_WIDTH,
        GOLDEN_HEIGHT,
        &golden_path("gaussian_splats"),
        DEFAULT_SSIM_THRESHOLD,
    )
    .expect("the frame matches its golden");
}
