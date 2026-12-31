// SPDX-License-Identifier: MPL-2.0
//! A reflection-probe capture between the host's frames and the mid-play warm: the warm keys still
//! build what the host's profile asks for, though a capture's own quality turns it off.

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, FrameScene, RenderDevice, RenderProfile,
    RenderProfilePreset,
};

fn scene(quality: FrameQuality) -> FrameScene<'static> {
    FrameScene {
        width: 64,
        height: 48,
        eye: [0.0, 2.0, 5.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.8,
        near: 0.1,
        far: 40.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 1_000.0,
        double_sided: false,
        post: None,
        fog: regia_render::FogSettings::default(),
        directional: DirectionalLightUniform::new([0.3, -1.0, 0.2], [1.0; 3], 50_000.0),
        local_lights: &[],
        quality,
        meshes: Vec::new(),
    }
}

#[test]
fn a_probe_capture_leaves_the_warm_keys_of_the_profile() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip the warm keys after a probe capture: {err}");
            return;
        }
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.csm_resolution = 256;
    for on in [true, false] {
        quality.glass_caustics = on;
        quality.blue_noise = on;
        let mut renderer = FrameRenderer::new();
        let scene = scene(quality);
        renderer.render_offscreen(&device, &scene).expect("host frame");
        renderer
            .capture_reflection_probe(&device, &scene, 1, [0.0, 1.0, 0.0], [4.0; 3])
            .expect("probe");
        for key in ["glass_caustics", "blue_noise"] {
            let asked = renderer.warm_pipeline_key_for_tests(&device, key);
            assert_eq!(asked > 0, on, "{key} with the switch {on}: {asked}");
        }
    }
}
