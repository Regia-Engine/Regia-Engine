// SPDX-License-Identifier: MPL-2.0
//! Regression checks for render-side fog defects: the linear band far out and the LUT sky.
//!
//! Each test names the defect it pins; the asserts describe the correct behavior.

use regia_render::{FogMode, FogSettings, LINEAR_FOG_MIN_BAND_M, apply_fog, fog_factor};

/// `FogMode::Linear` promises that `end <= start` is treated as `start + LINEAR_FOG_MIN_BAND_M`
/// so the band stays finite. Past 32 768 m the f32 sum `start + 1e-3` rounds back to `start`,
/// the packed inverse width `1 / (end - start)` is infinite, and the amount at `d == start` is
/// `0 * inf = NaN`, which `clamp` keeps: the fog colour turns NaN.
#[test]
fn pregate_review_a_far_degenerate_linear_band_stays_finite() {
    for start in [40_000.0_f32, 1.0e6] {
        let fog = FogSettings::linear(start, start, [0.5; 3]);
        let (s, e) = fog.mode.linear_band().expect("finite band");
        assert!(e - s > 0.0, "start {start}: band ({s}, {e}) has zero width");
        let packed = fog.params_vec4();
        assert!(
            packed[0].is_finite(),
            "start {start}: packed inverse width {packed:?}"
        );
        let amount = fog_factor(start, 0.0, &fog);
        assert!(
            amount.is_finite(),
            "start {start}: fog amount at the band start is {amount}"
        );
        let rgb = apply_fog([0.25; 3], start, 0.0, &fog);
        assert!(
            rgb.iter().all(|c| c.is_finite()),
            "start {start}: fogged colour {rgb:?}"
        );
    }
    // Control: a near degenerate band is finite today (the existing unit test's case).
    let near = FogSettings::linear(80.0, 80.0, [1.0; 3]);
    assert!(near.params_vec4()[0].is_finite());
    assert!(matches!(near.mode, FogMode::Linear { .. }));
    const { assert!(LINEAR_FOG_MIN_BAND_M > 0.0) }
}

mod lut_sky {
    use regia_render::{
        DirectionalLightUniform, FogSettings, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
        LabVertex, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset,
    };

    const W: u32 = 64;
    const H: u32 = 48;

    /// A black ground quad under an eye looking slightly up: the top rows are sky only.
    fn lab() -> LabScene {
        let corners = [
            [-50.0, 0.0, -50.0],
            [50.0, 0.0, -50.0],
            [50.0, 0.0, 50.0],
            [-50.0, 0.0, 50.0],
        ];
        LabScene {
            width: W,
            height: H,
            eye: [0.0, 1.5, 0.0],
            target: [0.0, 2.5, -10.0],
            fov_y: 0.9,
            near: 0.05,
            far: 400.0,
            depth_prepass: true,
            directional_shadows: false,
            // The forward sky (`fs_sky`) is drawn only with an IBL (`forward_pass.rs`).
            ibl: true,
            exposure_ev: 9.0,
            ambient_lux: 0.0,
            double_sided: true,
            post: None,
            directional: DirectionalLightUniform::new([0.3, -0.9, 0.3], [1.0; 3], 0.0),
            local_lights: Vec::new(),
            materials: vec![LabMaterial {
                base_color: [0.0, 0.0, 0.0, 1.0],
                roughness: 1.0,
                ..LabMaterial::default()
            }],
            meshes: vec![LabMesh {
                vertices: corners
                    .iter()
                    .zip([[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]])
                    .map(|(p, uv)| LabVertex::from_pos_normal_uv(*p, [0.0, 1.0, 0.0], uv))
                    .collect(),
                indices: vec![0, 2, 1, 0, 3, 2],
                material: 0,
                ..LabMesh::unskinned()
            }],
        }
    }

    /// Desktop High (single sample, nothing that keeps a history); `physical_atmosphere` as asked.
    fn quality(physical_atmosphere: bool) -> FrameQuality {
        let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
        q.physical_atmosphere = physical_atmosphere;
        q.taau = false;
        q.msaa_samples = 1;
        q.render_scale_permille = 1000;
        q.volumetric_fog = false;
        q.volumetric_clouds = false;
        q.ssr = false;
        q.reflection_probes = false;
        q.screen_space_gi = false;
        q.gi_probes = false;
        q.baked_gi = false;
        q
    }

    /// The linear HDR colour of the top row's middle pixel (sky) of the second still.
    fn sky(device: &RenderDevice, fog: FogSettings, physical_atmosphere: bool) -> [f32; 3] {
        let lab = lab();
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: lab.exposure_ev,
            bloom: false,
            ..PostSettings::golden_deterministic()
        };
        let mut renderer = FrameRenderer::new();
        renderer.set_ddgi_enabled(Some(false));
        let mut frame = lab.as_frame_scene_with_quality(quality(physical_atmosphere));
        frame.post = Some(&post);
        frame.fog = fog;
        for i in 0..2 {
            if i == 1 {
                renderer.request_hdr_capture();
            }
            renderer
                .render_offscreen(device, &frame)
                .unwrap_or_else(|err| panic!("frame: {err}"));
        }
        let hdr = renderer
            .take_hdr_capture(device)
            .unwrap_or_else(|err| panic!("read back: {err}"))
            .unwrap_or_else(|| panic!("the frame recorded its HDR copy"));
        hdr.rgb[(W / 2) as usize]
    }

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        a.iter()
            .zip(b)
            .all(|(x, y)| (x - y).abs() <= 1e-3 * x.abs().max(y.abs()).max(1e-6))
    }

    /// `FogSettings::mode` promises that every pass that fogs, the engine sky included, applies a
    /// linear band's amount. Since the forward pass keeps a linear band on under the LUT sky
    /// (`modes.rs`, ADR-11442), geometry past the band's end is the fog colour, but the band only
    /// reaches the sky in the forward `fs_sky`, which is not drawn when the LUT sky pass is: on
    /// Desktop High (`physical_atmosphere`) the sky stays the unfogged atmosphere behind fogged
    /// silhouettes. Control: with `physical_atmosphere` off (the analytic sky) the band covers the
    /// sky. No golden: each check compares two frames of one setup.
    #[test]
    fn pregate_review_a_a_linear_band_fogs_the_lut_sky_too() {
        let device = RenderDevice::headless().expect("headless device (lavapipe)");
        let off = FogSettings {
            enabled: false,
            ..FogSettings::default()
        };
        let band = FogSettings::linear(0.5, 1.0, [0.0, 0.3, 1.0]);
        let analytic_clear = sky(&device, off, false);
        let analytic_fogged = sky(&device, band, false);
        assert!(
            !close(analytic_clear, analytic_fogged),
            "control: the band covers the analytic sky: {analytic_clear:?} vs {analytic_fogged:?}"
        );
        let lut_clear = sky(&device, off, true);
        let lut_fogged = sky(&device, band, true);
        assert!(
            !close(lut_clear, lut_fogged),
            "the band past its end leaves the LUT sky unfogged: {lut_clear:?} vs {lut_fogged:?}"
        );
    }
}
