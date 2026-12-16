// SPDX-License-Identifier: MPL-2.0
//! Material quality schemes (`MaterialScheme`, `FrameRenderer::set_material_scheme_level`) and the
//! flat ambient's own color (`Environment::ambient_color`, `FrameRenderer::set_ambient_color`),
//! ADR-14655.
//!
//! The scheme tests draw one white-lit plane whose material comes from a scheme slot (high: an
//! opaque red, low: a double-sided blue, which needs the cull-none pipeline set), the way the ECS
//! path draws it: the frame mesh carries the slot's material and its registry key. Warming both
//! levels first, the switch builds no pipeline on the frame thread; without the warm the same
//! switch builds at least one (the control that shows the count can move).
//!
//! The ambient color tests light a white plane with the flat ambient only (IBL off, the sun below
//! the plane, so the plane is in its own shadow) and read the frame's pixels with the Neutral
//! tonemapper, which keeps a dim primary on its own channel. No golden.

use std::sync::Arc;

use regia_render::forward_lite::ForwardLite;
use regia_render::pipeline_cache::pipelines_created_on_this_thread;
use regia_render::shading_model::material_key;
use regia_render::{
    CpuMaterial, DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, FrameScene, GiMode,
    LabMaterial, LabMesh, LabScene, LabVertex, MaterialQualityLevel, MaterialScheme, PostSettings,
    RenderDevice, RenderProfile, RenderProfilePreset, TonemapOperator,
};

const W: u32 = 160;
const H: u32 = 120;

/// Serializes device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// A 40 × 40 m plane at y = 0 facing up.
fn ground() -> LabMesh {
    let corner = |x: f32, z: f32| LabVertex::from_pos_normal_uv([x, 0.0, z], [0.0, 1.0, 0.0], [0.0; 2]);
    LabMesh {
        vertices: vec![
            corner(-20.0, 20.0),
            corner(20.0, 20.0),
            corner(20.0, -20.0),
            corner(-20.0, -20.0),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        ..LabMesh::unskinned()
    }
}

/// The plane seen from 2 m up, lit by `ambient_lux` of flat ambient and a sun that shines from
/// below (the plane faces away from it: in shadow).
fn scene(ambient_lux: f32) -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 2.0, 4.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 13.5,
        ambient_lux,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 13.5,
            tonemap: TonemapOperator::Neutral,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.2, 1.0, 0.1], [1.0; 3], 50_000.0),
        local_lights: Vec::new(),
        materials: vec![white()],
        meshes: vec![ground()],
    }
}

fn white() -> LabMaterial {
    LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        roughness: 0.9,
        ..LabMaterial::default()
    }
}

/// The CPU color loop with the flat ambient and nothing that adds light of its own.
fn quality(preset: RenderProfilePreset) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
    q.gpu_driven = false;
    q.visibility_buffer = false;
    q.taau = false;
    q.msaa_samples = 1;
    q.render_scale_permille = 1000;
    q.horizontal_plus = false;
    q.volumetric_fog = false;
    q.volumetric_clouds = false;
    q.ssr = false;
    q.reflection_probes = false;
    q.gi = GiMode::Ambient;
    q.screen_space_gi = false;
    q.gi_probes = false;
    q.baked_gi = false;
    q
}

/// The pixel at the middle of the frame's lower third (on the plane).
fn plane_pixel(pixels: &[u8]) -> [u8; 3] {
    let (x, y) = (W / 2, H * 2 / 3);
    let i = ((y * W + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2]]
}

fn render_frame(device: &RenderDevice, renderer: &mut FrameRenderer, frame: &FrameScene<'_>) -> Vec<u8> {
    match renderer.render_offscreen(device, frame) {
        Ok(frame) => frame.pixels,
        Err(err) => panic!("offscreen frame: {err:?}"),
    }
}

fn render(device: &RenderDevice, renderer: &mut FrameRenderer, lab: &LabScene, q: FrameQuality) -> Vec<u8> {
    render_frame(device, renderer, &lab.as_frame_scene_with_quality(q))
}

/// The scheme: high an opaque red, low a double-sided blue. In a frame that culls back faces a
/// double-sided standard material draws with the cull-none pipeline set (forward, depth prepass
/// and shadow), which the red level never builds. An alpha-masked opaque material would not do:
/// it shares the opaque set and changes only a uniform.
fn red_blue_scheme() -> MaterialScheme {
    let high = Arc::new(CpuMaterial {
        base_color: [1.0, 0.0, 0.0, 1.0],
        roughness: 0.9,
        ..CpuMaterial::default()
    });
    let low = Arc::new(CpuMaterial {
        base_color: [0.0, 0.0, 1.0, 1.0],
        roughness: 0.9,
        double_sided: true,
        ..CpuMaterial::default()
    });
    MaterialScheme::default()
        .with(MaterialQualityLevel::High, high)
        .with(MaterialQualityLevel::Low, low)
}

/// `frame` with its plane drawn by the material `scheme` resolves to at `level`, under that
/// material's ECS key (what the extract path hands the renderer).
fn with_level<'a>(
    frame: &FrameScene<'a>,
    scheme: &'a MaterialScheme,
    level: MaterialQualityLevel,
) -> FrameScene<'a> {
    let Some((_, material)) = scheme.resolve(level) else {
        panic!("the scheme has a material for {level:?}");
    };
    let mut frame = frame.clone();
    frame.meshes[0] = FrameMesh {
        material: material.as_ref(),
        material_key: material_key(material),
        ..frame.meshes[0]
    };
    frame
}

/// Draws the high level twice (the second frame is steady), then switches to low, optionally
/// warming both levels first. Returns the high and low plane pixels and the pipelines the
/// switch frame built on this thread.
fn switch_high_to_low(prewarm: bool) -> ([u8; 3], [u8; 3], u64) {
    let device = device();
    let lab = scene(8_000.0);
    let scheme = red_blue_scheme();
    let base = lab.as_frame_scene_with_quality(quality(RenderProfilePreset::DesktopHigh));
    let high = with_level(&base, &scheme, MaterialQualityLevel::High);
    let low = with_level(&base, &scheme, MaterialQualityLevel::Low);
    let mut renderer = FrameRenderer::new();
    if prewarm {
        let warmed = renderer.prewarm_material_scheme(
            &device,
            &base.meshes[0],
            &scheme,
            &[MaterialQualityLevel::High, MaterialQualityLevel::Low],
        );
        assert_eq!(warmed.ok(), Some(2), "two distinct materials warmed");
    }
    let _ = render_frame(&device, &mut renderer, &high);
    let high_px = plane_pixel(&render_frame(&device, &mut renderer, &high));
    let before = pipelines_created_on_this_thread();
    let low_px = plane_pixel(&render_frame(&device, &mut renderer, &low));
    let built = pipelines_created_on_this_thread() - before;
    (high_px, low_px, built)
}

#[test]
fn a_prewarmed_level_switch_swaps_the_material_with_no_new_pipeline() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (high, low, built) = switch_high_to_low(true);
    assert!(high[0] > 10 && high[2] <= 1, "high draws red: {high:?}");
    assert!(
        low[2] > 10 && low[0] <= 1,
        "low draws blue on the switch frame: {low:?}"
    );
    assert_eq!(built, 0, "the switch to a warmed level built no pipeline");
}

#[test]
fn an_unwarmed_level_switch_builds_pipelines_on_the_frame() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (high, low, built) = switch_high_to_low(false);
    assert!(
        high[0] > 10 && low[2] > 10,
        "the switch still draws: {high:?} then {low:?}"
    );
    assert!(
        built > 0,
        "the double-sided low material needs cull-none pipelines the red one did not build"
    );
}

#[test]
fn a_blue_ambient_color_leaves_a_white_plane_in_shadow_blue_only() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let q = quality(RenderProfilePreset::DesktopHigh);
    let lab = scene(8_000.0);
    let mut renderer = FrameRenderer::new();
    assert_eq!(renderer.ambient_color(), None, "the sky's colors by default");
    let sky = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(
        sky.iter().all(|&c| c > 10),
        "the sky ambient lights every channel: {sky:?}"
    );

    renderer.set_ambient_color(Some([0.0, 0.0, 1.0]));
    assert_eq!(renderer.ambient_color(), Some([0.0, 0.0, 1.0]));
    let blue = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(blue[2] > 10, "blue carries the ambient: {blue:?}");
    assert!(
        blue[0] <= 1 && blue[1] <= 1,
        "only blue, got {blue:?} (sky {sky:?})"
    );

    // A white color is a flat gray, not the sky's blue-over-ground gradient.
    renderer.set_ambient_color(Some([1.0, 1.0, 1.0]));
    let gray = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(
        gray[0].abs_diff(gray[2]) <= 2 && gray[1].abs_diff(gray[2]) <= 2,
        "a white ambient color is neutral: {gray:?} (sky {sky:?})"
    );

    // The tint still multiplies the color.
    renderer.set_ambient_tint([0.0, 1.0, 1.0]);
    let cyan = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(
        cyan[0] <= 1 && cyan[1] > 10 && cyan[2] > 10,
        "tint × color: {cyan:?}"
    );

    // `None` returns to the sky's colors.
    renderer.set_ambient_tint([1.0; 3]);
    renderer.set_ambient_color(None);
    let back = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(
        back.iter().zip(sky).all(|(a, b)| a.abs_diff(b) <= 2),
        "back to the sky: {back:?} against {sky:?}"
    );
}

#[test]
fn the_lite_forward_takes_the_ambient_color_too() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let q = quality(RenderProfilePreset::MobileLow);
    let lab = scene(8_000.0);
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_lite(Some(ForwardLite::Low));
    let sky = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(sky.iter().all(|&c| c > 10), "sky colors: {sky:?}");
    renderer.set_ambient_color(Some([0.0, 0.0, 1.0]));
    let blue = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(blue[2] > 10, "blue carries the ambient: {blue:?}");
    assert!(
        blue[0] <= 1 && blue[1] <= 1,
        "only blue, got {blue:?} (sky {sky:?})"
    );
}

#[test]
fn the_ambient_color_clamps_bad_channels() {
    let mut renderer = FrameRenderer::new();
    renderer.set_ambient_color(Some([-1.0, f32::NAN, 1.0e9]));
    assert_eq!(
        renderer.ambient_color(),
        Some([0.0, 1.0, FrameRenderer::AMBIENT_TINT_MAX]),
        "negative to 0, non-finite to 1, huge to the cap"
    );
}

#[test]
fn environment_builders_carry_the_ambient_color() {
    let env = regia_render::Environment::new(false, 18_000.0)
        .with_double_sided(true)
        .with_ambient_color(Some([0.0, 0.0, 1.0]));
    assert!(!env.ibl);
    assert!(env.double_sided);
    assert_eq!(env.ambient_lux, 18_000.0);
    assert_eq!(env.ambient_color, Some([0.0, 0.0, 1.0]));
    assert_eq!(regia_render::Environment::default().ambient_color, None);
}
