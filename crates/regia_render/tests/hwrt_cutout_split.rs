// SPDX-License-Identifier: MPL-2.0
//! GPU check of the cutout BLAS split (ADR-16426).
//!
//! One masked mesh holds three triangles over a ground. Their texture coordinates classify as
//! opaque, fully transparent and mixed. The trace builds one bottom-level structure: the opaque
//! triangle commits, the transparent triangle is left out, and the mixed triangle is alpha-tested.
//! A ground point under the opaque triangle is dark. A ground point under the transparent triangle,
//! and under the mixed triangle's clear texel, matches the same frame with the card removed.
//!
//! The test returns without judging when the device has no ray queries or its cutout tier is not
//! `BindingArray`. `REGIA_REQUIRE_CUTOUT_MASK=1` turns that return into a failure.

use regia_render::hwrt::{CutoutMaskTier, RtShadowRequest, SunShadowVariant, cutout_mask_tier};
use regia_render::{
    ALPHA_MASK, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    LabTexture, LabVertex, RenderDevice, box_mesh,
};

const W: u32 = 384;
const H: u32 = 288;
/// Direction the sun's light travels. The shadow of a point is that point plus this vector times
/// the steps that reach the ground.
const LIGHT: [f32; 3] = [0.0, -1.0, 0.55];
/// Ground box plus the two triangles the split keeps (the transparent one is not a primitive).
const SPLIT_TRIANGLES: u64 = 14;

fn vert(position: [f32; 3], uv: [f32; 2]) -> LabVertex {
    LabVertex::from_pos_normal_uv(position, [0.0, 1.0, 0.0], uv)
}

/// 8×8 albedo. Columns 0–3 are opaque, columns 4–7 are clear. Cutoff 0.5.
fn half_alpha() -> LabTexture {
    let mut rgba = vec![0u8; 8 * 8 * 4];
    for y in 0..8 {
        for x in 0..8 {
            let i = (y * 8 + x) * 4;
            rgba[i] = 40;
            rgba[i + 1] = 140;
            rgba[i + 2] = 50;
            rgba[i + 3] = if x < 4 { 255 } else { 0 };
        }
    }
    LabTexture {
        width: 8,
        height: 8,
        rgba,
    }
}

/// The three triangles, in the winding a ray from the ground hits (the any-hit card).
fn card_mesh() -> LabMesh {
    // UVs are the classifier's opaque, transparent and mixed triples.
    let vertices = vec![
        vert([-3.25, 2.0, -0.25], [0.22, 0.35]),
        vert([-2.75, 2.0, -0.25], [0.30, 0.45]),
        vert([-3.00, 2.0, 0.20], [0.34, 0.38]),
        vert([-0.25, 2.0, -0.25], [0.72, 0.35]),
        vert([0.25, 2.0, -0.25], [0.80, 0.45]),
        vert([0.00, 2.0, 0.20], [0.76, 0.38]),
        vert([2.00, 2.0, -0.40], [0.30, 0.34]),
        vert([3.40, 2.0, -0.40], [0.70, 0.34]),
        vert([2.70, 2.0, 0.50], [0.50, 0.46]),
    ];
    LabMesh {
        vertices,
        indices: vec![0, 1, 2, 3, 4, 5, 6, 7, 8],
        material: 1,
        ..LabMesh::unskinned()
    }
}

fn scene(with_card: bool) -> LabScene {
    let (gv, gi) = box_mesh([12.0, 0.05, 12.0]);
    let mut meshes = vec![LabMesh {
        vertices: translate_y(&gv, -0.05),
        indices: gi,
        material: 0,
        ..LabMesh::unskinned()
    }];
    if with_card {
        meshes.push(card_mesh());
    }
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 9.0, 7.5],
        target: [0.0, 0.0, 0.4],
        fov_y: 0.8,
        near: 0.1,
        far: 80.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 14.0,
        ambient_lux: 2_000.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new(LIGHT, [1.0; 3], 80_000.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.55, 0.55, 0.52, 1.0],
                roughness: 0.8,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.15, 0.45, 0.18, 1.0],
                alpha_mode: ALPHA_MASK,
                alpha_cutoff: 0.5,
                albedo: Some(half_alpha()),
                roughness: 0.8,
                ..LabMaterial::default()
            },
        ],
        meshes,
    }
}

fn translate_y(vertices: &[LabVertex], y: f32) -> Vec<LabVertex> {
    vertices
        .iter()
        .map(|v| {
            let mut out = *v;
            out.position[1] += y;
            out
        })
        .collect()
}

fn quality() -> FrameQuality {
    let mut quality = FrameQuality::LAB;
    quality.sun_shadow_trace = RtShadowRequest::On;
    quality
}

fn project(world: [f32; 3]) -> (u32, u32) {
    let lab = scene(false);
    let view = regia_core::glam::camera::rh::view::look_at_mat4(
        lab.eye.into(),
        lab.target.into(),
        regia_core::glam::Vec3::Y,
    );
    let proj = regia_core::glam::camera::rh::proj::directx::perspective(
        lab.fov_y,
        W as f32 / H as f32,
        lab.near,
        lab.far,
    );
    let clip = proj * view * regia_core::glam::Vec3::from(world).extend(1.0);
    let ndc = clip.truncate() / clip.w;
    let x = (ndc.x * 0.5 + 0.5) * W as f32;
    let y = (0.5 - ndc.y * 0.5) * H as f32;
    (
        x.round().clamp(0.0, (W - 1) as f32) as u32,
        y.round().clamp(0.0, (H - 1) as f32) as u32,
    )
}

/// Where `point` (on the card) lands on the ground, along the light.
fn shadow_of(point: [f32; 3]) -> [f32; 3] {
    let t = -point[1] / LIGHT[1];
    [point[0] + LIGHT[0] * t, 0.0, point[2] + LIGHT[2] * t]
}

fn luma(pixels: &[u8], x: u32, y: u32) -> f32 {
    let i = ((y * W + x) * 4) as usize;
    0.25 * f32::from(pixels[i]) + 0.5 * f32::from(pixels[i + 1]) + 0.25 * f32::from(pixels[i + 2])
}

fn draw(device: &RenderDevice, lab: &LabScene) -> (Vec<u8>, regia_render::SunTraceReport) {
    let mut renderer = FrameRenderer::new();
    let frame = lab.as_frame_scene_with_quality(quality());
    let mut pixels = Vec::new();
    for _ in 0..3 {
        pixels = renderer.render_offscreen(device, &frame).expect("frame").pixels;
    }
    (pixels, renderer.sun_trace_report())
}

/// `true` when `at` is much darker in `caster` than in `open`.
fn is_shadow(caster: &[u8], open: &[u8], at: (u32, u32)) -> bool {
    let (x, y) = at;
    let o = luma(open, x, y);
    let c = luma(caster, x, y);
    o > 16.0 && c < 0.5 * o
}

/// `true` when `at` matches `open` within a tonemap step.
fn is_lit(caster: &[u8], open: &[u8], at: (u32, u32)) -> bool {
    let i = ((at.1 * W + at.0) * 4) as usize;
    (0..3).all(|k| caster[i + k].abs_diff(open[i + k]) <= 4)
}

#[test]
fn the_opaque_geometry_shadows_and_the_transparent_triangle_does_not() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        return;
    };
    let info = device.adapter.get_info();
    let limits = device.device.limits();
    let tier = cutout_mask_tier(device.device.features(), &limits, info.backend);
    if tier != CutoutMaskTier::BindingArray {
        println!("skipped: cutout mask tier {tier:?} on {}", info.name);
        if std::env::var_os("REGIA_REQUIRE_CUTOUT_MASK").is_some_and(|v| v == "1") {
            panic!(
                "REGIA_REQUIRE_CUTOUT_MASK=1 but the tier is {tier:?} on {} (binding arrays are requested when REGIA_BINDLESS_LEVEL is 3 before the device is created)",
                info.name
            );
        }
        return;
    }
    let (caster, report) = draw(&device, &scene(true));
    let (open, _) = draw(&device, &scene(false));
    assert_eq!(report.selection.variant, SunShadowVariant::RayQuery);
    assert_eq!(report.failure, None);
    assert_eq!(report.masked_casters, 1, "the card is the one masked caster");
    assert_eq!(report.skipped_masked, 0);
    assert_eq!(
        report.triangles, SPLIT_TRIANGLES,
        "the transparent triangle is not in the bottom-level structure"
    );

    // Opaque triangle centroid, transparent triangle centroid, mixed opaque texel, mixed clear texel.
    let samples = [
        ("opaque", [-3.0, 2.0, -0.1], true),
        ("transparent", [0.0, 2.0, -0.1], false),
        ("mixed-opaque", [2.161, 2.0, -0.337], true),
        ("mixed-clear", [3.239, 2.0, -0.337], false),
    ];
    let mut pixels = Vec::new();
    for (name, point, shadowed) in samples {
        let ground = shadow_of(point);
        let at = project(ground);
        let card_at = project(point);
        assert!(
            at.0.abs_diff(card_at.0) + at.1.abs_diff(card_at.1) > 8,
            "{name}: shadow pixel {at:?} sits on the card {card_at:?}"
        );
        let dark = is_shadow(&caster, &open, at);
        let lit = is_lit(&caster, &open, at);
        println!(
            "{name}: pixel {at:?} luma {:.1} against open {:.1}",
            luma(&caster, at.0, at.1),
            luma(&open, at.0, at.1)
        );
        if shadowed {
            assert!(dark, "{name} texel casts no shadow at {at:?}");
        } else {
            assert!(lit, "{name} texel still darkens {at:?}");
        }
        pixels.push(at);
    }
    assert!(
        pixels[2].0.abs_diff(pixels[3].0) + pixels[2].1.abs_diff(pixels[3].1) >= 8,
        "the mixed samples landed on the same pixels: {pixels:?}"
    );
}
