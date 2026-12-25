// SPDX-License-Identifier: MPL-2.0
//! Planar reflection views (ADR-14607, `book/systems/planar-reflections.md`).
//!
//! - A red cube above a flat plane at height 0 appears in the reflection texture at the
//!   mirrored position, while the cube is outside the main view.
//! - A red cube under the plane, inside the mirrored camera's frustum, is clipped by the
//!   oblique near plane: the reflection shows no red.
//! - The translucent layers sit the view out and come back for the main view.

use regia_core::glam::{Mat4, Vec3, Vec4};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, FrameScene, LabMaterial, LabMesh, LabScene,
    PlanarReflectionSettings, PostSettings, ReflectionPlane, RenderDevice, RenderProfile,
    RenderProfilePreset,
};

const W: u32 = 192;
const H: u32 = 128;
const EYE: [f32; 3] = [0.0, 5.0, 0.0];
const TARGET: [f32; 3] = [0.0, 0.0, -10.0];
const FOV_Y: f32 = 0.6;
const NEAR: f32 = 0.1;
const FAR: f32 = 400.0;
/// Above the plane, beyond the top edge of the main view; in the mirrored view.
const CUBE_ABOVE: [f32; 3] = [0.0, 6.0, -20.0];
/// Under the plane, between it and the mirrored eye: inside the mirrored frustum, so only the
/// oblique near plane keeps it out.
const CUBE_BELOW: [f32; 3] = [0.0, -2.0, -8.0];
const HALF: f32 = 1.0;

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip planar_reflection: {err}");
            None
        }
    }
}

/// Sky and one red cube at `center`; no ground (the reflector itself is the caller's).
fn scene(center: [f32; 3]) -> LabScene {
    let (cube, cube_i) = regia_render::box_mesh([2.0 * HALF; 3]);
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: FOV_Y,
        near: NEAR,
        far: FAR,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 14.5,
        ambient_lux: 12_000.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 14.5,
            auto_exposure: false,
            bloom: false,
            taa: false,
            ..PostSettings::default()
        }),
        // Traveling toward −z and down: lights the cube's +z face, the face both cameras see.
        directional: DirectionalLightUniform::new([0.2, -0.6, -0.75], [1.0, 0.97, 0.92], 100_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.9, 0.03, 0.03, 1.0],
            roughness: 0.8,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: regia_render::translate_mesh(&cube, center),
            indices: cube_i,
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

fn quality() -> FrameQuality {
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.gi_probes = false;
    quality.horizontal_plus = false;
    quality
}

fn settings() -> PlanarReflectionSettings {
    PlanarReflectionSettings {
        resolution_scale: 0.5,
        max_distance: 200.0,
        clip_plane_bias: 0.05,
        ..PlanarReflectionSettings::default()
    }
}

fn is_red(pixel: &[u8]) -> bool {
    let [r, g, b] = [pixel[0], pixel[1], pixel[2]].map(u32::from);
    r > 40 && r > 2 * g + 10 && r > 2 * b + 10
}

/// Pixel centroid of the red pixels, and their count.
fn red_centroid(pixels: &[u8], width: u32) -> (f32, f32, usize) {
    let (mut sx, mut sy, mut n) = (0.0, 0.0, 0_usize);
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        if is_red(pixel) {
            sx += (index as u32 % width) as f32 + 0.5;
            sy += (index as u32 / width) as f32 + 0.5;
            n += 1;
        }
    }
    if n == 0 {
        (0.0, 0.0, 0)
    } else {
        (sx / n as f32, sy / n as f32, n)
    }
}

fn main_clip_from_world() -> Mat4 {
    let view =
        regia_render::view_math::look_at_view(Vec3::from_array(EYE), Vec3::from_array(TARGET), Vec3::Y);
    regia_core::glam::camera::rh::proj::directx::perspective(FOV_Y, W as f32 / H as f32, NEAR, FAR) * view
}

/// Pixel position of `point` through `clip_from_world` in an image of `size`.
fn pixel_of(clip_from_world: Mat4, point: Vec3, size: [u32; 2]) -> (f32, f32, Vec4) {
    let clip = clip_from_world * point.extend(1.0);
    let (x, y) = (clip.x / clip.w, clip.y / clip.w);
    (
        (x * 0.5 + 0.5) * size[0] as f32,
        (0.5 - y * 0.5) * size[1] as f32,
        clip,
    )
}

fn reflect(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    lab: &LabScene,
) -> (regia_render::PlanarReflectionFrame, Vec<u8>) {
    let scene: FrameScene<'_> = lab.as_frame_scene_with_quality(quality());
    let frame = renderer
        .render_planar_reflection(device, 0, scene, ReflectionPlane::horizontal(0.0), &settings())
        .unwrap_or_else(|err| panic!("planar reflection: {err}"));
    let image = renderer
        .read_texture_target(device, frame.view_id)
        .unwrap_or_else(|err| panic!("read reflection: {err}"));
    assert_eq!([image.width, image.height], frame.size);
    (frame, image.pixels)
}

/// Serializes device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The acceptance check: the cube is off screen in the main view and in the reflection at the
/// mirrored position (its mirror image's main-view pixel, x flipped).
#[test]
fn cube_above_the_plane_appears_at_the_mirrored_position_while_off_screen() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let lab = scene(CUBE_ABOVE);
    let cube = Vec3::from_array(CUBE_ABOVE);

    // Off screen: every corner projects above the main view's top edge, and the main frame
    // shows no red.
    let main = main_clip_from_world();
    for corner in 0..8 {
        let sign = |bit: u32| if corner & bit == 0 { -HALF } else { HALF };
        let point = cube + Vec3::new(sign(1), sign(2), sign(4));
        let clip = main * point.extend(1.0);
        assert!(
            clip.w > 0.0 && clip.y / clip.w > 1.0,
            "corner {point} on screen: {clip}"
        );
    }
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    let main_frame = renderer
        .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality()))
        .unwrap_or_else(|err| panic!("main frame: {err}"));
    assert_eq!(
        red_centroid(&main_frame.pixels, W).2,
        0,
        "the cube is off screen in the main view"
    );

    let (frame, pixels) = reflect(&mut renderer, &device, &lab);
    assert_eq!(frame.size, [W / 2, H / 2]);
    assert!((Vec3::from_array(frame.eye) - Vec3::new(0.0, -5.0, 0.0)).length() < 1e-3);
    let (cx, cy, count) = red_centroid(&pixels, frame.size[0]);
    assert!(count >= 6, "the reflection shows the cube: {count} red pixels");

    // Where the mirror image of the cube lands in the main view, x flipped (the reflection is
    // stored mirrored), at the reflection's size.
    let mirrored = ReflectionPlane::horizontal(0.0).mirror_point(cube);
    let (mx, my, _) = pixel_of(main, mirrored, frame.size);
    let expected_x = frame.size[0] as f32 - mx;
    // The cube's centroid is not its center's projection exactly (perspective and the faces
    // seen): allow a quarter of its on-screen size.
    let tolerance = 3.0;
    assert!(
        (cx - expected_x).abs() < tolerance && (cy - my).abs() < tolerance,
        "red centroid ({cx:.1}, {cy:.1}) vs mirrored position ({expected_x:.1}, {my:.1})"
    );
    // The frame's own matrix agrees.
    let (fx, fy, _) = pixel_of(frame.clip_from_world, cube, frame.size);
    assert!((fx - expected_x).abs() < 0.01 && (fy - my).abs() < 0.01);
}

/// The oblique near plane is the reflector: a cube under it does not reach the reflection.
#[test]
fn cube_under_the_plane_is_clipped() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let lab = scene(CUBE_BELOW);
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    let (frame, pixels) = reflect(&mut renderer, &device, &lab);
    // Without the clip it would be in view: its center projects inside the reflection image.
    let (px, py, clip) = pixel_of(frame.clip_from_world, Vec3::from_array(CUBE_BELOW), frame.size);
    assert!(clip.w > 0.0, "in front of the mirrored eye");
    assert!(
        (0.0..frame.size[0] as f32).contains(&px) && (0.0..frame.size[1] as f32).contains(&py),
        "inside the mirrored frustum's sides: ({px}, {py})"
    );
    assert!(clip.z < 0.0, "behind the oblique near plane: {clip}");
    let (_, _, count) = red_centroid(&pixels, frame.size[0]);
    assert_eq!(count, 0, "the cube under the plane leaks into the reflection");
}

/// A camera under the plane gets an error, not a reflection; the renderer still draws.
#[test]
fn camera_under_the_plane_is_refused() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let lab = scene(CUBE_ABOVE);
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    let mut scene = lab.as_frame_scene_with_quality(quality());
    scene.eye = [0.0, -3.0, 0.0];
    let result =
        renderer.render_planar_reflection(&device, 0, scene, ReflectionPlane::horizontal(0.0), &settings());
    assert!(result.is_err());
    renderer
        .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality()))
        .unwrap_or_else(|err| panic!("main frame after a refusal: {err}"));
}

/// One reflector at half the framebuffer. `REGIA_PLANAR_GPU_MS=1` draws 1920×1080 so the
/// reflection is 960×540 and prints `gpu_ms` (two frames behind; 0 until a timed frame lands).
/// The check is the view size. It does not assert a wall-clock budget.
#[test]
fn one_reflector_at_half_scale_matches_the_framebuffer() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let wide = regia_core::brand::env_var("REGIA_PLANAR_GPU_MS").ok().as_deref() == Some("1");
    let (width, height) = if wide { (1920, 1080) } else { (W, H) };
    let mut lab = scene(CUBE_ABOVE);
    lab.width = width;
    lab.height = height;
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    renderer.set_gpu_timing(&device, true);
    let mut last = None;
    for _ in 0..4 {
        let frame = renderer
            .render_planar_reflection(
                &device,
                0,
                lab.as_frame_scene_with_quality(quality()),
                ReflectionPlane::horizontal(0.0),
                &settings(),
            )
            .unwrap_or_else(|err| panic!("planar reflection: {err}"));
        last = Some(frame);
    }
    let frame = last.unwrap_or_else(|| panic!("four frames"));
    let expect = settings().extent([width, height]);
    assert_eq!(frame.size, expect, "half scale of {width}x{height}");
    eprintln!(
        "planar_reflection gpu_ms={} size={:?} framebuffer={width}x{height}",
        frame.timing.gpu_ms, frame.size
    );
}
