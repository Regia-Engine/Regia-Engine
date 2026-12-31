// SPDX-License-Identifier: MPL-2.0
//! Forest-to-the-horizon bench (ADR-16494).
//!
//! Default run: one High overview pose, CPU only. It prints the tree count, whether a full-mesh
//! reference fits in the byte ceiling, the impostor atlas size, and one counter row.
//!
//! ```text
//! cargo run --release -p regia_terrain --example forest_horizon
//! FOREST_HORIZON_ALL=1 FOREST_HORIZON_RUNS=3 FOREST_HORIZON_GPU=1 \
//!   FOREST_HORIZON_PNG=reports/forest-horizon-bench/overview-lod.png \
//!   cargo run --release -p regia_terrain --example forest_horizon
//! ```
//!
//! `FOREST_HORIZON_TIERS` and `FOREST_HORIZON_PATHS` are comma-separated names. `FOREST_HORIZON_GPU=1`
//! draws a short offscreen loop and exits 1 when the device cannot open. `FOREST_HORIZON_PNG` is a
//! path, or `1` for `reports/forest-horizon-bench/overview-lod.png`. Number rows stay debug-off.
//! The picture is a separate debug-on overview. `FOREST_HORIZON_PHASES=1` walks each path one
//! frame at a time after the first pose has settled and prints p50, p95 and max scatter CPU
//! milliseconds per phase.

use std::path::PathBuf;

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, FrameTarget, LabScene, PostSettings, RenderDevice,
    RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::scatter::forest::horizon::{
    HorizonEye, HorizonFrameCpu, HorizonPathKind, HorizonTier, count_trees, encode_rgba_png, horizon_forest,
    no_lod_bytes, no_lod_fits, open_field, path_samples, percentile_u64, phase_spike_kind, raster_positions,
    representative_pose, sample_frame_phases, sample_pose, view_of,
};
use regia_terrain::{
    CdlodConfig, ImpostorSettings, LayerDesc, ScatterField, TerrainLayers, TerrainMap, TerrainSharedDraw,
};

fn env_text(name: &str) -> Option<String> {
    regia_core::brand::env_var(name)
        .ok()
        .filter(|text| !text.is_empty())
}

fn flag(name: &str) -> bool {
    matches!(env_text(name).as_deref(), Some("1") | Some("true"))
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("forest_horizon: {msg}");
    std::process::exit(1);
}

fn phase_ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}

fn phase_column(frames: &[HorizonFrameCpu], pick: impl Fn(&HorizonFrameCpu) -> u64) -> (u64, u64, u64) {
    let values: Vec<u64> = frames.iter().map(pick).collect();
    let max = values.iter().copied().max().unwrap_or(0);
    (percentile_u64(&values, 0.5), percentile_u64(&values, 0.95), max)
}

fn print_phases(tier: HorizonTier, kind: HorizonPathKind, frames: &[HorizonFrameCpu]) {
    let (p50, p95, max) = phase_column(frames, |frame| frame.phases.total_ns());
    let (_, scan_p95, _) = phase_column(frames, |frame| frame.phases.scan_ns);
    let (_, place_p95, _) = phase_column(frames, |frame| frame.phases.place_ns);
    let (_, evict_p95, _) = phase_column(frames, |frame| frame.phases.evict_ns);
    let (_, sort_p95, _) = phase_column(frames, |frame| frame.phases.sort_ns);
    let (_, resit_p95, _) = phase_column(frames, |frame| frame.phases.resit_ns);
    let (_, build_p95, _) = phase_column(frames, |frame| frame.phases.collect_build_ns);
    let (_, replay_p95, _) = phase_column(frames, |frame| frame.phases.collect_replay_ns);
    let max_placed = frames
        .iter()
        .map(|frame| frame.phases.tiles_placed)
        .max()
        .unwrap_or(0);
    let max_rebuilt = frames
        .iter()
        .map(|frame| frame.phases.tiles_rebuilt)
        .max()
        .unwrap_or(0);
    let max_pending = frames.iter().map(|frame| frame.pending_tiles).max().unwrap_or(0);
    let max_kind = frames
        .iter()
        .max_by_key(|frame| frame.phases.total_ns())
        .map(|frame| phase_spike_kind(frame.phases))
        .unwrap_or("idle");
    println!(
        "phase tier={} path={} frames={} p50_ms={:.3} p95_ms={:.3} max_ms={:.3} scan_p95_ms={:.3} place_p95_ms={:.3} evict_p95_ms={:.3} sort_p95_ms={:.3} resit_p95_ms={:.3} build_p95_ms={:.3} replay_p95_ms={:.3} max_placed={} max_rebuilt={} max_pending={} max_kind={}",
        tier.name(),
        kind.name(),
        frames.len(),
        phase_ms(p50),
        phase_ms(p95),
        phase_ms(max),
        phase_ms(scan_p95),
        phase_ms(place_p95),
        phase_ms(evict_p95),
        phase_ms(sort_p95),
        phase_ms(resit_p95),
        phase_ms(build_p95),
        phase_ms(replay_p95),
        max_placed,
        max_rebuilt,
        max_pending,
        max_kind
    );
    println!(
        "perf-count scatter_cpu_{}_{}_p95_us: ops=1 events={}",
        tier.name(),
        kind.name(),
        p95 / 1_000
    );
}

fn layers() -> TerrainLayers {
    TerrainLayers {
        layers: vec![LayerDesc {
            name: "leaf litter".into(),
            albedo: [0.16, 0.11, 0.07],
            roughness: 0.9,
            slope_min: 0.0,
            slope_max: 1.6,
            altitude_min: -1000.0,
            altitude_max: 5000.0,
            blend_sharpness: 0.15,
            triplanar: false,
            ..LayerDesc::ground()
        }],
        ..TerrainLayers::default()
    }
}

fn parse_list<T: Copy>(raw: Option<&str>, all: &[T], name_of: impl Fn(T) -> &'static str) -> Option<Vec<T>> {
    let raw = raw?;
    let picked: Vec<T> = raw
        .split(',')
        .filter_map(|part| {
            let part = part.trim();
            all.iter().copied().find(|item| name_of(*item) == part)
        })
        .collect();
    (!picked.is_empty()).then_some(picked)
}

fn clocks() -> String {
    let output = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=clocks.sm,clocks.mem,clocks.max.sm,clocks.max.mem,utilization.gpu,temperature.gpu",
            "--format=csv,noheader",
        ])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            format!("clocks: {}", String::from_utf8_lossy(&out.stdout).trim())
        }
        _ => "clocks: unavailable".to_string(),
    }
}

fn png_path() -> Option<PathBuf> {
    env_text("FOREST_HORIZON_PNG").map(|text| {
        if text == "1" {
            PathBuf::from("reports/forest-horizon-bench/overview-lod.png")
        } else {
            PathBuf::from(text)
        }
    })
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        eprintln!("forest_horizon: cannot create {}: {err}", parent.display());
        return;
    }
    let tmp = path.with_extension("png.tmp");
    if let Err(err) = std::fs::write(&tmp, bytes) {
        eprintln!("forest_horizon: cannot write {}: {err}", tmp.display());
        return;
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        eprintln!("forest_horizon: cannot rename {}: {err}", path.display());
    } else {
        println!("png: {}", path.display());
    }
}

fn preset_of(tier: HorizonTier) -> (RenderProfilePreset, u16) {
    match tier {
        HorizonTier::Low => (RenderProfilePreset::DesktopLow, 1000),
        HorizonTier::Medium => (RenderProfilePreset::DesktopHigh, 670),
        HorizonTier::High => (RenderProfilePreset::DesktopHigh, 1000),
        HorizonTier::Ultra | HorizonTier::NoLod => (RenderProfilePreset::DesktopUltra, 1000),
    }
}

#[derive(Clone, Copy)]
struct GpuPass {
    frame_ms: f32,
    forward_ms: f32,
    shadows_ms: f32,
    prepass_ms: f32,
}

struct GpuRig {
    device: RenderDevice,
    renderer: FrameRenderer,
    width: u32,
    height: u32,
    scene: LabScene,
    post: PostSettings,
    format: wgpu::TextureFormat,
    target: wgpu::TextureView,
}

fn open_gpu(map: &TerrainMap, field: &ScatterField) -> GpuRig {
    let size = env_text("FOREST_HORIZON_SIZE").unwrap_or_else(|| "1280x720".into());
    let (width, height): (u32, u32) = size
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .unwrap_or((1280, 720));
    let device = RenderDevice::headless().unwrap_or_else(|err| fail(format!("GPU device: {err}")));
    let draw = TerrainSharedDraw::new(&device, map.clone(), &layers(), CdlodConfig::default(), 5)
        .unwrap_or_else(|err| fail(format!("terrain: {err}")));
    let post = PostSettings {
        exposure_ev: 14.0,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width,
        height,
        eye: [0.0, 1.7, 0.0],
        target: [0.0, 1.7, -1.0],
        fov_y: 50f32.to_radians(),
        near: 0.3,
        far: 6000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 9_000.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.6, -0.36, -0.71], [1.0, 0.92, 0.82], 50_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    if let Err(err) = renderer.prewarm(&device, &field.prewarm_meshes(), 65_536) {
        fail(format!("prewarm: {err}"));
    }
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("forest horizon target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let target = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let info = device.adapter.get_info();
    println!("gpu: {} ({:?}) {width}x{height}", info.name, info.backend);
    GpuRig {
        device,
        renderer,
        width,
        height,
        scene,
        post,
        format,
        target,
    }
}

fn gpu_passes(
    rig: &mut GpuRig,
    pose: HorizonEye,
    tier: HorizonTier,
    draws: Vec<regia_render::FrameMesh<'_>>,
) -> GpuPass {
    let (preset, scale) = preset_of(tier);
    let mut quality = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
    quality.render_scale_permille = scale;
    let frames = 8usize;
    let mut last = GpuPass {
        frame_ms: 0.0,
        forward_ms: 0.0,
        shadows_ms: 0.0,
        prepass_ms: 0.0,
    };
    let mut kept = 0u32;
    let mut sum = last;
    for index in 0..frames {
        let mut frame = rig.scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&rig.post);
        frame.eye = pose.eye;
        frame.target = pose.target;
        frame.meshes = draws.clone();
        if let Err(err) = rig.renderer.render_into(
            &rig.device,
            &frame,
            FrameTarget::full(&rig.target, rig.format, rig.width, rig.height),
        ) {
            fail(format!("frame {index}: {err}"));
        }
        if let Some(submission) = rig.renderer.take_submission()
            && let Err(err) = rig.device.device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: None,
            })
        {
            fail(format!("poll: {err}"));
        }
        let timings = rig.renderer.gpu_timings();
        if index >= frames / 4 {
            kept += 1;
            sum.frame_ms += timings.frame_ms;
            sum.forward_ms += timings.forward_ms;
            sum.shadows_ms += timings.shadows_ms;
            sum.prepass_ms += timings.prepass_ms;
            last = GpuPass {
                frame_ms: timings.frame_ms,
                forward_ms: timings.forward_ms,
                shadows_ms: timings.shadows_ms,
                prepass_ms: timings.prepass_ms,
            };
        }
    }
    let _ = rig.device.device.poll(wgpu::PollType::wait_indefinitely());
    if kept == 0 {
        return last;
    }
    let n = kept as f32;
    GpuPass {
        frame_ms: sum.frame_ms / n,
        forward_ms: sum.forward_ms / n,
        shadows_ms: sum.shadows_ms / n,
        prepass_ms: sum.prepass_ms / n,
    }
}

fn debug_png(
    forest: &regia_terrain::scatter::forest::SyntheticForest,
    rig: Option<&mut GpuRig>,
    path: &std::path::Path,
) {
    let mut field = open_field(forest, HorizonTier::High).unwrap_or_else(|err| fail(err));
    field.set_lod_debug(true);
    let pose = representative_pose(&path_samples(&forest.source.map, HorizonPathKind::Overview));
    field.settle_streaming(pose.eye);
    field.restart_lod();
    let mut draws = Vec::new();
    let _stats = field.collect(&view_of(pose, 6000.0), &mut draws);
    if let Some(rig) = rig {
        let (preset, scale) = preset_of(HorizonTier::High);
        let mut quality = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
        quality.render_scale_permille = scale;
        let mut frame = rig.scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&rig.post);
        frame.eye = pose.eye;
        frame.target = pose.target;
        frame.meshes = draws;
        match rig.renderer.render_offscreen(&rig.device, &frame) {
            Ok(out) => match encode_rgba_png(out.width, out.height, &out.pixels) {
                Ok(bytes) => write_atomic(path, &bytes),
                Err(err) => eprintln!("forest_horizon: png encode: {err}"),
            },
            Err(err) => eprintln!("forest_horizon: offscreen: {err}"),
        }
        return;
    }
    let points: Vec<_> = draws
        .iter()
        .map(|mesh| {
            let model = mesh.model;
            ([model[3][0], model[3][1], model[3][2]], mesh.material.base_color)
        })
        .collect();
    let rgba = raster_positions(960, 540, &points, pose.eye, pose.target);
    match encode_rgba_png(960, 540, &rgba) {
        Ok(bytes) => write_atomic(path, &bytes),
        Err(err) => eprintln!("forest_horizon: raster png: {err}"),
    }
}

fn main() {
    let all = flag("FOREST_HORIZON_ALL");
    let runs = env_text("FOREST_HORIZON_RUNS")
        .and_then(|text| text.parse().ok())
        .unwrap_or(1usize)
        .max(1);
    let tiers = parse_list(
        env_text("FOREST_HORIZON_TIERS").as_deref(),
        &HorizonTier::ALL,
        HorizonTier::name,
    )
    .unwrap_or_else(|| {
        if all {
            HorizonTier::ALL.to_vec()
        } else {
            vec![HorizonTier::High]
        }
    });
    let paths = parse_list(
        env_text("FOREST_HORIZON_PATHS").as_deref(),
        &HorizonPathKind::ALL,
        HorizonPathKind::name,
    )
    .unwrap_or_else(|| {
        if all {
            HorizonPathKind::ALL.to_vec()
        } else {
            vec![HorizonPathKind::Overview]
        }
    });
    let gpu_on = flag("FOREST_HORIZON_GPU");
    let forest = horizon_forest().unwrap_or_else(|err| fail(err));
    let count = count_trees(&forest).unwrap_or_else(|err| fail(err.to_string()));
    let bytes = no_lod_bytes(&forest, count);
    println!(
        "forest: trees={count} species={} no_lod_bytes={bytes} no_lod_fits={}",
        forest.set.classes.len(),
        no_lod_fits(bytes)
    );
    let probe = open_field(&forest, HorizonTier::High).unwrap_or_else(|err| fail(err));
    let atlas = probe.bake_impostors(Some(ImpostorSettings::default()));
    println!("impostor_atlas_bytes: {}", atlas.bytes());
    drop(probe);
    let mut rig = gpu_on.then(|| {
        let field = open_field(&forest, HorizonTier::High).unwrap_or_else(|err| fail(err));
        open_gpu(&forest.source.map, &field)
    });
    for run in 0..runs {
        println!("{}", clocks());
        for &tier in &tiers {
            let mut field = open_field(&forest, tier).unwrap_or_else(|err| fail(err));
            for &kind in &paths {
                let pose = representative_pose(&path_samples(&forest.source.map, kind));
                let sample = sample_pose(&mut field, pose, 8000.0, true);
                let gpu = if let Some(rig) = rig.as_mut() {
                    let mut redraws = Vec::new();
                    let _ = field.collect(&view_of(pose, 8000.0), &mut redraws);
                    Some(gpu_passes(rig, pose, tier, redraws))
                } else {
                    None
                };
                let stats = sample.stats;
                let mesh: u32 = stats.per_lod.iter().sum();
                let fading = stats.fading + stats.lod_fading + stats.impostor_band;
                let gpu_text = gpu.map_or("na".to_string(), |pass| {
                    format!(
                        "{:.3},{:.3},{:.3},{:.3}",
                        pass.frame_ms, pass.forward_ms, pass.shadows_ms, pass.prepass_ms
                    )
                });
                println!(
                    "row tier={} path={} run={} submitted={} in_view={} mesh={} fading={} impostor={} culled={} per_lod={:?} cpu_cull_ms={:.3} cpu_scatter_ms={:.3} gpu_ms={}",
                    tier.name(),
                    kind.name(),
                    run,
                    stats.color_triangles,
                    stats.visible_triangles,
                    mesh,
                    fading,
                    stats.impostor,
                    stats.culled,
                    stats.per_lod,
                    sample.cpu_cull_ms,
                    sample.cpu_scatter_ms,
                    gpu_text
                );
            }
        }
    }
    if flag("FOREST_HORIZON_PHASES") {
        for &tier in &tiers {
            for &kind in &paths {
                let poses = path_samples(&forest.source.map, kind);
                let mut field = open_field(&forest, tier).unwrap_or_else(|err| fail(err));
                let frames = sample_frame_phases(&mut field, &poses, 8000.0);
                print_phases(tier, kind, &frames);
            }
        }
    }
    if let Some(path) = png_path() {
        debug_png(&forest, rig.as_mut(), &path);
    }
}
