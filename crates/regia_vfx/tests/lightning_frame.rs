// SPDX-License-Identifier: MPL-2.0
//! A lightning strike on the GPU (ADR-16458): a night storm under a cloud layer, the strike made
//! on frame N. Frame N's average luminance rises over the frames before it (the flash lights the
//! sky, the clouds and the ground's fill light, and the emissive bolt and its point light draw),
//! and frame N + duration is back at the baseline.
//!
//! Each frame feeds the renderer what `drive_lightning` puts in the world: the weather's
//! `sky_flash` and, per live strike, its bolt mesh with the emissive material and its point light.

use regia_render::{
    AtmosphereParameters, CloudSettings, DirectionalLightUniform, FrameQuality, FrameRenderer, GiMode,
    LabLocalLight, LabMaterial, LabMesh, LabPointLight, LabScene, LabVertex, OutdoorParams, PostSettings,
    RenderDevice, RenderProfile, RenderProfilePreset, SsaoMode, TimeOfDay,
};
use regia_vfx::weather::{Strike, bolt_mesh, sky_flash};
use regia_vfx::{Weather, WeatherState};

const W: u32 = 192;
const H: u32 = 108;
/// 50 ms frames: the 0.4 s strike lasts eight of them.
const DT: f64 = 0.05;

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip lightning frame: {err}");
            None
        }
    }
}

/// Desktop High with the sky and the cloud pass, full march every frame, no temporal effect.
fn quality() -> FrameQuality {
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.gpu_driven = false;
    quality.ssao = SsaoMode::Off;
    quality.ssr = false;
    quality.screen_space_gi = false;
    quality.gi_probes = false;
    quality.gi = GiMode::Ambient;
    quality.contact_shadows = false;
    quality.volumetric_fog = false;
    quality.taau = false;
    quality.render_scale_permille = 1000;
    quality.csm_cascade_count = 1;
    quality.csm_resolution = 256;
    quality.local_shadow_atlas_size = 0;
    quality.reflection_probes = false;
    quality.parallax_occlusion = false;
    quality.screen_space_refraction = false;
    quality.volumetric_clouds = true;
    quality.physical_atmosphere = true;
    quality.near_sun_tile = 0;
    quality.translucent_shadow_cascades = 0;
    quality.translucent_local_shadows = false;
    quality.cloud_reprojection = false;
    quality
}

fn quad(min: [f32; 2], max: [f32; 2], y: f32) -> (Vec<LabVertex>, Vec<u32>) {
    let n = [0.0, 1.0, 0.0];
    (
        vec![
            LabVertex::from_pos_normal_uv([min[0], y, min[1]], n, [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([max[0], y, min[1]], n, [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([max[0], y, max[1]], n, [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([min[0], y, max[1]], n, [0.0, 1.0]),
        ],
        vec![0, 2, 1, 0, 3, 2],
    )
}

/// Ground to the horizon under a night sky, the camera low and looking toward the strike.
fn lab() -> LabScene {
    let (gv, gi) = quad([-8000.0, -8000.0], [8000.0, 8000.0], 0.0);
    let mut ground = LabMaterial::EMPTY;
    ground.base_color = [0.22, 0.24, 0.16, 1.0];
    ground.roughness = 0.9;
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 3.0, 0.0],
        target: [0.0, 300.0, 1000.0],
        fov_y: 60.0_f32.to_radians(),
        near: 0.3,
        far: 40_000.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 2.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 2.0,
            fxaa: false,
            taa: false,
            film_grain: 0.0,
            vignette: 0.0,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![ground],
        meshes: vec![LabMesh {
            vertices: gv,
            indices: gi,
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

fn outdoor(weather: &Weather) -> OutdoorParams {
    OutdoorParams {
        time: Some(TimeOfDay {
            hour: 23.0,
            day_of_year: 172,
            latitude_deg: 30.0,
        }),
        clouds: CloudSettings::coverage_layer(0.7),
        planet: AtmosphereParameters::earth(),
        sky_flash: sky_flash(weather),
        ..OutdoorParams::default()
    }
}

/// The scene with every live strike's bolt mesh and point light at its envelope.
fn scene_with_bolts(weather: &Weather) -> LabScene {
    let mut lab = lab();
    for (_, strike, age) in weather.strikes() {
        let envelope = strike.envelope(age);
        let mesh = bolt_mesh(strike);
        lab.materials.push(strike.bolt_material(envelope));
        lab.meshes.push(LabMesh {
            vertices: mesh.vertices,
            indices: mesh.indices,
            material: lab.materials.len() - 1,
            ..LabMesh::unskinned()
        });
        let light = strike.bolt_light(envelope);
        lab.local_lights.push(LabLocalLight::Point(LabPointLight {
            position: light.position,
            color: light.color,
            intensity: light.intensity,
            radius: light.radius,
            cast_shadows: false,
            source_radius: None,
        }));
    }
    lab
}

/// Renders the weather's frame, then steps its strikes by one frame.
fn frame(r: &mut FrameRenderer, device: &RenderDevice, weather: &mut Weather) -> f32 {
    r.set_outdoor(outdoor(weather));
    let lab = scene_with_bolts(weather);
    let pixels = r
        .render_offscreen(device, &lab.as_frame_scene_with_quality(quality()))
        .unwrap_or_else(|err| panic!("lightning frame: {err}"))
        .pixels;
    weather.step_strikes(DT);
    mean_luma(&pixels)
}

/// Mean display luma in 8-bit levels.
fn mean_luma(pixels: &[u8]) -> f32 {
    let px = pixels.as_chunks::<4>().0;
    let sum: f32 = px
        .iter()
        .map(|p| 0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2]))
        .sum();
    sum / px.len().max(1) as f32
}

/// A strike on frame N raises the frame's average luminance well over the frames before it, and
/// frame N + duration is back at the baseline (within one march's noise).
#[test]
fn strike_raises_frame_n_and_returns_to_baseline_by_n_plus_duration() {
    let Some(device) = device() else { return };
    let mut weather = Weather::new(WeatherState::OVERCAST);
    let mut r = FrameRenderer::new();
    r.set_ddgi_enabled(Some(false));
    r.set_camera_cut_detection(None);
    r.set_outdoor(outdoor(&weather));
    let mut baseline = 0.0;
    for _ in 0..3 {
        baseline = frame(&mut r, &device, &mut weather);
    }
    let before = frame(&mut r, &device, &mut weather);
    let noise = (before - baseline).abs();
    let strike = Strike {
        position: [150.0, 0.0, 2500.0],
        seed: 0x00C0_FFEE,
        ..Strike::default()
    };
    let frames = (strike.duration() / DT).round() as usize;
    assert!(weather.strike(strike).is_some());
    let mut lit = Vec::new();
    for _ in 0..frames {
        lit.push(frame(&mut r, &device, &mut weather));
    }
    assert_eq!(
        weather.strikes().count(),
        0,
        "the strike is over after its duration"
    );
    let after = frame(&mut r, &device, &mut weather);
    eprintln!(
        "lightning: baseline {baseline:.3} (frame to frame {noise:.3}), strike frames {lit:.2?}, frame N + duration {after:.3}"
    );
    assert!(
        lit[0] > baseline + 10.0,
        "frame N is not lit: {} against a baseline of {baseline}",
        lit[0]
    );
    assert!(
        (after - before).abs() <= noise.max(0.05) * 2.0 + 0.05,
        "frame N + duration {after} is not back at the baseline {before} (noise {noise})"
    );
}
