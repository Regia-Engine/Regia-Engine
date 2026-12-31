// SPDX-License-Identifier: MPL-2.0
//! The outdoor composite honours fog switches on a Desktop High HDR frame.
//!
//! Physical atmosphere and the volumetric-fog profile stay on. Clouds stay off so a
//! clear pixel is not a cloud. The post stack is on (linear HDR) with bloom, vignette
//! and film grain off, and the camera exposure is pinned.
//!
//! - Authored fog off: a far `UnlitFog` card matches the same card with the outdoor composite off.
//! - Linear and exponential fog: a far `UnlitFog` card matches a clear of the fog colour.
//! - A sky-layer material with `fog: false` matches the same sprite drawn with the
//!   volumetric-fog profile off, even when the froxel density is positive.
//! - An airless planet does not haze a solid clear when the froxel density is positive.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{
    ALPHA_BLEND, Camera, ClearMode, CpuMaterial, CpuMesh, ExtractedFrame, FogMode, FogSettings,
    FrameRenderer, LabTexture, LabVertex, LodViewport, MeshRenderer, RenderDevice, RenderProfilePreset,
    RenderSettings, UnlitFog, ViewVisibilityStats, VolumetricFogSettings, WeatheringFactors, extract_frame,
    update_view_visibility,
};
use regia_scene::Transform;
use regia_scene::level::{AtmospherePreset, LevelSettings};
use regia_scene::propagate::propagate_transforms;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
const VERTEX: [f32; 4] = [0.9, 0.3, 0.1, 1.0];
const FOG: [f32; 3] = [0.25, 0.6, 0.35];
const SPRITE: [f32; 4] = [0.15, 0.75, 0.25, 1.0];
const CLEAR: [f32; 4] = [0.2, 0.4, 0.8, 1.0];

fn app(fog: FogSettings) -> App {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.init_resource::<ViewVisibilityStats>();
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post.enabled = true;
    settings.post.bloom = false;
    settings.post.vignette = 0.0;
    settings.post.film_grain = 0.0;
    settings.profile.volumetric_clouds = false;
    settings.fog = fog;
    app.insert_resource(settings);
    app.insert_resource(LodViewport {
        width: WIDTH,
        height: HEIGHT,
    });
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_systems(Render, (extract_frame, update_view_visibility).chain());
    app
}

fn spawn_camera(app: &mut App, clear: ClearMode) {
    app.world_mut().spawn((
        Transform::default(),
        Camera {
            clear,
            exposure_ev: Some(10.0),
            ..Camera::default()
        },
    ));
}

fn quad(half: f32, distance: f32, color: [f32; 4]) -> Arc<CpuMesh> {
    let corners = [[-half, -half], [half, -half], [half, half], [-half, half]];
    let vertices = corners
        .iter()
        .map(|&[x, y]| {
            let mut v = LabVertex::from_pos_normal_uv([x, y, -distance], [0.0, 0.0, 1.0], [0.0, 0.0]);
            v.color = color;
            v
        })
        .collect();
    Arc::new(CpuMesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

fn render(device: &RenderDevice, app: &mut App) -> Vec<u8> {
    app.update();
    let extracted = app.world().resource::<ExtractedFrame>();
    let keys = extracted.unlit_fog_keys.clone();
    // The froxel density and the planet preset live on the extracted outdoor params.
    // `FrameRenderer::new` stays on Earth with density 0 until this is installed, so a
    // test that only inserts the resources would never run the composite it names.
    let outdoor = extracted.outdoor.clone();
    let scene = extracted.frame_scene(0, WIDTH, HEIGHT);
    let mut renderer = FrameRenderer::new();
    renderer.set_unlit_fog(keys);
    renderer.set_outdoor(outdoor);
    renderer.render_offscreen(device, &scene).expect("frame").pixels
}

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn center(pixels: &[u8]) -> [i32; 3] {
    let i = ((HEIGHT / 2 * WIDTH + WIDTH / 2) * 4) as usize;
    [
        i32::from(pixels[i]),
        i32::from(pixels[i + 1]),
        i32::from(pixels[i + 2]),
    ]
}

fn assert_close(label: &str, got: [i32; 3], want: [i32; 3], tolerance: i32) {
    let off = got
        .iter()
        .zip(&want)
        .map(|(g, w)| (g - w).abs())
        .max()
        .unwrap_or(0);
    assert!(
        off <= tolerance,
        "{label}: read {got:?}, want {want:?} (±{tolerance})"
    );
}

fn vertex_material() -> CpuMaterial {
    CpuMaterial {
        base_color: [1.0; 4],
        ..CpuMaterial::default()
    }
}

fn dense_froxel() -> VolumetricFogSettings {
    VolumetricFogSettings {
        density: 0.05,
        height_falloff: 0.0,
        albedo: [0.95, 0.4, 0.25],
        anisotropy: 0.0,
        history_weight: 0.0,
        planet_medium: false,
        ..VolumetricFogSettings::default()
    }
}

fn unlit_fog_card(device: &RenderDevice, fog: FogSettings, clear: ClearMode, composite: bool) -> Vec<u8> {
    unlit_fog_card_of(device, fog, clear, composite, vertex_material())
}

fn unlit_fog_card_of(
    device: &RenderDevice,
    fog: FogSettings,
    clear: ClearMode,
    composite: bool,
    material: CpuMaterial,
) -> Vec<u8> {
    let mut app = app(fog);
    if !composite {
        let mut settings = app.world_mut().resource_mut::<RenderSettings>();
        settings.profile.physical_atmosphere = false;
        settings.profile.volumetric_fog = false;
    }
    spawn_camera(&mut app, clear);
    let renderer = MeshRenderer::new(quad(50.0, 500.0, VERTEX), Arc::new(material));
    let entity = app.world_mut().spawn((Transform::default(), renderer)).id();
    app.world_mut().entity_mut(entity).insert(UnlitFog);
    render(device, &mut app)
}

fn empty_clear(device: &RenderDevice, fog: FogSettings, clear: ClearMode) -> Vec<u8> {
    let mut app = app(fog);
    spawn_camera(&mut app, clear);
    render(device, &mut app)
}

/// Authored fog off: the outdoor composite must not haze a far `UnlitFog` card. The card's
/// unlit colour is not the clear's pre-exposed radiance, so the oracle is the same card with
/// the atmosphere and the volumetric-fog profile off.
#[test]
fn kib_unlit_fog_composite_disabled_fog_matches_unhazed() {
    let device = &device();
    let clear = ClearMode::Color(VERTEX);
    let card = unlit_fog_card(device, FogSettings::default(), clear, true);
    let plain = unlit_fog_card(device, FogSettings::default(), clear, false);
    assert_close("UnlitFog with fog disabled", center(&card), center(&plain), 2);
}

/// A weathered `UnlitFog` card (ADR-16670) keeps its layers when it is redrawn after the outdoor
/// composite: the redraw binds the `WEATHERING` pipeline and group 3, not the plain surface.
#[test]
fn kib_unlit_fog_composite_keeps_the_weathering_layers() {
    let device = &device();
    let clear = ClearMode::Color(VERTEX);
    let worn = CpuMaterial {
        weathering: WeatheringFactors {
            dirt: 1.0,
            ..WeatheringFactors::OFF
        },
        weathering_mask: Some(LabTexture {
            width: 4,
            height: 4,
            rgba: [0, 255, 0, 0].repeat(16),
        }),
        ..vertex_material()
    };
    let card = |material: &CpuMaterial, composite: bool| {
        let pixels = unlit_fog_card_of(device, FogSettings::default(), clear, composite, material.clone());
        center(&pixels)
    };
    let (redrawn, direct) = (card(&worn, true), card(&worn, false));
    let plain = card(&vertex_material(), false);
    assert!(
        direct.iter().zip(&plain).any(|(d, p)| (d - p).abs() > 40),
        "grime darkens the card: {direct:?} against {plain:?}"
    );
    assert_close("weathered UnlitFog card after the composite", redrawn, direct, 2);
}

/// A linear band stays in the forward pass. After the outdoor composite the far card must
/// still meet a clear of the fog colour.
#[test]
fn kib_unlit_fog_composite_linear_fog_matches_clear() {
    let device = &device();
    let mut fog = FogSettings::linear(5.0, 100.0, FOG);
    fog.sky_inscatter = false;
    let clear = ClearMode::Color([FOG[0], FOG[1], FOG[2], 1.0]);
    let card = unlit_fog_card(device, fog, clear, true);
    let background = empty_clear(device, fog, clear);
    assert_close(
        "linear UnlitFog against a fog-coloured clear",
        center(&card),
        center(&background),
        2,
    );
}

/// Exponential fog is not applied in the forward pass on this HDR frame. The card must
/// still meet a clear of the fog colour once the composite has run.
#[test]
fn kib_unlit_fog_composite_exponential_fog_matches_clear() {
    let device = &device();
    let fog = FogSettings {
        enabled: true,
        mode: FogMode::Exponential,
        density: 0.05,
        height_falloff: 0.0,
        base_height: 0.0,
        color: FOG,
        sky_inscatter: false,
        ..FogSettings::default()
    };
    let clear = ClearMode::Color([FOG[0], FOG[1], FOG[2], 1.0]);
    let card = unlit_fog_card(device, fog, clear, true);
    let background = empty_clear(device, fog, clear);
    assert_close(
        "exponential UnlitFog against a fog-coloured clear",
        center(&card),
        center(&background),
        2,
    );
}

/// `fog: false` on a sky-layer sprite keeps the sprite's colour when froxel density is positive.
#[test]
fn kib_unlit_fog_composite_sky_sprite_ignores_froxel() {
    let device = &device();
    let material = CpuMaterial {
        base_color: SPRITE,
        unlit: true,
        fog: false,
        sky_layer: true,
        alpha_mode: ALPHA_BLEND,
        ..CpuMaterial::default()
    };
    let hazed = sky_sprite(device, true, &material);
    let plain = sky_sprite(device, false, &material);
    assert_close(
        "sky-layer fog:false against the same sprite with volumetric fog off",
        center(&hazed),
        center(&plain),
        2,
    );
}

fn sky_sprite(device: &RenderDevice, volumetric_fog: bool, material: &CpuMaterial) -> Vec<u8> {
    let mut app = app(FogSettings::default());
    if !volumetric_fog {
        let mut settings = app.world_mut().resource_mut::<RenderSettings>();
        settings.profile.volumetric_fog = false;
    }
    app.insert_resource(dense_froxel());
    spawn_camera(&mut app, ClearMode::Color(CLEAR));
    let renderer = MeshRenderer::new(quad(200.0, 200.0, SPRITE), Arc::new(material.clone()));
    app.world_mut().spawn((Transform::default(), renderer));
    render(device, &mut app)
}

/// An airless planet does not run the froxel composite over a solid clear.
#[test]
fn kib_unlit_fog_composite_airless_clear_ignores_froxel() {
    let device = &device();
    let hazed = airless_clear(device, true);
    let plain = airless_clear(device, false);
    assert_close(
        "airless clear with froxel density against the same clear with volumetric fog off",
        center(&hazed),
        center(&plain),
        2,
    );
}

fn airless_clear(device: &RenderDevice, volumetric_fog: bool) -> Vec<u8> {
    let mut app = app(FogSettings::default());
    if !volumetric_fog {
        let mut settings = app.world_mut().resource_mut::<RenderSettings>();
        settings.profile.volumetric_fog = false;
    }
    app.insert_resource(dense_froxel());
    let mut level = LevelSettings::default();
    level.atmosphere.preset = AtmospherePreset::Airless;
    app.insert_resource(level);
    spawn_camera(&mut app, ClearMode::Color(CLEAR));
    render(device, &mut app)
}
