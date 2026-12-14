// SPDX-License-Identifier: MPL-2.0
//! Stochastic PCSS (shadow filter mode 5, ADR-10976) is off in every preset: a default preset's
//! frame does not move.
//!
//! The spec 27 sun wall with a shadowed spot light and a post, at the Desktop Low, High, Ultra and
//! Deck rows (their own shadow filter and temporal AA, the expensive sky, fog and GI terms off to
//! keep lavapipe fast), three frames each. The test prints an FNV-1a 64 hash of each last frame's
//! RGBA8 bytes and checks that a second renderer draws the same bytes. It uses only API that
//! predates mode 5, so the same file runs on the commit before the change, and the hashes it prints
//! there and here match (`stochastic_pcss_off_identical` on the base and the head).

use regia_core::glam::Vec3;
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, GiMode,
    LabLocalLight, LabMaterial, LabMesh, LabScene, LabSpotLight, LabVertex, OutdoorParams, PostSettings,
    RenderDevice, RenderProfile, RenderProfilePreset,
};

fn quad(c: Vec3, u: Vec3, v: Vec3, material: usize) -> LabMesh {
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
        material,
        ..LabMesh::unskinned()
    }
}

fn scene() -> LabScene {
    let grey = LabMaterial {
        base_color: [0.5, 0.5, 0.5, 1.0],
        roughness: 1.0,
        metallic: 0.0,
        double_sided: true,
        ..LabMaterial::default()
    };
    let e = 45f32.to_radians();
    LabScene {
        width: 128,
        height: 128,
        eye: [2.0, 4.0, 0.6],
        target: [1.0, 0.0, 0.0],
        fov_y: 50f32.to_radians(),
        near: 0.05,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 14.4,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 14.4,
            use_physical_camera: false,
            exposure_compensation: 0.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([e.cos(), -e.sin(), 0.0], [1.0; 3], 100_000.0),
        local_lights: vec![LabLocalLight::Spot(LabSpotLight {
            position: [2.5, 2.0, 1.0],
            direction: Vec3::new(-0.6, -1.0, -0.4).normalize().to_array(),
            color: [1.0; 3],
            intensity: 2.0e5,
            range: 30.0,
            inner_angle: 0.6,
            outer_angle: 0.8,
            cast_shadows: true,
            source_radius: Some(0.1),
        })],
        materials: vec![grey],
        meshes: vec![
            quad(Vec3::ZERO, Vec3::X * 30.0, -Vec3::Z * 30.0, 0),
            quad(Vec3::new(0.0, 3.0, -2.0), Vec3::Z * 2.0, Vec3::Y * 3.0, 0),
            quad(Vec3::new(1.4, 0.75, 0.6), Vec3::Y * 0.75, Vec3::Z * 0.1, 0),
        ],
    }
}

fn quality(preset: RenderProfilePreset) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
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
    q
}

fn fnv64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn render(device: &RenderDevice, scene: &LabScene, q: FrameQuality) -> Vec<u8> {
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    let frame = scene.as_frame_scene_with_quality(q);
    let mut last = Vec::new();
    for _ in 0..3 {
        last = renderer.render_offscreen(device, &frame).expect("frame").pixels;
    }
    last
}

#[test]
fn stochastic_pcss_off_identical() {
    let device = RenderDevice::headless().expect("headless GPU (lavapipe in CI)");
    let scene = scene();
    for preset in [
        RenderProfilePreset::DesktopLow,
        RenderProfilePreset::DesktopHigh,
        RenderProfilePreset::DesktopUltra,
        RenderProfilePreset::Deck,
    ] {
        let q = quality(preset);
        let (a, b) = (render(&device, &scene, q), render(&device, &scene, q));
        assert!(!a.is_empty(), "{preset:?}");
        assert!(a == b, "{preset:?}: two renderers drew different bytes");
        println!(
            "stochastic_pcss_off_identical {preset:?}: shadow filter mode {}, frame hash {:016x}",
            q.shadow_filter_mode(),
            fnv64(&a)
        );
    }
}
