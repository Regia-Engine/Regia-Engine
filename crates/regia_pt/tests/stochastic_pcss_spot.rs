// SPDX-License-Identifier: MPL-2.0
//! Stochastic PCSS on a local light (shadow filter mode 5, ADR-10976) against the path tracer.
//!
//! A spot light with a 0.1 m source radius 4 m in front of a wall (the x = 0 plane, facing +X), a
//! 0.4 m wide post standing 2 m from the wall between them. Geometry gives the post's edge a
//! penumbra of source radius × (4 − 2) / 2 = 0.1 m in radius on the wall, a 10-90 % width of
//! 1.374 × 0.1 m for a uniform disc; the tracer draws it from the sphere spot
//! (`PtLight::SphereSpot`). The raster runs Desktop High's local-light atlas with temporal AA on,
//! and its visibility (the frame with the post over the frame without, linear HDR before the
//! temporal resolve, same jitter) is averaged over 32 frames, what the history converges to.
//! Mode 5's 10-90 % width across the edge must be within 25 % of the tracer's; mode 3 (the fixed
//! 16-tap PCSS capped at a 10-texel radius) is recorded beside it.

use regia_core::glam::Vec3;
use regia_pt::extract::{ExtractOptions, from_frame};
use regia_pt::{PathTracer, PtSettings, PtSky};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, GiMode, LabLocalLight, LabMaterial, LabMesh,
    LabScene, LabSpotLight, LabVertex, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset,
    StochasticShadows,
};

const W: u32 = 160;
const H: u32 = 120;
const SOURCE_RADIUS: f32 = 0.1;
/// The light, the post and the wall along +X.
const LIGHT_X: f32 = 4.0;
const POST_X: f32 = 2.0;
const POST_HALF_WIDTH: f32 = 0.2;
const EYE: [f32; 3] = [1.2, 1.5, 0.4];
const TARGET: [f32; 3] = [0.0, 1.5, 0.4];
const FOV_Y: f32 = 0.5;
const FRAMES: usize = 32;

fn grey() -> LabMaterial {
    LabMaterial {
        base_color: [0.6, 0.6, 0.6, 1.0],
        roughness: 1.0,
        metallic: 0.0,
        double_sided: true,
        ..LabMaterial::default()
    }
}

fn quad(c: Vec3, u: Vec3, v: Vec3) -> LabMesh {
    let n = u.cross(v).normalize_or(Vec3::Y).to_array();
    let corners = [c - u - v, c + u - v, c + u + v, c - u + v];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    LabMesh {
        vertices: corners
            .iter()
            .zip(uvs)
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(p.to_array(), n, uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        ..LabMesh::unskinned()
    }
}

/// The scene with the post or without it.
fn scene(post: bool) -> LabScene {
    let mut meshes = vec![quad(Vec3::new(0.0, 1.5, 0.0), Vec3::Y * 3.0, Vec3::Z * 4.0)];
    if post {
        // The post's face toward the light, a plate 0.4 m wide and 4 m tall (double-sided).
        meshes.push(quad(
            Vec3::new(POST_X, 1.5, 0.0),
            Vec3::Y * 2.0,
            Vec3::Z * POST_HALF_WIDTH,
        ));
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
        exposure_ev: 6.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 6.0,
            use_physical_camera: false,
            exposure_compensation: 0.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: vec![LabLocalLight::Spot(LabSpotLight {
            position: [LIGHT_X, 1.5, 0.0],
            direction: [-1.0, 0.0, 0.0],
            color: [1.0; 3],
            intensity: 400.0,
            range: 40.0,
            inner_angle: 0.6,
            outer_angle: 0.7,
            cast_shadows: true,
            source_radius: Some(SOURCE_RADIUS),
        })],
        materials: vec![grey()],
        meshes,
    }
}

/// Desktop High's frame for the lab (as `stochastic_soft_shadows.rs`), temporal AA on, with
/// stochastic PCSS `stochastic` or the preset's PCSS-lite (mode 3).
fn quality(stochastic: bool) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    q.taau = true;
    q.msaa_samples = 1;
    q.render_scale_permille = 1000;
    q.horizontal_plus = false;
    q.volumetric_fog = false;
    q.volumetric_clouds = false;
    q.physical_atmosphere = false;
    q.ssr = false;
    q.reflection_probes = false;
    q.gi = GiMode::Ambient;
    q.screen_space_gi = false;
    q.gi_probes = false;
    q.baked_gi = false;
    q.contact_shadows = false;
    if stochastic {
        q.stochastic_shadows = StochasticShadows::for_preset(RenderProfilePreset::DesktopHigh);
    }
    q
}

/// `FRAMES` linear HDR frames after a camera cut, green channel.
fn frames(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    scene: &LabScene,
    q: FrameQuality,
) -> Vec<Vec<f32>> {
    renderer.camera_cut();
    let frame = scene.as_frame_scene_with_quality(q);
    (0..FRAMES)
        .map(|_| {
            renderer.request_hdr_capture();
            renderer.render_offscreen(device, &frame).expect("frame");
            renderer
                .take_hdr_capture(device)
                .expect("readback")
                .expect("post ran")
                .rgb
                .iter()
                .map(|c| c[1])
                .collect()
        })
        .collect()
}

/// The wall point under pixel (x, y).
fn wall_hit(x: u32, y: u32) -> Option<Vec3> {
    let eye = Vec3::from_array(EYE);
    let fwd = (Vec3::from_array(TARGET) - eye).normalize();
    let right = fwd.cross(Vec3::Y).normalize();
    let up = right.cross(fwd);
    let th = (FOV_Y * 0.5).tan();
    let aspect = W as f32 / H as f32;
    let sx = ((x as f32 + 0.5) / W as f32 * 2.0 - 1.0) * th * aspect;
    let sy = (1.0 - (y as f32 + 0.5) / H as f32 * 2.0) * th;
    let d = (fwd + right * sx + up * sy).normalize();
    (d.x < -1e-3).then(|| eye + d * (-eye.x / d.x))
}

/// Visibility across the post's +Z edge: 1 cm bins of the wall's z from 0.15 to 0.65 m over the
/// band |y − 1.5| < 0.2 m.
fn profile(with: &[f32], without: &[f32]) -> Vec<Option<f64>> {
    let bins = 50usize;
    let (mut sum, mut n) = (vec![0.0f64; bins], vec![0usize; bins]);
    for y in 0..H {
        for x in 0..W {
            let Some(p) = wall_hit(x, y) else { continue };
            if (p.y - 1.5).abs() > 0.2 || p.z < 0.15 || p.z >= 0.65 {
                continue;
            }
            let i = (y * W + x) as usize;
            let open = f64::from(without[i]);
            if open < 1e-6 {
                continue;
            }
            let b = (((p.z - 0.15) / 0.01) as usize).min(bins - 1);
            sum[b] += (f64::from(with[i]) / open).clamp(0.0, 1.5);
            n[b] += 1;
        }
    }
    sum.iter()
        .zip(&n)
        .map(|(s, &k)| (k > 0).then(|| s / k as f64))
        .collect()
}

/// The z (m) where the profile first rises through `level`, linear between bins.
fn crossing(profile: &[Option<f64>], level: f64) -> Option<f64> {
    let mut last: Option<(f64, f64)> = None;
    for (b, v) in profile.iter().enumerate() {
        let Some(v) = *v else { continue };
        let z = 0.15 + 0.01 * (b as f64 + 0.5);
        if let Some((z0, v0)) = last
            && v0 < level
            && v >= level
        {
            return Some(z0 + (z - z0) * (level - v0) / (v - v0).max(1e-9));
        }
        last = Some((z, v));
    }
    None
}

/// The 10-90 % width and the 50 % position of a profile.
fn edge(profile: &[Option<f64>]) -> (f64, f64) {
    let at = |level| crossing(profile, level).expect("the profile crosses 10, 50 and 90 %");
    (at(0.9) - at(0.1), at(0.5))
}

/// Per-frame visibility, averaged over the frames.
fn accumulated(with: &[Vec<f32>], without: &[Vec<f32>]) -> Vec<Option<f64>> {
    let rows: Vec<Vec<Option<f64>>> = with.iter().zip(without).map(|(a, b)| profile(a, b)).collect();
    (0..rows[0].len())
        .map(|b| {
            let v: Vec<f64> = rows.iter().filter_map(|r| r[b]).collect();
            (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
        })
        .collect()
}

#[test]
fn stochastic_pcss_spot_penumbra() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let (with_post, without) = (scene(true), scene(false));
    let traced = |s: &LabScene| -> Vec<f32> {
        let frame = s.as_frame_scene_with_quality(quality(false));
        let pt = from_frame(
            &frame,
            &ExtractOptions {
                sky: Some(PtSky::None),
                ..ExtractOptions::default()
            },
        );
        PathTracer::new(&device)
            .expect("compile")
            .render(
                &pt,
                &PtSettings {
                    spp: 256,
                    max_bounces: 1,
                    jitter: false,
                    ..PtSettings::default()
                },
            )
            .expect("trace")
            .direct
            .iter()
            .map(|c| c[1])
            .collect()
    };
    let pt_profile = profile(&traced(&with_post), &traced(&without));
    let (mut lit_r, mut open_r) = (FrameRenderer::new(), FrameRenderer::new());
    let mut raster = |stochastic: bool| {
        let q = quality(stochastic);
        let open = frames(&mut open_r, &device, &without, q);
        let lit = frames(&mut lit_r, &device, &with_post, q);
        accumulated(&lit, &open)
    };
    let (mode3, mode5) = (raster(false), raster(true));
    let show = |p: &[Option<f64>]| {
        p.iter()
            .map(|v| v.map_or("  -  ".to_string(), |v| format!("{v:.2}")))
            .collect::<Vec<_>>()
            .join(" ")
    };
    eprintln!(
        "traced: {}\nmode 3: {}\nmode 5: {}",
        show(&pt_profile),
        show(&mode3),
        show(&mode5)
    );
    let (t_w, t_50) = edge(&pt_profile);
    let (w3, m3) = edge(&mode3);
    let (w5, m5) = edge(&mode5);
    let disc = 1.374 * f64::from(SOURCE_RADIUS) * f64::from((LIGHT_X - POST_X) / POST_X);
    println!(
        "spot penumbra 10-90 %: traced {:.1} mm (uniform disc {:.1} mm); mode 3 {:.1} mm ({:.2}×, 50 % {:+.1} mm), \
         mode 5 {:.1} mm ({:.2}×, 50 % {:+.1} mm)",
        t_w * 1000.0,
        disc * 1000.0,
        w3 * 1000.0,
        w3 / t_w,
        (m3 - t_50) * 1000.0,
        w5 * 1000.0,
        w5 / t_w,
        (m5 - t_50) * 1000.0
    );
    assert!(
        (t_w / disc - 1.0).abs() < 0.2,
        "the traced sphere spot draws the geometric penumbra: {t_w:.3} m vs {disc:.3} m"
    );
    assert!(
        (w5 / t_w - 1.0).abs() <= 0.25,
        "mode 5's penumbra {w5:.3} m against the traced {t_w:.3} m"
    );
    assert!(
        (m5 - t_50).abs() < 0.03,
        "mode 5's 50 % edge moved: {m5:.3} vs traced {t_50:.3}"
    );
}
