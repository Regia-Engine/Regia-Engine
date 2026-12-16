// SPDX-License-Identifier: MPL-2.0
//! Explicit sun cascade far planes (`FrameRenderer::set_csm_splits`) and the flat ambient tint
//! (`FrameRenderer::set_ambient_tint`), ADR-14592.
//!
//! The cascade test reads the far planes the frame drew with back from the renderer
//! (`FrameRenderer::csm_far_planes`). The tint tests light a white plane with the flat ambient
//! only (IBL off, the sun below the plane, so the plane is in its own shadow) and read the
//! frame's pixels: with a `(1, 0, 0)` tint only the red channel carries light, and it carries
//! what it carried untinted. The display chain maps each channel on its own: the ACES fit is a
//! per-channel curve and the look is the identity (contrast and saturation 1). The default look's
//! saturation scales each channel around the pixel's luma, and the Neutral curve subtracts an
//! offset taken from the smallest channel, so either one moves the red of a blue-gray pixel when
//! green and blue drop out, though the shaded red is the same. The readback tests the shading,
//! not the display transform. No golden.

use regia_render::forward_lite::ForwardLite;
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, GiMode, LabMaterial, LabMesh, LabScene, LabVertex,
    PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, TonemapOperator,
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

/// A 40 × 40 m white plane at y = 0 facing up.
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

/// The white plane seen from 2 m up, lit by `ambient_lux` of flat ambient and a sun that shines
/// from below (the plane faces away from it: in shadow).
fn scene(ambient_lux: f32, shadows: bool) -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 2.0, 4.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: shadows,
        ibl: false,
        exposure_ev: 13.5,
        ambient_lux,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 13.5,
            tonemap: TonemapOperator::AcesFitted,
            contrast: 1.0,
            saturation: 1.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.2, 1.0, 0.1], [1.0; 3], 50_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [1.0, 1.0, 1.0, 1.0],
            roughness: 0.9,
            ..LabMaterial::default()
        }],
        meshes: vec![ground()],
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

fn render(device: &RenderDevice, renderer: &mut FrameRenderer, lab: &LabScene, q: FrameQuality) -> Vec<u8> {
    let frame = lab.as_frame_scene_with_quality(q);
    match renderer.render_offscreen(device, &frame) {
        Ok(frame) => frame.pixels,
        Err(err) => panic!("offscreen frame: {err:?}"),
    }
}

#[test]
fn explicit_splits_are_the_frames_cascade_far_planes() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut q = quality(RenderProfilePreset::DesktopHigh);
    q.csm_cascade_count = 4;
    let lab = scene(8_000.0, true);
    let mut renderer = FrameRenderer::new();
    // Automatic: the practical scheme over the 400 m view, whose first split is capped at 16 m.
    let _ = render(&device, &mut renderer, &lab, q);
    let auto = renderer.csm_far_planes().to_vec();
    assert_eq!(auto.len(), 4, "four cascades drawn: {auto:?}");
    assert!(
        (auto[3] - 400.0).abs() < 1e-3,
        "the last reaches the view's end: {auto:?}"
    );

    assert_eq!(renderer.set_csm_splits(Some([5.0, 15.0, 40.0, 100.0])), Ok(()));
    assert_eq!(renderer.csm_splits(), Some([5.0, 15.0, 40.0, 100.0]));
    let _ = render(&device, &mut renderer, &lab, q);
    assert_eq!(renderer.csm_far_planes(), &[5.0, 15.0, 40.0, 100.0][..]);

    // Back to the automatic layout.
    assert_eq!(renderer.set_csm_splits(None), Ok(()));
    let _ = render(&device, &mut renderer, &lab, q);
    assert_eq!(renderer.csm_far_planes(), &auto[..]);
}

#[test]
fn a_red_tint_leaves_a_white_plane_in_shadow_red_only() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let q = quality(RenderProfilePreset::DesktopHigh);
    for shadows in [false, true] {
        let lab = scene(8_000.0, shadows);
        let mut renderer = FrameRenderer::new();
        assert_eq!(renderer.ambient_tint(), [1.0; 3], "untinted by default");
        let plain = plane_pixel(&render(&device, &mut renderer, &lab, q));
        assert!(
            plain.iter().all(|&c| c > 10),
            "the untinted flat ambient lights every channel: {plain:?}"
        );
        renderer.set_ambient_tint([1.0, 0.0, 0.0]);
        assert_eq!(renderer.ambient_tint(), [1.0, 0.0, 0.0]);
        let red = plane_pixel(&render(&device, &mut renderer, &lab, q));
        assert!(red[0] > 10, "red carries the ambient: {red:?}");
        assert!(
            red[1] <= 1 && red[2] <= 1,
            "only red, got {red:?} (untinted {plain:?})"
        );
        assert!(
            red[0].abs_diff(plain[0]) <= 2,
            "the red channel keeps its untinted level: {red:?} against {plain:?}"
        );
    }
}

#[test]
fn the_lite_forward_takes_the_tint_too() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let q = quality(RenderProfilePreset::MobileLow);
    let lab = scene(8_000.0, true);
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_lite(Some(ForwardLite::Low));
    let plain = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(plain.iter().all(|&c| c > 10), "untinted: {plain:?}");
    renderer.set_ambient_tint([0.0, 0.0, 1.0]);
    let blue = plane_pixel(&render(&device, &mut renderer, &lab, q));
    assert!(blue[2] > 10, "blue carries the ambient: {blue:?}");
    assert!(
        blue[0] <= 1 && blue[1] <= 1,
        "only blue, got {blue:?} (untinted {plain:?})"
    );
}

#[test]
fn invalid_splits_are_refused_and_keep_the_setting() {
    let mut renderer = FrameRenderer::new();
    assert_eq!(renderer.csm_splits(), None, "automatic by default");
    assert_eq!(renderer.set_csm_splits(Some([5.0, 15.0, 40.0, 100.0])), Ok(()));
    for bad in [
        [0.0, 15.0, 40.0, 100.0],
        [-1.0, 15.0, 40.0, 100.0],
        [5.0, 5.0, 40.0, 100.0],
        [5.0, 15.0, 10.0, 100.0],
        [5.0, 15.0, 40.0, f32::NAN],
        [5.0, 15.0, 40.0, f32::INFINITY],
        [5.0, 15.0, 40.0, FrameRenderer::SUN_SHADOW_RANGE_MAX_M + 1.0],
    ] {
        assert!(renderer.set_csm_splits(Some(bad)).is_err(), "{bad:?} refused");
        assert_eq!(
            renderer.csm_splits(),
            Some([5.0, 15.0, 40.0, 100.0]),
            "{bad:?} kept the setting"
        );
    }
}

#[test]
fn the_tint_clamps_bad_channels() {
    let mut renderer = FrameRenderer::new();
    renderer.set_ambient_tint([-1.0, f32::NAN, 1.0e9]);
    assert_eq!(
        renderer.ambient_tint(),
        [0.0, 1.0, FrameRenderer::AMBIENT_TINT_MAX],
        "negative to 0, non-finite untinted, huge to the cap"
    );
}
