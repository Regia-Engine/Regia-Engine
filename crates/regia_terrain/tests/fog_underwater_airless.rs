// SPDX-License-Identifier: MPL-2.0
//! Lavapipe GPU tests for airless geometry-only fog and underwater Beer–Lambert fog on shared
//! heightfield terrain (`TerrainSharedDraw`, ADR-14253).

use regia_render::{
    AtmosphereParameters, DirectionalLightUniform, FogSettings, FrameQuality, FrameRenderer, LabScene,
    OutdoorParams, PostSettings, RenderDevice, SharedPassDraw, SkyBody,
};
use regia_terrain::{CdlodConfig, TerrainLayers, TerrainMap, TerrainSharedDraw};

const WIDTH: u32 = 96;
const HEIGHT: u32 = 64;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> (std::sync::MutexGuard<'static, ()>, RenderDevice) {
    let guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (
        guard,
        RenderDevice::shared_headless().expect("headless device (lavapipe)"),
    )
}

fn layers() -> TerrainLayers {
    TerrainLayers::from_ron(
        r#"
        TerrainLayers(
            version: 1,
            wetness_default: 0.0,
            layers: [
                LayerDesc(
                    name: "ground",
                    albedo: (0.12, 0.55, 0.10),
                    roughness: 0.9,
                    tiling: 4.0,
                    slope_min: 0.0,
                    slope_max: 1.2,
                    altitude_min: -1000.0,
                    altitude_max: 1000.0,
                    blend_sharpness: 0.15,
                    triplanar: false,
                ),
            ],
        )
        "#,
    )
    .expect("layers")
}

fn flat_map() -> TerrainMap {
    TerrainMap::from_heights(32, 32, vec![0.0; 32 * 32], 64.0, 1.0, 0.0).expect("map")
}

fn attach(device: &RenderDevice, renderer: &mut FrameRenderer) {
    let draw =
        TerrainSharedDraw::new(device, flat_map(), &layers(), CdlodConfig::default(), 3).expect("terrain");
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
}

fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 3] {
    let i = ((y * WIDTH + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2]]
}

/// With `airless: true`, sky pixels above the horizon on an airless planet (black space, stars
/// and a lit planet disc) stay bit-identical to fog-off while the terrain heightfield below the
/// horizon is fogged by the linear band.
#[test]
fn airless_fog_fogs_terrain_and_keeps_sky_above_horizon_unchanged() {
    let (_gpu, device) = device();
    let post = PostSettings {
        auto_exposure: false,
        exposure_ev: 14.5,
        bloom: false,
        taa: false,
        ..PostSettings::golden_deterministic()
    };
    let outdoor = OutdoorParams {
        planet: AtmosphereParameters::airless(),
        sky_body: Some(SkyBody {
            direction: [0.0, 0.28, -1.0],
            angular_diameter_deg: 18.0,
            tint: [0.92, 0.85, 0.72],
            bands: 0.35,
            fill_lux: None,
        }),
        ..OutdoorParams::default()
    };
    let lab = LabScene {
        width: WIDTH,
        height: HEIGHT,
        eye: [0.0, 3.0, 16.0],
        target: [0.0, 3.0, -16.0],
        fov_y: 0.9,
        near: 0.1,
        far: 120.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 14.5,
        ambient_lux: 6_000.0,
        double_sided: false,
        post: Some(post.clone()),
        // Shine from behind the camera onto the planet in front (-Z) and downward onto the terrain.
        directional: DirectionalLightUniform::new([0.2, -0.6, -0.75], [1.0, 0.98, 0.95], 110_000.0),
        local_lights: vec![],
        materials: vec![],
        meshes: vec![],
    };
    let render_with = |fog: FogSettings| {
        let mut renderer = FrameRenderer::new();
        renderer.set_outdoor(outdoor.clone());
        attach(&device, &mut renderer);
        let mut frame = lab.as_frame_scene_with_quality(FrameQuality::LAB);
        frame.post = Some(&post);
        frame.fog = fog;
        renderer.render_offscreen(&device, &frame).expect("frame").pixels
    };

    let fog_color = [0.85, 0.25, 0.05];
    let clear = render_with(FogSettings::default());
    let control = render_with(FogSettings::linear(4.0, 20.0, fog_color));
    let airless = render_with(FogSettings::linear_airless(4.0, 20.0, fog_color));

    // Upper sky rows (above horizon): black space + lit planet disc.
    let sky_rows = (22 * WIDTH * 4) as usize;
    let space_px = pixel(&clear, 4, 4);
    let planet_px = pixel(&clear, WIDTH / 2, 12);
    assert!(
        space_px[0] < 10 && space_px[1] < 10 && space_px[2] < 10,
        "airless space must be dark: {space_px:?}"
    );
    assert!(
        planet_px[0] > 40,
        "lit planet body should be visible above the horizon: {planet_px:?}"
    );
    assert_ne!(
        &control[..sky_rows],
        &clear[..sky_rows],
        "non-airless linear fog control must change the sky above the horizon"
    );
    assert_eq!(
        &airless[..sky_rows],
        &clear[..sky_rows],
        "airless fog must leave every sky pixel above the horizon bit-identical to fog-off"
    );

    // Mid-far terrain pixel (below horizon, ~18 m away inside the [4, 20] m linear band).
    let terr_clear = pixel(&clear, WIDTH / 2, HEIGHT / 2 + 8);
    let terr_ctrl = pixel(&control, WIDTH / 2, HEIGHT / 2 + 8);
    let terr_airless = pixel(&airless, WIDTH / 2, HEIGHT / 2 + 8);
    assert!(
        terr_clear[1] > terr_clear[0] + 20,
        "unfogged terrain must be green: {terr_clear:?}"
    );
    assert_eq!(
        terr_airless, terr_ctrl,
        "airless linear fog must fog terrain identically to non-airless linear fog"
    );
    assert!(
        terr_airless[0] > terr_clear[0] + 35 && terr_airless[1] + 20 < terr_clear[1],
        "airless linear fog must shift terrain toward orange fog colour: clear={terr_clear:?}, airless={terr_airless:?}"
    );
}

/// Underwater Beer–Lambert fog on shared terrain attenuates red faster than blue and shifts
/// distant ground toward the water's in-scatter colour.
#[test]
fn underwater_fog_attenuates_terrain_per_channel() {
    let (_gpu, device) = device();
    let post = PostSettings {
        auto_exposure: false,
        exposure_ev: 14.5,
        bloom: false,
        taa: false,
        ..PostSettings::golden_deterministic()
    };
    let lab = LabScene {
        width: WIDTH,
        height: HEIGHT,
        eye: [0.0, 4.0, 14.0],
        target: [0.0, 0.0, -6.0],
        fov_y: 0.9,
        near: 0.1,
        far: 80.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 14.5,
        ambient_lux: 6_000.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.2, -0.9, -0.3], [1.0, 0.97, 0.92], 110_000.0),
        local_lights: vec![],
        materials: vec![],
        meshes: vec![],
    };
    let render_with = |fog: FogSettings| {
        let mut renderer = FrameRenderer::new();
        attach(&device, &mut renderer);
        let mut frame = lab.as_frame_scene_with_quality(FrameQuality::LAB);
        frame.post = Some(&post);
        frame.fog = fog;
        renderer.render_offscreen(&device, &frame).expect("frame").pixels
    };

    let clear = render_with(FogSettings::default());
    let uw = render_with(FogSettings::underwater([0.45, 0.08, 0.04], [0.02, 0.14, 0.24]));

    let clear_px = pixel(&clear, WIDTH / 2, HEIGHT * 2 / 3);
    let uw_px = pixel(&uw, WIDTH / 2, HEIGHT * 2 / 3);
    assert!(
        uw_px[0] + 50 < clear_px[0] && uw_px[2] > uw_px[0] + 50 && uw_px[2] >= clear_px[2],
        "underwater terrain must attenuate red strongly while preserving blue-cyan: clear={clear_px:?}, uw={uw_px:?}"
    );
}
