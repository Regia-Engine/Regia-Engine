// SPDX-License-Identifier: MPL-2.0
//! The wave film of a running game (ADR-16959): waves wet the beach without a call, the wet band
//! dries at its material's rate, the window scrolls without moving the film, and rain and film
//! count by the larger one.

use std::sync::OnceLock;

use regia_app::prelude::*;
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, GiMode,
    LabScene, OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
    SsaoMode, SurfaceWeatherFrame,
};
use regia_terrain::water_body::{SwashConfig, SwashSettings, SwashSim, WaterPlugin};
use regia_terrain::wave_wet_live::{
    WaveWetLive, WaveWetMode, WaveWetState, WetGround, WetMaterial, WetMaterialTable, WetRates, WetWater,
    WetWindow, film_reach_m,
};
use regia_terrain::{
    CdlodConfig, LayerDesc, Terrain, TerrainLayers, TerrainMap, TerrainRelief, TerrainSharedDraw,
};

/// Serializes device use across this binary's test threads.
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

const HZ: f32 = 60.0;
/// One 8-bit step of the film texture, with room for float rounding.
const STEP: f32 = 1.0 / 255.0 + 1.0e-4;
/// Rise of the test beach per meter along +Z; the still waterline is at z = 0.
const SLOPE: f32 = 0.1;
/// Time for the swell to reach the beach and run up it once.
const CYCLE_S: f32 = 12.0;

fn strip() -> SwashConfig {
    SwashConfig {
        strip_size: [32.0, 32.0],
        cell_size: 0.5,
        ..SwashConfig::default()
    }
}

fn beach_map() -> TerrainMap {
    let heights = (0..129 * 129)
        .map(|i| ((i / 129) as f32 - 64.0) * SLOPE)
        .collect();
    TerrainMap::from_heights(129, 129, heights, 128.0, 20.0, -10.0).expect("map")
}

fn layer(name: &str) -> LayerDesc {
    LayerDesc {
        name: name.into(),
        albedo: [0.3; 3],
        roughness: 1.0,
        slope_min: 0.0,
        slope_max: 1.6,
        altitude_min: -100.0,
        altitude_max: 100.0,
        ..LayerDesc::ground()
    }
}

fn stack(name: &str) -> TerrainLayers {
    TerrainLayers {
        layers: vec![layer(name)],
        ..Default::default()
    }
}

/// A game with a beach of one material, a shore strip and a camera over the waterline.
fn beach(material: &str, table: WetMaterialTable) -> App {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, f64::from(HZ));
    app.add_plugins(WaterPlugin);
    app.insert_resource(table);
    app.insert_resource(SwashSettings {
        enabled: true,
        config: strip(),
        generation: 1,
        ..Default::default()
    });
    let map = beach_map();
    let mut terrain = Terrain::new(
        &map.to_heightfield(),
        128.0,
        20.0,
        -10.0,
        CdlodConfig::default(),
        4,
        stack(material),
    )
    .expect("terrain");
    terrain.map = map;
    app.world_mut().spawn(terrain);
    app.world_mut()
        .spawn((regia_render::Camera::default(), at([0.0, 2.0, 0.0])));
    app
}

fn at(p: [f32; 3]) -> regia_scene::GlobalTransform {
    regia_scene::GlobalTransform(glam::Affine3A::from_translation(p.into()))
}

fn run(app: &mut App, seconds: f32) {
    for _ in 0..(seconds * HZ).round() as u32 {
        app.update();
    }
}

fn live(app: &App) -> &WaveWetLive {
    app.world().resource::<WaveWetLive>()
}

/// Farthest z the drawn solver's water reached at x = 0 while the game ran one cycle.
fn run_up_z() -> f32 {
    static REACH: OnceLock<f32> = OnceLock::new();
    *REACH.get_or_init(|| {
        let config = strip();
        let mut sim = SwashSim::new(config, &beach_map()).expect("swash");
        let [nx, nz] = config.grid_size();
        let mut reach = f32::MIN;
        for _ in 0..(CYCLE_S * HZ) as u32 {
            sim.step(1.0 / HZ);
            for j in 0..nz {
                let depth = sim.state()[(j * nx + nx / 2) as usize][0];
                if depth > 0.01 {
                    reach = reach.max(config.cell_center(nx / 2, j)[1]);
                }
            }
        }
        reach
    })
}

#[test]
fn waves_wet_the_beach_without_a_call() {
    let run_up = run_up_z();
    assert!(run_up > 2.5, "the swell runs up the beach: {run_up}");
    let mut app = beach("sand", WetMaterialTable::default());
    run(&mut app, CYCLE_S);
    let live = live(&app);
    assert_eq!(live.state(), WaveWetState::Live);
    let under = live.sample(0.0, run_up - 1.25);
    let above = live.sample(0.0, run_up + 2.0);
    assert!(under > 0.5, "under the run-up line ({run_up}): {under}");
    assert_eq!(above, 0.0, "above the run-up line ({run_up})");
}

const W: u32 = 160;
const H: u32 = 90;
const EYE: [f32; 3] = [0.0, 12.0, -30.0];
const TARGET: [f32; 3] = [0.0, 0.0, 4.0];
const FOV: f32 = 0.9;

fn renderer(draw: TerrainSharedDraw) -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..Default::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    renderer
}

/// The beach's terrain draw, showing the film of `app` when given.
fn draw(app: Option<&App>) -> TerrainSharedDraw {
    let mut draw = TerrainSharedDraw::new(device(), beach_map(), &stack("sand"), CdlodConfig::default(), 3)
        .expect("terrain");
    draw.set_relief(TerrainRelief::off());
    if let Some(app) = app {
        draw.set_wet_film_handle(live(app).handle().clone());
    }
    draw
}

fn render(renderer: &mut FrameRenderer) -> Vec<u8> {
    let post = PostSettings {
        exposure_ev: 11.0,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: FOV,
        near: 0.1,
        far: 2000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 11.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.2, -0.7, 0.6], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.ssao = SsaoMode::Off;
    quality.gi = GiMode::Ambient;
    quality.screen_space_gi = false;
    quality.gi_probes = false;
    quality.ssr = false;
    quality.volumetric_fog = false;
    quality.volumetric_clouds = false;
    quality.cloud_reprojection = false;
    let mut frame = scene.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    let mut pixels = Vec::new();
    for _ in 0..4 {
        pixels = renderer.render_offscreen(device(), &frame).expect("frame").pixels;
    }
    pixels
}

/// Image row of the beach at `z` (x = 0).
fn row_of(z: f32) -> f32 {
    let forward = glam::Vec3::from(TARGET) - glam::Vec3::from(EYE);
    let forward = forward.normalize();
    let up = glam::Vec3::new(0.0, forward.z, -forward.y);
    let to = glam::Vec3::new(0.0, z * SLOPE, z) - glam::Vec3::from(EYE);
    let ndc = to.dot(up) / to.dot(forward) / (0.5 * FOV).tan();
    (0.5 - 0.5 * ndc) * H as f32
}

/// Mean RGB of the beach between two z lines, near the middle of the image.
fn mean(pixels: &[u8], z0: f32, z1: f32) -> f32 {
    let rows = row_of(z1).ceil() as usize..row_of(z0).floor() as usize;
    assert!(!rows.is_empty() && rows.end < H as usize, "{rows:?}");
    let mut sum = 0.0;
    let mut n = 0.0;
    for y in rows {
        for x in 60..100 {
            let i = (y * W as usize + x) * 4;
            for v in &pixels[i..i + 3] {
                sum += f32::from(*v);
                n += 1.0;
            }
        }
    }
    sum / n
}

#[test]
fn wet_band_darkens_then_dries() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let band = (0.5, run_up_z() - 1.25);
    // Share of the lost brightness that is back after the same drying time.
    let recovered = |material: &str| {
        let mut table = WetMaterialTable::default();
        for (class, evaporation_per_s, drainage_per_s) in
            [(WetMaterial::Sand, 0.1, 0.4), (WetMaterial::Rock, 0.02, 0.0)]
        {
            assert!(table.set(
                class,
                WetRates {
                    evaporation_per_s,
                    drainage_per_s,
                    runoff: 1.0,
                }
            ));
        }
        let mut app = beach(material, table);
        let mut renderer = renderer(draw(Some(&app)));
        let dry = mean(&render(&mut renderer), band.0, band.1);
        run(&mut app, CYCLE_S);
        let wet = mean(&render(&mut renderer), band.0, band.1);
        assert!(wet < dry * 0.9, "{material}: the band darkens: {dry} -> {wet}");
        app.world_mut().resource_mut::<SwashSettings>().enabled = false;
        run(&mut app, 5.0);
        let later = mean(&render(&mut renderer), band.0, band.1);
        println!("{material}: dry {dry:.2} wet {wet:.2} after 5 s {later:.2}");
        (later - wet) / (dry - wet)
    };
    let sand = recovered("sand");
    let rock = recovered("rock");
    assert!(sand > 0.6, "sand dries: {sand}");
    assert!(rock < 0.4, "rock still holds its film: {rock}");
    assert!(rock >= 0.0, "the band only gets brighter: {rock}");
}

/// Three flat terraces along X, one layer each.
fn terraces() -> (TerrainMap, TerrainLayers) {
    let heights = (0..129 * 129)
        .map(|i| match i % 129 {
            0..=58 => 1.0,
            59..=70 => 5.0,
            _ => 9.0,
        })
        .collect();
    let map = TerrainMap::from_heights(129, 129, heights, 128.0, 20.0, -10.0).expect("map");
    let band = |name: &str, altitude_min: f32, altitude_max: f32| LayerDesc {
        altitude_min,
        altitude_max,
        ..layer(name)
    };
    let layers = TerrainLayers {
        layers: vec![
            band("beach_sand", -10.0, 3.0),
            band("rock_cliff", 3.0, 7.0),
            band("soil", 7.0, 20.0),
        ],
        ..Default::default()
    };
    (map, layers)
}

/// Film left on sand, rock and soil after `seconds` without water.
fn left_after(table: &WetMaterialTable, seconds: f32) -> [f32; 3] {
    let (map, layers) = terraces();
    let ground = WetGround {
        map: &map,
        layers: &layers,
        paint: None,
        table,
    };
    let mut window = WetWindow::default();
    window.recenter([0.0, 0.0], &ground);
    let flood = |_: f32, _: f32| Some(20.0);
    let none = |_: f32, _: f32| None;
    for _ in 0..8 {
        window.advance(
            1.0 / HZ,
            &ground,
            &WetWater {
                swash: None,
                open: &flood,
            },
        );
    }
    for _ in 0..(seconds * HZ) as u32 {
        window.advance(
            1.0 / HZ,
            &ground,
            &WetWater {
                swash: None,
                open: &none,
            },
        );
    }
    [-20.0, 0.5, 20.0].map(|x| window.cell_value(x, 0.0).expect("inside"))
}

#[test]
fn wetness_rates_follow_the_material() {
    let table = WetMaterialTable::with_material_presets();
    let seconds = 20.0;
    let left = left_after(&table, seconds);
    for (value, class) in left
        .iter()
        .zip([WetMaterial::Sand, WetMaterial::Rock, WetMaterial::Soil])
    {
        let want = (-table.get(class).per_second(1.0) * seconds).exp();
        assert!((value - want).abs() < 0.01, "{class:?}: {value}, want {want}");
    }
    assert!(left[0] < left[1] && left[1] < left[2], "{left:?}");

    // Without rates of their own all three dry as before.
    let same = left_after(&WetMaterialTable::default(), seconds);
    let flat = (-regia_terrain::wave_wet::drying_rate(1.0) * seconds).exp();
    for value in same {
        assert!((value - flat).abs() < 0.01, "{same:?}, want {flat}");
    }
}

#[test]
fn wet_window_scroll_keeps_values() {
    // The same beach twice: one camera rests, the other walks away while the film dries.
    let mut rest = beach("sand", WetMaterialTable::with_material_presets());
    let mut walk = beach("sand", WetMaterialTable::with_material_presets());
    for app in [&mut rest, &mut walk] {
        run(app, CYCLE_S);
        app.world_mut().resource_mut::<SwashSettings>().enabled = false;
    }
    let camera = walk
        .world_mut()
        .query_filtered::<Entity, With<regia_render::Camera>>()
        .single(walk.world())
        .expect("camera");
    let before = live(&walk).window().origin();
    let mut wet_points = 0;
    for frame in 1..=240 {
        let d = frame as f32 * 0.05;
        walk.world_mut().entity_mut(camera).insert(at([d, 2.0, 0.5 * d]));
        rest.update();
        walk.update();
        if frame % 20 != 0 {
            continue;
        }
        for i in 0..32 {
            for j in 0..32 {
                let (x, z) = (i as f32 * 0.37 - 4.0, j as f32 * 0.37 - 4.0);
                let (a, b) = (live(&rest).sample(x, z), live(&walk).sample(x, z));
                assert!((a - b).abs() <= STEP, "frame {frame} ({x}, {z}): {a} and {b}");
                wet_points += u32::from(a > 0.1);
            }
        }
    }
    let after = live(&walk).window().origin();
    assert!(
        after[0] - before[0] > 10.0,
        "the window scrolled: {before:?} {after:?}"
    );
    assert!(wet_points > 1000, "the compared points are wet: {wet_points}");
}

fn rain(wetness: f32) -> SurfaceWeatherFrame {
    SurfaceWeatherFrame {
        wetness,
        ..SurfaceWeatherFrame::DRY
    }
}

#[test]
fn rain_and_film_combine_by_max() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let band = (0.5, run_up_z() - 1.25);
    let mut app = beach("sand", WetMaterialTable::default());
    run(&mut app, CYCLE_S);
    let mut plain = renderer(draw(None));
    let mut film = renderer(draw(Some(&app)));
    let shot = |renderer: &mut FrameRenderer, wetness: f32| {
        renderer.set_surface_weather(rain(wetness));
        render(renderer)
    };
    let dry = mean(&shot(&mut plain, 0.0), band.0, band.1);
    let film_only = mean(&shot(&mut film, 0.0), band.0, band.1);

    // Rain at least as wet as the film: the film adds nothing.
    let rain_full = shot(&mut plain, 1.0);
    let both_full = shot(&mut film, 1.0);
    let most = rain_full
        .iter()
        .zip(&both_full)
        .map(|(a, b)| a.abs_diff(*b))
        .max();
    assert!(most <= Some(1), "film under full rain changes {most:?} steps");

    // Light rain on a wet beach: the film counts, not the sum of both.
    let light = 0.25;
    let rain_light = mean(&shot(&mut plain, light), band.0, band.1);
    let both_light = mean(&shot(&mut film, light), band.0, band.1);
    println!("dry {dry:.2} film {film_only:.2} light rain {rain_light:.2} both {both_light:.2}");
    assert!(both_light < rain_light, "{both_light} {rain_light}");
    let larger = (dry - film_only).max(dry - rain_light);
    let sum = (dry - film_only) + (dry - rain_light);
    let both = dry - both_light;
    assert!(
        (both - larger).abs() < (sum - both).abs(),
        "both {both} is nearer the larger {larger} than the sum {sum}"
    );
}

#[test]
fn film_off_is_bit_identical() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let baseline = render(&mut renderer(draw(None)));
    let mut app = beach("sand", WetMaterialTable::default());
    let mut linked = renderer(draw(Some(&app)));
    assert_eq!(render(&mut linked), baseline, "a film that never ran");

    run(&mut app, CYCLE_S);
    let wet = render(&mut linked);
    assert_ne!(wet, baseline, "the film shows");
    // Rows of ground above the run-up line, inside the window: a dry film draws nothing.
    let above = row_of(run_up_z() + 2.5) as usize * W as usize * 4;
    assert!(
        wet[..above]
            .iter()
            .zip(&baseline[..above])
            .all(|(a, b)| a.abs_diff(*b) <= 1),
        "ground outside the film keeps its color"
    );

    app.world_mut().resource_mut::<WaveWetLive>().mode = WaveWetMode::Off;
    app.update();
    assert_eq!(live(&app).state(), WaveWetState::Off);
    assert_eq!(live(&app).sample(0.0, 1.0), 0.0);
    assert_eq!(render(&mut linked), baseline, "a film switched off");
}

#[test]
fn the_shader_fades_the_film_where_the_window_ends() {
    let source = include_str!("../src/gpu/terrain.wgsl");
    for line in [
        format!("const WET_FILM_REACH_M: f32 = {:.1};", film_reach_m()),
        format!(
            "const WET_FILM_FADE_M: f32 = {:.1};",
            regia_terrain::wave_wet_live::WINDOW_FADE_M
        ),
    ] {
        assert!(source.contains(&line), "terrain.wgsl lacks `{line}`");
    }
}
