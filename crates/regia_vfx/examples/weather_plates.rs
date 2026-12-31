// SPDX-License-Identifier: MPL-2.0
//! Headless stills of lightning, dust and ash, and lens weather (ADR-16458).
//!
//! ```text
//! weather_plates --feature lightning|dust|lens --out DIR [--size WxH]
//! ```
//!
//! Writes three RGBA8 PNGs and `timings.txt` under `DIR`. Each feature stays off in the off
//! still. The on still is the feature at full strength, and the third still is a second state
//! (a decayed bolt, ash, or grit). `frame_ms` is the GPU timestamp of the frame encoder
//! ([`regia_render::GpuTimings::frame_ms`]), not the readback.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use regia_render::{
    AtmosphereParameters, CloudSettings, DirectionalLightUniform, FrameQuality, FrameRenderer, GiMode,
    LabLocalLight, LabMaterial, LabMesh, LabPointLight, LabScene, LabVertex, LensWeather, OutdoorParams,
    PostSettings, QualityTier, RenderDevice, RenderProfile, RenderProfilePreset, SsaoMode, TimeOfDay,
};
use regia_vfx::precip::PrecipState;
use regia_vfx::runtime::translucent_layer_with_precipitation;
use regia_vfx::weather::{PrecipitationKind, Strike, bolt_mesh, sky_flash};
use regia_vfx::{
    PrecipBudget, PrecipIntegrator, PrecipitationGpu, PrecipitationHandle, PrecipitationSettings, VfxGpu,
    VfxProfile, Weather, WeatherConfig, WeatherState,
};

const DEFAULT_W: u32 = 2560;
const DEFAULT_H: u32 = 1440;

struct Options {
    feature: Feature,
    out: PathBuf,
    size: (u32, u32),
}

enum Feature {
    Lightning,
    Dust,
    Lens,
}

struct Sample {
    frame_ms: f32,
    scene_ms: f32,
    post_ms: f32,
    clouds_ms: f32,
    atmosphere_ms: f32,
    forward_ms: f32,
    mean_luma: f32,
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("weather_plates: {err}");
            ExitCode::from(1)
        }
    }
}

fn run(args: impl Iterator<Item = String>) -> Result<(), String> {
    let options = parse(args)?;
    std::fs::create_dir_all(&options.out).map_err(|e| format!("{}: {e}", options.out.display()))?;
    let device = RenderDevice::headless().map_err(|e| format!("no GPU: {e}"))?;
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    renderer.set_camera_cut_detection(None);
    renderer.enable_lens_weather();
    // Timestamps stay off until asked. `frame_ms` is those stamps, not the readback.
    renderer.set_gpu_timing(&device, true);
    note(
        &options.out.join("timings.txt"),
        &format!("gpu_timing_mode={:?}\n", renderer.gpu_timestamp_mode()),
    )?;
    match options.feature {
        Feature::Lightning => lightning(&mut renderer, &device, &options)?,
        Feature::Dust => dust(&mut renderer, &device, &options)?,
        Feature::Lens => lens(&mut renderer, &device, &options)?,
    }
    Ok(())
}

fn parse(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut feature = None;
    let mut out = None;
    let mut size = (DEFAULT_W, DEFAULT_H);
    let mut tokens = args;
    while let Some(flag) = tokens.next() {
        let value = tokens.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--feature" => feature = Some(parse_feature(&value)?),
            "--out" => out = Some(PathBuf::from(value)),
            "--size" => size = parse_size(&value)?,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(Options {
        feature: feature.ok_or("--feature lightning|dust|lens")?,
        out: out.ok_or("--out DIR")?,
        size,
    })
}

fn parse_feature(value: &str) -> Result<Feature, String> {
    match value {
        "lightning" => Ok(Feature::Lightning),
        "dust" => Ok(Feature::Dust),
        "lens" => Ok(Feature::Lens),
        other => Err(format!("unknown feature {other}")),
    }
}

fn parse_size(value: &str) -> Result<(u32, u32), String> {
    let (w, h) = value
        .split_once('x')
        .ok_or_else(|| format!("--size wants WxH, got {value}"))?;
    let width: u32 = w.parse().map_err(|_| format!("--size width {w}"))?;
    let height: u32 = h.parse().map_err(|_| format!("--size height {h}"))?;
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return Err("--size must be within 1x1 and 4096x4096".into());
    }
    Ok((width, height))
}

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

fn note(path: &Path, line: &str) -> Result<(), String> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale(v: [f32; 3], s: f32) -> [f32; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn length(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn unit(v: [f32; 3]) -> Option<[f32; 3]> {
    let len = length(v);
    if len < 1.0e-5 {
        None
    } else {
        Some(scale(v, 1.0 / len))
    }
}

/// A 4×3 checker of albedo panels six meters in front of the eye, facing the camera.
fn with_contrast_wall(mut scene: LabScene, view: &View) -> LabScene {
    let Some(forward) = unit([
        view.target[0] - view.eye[0],
        view.target[1] - view.eye[1],
        view.target[2] - view.eye[2],
    ]) else {
        return scene;
    };
    let Some(right) = unit(cross(forward, [0.0, 1.0, 0.0])) else {
        return scene;
    };
    let up = [0.0, 1.0, 0.0];
    let normal = cross(right, up);
    let colors: [[f32; 3]; 4] = [
        [0.04, 0.04, 0.045],
        [0.82, 0.78, 0.68],
        [0.12, 0.22, 0.48],
        [0.62, 0.16, 0.10],
    ];
    let tile_w = 1.5;
    let tile_h = 1.35;
    let cols: u16 = 4;
    let rows: u16 = 3;
    let origin = add(view.eye, scale(forward, 6.0));
    for row in 0..rows {
        for col in 0..cols {
            let corner = add(
                add(
                    origin,
                    scale(right, (f32::from(col) - f32::from(cols) * 0.5) * tile_w),
                ),
                scale(up, (f32::from(row) - f32::from(rows) * 0.5) * tile_h),
            );
            let across = scale(right, tile_w);
            let rise = scale(up, tile_h);
            let (vertices, indices) = upright(corner, across, rise, normal);
            let color = colors[(usize::from(row) + usize::from(col)) % colors.len()];
            let mut material = LabMaterial::EMPTY;
            material.base_color = [color[0], color[1], color[2], 1.0];
            material.roughness = 0.85;
            scene.materials.push(material);
            scene.meshes.push(LabMesh {
                vertices,
                indices,
                material: scene.materials.len() - 1,
                ..LabMesh::unskinned()
            });
        }
    }
    scene
}

fn upright(origin: [f32; 3], right: [f32; 3], up: [f32; 3], normal: [f32; 3]) -> (Vec<LabVertex>, Vec<u32>) {
    let p = |s: f32, t: f32| add(add(origin, scale(right, s)), scale(up, t));
    (
        vec![
            LabVertex::from_pos_normal_uv(p(0.0, 0.0), normal, [0.0, 0.0]),
            LabVertex::from_pos_normal_uv(p(1.0, 0.0), normal, [1.0, 0.0]),
            LabVertex::from_pos_normal_uv(p(1.0, 1.0), normal, [1.0, 1.0]),
            LabVertex::from_pos_normal_uv(p(0.0, 1.0), normal, [0.0, 1.0]),
        ],
        vec![0, 2, 1, 0, 3, 2],
    )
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

struct View {
    size: (u32, u32),
    eye: [f32; 3],
    target: [f32; 3],
    hour: f32,
    exposure_ev: f32,
    illuminance: f32,
}

fn ground(view: &View, post: PostSettings) -> LabScene {
    let (gv, gi) = quad([-8000.0, -8000.0], [8000.0, 8000.0], 0.0);
    let mut material = LabMaterial::EMPTY;
    material.base_color = [0.28, 0.30, 0.22, 1.0];
    material.roughness = 0.9;
    LabScene {
        width: view.size.0,
        height: view.size.1,
        eye: view.eye,
        target: view.target,
        fov_y: 60.0_f32.to_radians(),
        near: 0.3,
        far: 40_000.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: view.exposure_ev,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(post),
        directional: DirectionalLightUniform::new([0.35, -0.85, 0.25], [1.0, 0.96, 0.88], view.illuminance),
        local_lights: Vec::new(),
        materials: vec![material],
        meshes: vec![LabMesh {
            vertices: gv,
            indices: gi,
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

fn post(exposure_ev: f32, lens: Option<LensWeather>) -> PostSettings {
    PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev,
        fxaa: false,
        taa: false,
        film_grain: 0.0,
        vignette: 0.0,
        lens_weather: lens,
        ..PostSettings::default()
    }
}

fn outdoor(hour: f32, coverage: f32, extinction: f32, weather: Option<&Weather>) -> OutdoorParams {
    let mut params = OutdoorParams {
        time: Some(TimeOfDay {
            hour,
            day_of_year: 172,
            latitude_deg: 30.0,
        }),
        clouds: CloudSettings::coverage_layer(coverage),
        planet: AtmosphereParameters::earth(),
        precip_extinction_per_m: extinction.max(0.0),
        ..OutdoorParams::default()
    };
    if let Some(weather) = weather {
        params.sky_flash = sky_flash(weather);
    }
    params
}

fn render_one(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    scene: &LabScene,
    outdoor: OutdoorParams,
) -> Result<(Sample, Vec<u8>), String> {
    renderer.set_outdoor(outdoor);
    let frame = renderer
        .render_offscreen(device, &scene.as_frame_scene_with_quality(quality()))
        .map_err(|e| format!("frame: {e}"))?;
    let timings = renderer.gpu_timings();
    Ok((
        Sample {
            frame_ms: timings.frame_ms,
            scene_ms: timings.scene_ms,
            post_ms: timings.post_ms,
            clouds_ms: timings.clouds_ms,
            atmosphere_ms: timings.atmosphere_ms,
            forward_ms: timings.forward_ms,
            mean_luma: mean_luma(&frame.pixels),
        },
        frame.pixels,
    ))
}

/// Renders `warmup` frames and drops them, then one frame whose pixels and timings are kept.
fn settle(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    scene: &LabScene,
    outdoor: OutdoorParams,
    warmup: u32,
) -> Result<(Sample, Vec<u8>), String> {
    for _ in 0..warmup {
        let _ = render_one(renderer, device, scene, outdoor.clone())?;
    }
    render_one(renderer, device, scene, outdoor)
}

fn mean_of(samples: &[Sample]) -> Sample {
    let n = samples.len().max(1) as f32;
    let sum = |f: fn(&Sample) -> f32| samples.iter().map(f).sum::<f32>() / n;
    Sample {
        frame_ms: sum(|s| s.frame_ms),
        scene_ms: sum(|s| s.scene_ms),
        post_ms: sum(|s| s.post_ms),
        clouds_ms: sum(|s| s.clouds_ms),
        atmosphere_ms: sum(|s| s.atmosphere_ms),
        forward_ms: sum(|s| s.forward_ms),
        mean_luma: sum(|s| s.mean_luma),
    }
}

fn mean_luma(pixels: &[u8]) -> f32 {
    let (chunks, _) = pixels.as_chunks::<4>();
    if chunks.is_empty() {
        return 0.0;
    }
    let sum: f64 = chunks
        .iter()
        .map(|p| 0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2]))
        .sum();
    (sum / chunks.len() as f64) as f32
}

fn write_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("png.tmp");
    let write = || -> Result<(), String> {
        let file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(pixels).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())
    };
    if let Err(err) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

fn record(path: &Path, feature: &str, still: &str, size: (u32, u32), sample: &Sample) -> Result<(), String> {
    let line = format!(
        "feature={feature} still={still} width={} height={} frame_ms={:.3} scene_ms={:.3} post_ms={:.3} clouds_ms={:.3} atmosphere_ms={:.3} forward_ms={:.3} mean_luma={:.2}\n",
        size.0,
        size.1,
        sample.frame_ms,
        sample.scene_ms,
        sample.post_ms,
        sample.clouds_ms,
        sample.atmosphere_ms,
        sample.forward_ms,
        sample.mean_luma
    );
    print!("{line}");
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn save(options: &Options, name: &str, sample: &Sample, pixels: &[u8]) -> Result<(), String> {
    let feature = match options.feature {
        Feature::Lightning => "lightning",
        Feature::Dust => "dust",
        Feature::Lens => "lens",
    };
    write_png(
        &options.out.join(format!("{feature}_{name}.png")),
        options.size.0,
        options.size.1,
        pixels,
    )?;
    record(
        &options.out.join("timings.txt"),
        feature,
        name,
        options.size,
        sample,
    )
}

fn lightning(renderer: &mut FrameRenderer, device: &RenderDevice, options: &Options) -> Result<(), String> {
    let view = View {
        size: options.size,
        eye: [0.0, 3.0, 0.0],
        target: [0.0, 300.0, 1000.0],
        hour: 23.0,
        exposure_ev: 2.0,
        illuminance: 0.0,
    };
    let mut weather = Weather::new(WeatherState {
        precipitation: 0.0,
        coverage: 1.0,
        ..WeatherState::STORM
    });
    let scene = |weather: &Weather| with_bolts(ground(&view, post(view.exposure_ev, None)), weather);
    let air = outdoor(view.hour, 1.0, 0.0, Some(&weather));
    let (off, pixels) = settle(renderer, device, &scene(&weather), air, 3)?;
    save(options, "off", &off, &pixels)?;

    let strike = Strike {
        position: [150.0, 0.0, 2500.0],
        seed: 0x00C0_FFEE,
        ..Strike::default()
    };
    weather.strike(strike).ok_or("the strike did not start")?;
    let (peak, pixels) = render_one(
        renderer,
        device,
        &scene(&weather),
        outdoor(view.hour, 1.0, 0.0, Some(&weather)),
    )?;
    save(options, "peak", &peak, &pixels)?;

    weather.step_strikes(0.2);
    let mut repeats = Vec::new();
    let (late, pixels) = render_one(
        renderer,
        device,
        &scene(&weather),
        outdoor(view.hour, 1.0, 0.0, Some(&weather)),
    )?;
    repeats.push(late);
    for _ in 0..5 {
        let (again, _) = render_one(
            renderer,
            device,
            &scene(&weather),
            outdoor(view.hour, 1.0, 0.0, Some(&weather)),
        )?;
        repeats.push(again);
    }
    save(options, "late", &repeats[0], &pixels)?;
    record(
        &options.out.join("timings.txt"),
        "lightning",
        "late_mean",
        options.size,
        &mean_of(&repeats),
    )
}

fn with_bolts(mut scene: LabScene, weather: &Weather) -> LabScene {
    for (_, strike, age) in weather.strikes() {
        let envelope = strike.envelope(age);
        let mesh = bolt_mesh(strike);
        scene.materials.push(strike.bolt_material(envelope));
        scene.meshes.push(LabMesh {
            vertices: mesh.vertices,
            indices: mesh.indices,
            material: scene.materials.len() - 1,
            ..LabMesh::unskinned()
        });
        let light = strike.bolt_light(envelope);
        scene.local_lights.push(LabLocalLight::Point(LabPointLight {
            position: light.position,
            color: light.color,
            intensity: light.intensity,
            radius: light.radius,
            cast_shadows: false,
            source_radius: None,
        }));
    }
    scene
}

fn dust(renderer: &mut FrameRenderer, device: &RenderDevice, options: &Options) -> Result<(), String> {
    let handle = install_precip(renderer, device)?;
    // EV 14.5 is a daytime meter (the same stop sky_lab uses). EV 1 clips the sky to white.
    let view = View {
        size: options.size,
        eye: [0.0, 2.0, 0.0],
        target: [80.0, 1.4, 220.0],
        hour: 16.0,
        exposure_ev: 14.5,
        illuminance: 100_000.0,
    };
    let scene = ground(&view, post(view.exposure_ev, None));
    set_precip(&handle, PrecipState::default())?;
    let (off, pixels) = settle(renderer, device, &scene, outdoor(view.hour, 0.45, 0.0, None), 3)?;
    save(options, "off", &off, &pixels)?;

    let dust = particulate_state(PrecipitationKind::Dust)?;
    let extinction = dust.rates.extinction_per_m();
    set_precip(&handle, dust)?;
    let (on, pixels) = settle(
        renderer,
        device,
        &scene,
        outdoor(view.hour, 0.45, extinction, None),
        2,
    )?;
    save(options, "on", &on, &pixels)?;

    let ash = particulate_state(PrecipitationKind::Ash)?;
    let extinction = ash.rates.extinction_per_m();
    set_precip(&handle, ash)?;
    let mut repeats = Vec::new();
    let (shot, pixels) = render_one(
        renderer,
        device,
        &scene,
        outdoor(view.hour, 0.55, extinction, None),
    )?;
    repeats.push(shot);
    for _ in 0..5 {
        let (again, _) = render_one(
            renderer,
            device,
            &scene,
            outdoor(view.hour, 0.55, extinction, None),
        )?;
        repeats.push(again);
    }
    save(options, "ash", &repeats[0], &pixels)?;
    record(
        &options.out.join("timings.txt"),
        "dust",
        "ash_mean",
        options.size,
        &mean_of(&repeats),
    )
}

fn particulate_state(kind: PrecipitationKind) -> Result<PrecipState, String> {
    let config = WeatherConfig::default();
    let weather = WeatherState {
        precipitation: 1.0,
        precipitation_kind: kind,
        coverage: 0.45,
        ..WeatherState::CLOUDY
    };
    let rates = weather.rates(&config);
    let budget = PrecipBudget::for_quality(QualityTier::High);
    let mut integrator = PrecipIntegrator::default();
    let settings = PrecipitationSettings {
        enabled: true,
        ..PrecipitationSettings::from_config(&config)
    };
    for _ in 0..30 {
        integrator.step(&rates, &config, weather.wind_m_per_s, &budget, 1.0 / 60.0);
    }
    Ok(PrecipState {
        integrator,
        clock_s: 0.5,
        rates,
        config,
        settings,
        wind_m_per_s: [weather.wind_m_per_s[0], 0.0, weather.wind_m_per_s[1]],
        quality: QualityTier::High,
        active: true,
        last_eye: None,
        since_draw_s: 1.0 / 60.0,
        cloud_coverage: weather.coverage,
    })
}

fn install_precip(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
) -> Result<PrecipitationHandle, String> {
    let gpu = VfxGpu::new(device, VfxProfile::desktop_high()).map_err(|e| format!("vfx gpu: {e}"))?;
    let handle = PrecipitationHandle::default();
    {
        let mut slot = handle.gpu.lock().map_err(|e| format!("precip gpu lock: {e}"))?;
        *slot = Some(
            PrecipitationGpu::new(device, &VfxProfile::desktop_high())
                .map_err(|e| format!("precip gpu: {e}"))?,
        );
    }
    let layer =
        translucent_layer_with_precipitation(Arc::new(Mutex::new(gpu)), handle.clone(), device.queue.clone());
    renderer.set_translucent_layers(vec![layer]);
    renderer
        .set_precipitation_occlusion_budget(PrecipBudget::for_quality(QualityTier::High).occlusion, 16_384);
    Ok(handle)
}

fn set_precip(handle: &PrecipitationHandle, state: PrecipState) -> Result<(), String> {
    let mut slot = handle
        .state
        .lock()
        .map_err(|e| format!("precip state lock: {e}"))?;
    *slot = state;
    Ok(())
}

fn lens(renderer: &mut FrameRenderer, device: &RenderDevice, options: &Options) -> Result<(), String> {
    // A checker wall gives the drops and the grit an edge to bend. A bare sky hides them.
    let view = View {
        size: options.size,
        eye: [0.0, 1.7, 0.0],
        target: [0.0, 1.7, 12.0],
        hour: 16.0,
        exposure_ev: 14.5,
        illuminance: 100_000.0,
    };
    let air = outdoor(view.hour, 0.35, 0.0, None);
    let dry = with_contrast_wall(ground(&view, post(view.exposure_ev, None)), &view);
    let (off, pixels) = settle(renderer, device, &dry, air.clone(), 3)?;
    save(options, "off", &off, &pixels)?;

    let rain = with_contrast_wall(
        ground(
            &view,
            post(
                view.exposure_ev,
                Some(LensWeather {
                    rain: 0.7,
                    grit: 0.0,
                    wipe_dir: [0.0, -1.0],
                }),
            ),
        ),
        &view,
    );
    let mut last = None;
    for _ in 0..36 {
        last = Some(render_one(renderer, device, &rain, air.clone())?);
    }
    let (shot, pixels) = last.ok_or("rain produced no frame")?;
    save(options, "rain", &shot, &pixels)?;

    let grit = with_contrast_wall(
        ground(
            &view,
            post(
                view.exposure_ev,
                Some(LensWeather {
                    rain: 0.0,
                    grit: 0.65,
                    wipe_dir: [0.0, 0.0],
                }),
            ),
        ),
        &view,
    );
    let mut repeats = Vec::new();
    let (shot, pixels) = render_one(renderer, device, &grit, air.clone())?;
    repeats.push(shot);
    for _ in 0..5 {
        let (again, _) = render_one(renderer, device, &grit, air.clone())?;
        repeats.push(again);
    }
    save(options, "grit", &repeats[0], &pixels)?;
    record(
        &options.out.join("timings.txt"),
        "lens",
        "grit_mean",
        options.size,
        &mean_of(&repeats),
    )
}
