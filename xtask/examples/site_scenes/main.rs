// SPDX-License-Identifier: MPL-2.0
//! Capture scenes for the website stills (`xtask --example site_scenes`).
//!
//! One generated coast seen two ways, rendered headless with the `DesktopUltra` profile:
//! - `coast`: beach, headlands, FFT ocean, turf and boulders under a low sun (`home-terrain`).
//! - `physics`: a boulder going through a dry-laid stone wall on the bluff (`home-physics`).
//!
//! `export` writes the same place as project content, which the editor still opens (`home-editor`).
//!
//! Everything in frame is generated here or comes from `starter-content/core`.

mod export;
mod ground;
mod land;
mod masonry;
mod panel;
mod rocks;
mod stone;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use regia_core::glam::{Quat, Vec3};
use regia_render::{
    AtmosphereParameters, AtmospherePreset, CloudGenus, CloudSettings, ColorGrade, DirectionalLightUniform,
    FogSunShadowRule, FogVolume, FrameQuality, FrameRenderer, GiLookupResolution, LabMaterial, LabMesh,
    LabScene, LocalExposure, OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset,
    TemporalUpscaler, TonemapOperator, VolumetricFogSettings,
};
use regia_terrain::water_body::ShoreField;
use regia_terrain::{
    CdlodConfig, ContactMap, FftOcean, GrassLayer, GrassMask, GrassMaskInputs, GrassQuality, GrassRequest,
    Swell, TerrainMap, TerrainRelief, TerrainSharedDraw, WaterBody, WaterClock, WaterLook, WaterRenderer,
    WaterTier,
};
use regia_test_utils::golden::measure_golden;

use rocks::{Dice, Mesh, Shape, boulder};

/// Command-line interface for the website capture scenes.
#[derive(Parser, Debug)]
#[command(name = "site_scenes", about = "Capture the generated-coast website stills")]
struct Cli {
    /// Scene to capture.
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Beach, headland and sea under a low sun (`home-terrain`).
    Coast(View),
    /// A boulder breaking a dry-stone wall, frozen mid-flight (`home-physics`).
    Physics {
        /// Camera, light and output.
        #[command(flatten)]
        view: View,
        /// Fixed 60 Hz steps from the boulder's launch to the frozen frame.
        #[arg(long, default_value_t = 16)]
        tick: u32,
        /// Turn of the wall about the vertical, degrees.
        #[arg(long, default_value_t = 0.0)]
        wall_yaw: f32,
        /// Extinction of the stone dust at the impact, 1/metres (0 = none).
        #[arg(long, default_value_t = 0.10)]
        dust: f32,
    },
    /// Write the coast, the wall and loose boulders as project content for the editor still
    /// (`home-editor`).
    Export {
        /// Folder to write into.
        #[arg(long)]
        out: PathBuf,
    },
    /// Example agent for the editor's Agent panel; the editor starts it (`home-editor`).
    PanelAgent,
}

/// Camera, light and output shared by both scenes.
#[derive(clap::Args, Debug, Clone)]
struct View {
    /// Output PNG path.
    #[arg(long)]
    out: PathBuf,
    /// Output width in pixels.
    #[arg(long, default_value_t = 1600)]
    width: u32,
    /// Output height in pixels.
    #[arg(long, default_value_t = 900)]
    height: u32,
    /// Settling frames rendered before the saved one.
    #[arg(long, default_value_t = 96)]
    frames: u32,
    /// Camera `x,y,z` in metres; `y` is the height above the ground.
    #[arg(long, allow_hyphen_values = true)]
    eye: String,
    /// Look-at point `x,y,z` in metres, world space.
    #[arg(long, allow_hyphen_values = true)]
    target: String,
    /// Vertical field of view, degrees.
    #[arg(long, default_value_t = 40.0)]
    fov_deg: f32,
    /// Direction to the sun: 0 is out to sea (−Z), 90 is +X, 180 is inland.
    #[arg(long, default_value_t = 30.0, allow_hyphen_values = true)]
    sun_azimuth: f32,
    /// Sun height above the horizon, degrees.
    #[arg(long, default_value_t = 16.0)]
    sun_elevation: f32,
    /// Fixed exposure, EV100.
    #[arg(long, default_value_t = 13.6)]
    ev: f32,
    /// Kind of cloud: `fair_cumulus`, `cumulus`, `stratocumulus` or `cirrus`.
    #[arg(long, default_value = "fair_cumulus")]
    cloud_genus: String,
    /// Cloud cover, 0..1 (0 draws a clear sky); the genus's own when left out.
    #[arg(long)]
    clouds: Option<f32>,
    /// Seed of the cloud field.
    #[arg(long, default_value_t = 7)]
    cloud_seed: u32,
    /// Haze extinction at sea level, 1/metres.
    #[arg(long, default_value_t = 0.000_12)]
    haze: f32,
    /// Display contrast.
    #[arg(long, default_value_t = 1.10)]
    contrast: f32,
    /// Display saturation.
    #[arg(long, default_value_t = 1.10)]
    saturation: f32,
    /// White balance, kelvin.
    #[arg(long, default_value_t = 6400.0)]
    white_balance: f32,
    /// Center `x,z` of the beach's boulder group, metres; the camera's foot when left out.
    #[arg(long, allow_hyphen_values = true)]
    rocks_at: Option<String>,
    /// Leave the grass out.
    #[arg(long)]
    no_grass: bool,
}

fn parse_vec3(raw: &str, flag: &str) -> Result<[f32; 3]> {
    let parts: Vec<f32> = raw
        .split(',')
        .map(|s| {
            s.trim()
                .parse::<f32>()
                .with_context(|| format!("{flag}: invalid number in {raw:?}"))
        })
        .collect::<Result<_>>()?;
    match parts[..] {
        [x, y, z] => Ok([x, y, z]),
        _ => bail!("{flag}: expected x,y,z, got {raw:?}"),
    }
}

/// Unit vector toward a sun at `azimuth` (0 = −Z, 90 = +X) and `elevation`, degrees.
fn toward_sun(azimuth: f32, elevation: f32) -> Vec3 {
    let (sa, ca) = azimuth.to_radians().sin_cos();
    let (se, ce) = elevation.to_radians().sin_cos();
    Vec3::new(ce * sa, se, -ce * ca)
}

fn quality(clouds: bool) -> FrameQuality {
    let mut profile = RenderProfile::from_preset(RenderProfilePreset::DesktopUltra);
    profile.motion_blur = false;
    profile.depth_of_field = false;
    profile.lens_effects = false;
    let mut q = FrameQuality::from_profile(&profile);
    q.render_scale_permille = 1000;
    q.horizontal_plus = false;
    q.gi_probes = true;
    q.screen_space_gi = true;
    q.ssr = true;
    q.physical_atmosphere = true;
    q.volumetric_clouds = clouds;
    q.volumetric_fog = true;
    q
}

/// The cloud layer `view` asks for.
fn clouds(view: &View) -> Result<CloudSettings> {
    let genus = CloudGenus::from_name(&view.cloud_genus)
        .ok_or_else(|| anyhow!("--cloud-genus: one of {:?}", CloudGenus::NAMES))?;
    let mut settings = CloudSettings {
        seed: view.cloud_seed,
        ..CloudSettings::default()
    }
    .with_genus(genus);
    if let Some(coverage) = view.clouds {
        settings.coverage = coverage;
    }
    Ok(settings)
}

fn lab_mesh(mesh: Mesh, material: usize) -> LabMesh {
    LabMesh {
        vertices: mesh.vertices,
        indices: mesh.indices,
        material,
        ..LabMesh::unskinned()
    }
}

/// Appends a rock resting `sunk` of its radius deep in the ground at `(x, z)`.
fn place_rock(
    out: &mut Mesh,
    rock: &Mesh,
    map: &TerrainMap,
    dice: &mut Dice,
    at: [f32; 2],
    radius: f32,
    sunk: f32,
) {
    let ground = map.sample_bilinear(at[0], at[1]);
    let squash = Vec3::new(1.0, dice.range(0.62, 0.92), dice.range(0.75, 1.1)) * radius;
    let turn = Quat::from_rotation_y(dice.range(0.0, std::f32::consts::TAU))
        * Quat::from_rotation_x(dice.range(-0.35, 0.35))
        * Quat::from_rotation_z(dice.range(-0.35, 0.35));
    let tone = dice.range(0.78, 1.08);
    let first = out.vertices.len();
    let center = Vec3::new(at[0], ground + squash.y * (1.0 - 2.0 * sunk), at[1]);
    out.append(rock, turn, squash, center, [tone, tone * 0.985, tone * 0.96]);
    // The sea keeps the foot of a shore rock dark.
    for v in &mut out.vertices[first..] {
        let dry = 0.42 + 0.58 * land::smooth(0.25, 0.95, v.position[1]);
        for channel in &mut v.color[..3] {
            *channel *= dry;
        }
    }
}

/// Boulders and shingle along the beach, densest around `focus` where the camera stands.
fn shore_rocks(map: &TerrainMap, focus: [f32; 2]) -> (Mesh, Mesh) {
    let mut dice = Dice::new(515);
    let shape = |subdivisions, relief| Shape {
        subdivisions,
        cuts: 14,
        relief,
        uv_scale: 0.9,
    };
    let large: Vec<Mesh> = (0..6).map(|i| boulder(100 + i, shape(6, 0.11))).collect();
    let middle: Vec<Mesh> = (0..8).map(|i| boulder(200 + i, shape(4, 0.10))).collect();
    let small: Vec<Mesh> = (0..8).map(|i| boulder(300 + i, shape(2, 0.05))).collect();
    let (mut rocks, mut shingle) = (Mesh::default(), Mesh::default());
    // Offsets from the camera's foot: the group frames the left edge and trails into the water.
    for (dx, dz, radius) in [
        (-9.5, -6.5, 1.15),
        (-12.5, -8.6, 1.7),
        (-15.6, -7.2, 0.9),
        (-18.5, -12.0, 2.1),
        (-26.0, -15.5, 1.5),
        (-34.0, -19.0, 2.6),
        (-14.0, 3.2, 1.0),
        (-41.0, -13.0, 1.3),
        (-52.0, -24.0, 2.4),
        (-68.0, -20.0, 1.8),
    ] {
        let pick = (dice.roll() * 5.99) as usize;
        let sunk = dice.range(0.22, 0.34);
        place_rock(
            &mut rocks,
            &large[pick],
            map,
            &mut dice,
            [focus[0] + dx, focus[1] + dz],
            radius,
            sunk,
        );
    }
    let mut placed = 0;
    for _ in 0..40_000 {
        if placed == 620 {
            break;
        }
        let (x, z) = (dice.range(-330.0, focus[0] + 25.0), dice.range(-200.0, 60.0));
        let height = map.sample_bilinear(x, z);
        let cluster = land::fbm(x, z, 17.0, 3, 81);
        if !(-1.2..2.6).contains(&height) || cluster < 0.12 {
            continue;
        }
        let pick = (dice.roll() * 7.99) as usize;
        let radius = 0.16 + 0.75 * dice.roll().powi(3);
        let sunk = dice.range(0.18, 0.36);
        place_rock(&mut rocks, &middle[pick], map, &mut dice, [x, z], radius, sunk);
        placed += 1;
    }
    for _ in 0..9000 {
        let reach = 34.0 * dice.roll().sqrt();
        let (s, c) = dice.range(0.0, std::f32::consts::TAU).sin_cos();
        let (x, z) = (focus[0] - 14.0 + reach * c, focus[1] - 4.0 + reach * s);
        let height = map.sample_bilinear(x, z);
        let band = land::smooth(-0.6, 0.1, height) * (1.0 - land::smooth(0.7, 1.7, height));
        if dice.roll() > band * land::smooth(-0.25, 0.45, land::fbm(x, z, 6.0, 3, 82)) {
            continue;
        }
        let pick = (dice.roll() * 7.99) as usize;
        let radius = 0.018 + 0.085 * dice.roll().powi(4);
        place_rock(&mut shingle, &small[pick], map, &mut dice, [x, z], radius, 0.25);
    }
    (rocks, shingle)
}

/// Loose stones in the turf around the wall.
fn field_stones(map: &TerrainMap) -> Mesh {
    let mut dice = Dice::new(929);
    let stones: Vec<Mesh> = (0..6)
        .map(|i| {
            boulder(
                400 + i,
                Shape {
                    subdivisions: 4,
                    cuts: 14,
                    relief: 0.09,
                    uv_scale: 0.8,
                },
            )
        })
        .collect();
    let mut out = Mesh::default();
    for _ in 0..160 {
        let reach = 4.8 + 55.0 * dice.roll().powi(2);
        let (s, c) = dice.range(0.0, std::f32::consts::TAU).sin_cos();
        let at = [land::PAD[0] + reach * c, land::PAD[1] + reach * s];
        let pick = (dice.roll() * 5.99) as usize;
        let radius = 0.10 + 0.65 * dice.roll().powi(3);
        place_rock(&mut out, &stones[pick], map, &mut dice, at, radius, 0.32);
    }
    out
}

/// The sea at height 0: a low swell and a light wind sea running ashore.
fn sea_body() -> WaterBody {
    let mut look = WaterLook::ocean();
    look.absorption = [0.36, 0.075, 0.045];
    look.scattering = 0.09;
    look.scatter_color = [0.05, 0.24, 0.27];
    look.wet_darkening = 0.55;
    look.wet_height = 0.35;
    let mut body = WaterBody::plane([0.0, 0.0, 0.0], [8000.0, 8000.0], look);
    // Waves run ashore, a little across the beach.
    body.swell = Some(Swell::open_sea([0.25, 0.97], 0.55, 34.0, 12));
    body.ocean = Some(FftOcean {
        wind_speed: 7.5,
        wind_direction: [0.35, 0.94],
        foam_look: true,
        tile_blend: true,
        ..FftOcean::default()
    });
    body
}

fn sea(device: &RenderDevice, map: &TerrainMap) -> Result<WaterRenderer> {
    let body = sea_body();
    let shore = ShoreField::bake_terrain(map, 0.0, [-560.0, -460.0], [420.0, 130.0], 7.0)
        .map_err(|e| anyhow!("shore bake: {e}"))?;
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::Ultra);
    water.set_bodies(&[&body]);
    water.set_shores(&[Some(Arc::new(shore))]);
    water.set_shore_refraction(true);
    water.set_ocean_draw(true);
    water.set_ambient_lux(16_000.0);
    water.set_clock(WaterClock {
        tick: 3600,
        ..WaterClock::default()
    });
    Ok(water)
}

fn ground(device: &RenderDevice, map: &TerrainMap, grass: bool) -> Result<TerrainSharedDraw> {
    let layers = land::layers();
    let root_level = lookdev::scene::root_level_for(map.width());
    let mut draw = TerrainSharedDraw::new(device, map.clone(), &layers, CdlodConfig::default(), root_level)
        .map_err(|e| anyhow!("terrain draw: {e}"))?;
    draw.set_material(&land::material(map)?, &[])
        .map_err(|e| anyhow!("terrain material: {e}"))?;
    draw.set_relief(TerrainRelief::default());
    let contact = ContactMap::new(&device.device);
    draw.set_contact_map(Some(&contact));
    if grass {
        let set = land::grass();
        let mask = GrassMask::build(
            &set,
            &GrassMaskInputs {
                layers: Some(&layers),
                texel_m: 0.75,
                ..GrassMaskInputs::new(map)
            },
        )
        .map_err(|e| anyhow!("grass mask: {e}"))?;
        let layer = GrassLayer::new(&device.device, &device.queue, set, mask)
            .map_err(|e| anyhow!("grass layer: {e}"))?;
        layer.handle().set_request(GrassRequest {
            enabled: true,
            quality: GrassQuality::from_name("ultra"),
            range_scale: 1.6,
            ..GrassRequest::default()
        });
        draw.set_grass(Some(layer));
    }
    Ok(draw)
}

fn post(view: &View) -> PostSettings {
    PostSettings {
        enabled: true,
        bloom: true,
        bloom_mips: 6,
        bloom_intensity: 0.02,
        auto_exposure: false,
        exposure_ev: view.ev,
        tonemap: TonemapOperator::AgX,
        fxaa: false,
        taa: true,
        vignette: 0.05,
        film_grain: 0.0,
        contrast: view.contrast,
        saturation: view.saturation,
        grade: ColorGrade {
            white_balance_kelvin: view.white_balance,
            ..ColorGrade::default()
        },
        local_exposure: Some(LocalExposure {
            shadow_contrast: 0.82,
            highlight_contrast: 0.84,
            detail_strength: 1.05,
        }),
        ..PostSettings::default()
    }
}

struct Set {
    materials: Vec<LabMaterial>,
    meshes: Vec<LabMesh>,
    volumes: Vec<FogVolume>,
}

fn capture(view: &View, map: &TerrainMap, set: Set) -> Result<()> {
    let started = Instant::now();
    let mut eye = parse_vec3(&view.eye, "--eye")?;
    eye[1] += map.sample_bilinear(eye[0], eye[2]);
    let target = parse_vec3(&view.target, "--target")?;
    let toward = toward_sun(view.sun_azimuth, view.sun_elevation);
    let luts = regia_render::build_atmosphere_luts(toward.to_array(), eye[1]);
    let (color, lux) = regia_render::transmitted_sun(&luts, &luts.params);

    let device = RenderDevice::headless().map_err(|e| anyhow!("no GPU device: {e}"))?;
    let info = device.adapter.get_info();
    println!(
        "GPU {} ({:?}), {}x{}, eye {eye:?}, target {target:?}, sun {lux:.0} lux {color:?}",
        info.name, info.backend, view.width, view.height
    );
    let sky = clouds(view)?;
    let cloudy = view.clouds != Some(0.0) && sky.draws_anything();
    let mut renderer = FrameRenderer::new();
    renderer.set_temporal_upscaler(TemporalUpscaler::Tsr);
    renderer.set_ddgi_enabled(Some(true));
    renderer.set_gi_lookup_resolution(GiLookupResolution::Full);
    renderer.set_ssgi_half_res(Some(false));
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Earth),
        fog: VolumetricFogSettings {
            density: view.haze,
            height_falloff: 0.012,
            base_height: 0.0,
            albedo: [0.94, 0.95, 0.97],
            anisotropy: 0.6,
            history_weight: 0.85,
            planet_medium: false,
            sun_shadow: FogSunShadowRule::Calibrated,
            ..VolumetricFogSettings::default()
        },
        volumes: set.volumes,
        clouds: sky,
        ..OutdoorParams::default()
    });
    let water = sea(&device, map)?;
    renderer.set_translucent_layers(vec![water.layer()]);
    renderer.set_shared_draw(Some(Box::new(ground(&device, map, !view.no_grass)?)));

    let lab = LabScene {
        width: view.width,
        height: view.height,
        eye,
        target,
        fov_y: view.fov_deg.to_radians(),
        near: 0.2,
        far: 12_000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: view.ev,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post(view)),
        directional: DirectionalLightUniform::new((-toward).to_array(), color, lux),
        local_lights: Vec::new(),
        materials: set.materials,
        meshes: set.meshes,
    };
    let settings = quality(cloudy);
    let mut pixels = Vec::new();
    for frame in 0..view.frames.max(1) {
        pixels = renderer
            .render_offscreen(&device, &lab.as_frame_scene_with_quality(settings))
            .map_err(|e| anyhow!("frame {frame}: {e}"))?
            .pixels;
    }
    save_png(&view.out, view.width, view.height, &pixels)?;
    let stats = measure_golden(&pixels, view.width, view.height);
    println!(
        "wrote {} in {:.1} s: mean {:.1}, near white {:.2} %, near black {:.2} %",
        view.out.display(),
        started.elapsed().as_secs_f32(),
        stats.mean_lum,
        stats.near_white_pct,
        stats.near_black_pct
    );
    Ok(())
}

fn save_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    image::save_buffer(path, pixels, width, height, image::ColorType::Rgba8)
        .with_context(|| format!("writing {}", path.display()))
}

fn coast(view: &View) -> Result<()> {
    let map = land::build_map()?;
    let eye = parse_vec3(&view.eye, "--eye")?;
    let foot = match &view.rocks_at {
        Some(raw) => {
            let at = parse_vec3(&raw.replacen(',', ",0,", 1), "--rocks-at")?;
            [at[0], at[2]]
        }
        None => [eye[0], eye[2]],
    };
    let (rocks, shingle) = shore_rocks(&map, foot);
    println!(
        "coast: {} rock triangles, {} shingle triangles",
        rocks.indices.len() / 3,
        shingle.indices.len() / 3
    );
    let set = Set {
        materials: vec![stone::material([0.92, 0.90, 0.88], 0.95)],
        meshes: vec![lab_mesh(rocks, 0), lab_mesh(shingle, 0)],
        volumes: Vec::new(),
    };
    capture(view, &map, set)
}

fn physics(view: &View, tick: u32, wall_yaw: f32, dust: f32) -> Result<()> {
    let map = land::build_map()?;
    let frozen = masonry::simulate(tick, wall_yaw);
    println!(
        "physics: {} bodies, tick {tick}, state hash {:016x}, boulder at {}",
        frozen.bodies, frozen.state_hash, frozen.boulder_at
    );
    let mut volumes = Vec::new();
    if dust > 0.0 {
        let mut dice = Dice::new(33);
        for i in 0..14 {
            let along = i as f32 / 13.0;
            let spread = Vec3::new(
                dice.range(-0.9, 0.9),
                dice.range(-0.7, 0.6),
                dice.range(-0.4, 0.4),
            );
            let center = frozen.impact.lerp(frozen.boulder_at, along * 0.8) + spread;
            volumes.push(FogVolume::Sphere {
                center: center.to_array(),
                radius: dice.range(0.35, 0.85),
                density: dust * dice.range(0.4, 1.0),
            });
        }
    }
    let set = Set {
        materials: vec![
            stone::material([1.0, 0.97, 0.92], 1.0),
            stone::material([0.90, 0.90, 0.90], 1.0),
        ],
        meshes: vec![
            lab_mesh(frozen.blocks, 0),
            lab_mesh(frozen.boulder, 1),
            lab_mesh(field_stones(&map), 1),
        ],
        volumes,
    };
    capture(view, &map, set)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    match Cli::parse().command {
        Command::Coast(view) => coast(&view),
        Command::Physics {
            view,
            tick,
            wall_yaw,
            dust,
        } => physics(&view, tick, wall_yaw, dust),
        Command::Export { out } => export::export(&out),
        Command::PanelAgent => panel::run(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sun_direction_follows_its_angles() {
        assert!((toward_sun(0.0, 0.0) - Vec3::NEG_Z).length() < 1e-6);
        assert!((toward_sun(90.0, 0.0) - Vec3::X).length() < 1e-6);
        assert!((toward_sun(45.0, 90.0) - Vec3::Y).length() < 1e-6);
    }

    #[test]
    fn a_vector_needs_three_numbers() {
        assert_eq!(parse_vec3("1, -2.5,3", "--eye").expect("three"), [1.0, -2.5, 3.0]);
        assert!(parse_vec3("1,2", "--eye").is_err());
        assert!(parse_vec3("a,b,c", "--eye").is_err());
    }
}
