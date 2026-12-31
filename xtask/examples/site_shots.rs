// SPDX-License-Identifier: MPL-2.0
//! Website replacement still-shot capture tool (`xtask --example site_shots`).
//!
//! Renders high-resolution, temporally settled frames on a hardware GPU through
//! [`regia_render::FrameRenderer`] using the `DesktopUltra` profile (4-cascade PCSS-lite
//! shadows, full-resolution GTAO, bent normals, contact shadows, live GPU-traced DDGI
//! irradiance probes, SSGI, SSR, physical atmosphere sky, calibrated volumetric fog light
//! shafts, AgX tonemapping, and TSR anti-aliasing).
//!
//! Subcommands:
//! - `sponza`: Khronos Sponza atrium nave view (`home-runtime` replacement).
//! - `canyon`: Procedural stratified canyon terrain candidate (`hero-canyon` evaluation).

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use regia_core::glam::Vec3;
use regia_render::{
    AtmosphereParameters, AtmospherePreset, CloudSettings, ColorGrade, DirectionalLightUniform,
    FogSunShadowRule, FogVolume, FrameQuality, FrameRenderer, GiLookupResolution, InteriorVolume,
    LocalExposure, OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset,
    TemporalUpscaler, TimeOfDay, TonemapOperator, VolumetricFogSettings, sun_position,
};
use regia_terrain::{
    ContactMap, LayerDesc, LayerStyle, LayerTextures, MacroBake, MaterialParams, TerrainLayers,
    TerrainMaterial, TerrainRelief, TerrainSharedDraw,
};
use regia_test_utils::golden::measure_golden;
use regia_test_utils::scene_loader::{LabView, ensure_model, load_gltf_model_with_view};

/// Command-line interface for website replacement shot captures.
#[derive(Parser, Debug)]
#[command(
    name = "site_shots",
    about = "Capture high-quality website replacement stills"
)]
struct Cli {
    /// Scene to capture.
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Capture the Khronos Sponza nave (`home-runtime`).
    Sponza(SponzaArgs),
    /// Capture a procedural sandstone canyon terrain view (`hero-canyon` candidate).
    Canyon(CanyonArgs),
}

/// Options for the Sponza nave capture.
#[derive(clap::Args, Debug)]
struct SponzaArgs {
    /// Output PNG path.
    #[arg(long)]
    out: PathBuf,
    /// Output width in pixels.
    #[arg(long, default_value_t = 1920)]
    width: u32,
    /// Output height in pixels.
    #[arg(long, default_value_t = 1080)]
    height: u32,
    /// Settling frames rendered before saving the final image.
    #[arg(long, default_value_t = 64)]
    frames: u32,
    /// Camera eye position `x,y,z` in metres (defaults to Sponza atrium nave).
    #[arg(long)]
    eye: Option<String>,
    /// Camera look-at target `x,y,z` in metres.
    #[arg(long)]
    target: Option<String>,
    /// Vertical field of view in degrees.
    #[arg(long, default_value_t = 52.0)]
    fov_deg: f32,
    /// Direction light travels `x,y,z` (normalized automatically).
    #[arg(long, default_value = "-0.34,-0.82,-0.46")]
    sun_dir: String,
    /// Linear RGB sun colour `r,g,b`.
    #[arg(long, default_value = "1.0,0.92,0.80")]
    sun_color: String,
    /// Sun illuminance in lux.
    #[arg(long, default_value_t = 110_000.0)]
    sun_lux: f32,
    /// Global volumetric fog density (1/metres) for nave light shafts.
    #[arg(long, default_value_t = 0.008)]
    fog_density: f32,
    /// Volumetric fog height falloff (1/metres).
    #[arg(long, default_value_t = 0.04)]
    fog_falloff: f32,
    /// Volumetric fog forward-scattering anisotropy (-1..1).
    #[arg(long, default_value_t = 0.72)]
    fog_anisotropy: f32,
    /// Volumetric fog scatter albedo `r,g,b`.
    #[arg(long, default_value = "1.0,0.93,0.82")]
    fog_albedo: String,
    /// Optional interior box fog volume density (1/metres) spanning the nave.
    #[arg(long, default_value_t = 0.014)]
    nave_fog_density: f32,
    /// Fixed exposure in EV100 (ignored when `--auto-exposure` is passed).
    #[arg(long, default_value_t = 11.8)]
    ev: f32,
    /// Use histogram auto-exposure instead of fixed EV100.
    #[arg(long)]
    auto_exposure: bool,
    /// Exposure compensation in EV (applied on top of fixed or auto exposure).
    #[arg(long, default_value_t = 0.0)]
    ev_comp: f32,
    /// Minimum auto-exposure EV100 clamp.
    #[arg(long, default_value_t = 9.5)]
    min_ev: f32,
    /// Maximum auto-exposure EV100 clamp.
    #[arg(long, default_value_t = 13.5)]
    max_ev: f32,
    /// Display-space contrast around middle grey.
    #[arg(long, default_value_t = 1.08)]
    contrast: f32,
    /// Display-space saturation around Rec.709 luma.
    #[arg(long, default_value_t = 1.06)]
    saturation: f32,
    /// Camera white balance temperature in kelvin (6500 = neutral).
    #[arg(long, default_value_t = 6300.0)]
    wb_kelvin: f32,
    /// Energy-conserving bloom blend intensity.
    #[arg(long, default_value_t = 0.035)]
    bloom_intensity: f32,
    /// Local exposure shadow contrast (1.0 = neutral, <1 lifts deep shadows gently).
    #[arg(long, default_value_t = 0.86)]
    shadow_contrast: f32,
    /// Local exposure highlight contrast (1.0 = neutral, <1 recovers bright sunlit stone).
    #[arg(long, default_value_t = 0.90)]
    highlight_contrast: f32,
    /// Local exposure detail preservation strength.
    #[arg(long, default_value_t = 1.05)]
    detail_strength: f32,
    /// Finest DDGI probe cascade spacing in metres.
    #[arg(long, default_value_t = 1.0)]
    ddgi_spacing: f32,
    /// DDGI irradiance multiplier.
    #[arg(long, default_value_t = 1.15)]
    ddgi_intensity: f32,
    /// Enable procedural cumulus clouds in the sky visible through the oculus.
    #[arg(long)]
    clouds: bool,
    /// Disable volumetric fog completely (diagnostic / A/B).
    #[arg(long)]
    no_fog: bool,
    /// Suppress outdoor sky in-scatter inside Sponza so volumetric fog glows only in sunbeams.
    #[arg(long, default_value_t = true)]
    interior_fog_mask: bool,
    /// Maximum SDF brick instances traced per DDGI cascade.
    #[arg(long, default_value_t = 512)]
    ddgi_max_instances: u32,
    /// Minimum mesh radius (metres) included in DDGI SDF brick tracing.
    #[arg(long, default_value_t = 0.25)]
    ddgi_min_radius: f32,
    /// Flat ambient sky fill in lux (0 uses pure physical sky IBL + DDGI/SSGI).
    #[arg(long, default_value_t = 0.0)]
    ambient_lux: f32,
}

/// Options for the procedural sandstone canyon capture.
#[derive(clap::Args, Debug)]
struct CanyonArgs {
    /// Output PNG path.
    #[arg(long)]
    out: PathBuf,
    /// Output width in pixels.
    #[arg(long, default_value_t = 1920)]
    width: u32,
    /// Output height in pixels.
    #[arg(long, default_value_t = 1080)]
    height: u32,
    /// Settling frames rendered before saving.
    #[arg(long, default_value_t = 64)]
    frames: u32,
    /// Heightfield edge length in samples.
    #[arg(long, default_value_t = 2049)]
    res: u32,
    /// Camera eye `x,y,z` in metres (`y` is height above ground when `--above-ground` is set).
    #[arg(long, default_value = "-220.0,32.0,260.0")]
    eye: String,
    /// Camera look-at target `x,y,z` in metres (`y` is height above ground when `--above-ground` is set).
    #[arg(long, default_value = "280.0,22.0,360.0")]
    target: String,
    /// Interpret eye/target Y values as offsets above the terrain heightfield.
    #[arg(long, default_value_t = true)]
    above_ground: bool,
    /// Vertical field of view in degrees.
    #[arg(long, default_value_t = 44.0)]
    fov_deg: f32,
    /// Solar hour (0..24) for low-sun lighting.
    #[arg(long, default_value_t = 16.9)]
    hour: f32,
    /// Latitude in degrees for solar azimuth/elevation.
    #[arg(long, default_value_t = 35.0)]
    latitude_deg: f32,
    /// Day of year (1..365).
    #[arg(long, default_value_t = 260)]
    day_of_year: u16,
    /// Fixed exposure EV100 (ignored when `--auto-exposure` is set).
    #[arg(long, default_value_t = 13.8)]
    ev: f32,
    /// Use histogram auto-exposure instead of fixed EV100.
    #[arg(long)]
    auto_exposure: bool,
    /// Exposure compensation in EV.
    #[arg(long, default_value_t = 0.0)]
    ev_comp: f32,
    /// Display-space contrast.
    #[arg(long, default_value_t = 1.08)]
    contrast: f32,
    /// Display-space saturation.
    #[arg(long, default_value_t = 1.05)]
    saturation: f32,
    /// Enable volumetric cumulus clouds.
    #[arg(long, default_value_t = true)]
    clouds: bool,
    /// Volumetric atmospheric haze density (1/metres).
    #[arg(long, default_value_t = 0.000_04)]
    fog_density: f32,
}

fn parse_vec3(raw: &str, flag: &str) -> Result<[f32; 3]> {
    let parts: Vec<f32> = raw
        .split(',')
        .map(|s| {
            s.trim()
                .parse::<f32>()
                .with_context(|| format!("{flag}: invalid float in {raw:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    if parts.len() != 3 {
        bail!("{flag}: expected 3 comma-separated floats, got {raw:?}");
    }
    Ok([parts[0], parts[1], parts[2]])
}

fn ultra_quality() -> FrameQuality {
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
    q
}

fn save_rgba8_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory for {}", path.display()))?;
    }
    image::save_buffer(path, pixels, width, height, image::ColorType::Rgba8)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn capture_sponza(args: &SponzaArgs) -> Result<()> {
    let started = Instant::now();
    let model_path = ensure_model("Sponza").map_err(|e| anyhow!("{e}"))?;
    let mut lab = load_gltf_model_with_view(&model_path, LabView::SponzaAtrium, None)
        .map_err(|e| anyhow!("load Sponza: {e}"))?;

    let mut bounds_min = Vec3::splat(f32::MAX);
    let mut bounds_max = Vec3::splat(f32::MIN);
    for mesh in &lab.meshes {
        let model = regia_core::glam::Mat4::from_cols_array_2d(&mesh.model);
        for v in &mesh.vertices {
            let wp = model.transform_point3(Vec3::from_array(v.position));
            bounds_min = bounds_min.min(wp);
            bounds_max = bounds_max.max(wp);
        }
    }
    let center = (bounds_min + bounds_max) * 0.5;
    let size = bounds_max - bounds_min;

    lab.width = args.width;
    lab.height = args.height;
    lab.fov_y = args.fov_deg.to_radians();
    if let Some(raw_eye) = &args.eye {
        lab.eye = parse_vec3(raw_eye, "--eye")?;
    }
    if let Some(raw_target) = &args.target {
        lab.target = parse_vec3(raw_target, "--target")?;
    }
    lab.near = 0.1;
    lab.far = 200.0;
    lab.depth_prepass = true;
    lab.directional_shadows = true;
    lab.ibl = true;
    lab.double_sided = true;
    lab.exposure_ev = args.ev;
    lab.ambient_lux = args.ambient_lux;

    let sun_dir = Vec3::from_array(parse_vec3(&args.sun_dir, "--sun-dir")?).normalize_or_zero();
    if sun_dir.length_squared() < 1.0e-6 {
        bail!("--sun-dir must be non-zero");
    }
    let sun_color = parse_vec3(&args.sun_color, "--sun-color")?;
    lab.directional = DirectionalLightUniform::new(sun_dir.to_array(), sun_color, args.sun_lux);

    let local_exposure = if (args.shadow_contrast - 1.0).abs() > 1.0e-4
        || (args.highlight_contrast - 1.0).abs() > 1.0e-4
        || (args.detail_strength - 1.0).abs() > 1.0e-4
    {
        Some(LocalExposure {
            shadow_contrast: args.shadow_contrast,
            highlight_contrast: args.highlight_contrast,
            detail_strength: args.detail_strength,
        })
    } else {
        None
    };

    let mut post = PostSettings {
        enabled: true,
        bloom: args.bloom_intensity > 0.0,
        bloom_mips: 6,
        bloom_intensity: args.bloom_intensity,
        auto_exposure: args.auto_exposure,
        exposure_ev: args.ev,
        exposure_compensation: args.ev_comp,
        auto_exposure_min_ev100: args.min_ev,
        auto_exposure_max_ev100: args.max_ev,
        tonemap: TonemapOperator::AgX,
        fxaa: false,
        taa: true,
        vignette: 0.08,
        film_grain: 0.0,
        contrast: args.contrast,
        saturation: args.saturation,
        grade: ColorGrade {
            white_balance_kelvin: args.wb_kelvin,
            tint: 0.0,
            ..ColorGrade::default()
        },
        local_exposure,
        ..PostSettings::default()
    };
    post.meter.low_percentile = 0.10;
    post.meter.high_percentile = 0.96;
    post.meter.center_weight = 0.35;
    lab.post = Some(post);

    let mut quality = ultra_quality();
    quality.volumetric_fog = !args.no_fog;
    quality.volumetric_clouds = args.clouds;

    let device = RenderDevice::headless().map_err(|e| anyhow!("no GPU device: {e}"))?;
    let info = device.adapter.get_info();
    let mut renderer = FrameRenderer::new();
    // TSR gives crisp sub-pixel temporal anti-aliasing and opts out of early static-screen reuse
    // so DDGI, SSGI, and volumetric fog converge across every settling frame.
    renderer.set_temporal_upscaler(TemporalUpscaler::Tsr);
    renderer.set_ddgi_enabled(Some(true));
    renderer.set_gi_lookup_resolution(GiLookupResolution::Full);
    renderer.set_ssgi_half_res(Some(false));

    let mut ddgi = renderer.ddgi_settings().clone();
    ddgi.spacing = args.ddgi_spacing;
    ddgi.spacing_ratio = 2.0;
    ddgi.dims = [24, 14, 20];
    ddgi.cascades = 3;
    ddgi.update_divisor = 1;
    ddgi.hysteresis = 0.90;
    ddgi.intensity = args.ddgi_intensity;
    ddgi.max_instances_per_cascade = args.ddgi_max_instances;
    ddgi.min_proxy_radius = args.ddgi_min_radius;
    ddgi.visibility_blend = true;
    ddgi.front_weights = true;
    ddgi.recent_weight = 2;
    ddgi.irradiance_gradients = 1.0;
    ddgi.bake_on_caller = true;
    renderer.set_ddgi_settings(ddgi);

    let fog_albedo = parse_vec3(&args.fog_albedo, "--fog-albedo")?;
    let mut volumes = Vec::new();
    if !args.no_fog && args.nave_fog_density > 0.0 {
        volumes.push(FogVolume::Box {
            center: [center.x, bounds_min.y + size.y * 0.5, center.z],
            extents: [size.x * 0.55, size.y * 0.55, size.z * 0.55],
            density: args.nave_fog_density,
        });
    }
    let interiors = if args.interior_fog_mask {
        vec![InteriorVolume::with_floor(
            [center.x, bounds_min.y + size.y * 0.5, center.z],
            [size.x * 0.55, size.y * 0.55, size.z * 0.55],
        )]
    } else {
        Vec::new()
    };
    let clouds = if args.clouds {
        CloudSettings {
            coverage: 0.36,
            cloud_type: 0.45,
            ..CloudSettings::default()
        }
    } else {
        CloudSettings::default()
    };
    let fog = if args.no_fog {
        VolumetricFogSettings::default()
    } else {
        VolumetricFogSettings {
            density: args.fog_density,
            height_falloff: args.fog_falloff,
            base_height: bounds_min.y,
            albedo: fog_albedo,
            anisotropy: args.fog_anisotropy,
            history_weight: 0.85,
            planet_medium: false,
            sun_shadow: FogSunShadowRule::Calibrated,
            ..VolumetricFogSettings::default()
        }
    };
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Earth),
        fog,
        volumes,
        clouds,
        interiors,
        ..OutdoorParams::default()
    });

    println!(
        "sponza: GPU={} ({:?}), meshes={}, materials={}, bounds={:?}..{:?}, size={:?}",
        info.name,
        info.backend,
        lab.meshes.len(),
        lab.materials.len(),
        bounds_min.to_array(),
        bounds_max.to_array(),
        size.to_array(),
    );
    println!(
        "sponza: {}x{}, frames={}, eye={:?}, target={:?}, fov={:.1} deg, sun_dir={:?}, fog_density={}, nave_fog={}, ev={}{}",
        args.width,
        args.height,
        args.frames,
        lab.eye,
        lab.target,
        args.fov_deg,
        sun_dir.to_array(),
        args.fog_density,
        args.nave_fog_density,
        args.ev,
        if args.auto_exposure { " (auto)" } else { " (fixed)" },
    );

    let frames = args.frames.max(1);
    let mut last_pixels = Vec::new();
    for frame_idx in 0..frames {
        let frame_scene = lab.as_frame_scene_with_quality(quality);
        let result = renderer
            .render_offscreen(&device, &frame_scene)
            .map_err(|e| anyhow!("render frame {frame_idx}: {e}"))?;
        if frame_idx + 1 == frames {
            last_pixels = result.pixels;
        }
    }

    let stats = measure_golden(&last_pixels, args.width, args.height);
    save_rgba8_png(&args.out, args.width, args.height, &last_pixels)?;
    println!(
        "sponza: wrote {} ({:.1} s) | mean_lum={:.1}, near_white={:.2}%, near_black={:.2}%, object={:.2}%",
        args.out.display(),
        started.elapsed().as_secs_f32(),
        stats.mean_lum,
        stats.near_white_pct,
        stats.near_black_pct,
        stats.object_pct,
    );
    Ok(())
}

fn sandstone_layers(lo: f32, hi: f32) -> TerrainLayers {
    let span = (hi - lo).max(1.0);
    let layer = |name: &str,
                 albedo: [f32; 3],
                 slope: (f32, f32),
                 alt: (f32, f32),
                 tiling: f32,
                 roughness: f32,
                 triplanar: bool| LayerDesc {
        name: name.to_string(),
        albedo,
        roughness,
        tiling,
        slope_min: slope.0,
        slope_max: slope.1,
        altitude_min: alt.0,
        altitude_max: alt.1,
        blend_sharpness: 0.15,
        triplanar,
        height_blend: 0.7,
        detail_normal_strength: 0.85,
        ..LayerDesc::ground()
    };
    // Warm earth-lit desert sandstone and dry canyon floor albedos without magenta cast.
    TerrainLayers {
        layers: vec![
            layer(
                "canyon floor",
                [0.44, 0.34, 0.24],
                (0.0, 0.42),
                (lo - 1.0, hi + 1.0),
                0.55,
                0.92,
                false,
            ),
            layer(
                "talus scree",
                [0.48, 0.35, 0.25],
                (0.28, 0.85),
                (lo - 1.0, hi + 1.0),
                0.65,
                0.91,
                true,
            ),
            layer(
                "sandstone cliff",
                [0.54, 0.37, 0.24],
                (0.58, 1.6),
                (lo - 1.0, hi + 1.0),
                0.35,
                0.88,
                true,
            ),
            layer(
                "mesa caprock",
                [0.60, 0.48, 0.35],
                (0.0, 0.38),
                (lo + span * 0.65, hi + 1.0),
                0.75,
                0.90,
                false,
            ),
        ],
        ..Default::default()
    }
}

fn capture_canyon(args: &CanyonArgs) -> Result<()> {
    let started = Instant::now();
    let cfg = lookdev::LookdevConfig {
        height_resolution: args.res,
        ..lookdev::LookdevConfig::baseline()
    };
    let generated = lookdev::scene::generate(lookdev::Planet::Mars, &cfg)
        .map_err(|e| anyhow!("generate canyon terrain: {e}"))?;
    let (lo, hi) = generated
        .map
        .heights()
        .iter()
        .fold((f32::MAX, f32::MIN), |(a, b), h| (a.min(*h), b.max(*h)));
    let layers = sandstone_layers(lo, hi);
    let styles = [
        LayerStyle::Dirt,
        LayerStyle::Dirt,
        LayerStyle::Rock,
        LayerStyle::Sand,
    ];
    let layer_textures: Vec<Option<LayerTextures>> = styles
        .iter()
        .enumerate()
        .map(|(i, style)| Some(style.bake(512, 101 + i as u32)))
        .collect();
    let macro_set = MacroBake::from_heightfield(&generated.map, 2, 512, 909).ok();
    let material = TerrainMaterial {
        layers: layer_textures,
        macro_set,
        params: MaterialParams {
            macro_world_size: 4096.0,
            anti_tiling_cell: 4.0,
            ..MaterialParams::default()
        },
    };

    let mut eye = parse_vec3(&args.eye, "--eye")?;
    let mut target = parse_vec3(&args.target, "--target")?;
    if args.above_ground {
        eye[1] += generated.height_at(eye[0], eye[2]);
        target[1] += generated.height_at(target[0], target[2]);
    }

    let time = TimeOfDay {
        hour: args.hour,
        day_of_year: args.day_of_year,
        latitude_deg: args.latitude_deg,
    };
    let sun = sun_position(&time);
    let light_travel = sun.travel_direction();

    let device = RenderDevice::headless().map_err(|e| anyhow!("no GPU device: {e}"))?;
    let info = device.adapter.get_info();
    let mut renderer = FrameRenderer::new();
    renderer.set_temporal_upscaler(TemporalUpscaler::Tsr);
    renderer.set_ddgi_enabled(Some(true));
    renderer.set_gi_lookup_resolution(GiLookupResolution::Full);
    renderer.set_ssgi_half_res(Some(false));

    let mut draw = TerrainSharedDraw::new(
        &device,
        generated.map.clone(),
        &layers,
        generated.cdlod.clone(),
        generated.root_level,
    )
    .map_err(|e| anyhow!("TerrainSharedDraw::new: {e}"))?;
    draw.set_material(&material, &[])
        .map_err(|e| anyhow!("TerrainSharedDraw::set_material: {e}"))?;
    draw.set_relief(TerrainRelief::default());
    let contact = ContactMap::new(&device.device);
    draw.set_contact_map(Some(&contact));

    let clouds = if args.clouds {
        CloudSettings {
            coverage: 0.36,
            cloud_type: 0.45,
            ..CloudSettings::default()
        }
    } else {
        CloudSettings::default()
    };
    renderer.set_outdoor(OutdoorParams {
        time: Some(time),
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Earth),
        fog: VolumetricFogSettings {
            density: args.fog_density,
            height_falloff: 0.008,
            base_height: lo,
            albedo: [0.95, 0.90, 0.84],
            anisotropy: 0.55,
            history_weight: 0.85,
            planet_medium: false,
            sun_shadow: FogSunShadowRule::Calibrated,
            ..VolumetricFogSettings::default()
        },
        clouds,
        ..OutdoorParams::default()
    });

    let mut post = PostSettings {
        enabled: true,
        bloom: true,
        bloom_mips: 6,
        bloom_intensity: 0.025,
        auto_exposure: args.auto_exposure,
        exposure_ev: args.ev,
        exposure_compensation: args.ev_comp,
        auto_exposure_min_ev100: 12.0,
        auto_exposure_max_ev100: 15.0,
        tonemap: TonemapOperator::AgX,
        fxaa: false,
        taa: true,
        vignette: 0.06,
        film_grain: 0.0,
        contrast: args.contrast,
        saturation: args.saturation,
        grade: ColorGrade::default(),
        ..PostSettings::default()
    };
    post.meter.low_percentile = 0.25;
    post.meter.high_percentile = 0.96;
    post.meter.center_weight = 0.35;

    let lab = regia_render::LabScene {
        width: args.width,
        height: args.height,
        eye,
        target,
        fov_y: args.fov_deg.to_radians(),
        near: 0.5,
        far: 12_000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: args.ev,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post),
        directional: DirectionalLightUniform::new(light_travel, [1.0, 0.96, 0.90], 100_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };

    let mut quality = ultra_quality();
    quality.volumetric_clouds = args.clouds;
    quality.volumetric_fog = args.fog_density > 0.0;

    renderer.set_shared_draw(Some(Box::new(draw)));

    println!(
        "canyon: GPU={} ({:?}), heights={lo:.1}..{hi:.1} m, eye={eye:?}, target={target:?}, hour={:.2}, sun_el={:.1} deg",
        info.name,
        info.backend,
        args.hour,
        sun.elevation_rad.to_degrees(),
    );

    let frames = args.frames.max(1);
    let mut last_pixels = Vec::new();
    for frame_idx in 0..frames {
        let frame_scene = lab.as_frame_scene_with_quality(quality);
        let result = renderer
            .render_offscreen(&device, &frame_scene)
            .map_err(|e| anyhow!("render canyon frame {frame_idx}: {e}"))?;
        if frame_idx + 1 == frames {
            last_pixels = result.pixels;
        }
    }

    let stats = measure_golden(&last_pixels, args.width, args.height);
    save_rgba8_png(&args.out, args.width, args.height, &last_pixels)?;
    println!(
        "canyon: wrote {} ({:.1} s) | mean_lum={:.1}, near_white={:.2}%, near_black={:.2}%, object={:.2}%",
        args.out.display(),
        started.elapsed().as_secs_f32(),
        stats.mean_lum,
        stats.near_white_pct,
        stats.near_black_pct,
        stats.object_pct,
    );
    Ok(())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    let cli = Cli::parse();
    match cli.command {
        Command::Sponza(args) => capture_sponza(&args),
        Command::Canyon(args) => capture_canyon(&args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vec3_accepts_three_floats_and_rejects_bad_arity() {
        assert_eq!(
            parse_vec3("-0.32, -0.92, -0.23", "--sun-dir").expect("valid vec3"),
            [-0.32, -0.92, -0.23]
        );
        assert!(parse_vec3("1.0,2.0", "--sun-dir").is_err());
        assert!(parse_vec3("a,b,c", "--sun-dir").is_err());
    }

    #[test]
    fn ultra_quality_enables_gi_and_native_scale() {
        let q = ultra_quality();
        assert_eq!(q.render_scale_permille, 1000);
        assert!(q.gi_probes);
        assert!(q.screen_space_gi);
        assert!(q.physical_atmosphere);
        assert_eq!(q.csm_cascade_count, 4);
    }
}
