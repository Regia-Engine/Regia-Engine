// SPDX-License-Identifier: MPL-2.0
//! Capsule occlusion against the path tracer (ADR-11270, `regia_render::capsule_occlusion`).
//!
//! A T-posed body stands on a grey floor under a uniform sky. The path tracer sees the body as
//! real geometry (each capsule a chain of black spheres, so it bounces nothing back), the raster
//! sees the same body drawn plus its 13 capsules as occluders. In a floor disc under the feet the
//! darkening ratio (1 − with body / without) of the raster must be within 20 % of the traced one.
//! Pixels where the body itself is in view are left out (the tracer's first-hit albedo is the
//! body's black there). Both numbers are printed.

use regia_core::glam::camera::rh::proj::directx::perspective;
use regia_core::glam::camera::rh::view::look_at_mat4;
use regia_core::glam::{Vec3, Vec4};
use regia_pt::extract::{ExtractOptions, from_frame};
use regia_pt::{PathTracer, PtSettings, PtSky};
use regia_render::{
    CapsuleOcclusionSettings, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh,
    LabScene, LabVertex, RenderDevice, box_mesh, translate_mesh, uv_sphere,
};
use regia_scene::character_capsules::{BodyCapsule, CharacterCapsules};

const W: u32 = 256;
const H: u32 = 144;
const EYE: [f32; 3] = [0.0, 2.4, 2.2];
const TARGET: [f32; 3] = [0.0, 0.2, -0.05];
const FOV_Y: f32 = 0.7;
/// The foot disc: centre and radius on the floor, metres.
const FOOT: ([f32; 3], f32) = ([0.0, 0.0, -0.05], 0.25);

/// The GPU test's T-posed body (`regia_render/tests/capsule_occlusion.rs`).
fn t_pose() -> CharacterCapsules {
    let v = |x: f32, y: f32, z: f32| Vec3::new(x, y, z);
    let mut body = CharacterCapsules::default();
    for s in [1.0f32, -1.0] {
        let x = 0.1 * s;
        body.push(BodyCapsule::new(v(x, 0.05, 0.0), v(x, 0.05, -0.15), 0.045));
        body.push(BodyCapsule::new(v(x, 0.08, 0.0), v(x, 0.5, 0.0), 0.055));
        body.push(BodyCapsule::new(v(x, 0.5, 0.0), v(x, 0.95, 0.0), 0.08));
        body.push(BodyCapsule::new(
            v(0.2 * s, 1.45, 0.0),
            v(0.5 * s, 1.45, 0.0),
            0.05,
        ));
        body.push(BodyCapsule::new(
            v(0.5 * s, 1.45, 0.0),
            v(0.77 * s, 1.45, 0.0),
            0.04,
        ));
    }
    body.push(BodyCapsule::new(v(-0.1, 0.95, 0.0), v(0.1, 0.95, 0.0), 0.11));
    body.push(BodyCapsule::new(v(0.0, 1.05, 0.0), v(0.0, 1.5, 0.0), 0.15));
    body.push(BodyCapsule::new(v(0.0, 1.6, 0.0), v(0.0, 1.72, 0.0), 0.10));
    body
}

/// The body as one mesh: every capsule a chain of spheres 0.4 radii apart.
fn body_mesh(body: &CharacterCapsules) -> (Vec<LabVertex>, Vec<u32>) {
    let (mut vertices, mut indices) = (Vec::new(), Vec::new());
    for cap in &body.capsules {
        let (sv, si) = uv_sphere(cap.radius, 16, 10);
        let steps = ((cap.b - cap.a).length() / (0.4 * cap.radius)).ceil().max(1.0) as u32;
        for k in 0..=steps {
            let c = cap.a.lerp(cap.b, k as f32 / steps as f32);
            let base = vertices.len() as u32;
            vertices.extend(translate_mesh(&sv, c.to_array()));
            indices.extend(si.iter().map(|i| i + base));
        }
    }
    (vertices, indices)
}

fn scene(with_body: bool) -> LabScene {
    let (gv, gi) = box_mesh([12.0, 0.05, 12.0]);
    let mut meshes = vec![LabMesh {
        vertices: translate_mesh(&gv, [0.0, -0.05, 0.0]),
        indices: gi,
        material: 0,
        ..LabMesh::unskinned()
    }];
    if with_body {
        let (vertices, indices) = body_mesh(&t_pose());
        meshes.push(LabMesh {
            vertices,
            indices,
            material: 1,
            ..LabMesh::unskinned()
        });
    }
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: FOV_Y,
        near: 0.05,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 10_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.5, 0.5, 0.5, 1.0],
                roughness: 1.0,
                metallic: 0.0,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.0, 0.0, 0.0, 1.0],
                roughness: 1.0,
                metallic: 0.0,
                ..LabMaterial::default()
            },
        ],
        meshes,
    }
}

fn quality() -> FrameQuality {
    let mut q = FrameQuality::LAB;
    q.horizontal_plus = false;
    q
}

fn disc_pixels() -> Vec<usize> {
    let vp = perspective(FOV_Y, W as f32 / H as f32, 0.05, 100.0)
        * look_at_mat4(Vec3::from_array(EYE), Vec3::from_array(TARGET), Vec3::Y);
    let ((centre, radius), steps) = (FOOT, 48);
    let mut out = Vec::new();
    for i in 0..steps {
        for j in 0..steps {
            let x = -radius + 2.0 * radius * (i as f32 + 0.5) / steps as f32;
            let z = -radius + 2.0 * radius * (j as f32 + 0.5) / steps as f32;
            if x * x + z * z > radius * radius {
                continue;
            }
            let clip = vp * Vec4::new(centre[0] + x, centre[1], centre[2] + z, 1.0);
            let ndc = clip.truncate() / clip.w;
            let (px, py) = (
                ((ndc.x * 0.5 + 0.5) * W as f32) as u32,
                ((0.5 - ndc.y * 0.5) * H as f32) as u32,
            );
            if px < W && py < H {
                out.push((py * W + px) as usize);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn srgb_to_linear(c: u8) -> f64 {
    let c = f64::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn luma(rgb: [f64; 3]) -> f64 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

fn pt_luma(img: &regia_pt::PtImage, i: usize) -> f64 {
    let [r, g, b] = img.beauty[i];
    luma([f64::from(r), f64::from(g), f64::from(b)])
}

fn px_luma(bytes: &[u8], i: usize) -> f64 {
    luma([
        srgb_to_linear(bytes[4 * i]),
        srgb_to_linear(bytes[4 * i + 1]),
        srgb_to_linear(bytes[4 * i + 2]),
    ])
}

/// Acceptance (ADR-11270): the raster's darkening in the foot disc is within 20 % of the path
/// tracer's.
#[test]
fn capsule_occlusion_against_reference() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let tracer = match PathTracer::new(&device) {
        Ok(tracer) => tracer,
        Err(err) => panic!("compile the path tracer: {err:?}"),
    };
    let settings = PtSettings {
        spp: 48,
        max_bounces: 2,
        jitter: false,
        ..PtSettings::default()
    };
    let options = ExtractOptions {
        sky: Some(PtSky::Uniform([1000.0; 3])),
        ..ExtractOptions::default()
    };
    let (open_scene, body_scene) = (scene(false), scene(true));
    let trace = |lab: &LabScene| match tracer.render(
        &from_frame(&lab.as_frame_scene_with_quality(quality()), &options),
        &settings,
    ) {
        Ok(image) => image,
        Err(err) => panic!("trace: {err:?}"),
    };
    let (pt_open, pt_body) = (trace(&open_scene), trace(&body_scene));

    let mut renderer = FrameRenderer::new();
    let raster = |renderer: &mut FrameRenderer| match renderer
        .render_offscreen(&device, &body_scene.as_frame_scene_with_quality(quality()))
    {
        Ok(frame) => frame.pixels,
        Err(err) => panic!("frame: {err}"),
    };
    let raster_off = raster(&mut renderer);
    renderer.set_occlusion_characters(&[t_pose()]);
    renderer.set_capsule_occlusion(CapsuleOcclusionSettings {
        enabled: true,
        ..CapsuleOcclusionSettings::default()
    });
    let raster_on = raster(&mut renderer);

    // Floor pixels only: the tracer's first hit is the grey floor, not the black body.
    let pixels: Vec<usize> = disc_pixels()
        .into_iter()
        .filter(|&i| pt_body.albedo[i][1] > 0.25)
        .collect();
    assert!(
        pixels.len() > 100,
        "{} floor pixels in the foot disc",
        pixels.len()
    );
    let mean = |f: &dyn Fn(usize) -> f64| pixels.iter().map(|&i| f(i)).sum::<f64>() / pixels.len() as f64;
    let traced = 1.0 - mean(&|i| pt_luma(&pt_body, i)) / mean(&|i| pt_luma(&pt_open, i));
    let shaded = 1.0 - mean(&|i| px_luma(&raster_on, i)) / mean(&|i| px_luma(&raster_off, i));
    let ratio = shaded / traced;
    eprintln!(
        "foot disc ({} floor pixels): traced darkening {:.1} %, raster darkening {:.1} %, ratio {ratio:.3}",
        pixels.len(),
        100.0 * traced,
        100.0 * shaded
    );
    assert!(traced > 0.1, "the traced body darkens the disc: {traced}");
    assert!(
        (0.8..=1.2).contains(&ratio),
        "raster darkening {shaded:.3} vs traced {traced:.3}"
    );
}
