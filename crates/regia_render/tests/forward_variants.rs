// SPDX-License-Identifier: MPL-2.0
//! Per-frame forward variants (ADR-10767), on whatever adapter runs them (lavapipe in CI).
//!
//! A renderer in [`ForwardVariantMode::PerFrame`] (the Adreno default) composes the forward module
//! with only the per-frame blocks its frame uses. These tests hold every such frame to the full
//! module's pixels byte for byte ([`ForwardVariantMode::Full`], what every other device draws):
//! a frame without any of the five features (all five blocks out), and frames with extra
//! directional lights, ambient volumes, a shading debug view, and all three together (those blocks
//! in, the others out). They also pin what the variants build: the blocks a frame used are the
//! ones it composed, and a frame without a feature builds no set with its block.

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    AtmospherePreset, DebugViewMode, DirectionalLightUniform, ForwardExtras, ForwardVariantMode,
    FrameAmbientVolume, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex, LightsViews,
    MeshOccluder, OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SsaoMode,
    TextureStreaming, box_mesh, translate_mesh, uv_sphere,
};

const W: u32 = 160;
const H: u32 = 112;

fn floor_mesh(half: f32) -> (Vec<LabVertex>, Vec<u32>) {
    let v = |x: f32, z: f32| LabVertex {
        position: [x, 0.0, z],
        normal: [0.0, 1.0, 0.0],
        uv: [x / half, z / half],
        tangent: [1.0, 0.0, 0.0, 1.0],
        color: [1.0; 4],
        joints: [0; 4],
        weights: [1.0, 0.0, 0.0, 0.0],
    };
    (
        vec![v(-half, -half), v(half, -half), v(half, half), v(-half, half)],
        vec![0, 2, 1, 0, 3, 2],
    )
}

/// A sunlit floor and a sphere on Desktop High's defaults.
fn scene() -> LabScene {
    let (sv, si) = uv_sphere(1.0, 40, 20);
    let (fv, fi) = floor_mesh(40.0);
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 1.6, 6.0],
        target: [0.0, 1.0, 0.0],
        fov_y: 0.9,
        near: 0.05,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(PostSettings {
            auto_exposure: false,
            exposure_ev: 14.5,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new([0.3, -1.0, 0.2], [1.0, 0.98, 0.95], 60_000.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.5, 0.5, 0.5, 1.0],
                metallic: 0.0,
                roughness: 0.8,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.8, 0.3, 0.2, 1.0],
                metallic: 0.0,
                roughness: 0.35,
                ..LabMaterial::default()
            },
        ],
        meshes: vec![
            LabMesh {
                vertices: fv,
                indices: fi,
                material: 0,
                ..LabMesh::unskinned()
            },
            LabMesh {
                vertices: translate_mesh(&sv, [0.0, 1.0, 0.0]),
                indices: si,
                material: 1,
                ..LabMesh::unskinned()
            },
        ],
    }
}

fn desktop_high() -> FrameQuality {
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.texture_streaming = TextureStreaming::OFF;
    quality
}

/// The frames under test: which of the per-frame features they use.
#[derive(Clone, Copy, Debug)]
enum Setup {
    /// None of the five.
    Plain,
    /// A second directional light.
    ExtraLight,
    /// An ambient volume around the sphere.
    AmbientVolume,
    /// The roughness debug view.
    DebugView,
    /// All three.
    Together,
}

const SETUPS: [Setup; 5] = [
    Setup::Plain,
    Setup::ExtraLight,
    Setup::AmbientVolume,
    Setup::DebugView,
    Setup::Together,
];

fn views(setup: Setup) -> LightsViews {
    let light = || DirectionalLightUniform::new([-0.7, -0.4, -0.5], [1.0, 0.85, 0.7], 20_000.0);
    let volume = || FrameAmbientVolume {
        center: [0.0, 1.0, 0.0],
        half_extents: [1.5, 1.5, 1.5],
        irradiance: [3000.0, 1500.0, 800.0],
        blend_distance: 1.0,
        ..FrameAmbientVolume::default()
    };
    let mut views = LightsViews::default();
    if matches!(setup, Setup::ExtraLight | Setup::Together) {
        views.extra_directional.push(light());
    }
    if matches!(setup, Setup::AmbientVolume | Setup::Together) {
        views.ambient_volumes.push(volume());
    }
    if matches!(setup, Setup::DebugView | Setup::Together) {
        views.shading_view = DebugViewMode::Roughness;
    }
    views
}

/// The pane-trace block of a frame drawn at `quality`: its reflection occlusion (ADR-10861).
fn pane(quality: &FrameQuality) -> ForwardExtras {
    if quality.reflection_occlusion {
        ForwardExtras::PANE_TRACE
    } else {
        ForwardExtras::NONE
    }
}

/// The blocks a frame of `setup` uses (at [`desktop_high`], whose reflection occlusion is on).
fn expected(setup: Setup) -> ForwardExtras {
    setup_blocks(setup).union(pane(&desktop_high()))
}

/// The blocks of `setup`'s features.
fn setup_blocks(setup: Setup) -> ForwardExtras {
    match setup {
        Setup::Plain => ForwardExtras::NONE,
        Setup::ExtraLight => ForwardExtras::EXTRA_LIGHTS,
        Setup::AmbientVolume => ForwardExtras::AMBIENT_VOLUMES,
        Setup::DebugView => ForwardExtras::DEBUG_VIEWS,
        Setup::Together => ForwardExtras::EXTRA_LIGHTS
            .union(ForwardExtras::AMBIENT_VOLUMES)
            .union(ForwardExtras::DEBUG_VIEWS),
    }
}

/// Renders `frames` frames of `setup` in `mode` (a fresh renderer) and returns the last image.
fn render(
    device: &RenderDevice,
    setup: Setup,
    mode: ForwardVariantMode,
    frames: usize,
) -> (Vec<u8>, FrameRenderer) {
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_variant_mode(Some(mode));
    renderer.set_lights_views(&views(setup));
    let lab = scene();
    let frame = lab.as_frame_scene_with_quality(desktop_high());
    let mut pixels = Vec::new();
    for _ in 0..frames {
        pixels = renderer.render_offscreen(device, &frame).expect("frame").pixels;
    }
    (pixels, renderer)
}

/// Largest per-channel difference and how many bytes differ.
fn diff(a: &[u8], b: &[u8]) -> (u8, usize) {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).fold((0, 0), |(max, count), (x, y)| {
        let d = x.abs_diff(*y);
        (max.max(d), count + usize::from(d > 0))
    })
}

#[test]
fn every_per_frame_variant_draws_the_full_modules_pixels() {
    let device = RenderDevice::shared_headless().expect("lavapipe");
    // These frames have reflection occlusion on: every one composes the pane trace (ADR-10861);
    // the ground frames below have it off.
    assert_eq!(pane(&desktop_high()), ForwardExtras::PANE_TRACE);
    for setup in SETUPS {
        let (variant, renderer) = render(&device, setup, ForwardVariantMode::PerFrame, 5);
        let report = renderer.forward_variants_report();
        assert_eq!(report.mode, ForwardVariantMode::PerFrame);
        assert_eq!(report.used, expected(setup), "{setup:?}: {report:?}");
        assert_eq!(
            report.composed, report.used,
            "{setup:?}: per frame composes what the frame uses"
        );
        assert!(
            report
                .sets_by_extras
                .iter()
                .all(|(extras, _)| *extras == report.used),
            "{setup:?}: every per-object set has the frame's blocks: {report:?}"
        );
        assert!(
            report
                .gpu_color_by_extras
                .iter()
                .all(|(extras, _)| *extras == report.used),
            "{setup:?}: {report:?}"
        );

        let (full, renderer) = render(&device, setup, ForwardVariantMode::Full, 5);
        let report = renderer.forward_variants_report();
        assert_eq!(report.composed, ForwardExtras::ALL, "{setup:?}: {report:?}");
        assert_eq!(report.used, expected(setup), "{setup:?}");

        let (max, count) = diff(&variant, &full);
        if (max, count) != (0, 0) {
            // Tell a moved frame from a frame that does not repeat: the same mode twice.
            let control = diff(
                &variant,
                &render(&device, setup, ForwardVariantMode::PerFrame, 5).0,
            );
            panic!(
                "{setup:?}: the per-frame variant {:?} moved the frame ({count} bytes differ, up to \
                 {max} levels; the variant against itself: {control:?}): a block it drops is not \
                 behind a uniform that is off in this frame",
                expected(setup).names()
            );
        }
        // The feature is really drawn: the frame differs from the plain one.
        if !matches!(setup, Setup::Plain) {
            let (plain, _) = render(&device, Setup::Plain, ForwardVariantMode::Full, 5);
            assert_ne!(diff(&full, &plain).1, 0, "{setup:?} draws something");
        }
    }
}

/// Turning a feature on mid-play builds the variant with its block; turning it off again goes
/// back to the sets already built (no new pipeline).
#[test]
fn a_feature_turned_on_builds_its_variant_and_off_again_builds_nothing() {
    let device = RenderDevice::shared_headless().expect("lavapipe");
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_variant_mode(Some(ForwardVariantMode::PerFrame));
    let lab = scene();
    let frame = lab.as_frame_scene_with_quality(desktop_high());
    renderer.render_offscreen(&device, &frame).expect("frame");
    let plain = renderer.forward_variants_report();
    let panes = pane(&desktop_high());
    assert_eq!(plain.used, panes, "{plain:?}");
    let plain_sets: usize = plain.sets_by_extras.iter().map(|(_, n)| n).sum();
    assert!(plain_sets > 0, "{plain:?}");

    renderer.set_lights_views(&views(Setup::ExtraLight));
    renderer.render_offscreen(&device, &frame).expect("frame");
    let lit = renderer.forward_variants_report();
    assert_eq!(lit.composed, ForwardExtras::EXTRA_LIGHTS.union(panes), "{lit:?}");
    let with_block = |report: &regia_render::ForwardVariantsReport, extras: ForwardExtras| {
        report
            .sets_by_extras
            .iter()
            .find(|(e, _)| *e == extras)
            .map_or(0, |(_, n)| *n)
    };
    assert_eq!(with_block(&lit, panes), plain_sets, "{lit:?}");
    assert!(
        with_block(&lit, ForwardExtras::EXTRA_LIGHTS.union(panes)) > 0,
        "{lit:?}"
    );

    renderer.set_lights_views(&LightsViews::default());
    renderer.render_offscreen(&device, &frame).expect("frame");
    let again = renderer.forward_variants_report();
    assert_eq!(again.composed, panes, "{again:?}");
    assert_eq!(again.sets_by_extras, lit.sets_by_extras, "no new set: {again:?}");
    assert_eq!(again.gpu_color_by_extras, lit.gpu_color_by_extras, "{again:?}");
}

/// A box proxy standing on the ground at `(x, 0, z)` (the `tests/mesh_occluders.rs` hull).
fn hull(x: f32, z: f32, far_band: bool) -> MeshOccluder {
    MeshOccluder::from_local_bounds(
        Mat4::from_translation(Vec3::new(x, 0.0, z)).to_cols_array_2d(),
        [-2.0, 0.4, -1.0],
        [2.0, 1.8, 1.0],
        [0.3; 3],
    )
    .with_ground(0.0)
    .with_far_band(far_band)
}

/// 32 near proxies and 8 more that only the far band takes (`far_band`), as in
/// `tests/mesh_occluders.rs`.
fn proxies(far_band: bool) -> Vec<MeshOccluder> {
    let near = (0..32).map(|k| {
        hull(
            -15.0 + 2.0 * (k % 16) as f32,
            28.0 + 4.0 * (k / 16) as f32,
            far_band,
        )
    });
    let far = (0..8).map(|k| {
        hull(
            -12.0 + 8.0 * (k % 4) as f32,
            -4.0 - 8.0 * (k / 4) as f32,
            far_band,
        )
    });
    near.chain(far).collect()
}

/// The ground under the planet image light seen from above, with `occluders`, in `mode`.
fn render_ground(
    device: &RenderDevice,
    occluders: Vec<MeshOccluder>,
    mode: ForwardVariantMode,
) -> (Vec<u8>, FrameRenderer) {
    let to_sun = Vec3::new(-0.4, 0.7, -0.5).normalize();
    let (vertices, indices) = box_mesh([60.0, 0.05, 60.0]);
    let lab = LabScene {
        width: W,
        height: H,
        eye: [0.0, 30.0, 20.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.05,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 13.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            auto_exposure: false,
            exposure_ev: 13.0,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new((-to_sun).to_array(), [1.0; 3], 30_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.3, 0.3, 0.3, 1.0],
            metallic: 0.0,
            roughness: 1.0,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: translate_mesh(&vertices, [0.0, -0.05, 0.0]),
            indices,
            material: 0,
            ..LabMesh::unskinned()
        }],
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.ssao = SsaoMode::Off;
    quality.taau = false;
    quality.screen_space_gi = false;
    quality.ssr = false;
    quality.gi_probes = false;
    quality.texture_streaming = TextureStreaming::OFF;
    // Reflection occlusion off, as on every mobile preset: no pane trace (ADR-10861).
    quality.reflection_occlusion = false;
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_variant_mode(Some(mode));
    renderer.set_outdoor(OutdoorParams {
        planet: regia_render::AtmosphereParameters::from_preset(AtmospherePreset::Mars),
        ..OutdoorParams::default()
    });
    renderer.set_mesh_occluders(occluders);
    let frame = lab.as_frame_scene_with_quality(quality);
    let mut pixels = Vec::new();
    for _ in 0..3 {
        pixels = renderer.render_offscreen(device, &frame).expect("frame").pixels;
    }
    (pixels, renderer)
}

/// The mesh-occluder and far-band blocks: a frame with near proxies only composes the occluders
/// without the far band, a frame whose proxies reach the far band composes both, and a frame
/// without proxies neither; each draws the full module's bytes.
#[test]
fn the_mesh_occluder_and_far_band_variants_draw_the_full_modules_pixels() {
    let device = RenderDevice::shared_headless().expect("lavapipe");
    let cases = [
        ("no proxies", Vec::new(), ForwardExtras::NONE),
        ("near only", proxies(false), ForwardExtras::MESH_OCCLUDERS),
        (
            "near and far",
            proxies(true),
            ForwardExtras::MESH_OCCLUDERS.union(ForwardExtras::FAR_BAND),
        ),
    ];
    for (name, occluders, expected) in cases {
        let (variant, renderer) = render_ground(&device, occluders.clone(), ForwardVariantMode::PerFrame);
        let report = renderer.forward_variants_report();
        assert_eq!(report.used, expected, "{name}: {report:?}");
        assert_eq!(report.composed, expected, "{name}: {report:?}");
        let (full, _) = render_ground(&device, occluders, ForwardVariantMode::Full);
        assert_eq!(
            diff(&variant, &full),
            (0, 0),
            "{name}: the per-frame variant {:?} moved the frame",
            expected.names()
        );
    }
}
