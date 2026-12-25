// SPDX-License-Identifier: MPL-2.0
//! Cutout leaf cards for a sun-trace measurement.
//!
//! Ignored by the default test run. A card run names this test and sets `REGIA_CUTOUT_SHOTS` to a
//! directory. The last frame is written there as `REGIA_CUTOUT_SHOT_NAME` (default
//! `cutout-leaves.png`). The printed `trace_ms` is the contact-shadow timestamp slot the sun
//! trace runs in, averaged over the second half of the frames.

use regia_render::hwrt::RtShadowRequest;
use regia_render::{
    ALPHA_MASK, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    LabTexture, LabVertex, box_mesh,
};

const W: u32 = 1280;
const H: u32 = 720;
const LIGHT: [f32; 3] = [0.35, -1.0, 0.2];
const FRAMES: u32 = 24;

fn leaf_alpha() -> LabTexture {
    const N: u32 = 32;
    let mut rgba = vec![0u8; (N * N * 4) as usize];
    for y in 0..N {
        for x in 0..N {
            let u = (x as f32 + 0.5) / N as f32;
            let v = (y as f32 + 0.5) / N as f32;
            let dx = (u - 0.5) * 2.0;
            let dy = (v - 0.5) * 2.4;
            let inside = dx * dx + dy * dy < 0.62;
            let i = ((y * N + x) * 4) as usize;
            rgba[i] = 30;
            rgba[i + 1] = if inside { 110 } else { 40 };
            rgba[i + 2] = 28;
            rgba[i + 3] = if inside { 255 } else { 0 };
        }
    }
    LabTexture {
        width: N,
        height: N,
        rgba,
    }
}

fn leaf_card(center: [f32; 3], half: f32) -> LabMesh {
    let [x, y, z] = center;
    let n = [0.0, 1.0, 0.0];
    let corner = |px: f32, pz: f32, uv: [f32; 2]| LabVertex::from_pos_normal_uv([px, y, pz], n, uv);
    // Same winding as the any-hit card: a ray from the ground hits it.
    LabMesh {
        vertices: vec![
            corner(x - half, z - half, [0.0, 0.0]),
            corner(x + half, z - half, [1.0, 0.0]),
            corner(x + half, z + half, [1.0, 1.0]),
            corner(x - half, z + half, [0.0, 1.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 1,
        ..LabMesh::unskinned()
    }
}

fn forest() -> LabScene {
    let (gv, gi) = box_mesh([18.0, 0.05, 18.0]);
    let mut meshes = vec![LabMesh {
        vertices: gv
            .into_iter()
            .map(|mut v| {
                v.position[1] -= 0.05;
                v
            })
            .collect(),
        indices: gi,
        material: 0,
        ..LabMesh::unskinned()
    }];
    let (tv, ti) = box_mesh([0.08, 0.7, 0.08]);
    for row in 0..6 {
        for col in 0..8 {
            let x = col as f32 * 1.7 - 6.0;
            let z = row as f32 * 1.7 - 4.2;
            meshes.push(leaf_card([x, 2.4, z], 0.55));
            meshes.push(LabMesh {
                vertices: tv
                    .iter()
                    .map(|v| {
                        let mut out = *v;
                        out.position[0] += x;
                        out.position[1] += 0.7;
                        out.position[2] += z;
                        out
                    })
                    .collect(),
                indices: ti.clone(),
                material: 2,
                ..LabMesh::unskinned()
            });
        }
    }
    LabScene {
        width: W,
        height: H,
        eye: [9.0, 5.5, 11.0],
        target: [0.0, 1.2, 0.0],
        fov_y: 0.72,
        near: 0.1,
        far: 80.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 13.5,
        ambient_lux: 3_000.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new(LIGHT, [1.0, 0.96, 0.88], 70_000.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.35, 0.38, 0.28, 1.0],
                roughness: 0.9,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.2, 0.45, 0.16, 1.0],
                alpha_mode: ALPHA_MASK,
                alpha_cutoff: 0.5,
                albedo: Some(leaf_alpha()),
                roughness: 0.7,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.28, 0.2, 0.12, 1.0],
                roughness: 0.85,
                ..LabMaterial::default()
            },
        ],
        meshes,
    }
}

fn clocks() -> String {
    match std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=clocks.sm,clocks.max.sm,clocks.mem,pstate,utilization.gpu,temperature.gpu",
            "--format=csv,noheader",
        ])
        .output()
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Ok(out) => format!("nvidia-smi exit {}", out.status),
        Err(err) => format!("nvidia-smi unavailable ({err})"),
    }
}

fn loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[test]
#[ignore = "5080 cutout measurement; set REGIA_CUTOUT_SHOTS"]
fn cutout_leaf_cards_sun_trace() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        if std::env::var_os("REGIA_REQUIRE_CUTOUT_MASK").is_some_and(|v| v == "1") {
            panic!("REGIA_REQUIRE_CUTOUT_MASK=1 but this adapter has no ray queries");
        }
        return;
    };
    let info = device.adapter.get_info();
    let dir = std::env::var("REGIA_CUTOUT_SHOTS").unwrap_or_default();
    assert!(!dir.is_empty(), "REGIA_CUTOUT_SHOTS is not set");
    let name = std::env::var("REGIA_CUTOUT_SHOT_NAME").unwrap_or_else(|_| "cutout-leaves.png".to_string());
    println!("adapter: {} ({:?})", info.name, info.backend);
    println!("clocks before: {}", clocks());
    println!("load before: {}", loadavg());

    let lab = forest();
    let mut quality = FrameQuality::LAB;
    quality.sun_shadow_trace = RtShadowRequest::On;
    let frame = lab.as_frame_scene_with_quality(quality);
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    let mut pixels = Vec::new();
    let mut trace = 0.0f32;
    let mut shadows = 0.0f32;
    let mut frame_ms = 0.0f32;
    let counted = FRAMES / 2;
    for i in 0..FRAMES {
        pixels = renderer.render_offscreen(&device, &frame).expect("frame").pixels;
        if i >= counted {
            let gpu = renderer.gpu_timings();
            trace += gpu.contact_shadows_ms;
            shadows += gpu.shadows_ms;
            frame_ms += gpu.frame_ms;
        }
    }
    let n = counted as f32;
    let report = renderer.sun_trace_report();
    println!("clocks after: {}", clocks());
    println!("load after: {}", loadavg());
    println!(
        "trace_ms {:.4} shadow_maps_ms {:.4} frame_ms {:.4} variant {} casters {} triangles {} masked {}",
        trace / n,
        shadows / n,
        frame_ms / n,
        report.selection.variant.as_str(),
        report.casters,
        report.triangles,
        report.masked_casters
    );
    let path = std::path::Path::new(&dir).join(&name);
    let file = std::fs::File::create(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    writer.write_image_data(&pixels).expect("png data");
    println!("wrote {}", path.display());
}
