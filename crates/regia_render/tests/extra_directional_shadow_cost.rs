// SPDX-License-Identifier: MPL-2.0
//! What one shadowed extra directional light costs on Desktop High (KI-RN-001, ADR-10214).
//!
//! Two renderers draw the same scene (a ground, 64 boxes, the sun with its cascades and one extra
//! directional light), frame for frame interleaved: A with the extra light unshadowed, B with it
//! casting. The camera steps every frame so no frame is a held (static-screen) frame.
//!
//! Asserted (deterministic counters, every adapter): B draws the light's two cascade squares into
//! the atlas every frame on top of what A draws. Printed (no wall-clock assert): the median GPU
//! timestamps of the shadow, prepass and forward passes of both, and B − A. They mean something on
//! a card only; on a CPU adapter (lavapipe) the test says so and runs few frames.

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    LightsViews, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, box_mesh,
};

fn ground() -> LabMesh {
    let h = 40.0;
    let corners = [
        ([-h, 0.0, -h], [0.0, 0.0]),
        ([h, 0.0, -h], [1.0, 0.0]),
        ([h, 0.0, h], [1.0, 1.0]),
        ([-h, 0.0, h], [0.0, 1.0]),
    ];
    LabMesh {
        vertices: corners
            .iter()
            .map(|&(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 1.0, 0.0], uv))
            .collect(),
        indices: vec![0, 2, 1, 0, 3, 2],
        ..LabMesh::unskinned()
    }
}

fn scene(width: u32, height: u32) -> LabScene {
    let mut meshes = vec![ground()];
    let (vertices, indices) = box_mesh([0.5, 1.0, 0.5]);
    for i in 0..64 {
        let (x, z) = ((i % 8) as f32 * 4.0 - 14.0, (i / 8) as f32 * 4.0 - 20.0);
        meshes.push(LabMesh {
            vertices: vertices
                .iter()
                .map(|v| {
                    let mut v = *v;
                    v.position = [v.position[0] + x, v.position[1] + 1.0, v.position[2] + z];
                    v
                })
                .collect(),
            indices: indices.clone(),
            ..LabMesh::unskinned()
        });
    }
    LabScene {
        width,
        height,
        eye: [0.0, 6.0, 14.0],
        target: [0.0, 0.0, -6.0],
        fov_y: 0.9,
        near: 0.1,
        far: 500.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 13.0,
        ambient_lux: 2_000.0,
        double_sided: false,
        post: Some(PostSettings {
            auto_exposure: false,
            exposure_ev: 13.0,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new([0.3, -1.0, -0.4], [1.0; 3], 60_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.6, 0.6, 0.6, 1.0],
            roughness: 0.8,
            ..LabMaterial::default()
        }],
        meshes,
    }
}

fn median(mut v: Vec<f32>) -> f32 {
    v.sort_by(f32::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(0.0)
}

#[test]
fn extra_directional_shadow_cost_a_b() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skipping: no headless GPU: {err}");
            return;
        }
    };
    let info = device.adapter.get_info();
    let cpu_adapter = info.device_type == wgpu::DeviceType::Cpu;
    let (width, height, frames) = if cpu_adapter {
        (320, 180, 4)
    } else {
        (1920, 1080, 120)
    };
    if cpu_adapter {
        eprintln!(
            "CPU adapter ({}): the counters are checked, the timings are not meaningful",
            info.name
        );
    }
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.render_scale_permille = 1000;
    assert_eq!(quality.extra_directional_shadows, 1);
    let lab = scene(width, height);
    let light = DirectionalLightUniform::new([-0.6, -0.8, 0.2], [1.0, 0.9, 0.8], 30_000.0);
    let make = |casts: bool| {
        let mut renderer = FrameRenderer::new();
        renderer.set_gpu_timing(&device, true);
        let mut extra_shadows = [false; regia_render::MAX_EXTRA_DIRECTIONAL];
        extra_shadows[0] = casts;
        renderer.set_lights_views(&LightsViews {
            extra_directional: vec![light],
            extra_shadows,
            ..LightsViews::default()
        });
        renderer
    };
    let mut a = make(false);
    let mut b = make(true);
    let warm = 3;
    let mut times: [[Vec<f32>; 3]; 2] = Default::default();
    for i in 0..warm + frames {
        let mut lab = lab.clone();
        lab.eye[0] = if i % 2 == 0 { 0.0 } else { 0.02 };
        let frame = lab.as_frame_scene_with_quality(quality);
        let mut tiles = [0u32; 2];
        for (k, renderer) in [&mut a, &mut b].into_iter().enumerate() {
            renderer
                .render_offscreen(&device, &frame)
                .unwrap_or_else(|err| panic!("frame {i}: {err}"));
            tiles[k] = renderer.shadow_cache_report().atlas_tiles_drawn;
            if i >= warm {
                let gpu = renderer.gpu_timings();
                times[k][0].push(gpu.shadows_ms);
                times[k][1].push(gpu.prepass_ms);
                times[k][2].push(gpu.forward_ms);
            }
        }
        assert!(
            tiles[1] >= tiles[0] + 2,
            "frame {i}: the shadowed light's two cascades are drawn every frame: {} vs {}",
            tiles[1],
            tiles[0]
        );
    }
    let names = ["shadows", "prepass", "forward"];
    let mut sum = [0.0f32; 2];
    for (p, name) in names.iter().enumerate() {
        let (ma, mb) = (median(times[0][p].clone()), median(times[1][p].clone()));
        sum[0] += ma;
        sum[1] += mb;
        eprintln!(
            "{name}: unshadowed {ma:.3} ms, shadowed {mb:.3} ms, delta {:+.3} ms",
            mb - ma
        );
    }
    eprintln!(
        "{} ({:?}) {width}x{height}, {frames} frames each, interleaved: shadows+prepass+forward {:.3} -> {:.3} ms ({:+.3} ms)",
        info.name,
        info.backend,
        sum[0],
        sum[1],
        sum[1] - sum[0]
    );
}
