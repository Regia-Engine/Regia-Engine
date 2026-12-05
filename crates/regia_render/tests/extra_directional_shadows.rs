// SPDX-License-Identifier: MPL-2.0
//! Shadows of the extra directional lights (KI-RN-001, ADR-10214), on lavapipe.
//!
//! The scene: a matte ground quad at y = 0, a small square blocker 1 m over it, a dark sun (no
//! cascades) and ambient 0, so the only light is one extra directional light travelling along
//! +x and down at 45 degrees. Its shadow of the blocker on the ground is then the blocker's
//! square moved 1 m along +x: the test projects that square through the camera and checks the
//! frame is dark there and lit on the far side, against the same frame with the light unshadowed.

use regia_core::glam::{Vec3, Vec4};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    LightsViews, PostSettings, RenderDevice,
};

/// One GPU test of this binary at a time: each test opens its own headless device, and concurrent
/// device create-and-drop in one process live-locks the NVIDIA driver (ADR-1438, ADR-1439). Held for
/// the whole test body, declared before the device so the device drops first (ADR-11276).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

const W: u32 = 160;
const H: u32 = 120;
const EYE: [f32; 3] = [0.0, 6.0, 4.0];
const FOV_Y: f32 = 0.9;
/// Blocker height over the ground and half size (metres).
const BLOCKER_Y: f32 = 1.0;
const BLOCKER_HALF: f32 = 0.5;

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skipping: no headless GPU (lavapipe?): {err}");
            None
        }
    }
}

/// A horizontal quad at height `y`, centred on `(cx, cz)`, front face +Y.
fn flat(cx: f32, cz: f32, y: f32, half: f32) -> LabMesh {
    let corners = [
        ([cx - half, y, cz + half], [0.0, 1.0]),
        ([cx + half, y, cz + half], [1.0, 1.0]),
        ([cx + half, y, cz - half], [1.0, 0.0]),
        ([cx - half, y, cz - half], [0.0, 0.0]),
    ];
    LabMesh {
        vertices: corners
            .iter()
            .map(|&(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 1.0, 0.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    }
}

/// The extra light: travels along +x and down at 45 degrees.
fn light() -> DirectionalLightUniform {
    DirectionalLightUniform::new([1.0, -1.0, 0.0], [1.0, 1.0, 1.0], 20_000.0)
}

fn scene(blocker: bool) -> LabScene {
    let mut meshes = vec![flat(0.0, 0.0, 0.0, 6.0)];
    if blocker {
        meshes.push(flat(0.0, 0.0, BLOCKER_Y, BLOCKER_HALF));
    }
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: [0.0, 0.0, 0.0],
        fov_y: FOV_Y,
        near: 0.05,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        // The blocker's underside faces the ground: it must cast from both faces.
        double_sided: true,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.6, 0.6, 0.6, 1.0],
            roughness: 1.0,
            metallic: 0.0,
            ..LabMaterial::default()
        }],
        meshes,
    }
}

fn render(device: &RenderDevice, scene: &LabScene, quality: FrameQuality, casts: bool) -> Vec<u8> {
    let frame = scene.as_frame_scene_with_quality(quality);
    let mut renderer = FrameRenderer::new();
    let mut extra_shadows = [false; regia_render::MAX_EXTRA_DIRECTIONAL];
    extra_shadows[0] = casts;
    renderer.set_lights_views(&LightsViews {
        extra_directional: vec![light()],
        extra_shadows,
        ..LightsViews::default()
    });
    renderer.render_offscreen(device, &frame).expect("frame").pixels
}

fn shadowing() -> FrameQuality {
    FrameQuality {
        extra_directional_shadows: 1,
        ..FrameQuality::LAB
    }
}

/// Pixel of a world point through the scene's camera (right-handed, y up, the picture's y down).
fn pixel_of(p: [f32; 3]) -> (f32, f32) {
    let view = regia_core::glam::camera::rh::view::look_at_mat4(Vec3::from_array(EYE), Vec3::ZERO, Vec3::Y);
    let proj =
        regia_core::glam::camera::rh::proj::directx::perspective(FOV_Y, W as f32 / H as f32, 0.05, 100.0);
    let clip = proj * view * Vec4::new(p[0], p[1], p[2], 1.0);
    let ndc = clip.truncate() / clip.w;
    ((ndc.x * 0.5 + 0.5) * W as f32, (0.5 - ndc.y * 0.5) * H as f32)
}

fn luma_at(px: &[u8], x: u32, y: u32) -> f64 {
    let i = ((y * W + x) * 4) as usize;
    0.2126 * f64::from(px[i]) + 0.7152 * f64::from(px[i + 1]) + 0.0722 * f64::from(px[i + 2])
}

/// Mean luma over a 5 × 5 pixel window around the projection of the ground point `(x, 0, z)`.
fn ground_luma(px: &[u8], x: f32, z: f32) -> f64 {
    let (cx, cy) = pixel_of([x, 0.0, z]);
    let (cx, cy) = (cx.round() as i64, cy.round() as i64);
    let mut sum = 0.0;
    let mut n = 0.0;
    for dy in -2..=2 {
        for dx in -2..=2 {
            let (x, y) = (cx + dx, cy + dy);
            assert!(
                x >= 0 && y >= 0 && x < W as i64 && y < H as i64,
                "probe off screen"
            );
            sum += luma_at(px, x as u32, y as u32);
            n += 1.0;
        }
    }
    sum / n
}

#[test]
fn second_directional_light_casts_shadow() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let blocked = scene(true);
    let shadowed = render(&device, &blocked, shadowing(), true);
    let unshadowed = render(&device, &blocked, shadowing(), false);
    // The analytic shadow: the blocker's square moved by its height along +x (light at 45 degrees).
    let (sx, sz) = (BLOCKER_Y, 0.0);
    let inside = ground_luma(&shadowed, sx, sz);
    let inside_lit = ground_luma(&unshadowed, sx, sz);
    // Lit ground beside the shadow, on the far side (+x) and on the light's side (-x, past the
    // blocker's own outline as the camera sees it).
    let far_side = ground_luma(&shadowed, sx + 1.2, sz);
    let far_side_lit = ground_luma(&unshadowed, sx + 1.2, sz);
    let light_side = ground_luma(&shadowed, -1.6, 0.6);
    let light_side_lit = ground_luma(&unshadowed, -1.6, 0.6);
    eprintln!(
        "shadow centre {inside:.1} (unshadowed {inside_lit:.1}); far side {far_side:.1} ({far_side_lit:.1}); \
         light side {light_side:.1} ({light_side_lit:.1})"
    );
    assert!(
        inside_lit > 40.0,
        "the extra light must light the ground: {inside_lit:.1}"
    );
    assert!(
        inside < 0.25 * inside_lit,
        "the blocker must shadow the ground under the extra light: {inside:.1} vs lit {inside_lit:.1}"
    );
    assert!(
        (far_side - far_side_lit).abs() <= 3.0,
        "past the analytic shadow the ground stays lit: {far_side:.1} vs {far_side_lit:.1}"
    );
    assert!(
        (light_side - light_side_lit).abs() <= 3.0,
        "the light's side of the blocker stays lit: {light_side:.1} vs {light_side_lit:.1}"
    );
    // The edges sit where the analytic square does: 0.25 m inside each edge along x is dark, 0.25 m
    // outside lit.
    for (x, dark) in [
        (sx - BLOCKER_HALF + 0.25, true),
        (sx + BLOCKER_HALF - 0.25, true),
        (sx + BLOCKER_HALF + 0.25, false),
    ] {
        let got = ground_luma(&shadowed, x, sz);
        let lit = ground_luma(&unshadowed, x, sz);
        eprintln!("x = {x:.2}: {got:.1} (lit {lit:.1})");
        if dark {
            assert!(
                got < 0.5 * lit,
                "x = {x:.2} lies in the analytic shadow: {got:.1} vs {lit:.1}"
            );
        } else {
            assert!(
                got > 0.85 * lit,
                "x = {x:.2} lies outside the analytic shadow: {got:.1} vs {lit:.1}"
            );
        }
    }
}

#[test]
fn an_extra_light_the_tier_does_not_shadow_stays_unshadowed() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Tier cap 0 (the lab baseline, Desktop Low and below): the casting light shades unshadowed,
    // byte for byte the frame of a light that does not cast.
    let Some(device) = device() else { return };
    let blocked = scene(true);
    let capped = render(&device, &blocked, FrameQuality::LAB, true);
    let off = render(&device, &blocked, FrameQuality::LAB, false);
    assert!(
        capped == off,
        "a tier cap of 0 must leave the extra light unshadowed"
    );
    let inside = ground_luma(&capped, BLOCKER_Y, 0.0);
    assert!(
        inside > 40.0,
        "unshadowed: the ground under the blocker is lit: {inside:.1}"
    );
}
