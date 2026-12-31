// SPDX-License-Identifier: MPL-2.0
//! What runtime weathering and a bent normal cost the GPU (ADR-16670), by timestamps on a real card.
//! A measurement, not a check: it is ignored by default and prints its numbers.

use regia_core::glam::Mat4;
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabTexture, LabVertex, RenderDevice, ShadowCast, WeatheringFactors, box_mesh,
};

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
const SIZE: u32 = 256;

fn texture(pixel: impl Fn(u32, u32) -> [u8; 4]) -> LabTexture {
    LabTexture {
        width: SIZE,
        height: SIZE,
        rgba: (0..SIZE * SIZE).flat_map(|i| pixel(i % SIZE, i / SIZE)).collect(),
    }
}

/// Painted metal with the maps a finished material has, so the slots under test are the only
/// difference between the modes.
fn material(mask: bool, bent: bool) -> LabMaterial {
    LabMaterial {
        base_color: [0.3, 0.35, 0.2, 1.0],
        roughness: 0.5,
        normal_map: Some(texture(|x, y| {
            [124 + (x % 8) as u8, 124 + (y % 8) as u8, 254, 255]
        })),
        occlusion_map: Some(texture(|x, _| [128 + (x / 2) as u8, 0, 0, 255])),
        weathering: WeatheringFactors {
            wear: 0.6,
            dirt: 0.6,
            age: 0.6,
            ..WeatheringFactors::OFF
        },
        weathering_mask: mask.then(|| texture(|x, y| [x as u8, y as u8, (x ^ y) as u8, 0])),
        bent_normal_map: bent.then(|| texture(|x, _| [96 + (x / 4) as u8, 128, 240, 255])),
        ..LabMaterial::EMPTY
    }
}

fn scene<'a>(wall: &'a (Vec<LabVertex>, Vec<u32>), material: &'a LabMaterial, step: usize) -> FrameScene<'a> {
    FrameScene {
        width: WIDTH,
        height: HEIGHT,
        // The camera moves, so no static-screen reuse replaces the measured pass.
        eye: [step as f32 * 0.001, 0.0, 3.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 13.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: None,
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([-0.35, -0.5, -0.8], [1.0, 0.98, 0.95], 20_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes: vec![FrameMesh {
            is_static: false,
            mesh_key: 1,
            material_key: 1,
            object_key: 1,
            vertices: &wall.0,
            indices: &wall.1,
            material,
            model: Mat4::IDENTITY.to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: 0.0,
        }],
    }
}

/// One wall covering the whole 2560×1440 frame, drawn plain, with the mask, with the bent normal and
/// with both; the modes take turns so clock drift reaches them alike.
#[test]
#[ignore = "GPU timestamp measurement; run on an exclusively locked card"]
fn full_screen_weathering_gpu_cost() {
    const WARM: usize = 30;
    const STEPS: usize = 330;
    let device = RenderDevice::headless().expect("no headless GPU");
    assert!(
        device.capabilities.timestamp_mode.is_timed(),
        "timestamps required"
    );
    let wall = box_mesh([8.0, 6.0, 0.1]);
    let modes = [
        ("plain", material(false, false)),
        ("mask", material(true, false)),
        ("bent normal", material(false, true)),
        ("mask + bent normal", material(true, true)),
    ];
    let mut renderers = [(); 4].map(|()| {
        let mut renderer = FrameRenderer::new();
        renderer.set_gpu_timing(&device, true);
        renderer
    });
    let mut samples: [Vec<f32>; 4] = std::array::from_fn(|_| Vec::new());
    let mut last = [0; 4];
    for step in 0..STEPS {
        for (i, (name, material)) in modes.iter().enumerate() {
            renderers[i]
                .render_offscreen(&device, &scene(&wall, material, step))
                .expect("measured frame");
            assert_eq!(
                renderers[i].weathering_stats().drawn,
                usize::from(i > 0),
                "{name} draws through its own path"
            );
            let gpu = renderers[i].gpu_timings();
            if step >= WARM && gpu.sample_id != last[i] {
                samples[i].push(gpu.forward_ms);
                last[i] = gpu.sample_id;
            }
        }
    }
    eprintln!(
        "{:?} {:?} {WIDTH}x{HEIGHT}, forward pass:",
        device.capabilities.adapter_name, device.capabilities.backend
    );
    for ((name, _), samples) in modes.iter().zip(&mut samples) {
        assert!(!samples.is_empty(), "{name}: no timestamp samples");
        samples.sort_by(f32::total_cmp);
        let at = |q: usize| samples[(samples.len() - 1) * q / 100];
        eprintln!(
            "{name}: median {:.4} ms (p10 {:.4}, p90 {:.4}), {} samples",
            at(50),
            at(10),
            at(90),
            samples.len()
        );
    }
}
