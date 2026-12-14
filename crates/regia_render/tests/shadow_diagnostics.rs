// SPDX-License-Identifier: MPL-2.0
//! Sun shadow diagnostics (ADR-10977, `book/agents/shadow-diagnostics.md`): the acceptance rows of
//! the diagnose method. CPU only: the cascades are placed as the renderer places them and
//! the scenes are small triangle lists, so no GPU and no golden image is involved.

use regia_render::FrameQuality;
use regia_render::shadow_diagnostics::{
    MAX_SAMPLES, SceneHit, ShadowDiagCamera, ShadowDiagScene, ShadowDiagSettings, ShadowHint, TriangleScene,
    diagnose_sun,
};

#[test]
fn empty_scene_sampling_respects_the_budget_at_viewport_extremes() {
    struct EmptyScene(std::cell::Cell<u32>);
    impl ShadowDiagScene for EmptyScene {
        fn cast(&self, _: [f32; 3], _: [f32; 3], _: f32) -> Option<SceneHit> {
            self.0.set(self.0.get() + 1);
            None
        }
    }
    for (width, height, samples) in [
        (0, 0, 0),
        (1920, 1080, 4096),
        (16_384, 16_384, u32::MAX),
        (u32::MAX, u32::MAX, 1),
    ] {
        let scene = EmptyScene(std::cell::Cell::new(0));
        let cam = ShadowDiagCamera {
            width,
            height,
            ..camera([0.0, 1.0, 0.0], [0.0, 0.0, -1.0], 100.0)
        };
        let report = diagnose_sun(
            &scene,
            &cam,
            [0.0, -1.0, 0.0],
            &quality(),
            &ShadowDiagSettings {
                samples,
                ..ShadowDiagSettings::default()
            },
        );
        assert_eq!(scene.0.get(), report.samples);
        assert!(report.samples > 0 && report.samples <= samples.clamp(1, MAX_SAMPLES));
        if report.stride > 1 {
            let previous = report.stride - 1;
            let denser =
                u64::from(width.max(1).div_ceil(previous)) * u64::from(height.max(1).div_ceil(previous));
            assert!(denser > u64::from(samples.clamp(1, MAX_SAMPLES)));
        }
        assert_eq!(report.receivers, 0);
        assert_eq!(report.texels_per_pixel, Default::default());
        assert_eq!(report.undersampled_pct, 0.0);
        assert_eq!(report.oversampled_pct, 0.0);
        assert!(report.hints.is_empty());
    }
}

fn quality() -> FrameQuality {
    FrameQuality {
        csm_cascade_count: 4,
        csm_resolution: 2048,
        ..FrameQuality::LAB
    }
}

fn ground(half: f32) -> TriangleScene {
    let mut s = TriangleScene::default();
    s.quad(
        [-half, 0.0, -half],
        [half, 0.0, -half],
        [half, 0.0, half],
        [-half, 0.0, half],
    );
    s
}

fn camera(eye: [f32; 3], target: [f32; 3], far: f32) -> ShadowDiagCamera {
    let f = [target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]];
    let len = (f[0] * f[0] + f[1] * f[1] + f[2] * f[2]).sqrt();
    ShadowDiagCamera {
        eye,
        forward: f.map(|c| c / len),
        fov_y: 60f32.to_radians(),
        width: 320,
        height: 180,
        near: 0.1,
        far,
    }
}

fn normalized(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    v.map(|c| c / len)
}

/// An orthographic sun over a plane, the camera straight above it at a known height: a plane
/// parallel to the image maps uniformly, so every pixel covers `pixel_m²` of ground, which the sun
/// projects to `pixel_m² · (n · l)` on its own plane, `texel_m²` per texel. The median texels per
/// pixel is therefore `pixel_m · sqrt(n · l) / texel_m`.
#[test]
fn shadow_texel_density_matches_analytic() {
    let height = 1.0;
    let cam = camera([0.0, height, 0.0], [0.0, 0.0, 0.0], 100.0);
    let sun = normalized([0.3, -1.0, 0.2]);
    let report = diagnose_sun(
        &ground(50.0),
        &cam,
        sun,
        &quality(),
        &ShadowDiagSettings::default(),
    );
    assert!(report.receivers > 1000, "{report:?}");
    let c0 = report.cascades[0];
    assert_eq!(
        c0.pixels, report.receivers,
        "the whole view is in cascade 0: {report:?}"
    );
    let n_dot_l = -sun[1];
    let analytic = cam.pixel_m_at(height) * n_dot_l.sqrt() / c0.texel_m;
    let p50 = report.texels_per_pixel.p50;
    let err = (p50 - analytic).abs() / analytic;
    eprintln!(
        "texels per pixel: p50 {p50}, analytic {analytic}, error {:.4} %",
        100.0 * err
    );
    assert!(err < 0.05, "p50 {p50} vs analytic {analytic}");
    assert_eq!(c0.texels_per_pixel.p50, p50);
}

/// A 64-texel map seen from a meter away: every texel spans many pixels (blocky), and the
/// report asks for more resolution.
#[test]
fn shadow_texel_density_flags_blocky_cascades() {
    let low = FrameQuality {
        csm_resolution: 64,
        ..quality()
    };
    let cam = camera([0.0, 1.0, 0.0], [0.0, 0.0, 0.0], 100.0);
    let report = diagnose_sun(
        &ground(50.0),
        &cam,
        normalized([0.3, -1.0, 0.2]),
        &low,
        &ShadowDiagSettings::default(),
    );
    eprintln!("{report:?}");
    assert!(report.undersampled_pct > 10.0, "{report:?}");
    assert!(report.hints.contains(&ShadowHint::RaiseCascadeResolution));
}

fn seam_view() -> (TriangleScene, ShadowDiagCamera) {
    (ground(18.0), camera([0.0, 4.0, 0.0], [0.0, 0.0, -5.0], 40.0))
}

#[test]
fn shadow_seam_detected_without_blend() {
    let (scene, cam) = seam_view();
    let sun = normalized([0.3, -1.0, 0.2]);
    let no_band = ShadowDiagSettings {
        blend_band: 0.0,
        samples: MAX_SAMPLES,
        ..ShadowDiagSettings::default()
    };
    let hard = diagnose_sun(&scene, &cam, sun, &quality(), &no_band);
    eprintln!("band 0: {hard:?}");
    let used = hard.cascades.iter().filter(|c| c.pixels > 0).count();
    assert!(used >= 2, "the view must cross a split: {hard:?}");
    assert!(hard.seam_pixels > 0, "{hard:?}");
    assert!(hard.hints.contains(&ShadowHint::BlendBandTooNarrow));

    let default = ShadowDiagSettings {
        samples: MAX_SAMPLES,
        ..ShadowDiagSettings::default()
    };
    let blended = diagnose_sun(&scene, &cam, sun, &quality(), &default);
    eprintln!("default band: {blended:?}");
    assert_eq!(blended.seam_pixels, 0, "{blended:?}");
    assert!(!blended.hints.contains(&ShadowHint::BlendBandTooNarrow));
}

/// A thin wall with the sun low behind it shadows the ground on the camera's side. A normal offset
/// far past the wall's height lifts the ground's lookups over the wall: the shadow's far part
/// leaks.
fn leak_view() -> (TriangleScene, ShadowDiagCamera, [f32; 3]) {
    let mut scene = ground(40.0);
    scene.cuboid([-6.0, 0.0, -0.05], [6.0, 2.0, 0.05]);
    let cam = camera([0.0, 3.0, 8.0], [0.0, 0.0, 2.0], 60.0);
    (scene, cam, normalized([0.0, -0.5, 1.0]))
}

#[test]
fn shadow_leak_detected() {
    let (scene, cam, sun) = leak_view();
    let big_offset = ShadowDiagSettings {
        normal_offset_texels: Some(300.0),
        ..ShadowDiagSettings::default()
    };
    let leaky = diagnose_sun(&scene, &cam, sun, &quality(), &big_offset);
    eprintln!("normal offset 300 texels: {leaky:?}");
    assert!(leaky.leak_pixels > 0, "{leaky:?}");
    assert!(leaky.hints.contains(&ShadowHint::LowerNormalBias), "{leaky:?}");

    let renderer = diagnose_sun(&scene, &cam, sun, &quality(), &ShadowDiagSettings::default());
    eprintln!("renderer biases: {renderer:?}");
    assert_eq!(renderer.leak_pixels, 0, "{renderer:?}");
    assert!(
        !renderer.hints.contains(&ShadowHint::LowerNormalBias),
        "{renderer:?}"
    );
}

/// A depth bias deeper than the wall is thick lights the wall's dark side and the ground behind it.
#[test]
fn shadow_leak_from_depth_bias_asks_to_lower_it() {
    let (scene, cam, sun) = leak_view();
    let deep = ShadowDiagSettings {
        depth_bias_texels: Some(2_000.0),
        ..ShadowDiagSettings::default()
    };
    let leaky = diagnose_sun(&scene, &cam, sun, &quality(), &deep);
    eprintln!("depth bias 2000 texels: {leaky:?}");
    assert!(leaky.leak_pixels + leaky.peter_pan_pixels > 0, "{leaky:?}");
    assert!(leaky.hints.contains(&ShadowHint::LowerDepthBias), "{leaky:?}");
}

/// A plane tilted 45° toward the sun shadows itself when nothing biases the compare.
fn acne_view() -> (TriangleScene, ShadowDiagCamera, [f32; 3]) {
    let mut scene = TriangleScene::default();
    // The plane through the origin with normal (0, 1, 1) / sqrt 2, 20 m on a side.
    scene.quad(
        [-10.0, -7.0, 7.0],
        [10.0, -7.0, 7.0],
        [10.0, 7.0, -7.0],
        [-10.0, 7.0, -7.0],
    );
    let cam = camera([0.0, 4.0, 6.0], [0.0, 0.0, 0.0], 60.0);
    (scene, cam, normalized([0.0, -1.0, -0.3]))
}

#[test]
fn shadow_acne_detected() {
    let (scene, cam, sun) = acne_view();
    let zero = ShadowDiagSettings {
        depth_bias_texels: Some(0.0),
        normal_offset_texels: Some(0.0),
        ..ShadowDiagSettings::default()
    };
    let acne = diagnose_sun(&scene, &cam, sun, &quality(), &zero);
    eprintln!("zero bias: {acne:?}");
    assert!(acne.acne_pixels > 0, "{acne:?}");
    assert!(acne.hints.contains(&ShadowHint::RaiseDepthBias), "{acne:?}");

    let plain = ShadowDiagSettings {
        receiver_plane: false,
        ..zero
    };
    let plain = diagnose_sun(&scene, &cam, sun, &quality(), &plain);
    eprintln!("plain compare, zero bias: {plain:?}");
    assert!(plain.acne_pixels > 0, "{plain:?}");

    let renderer = diagnose_sun(&scene, &cam, sun, &quality(), &ShadowDiagSettings::default());
    eprintln!("renderer biases: {renderer:?}");
    assert_eq!(renderer.acne_pixels, 0, "{renderer:?}");
    assert!(
        !renderer.hints.contains(&ShadowHint::RaiseDepthBias),
        "{renderer:?}"
    );
}

/// The same inputs give the same report (no hidden state, no randomness).
#[test]
fn shadow_diagnosis_is_deterministic() {
    let (scene, cam, sun) = leak_view();
    let a = diagnose_sun(&scene, &cam, sun, &quality(), &ShadowDiagSettings::default());
    let b = diagnose_sun(&scene, &cam, sun, &quality(), &ShadowDiagSettings::default());
    assert_eq!(a, b);
}
