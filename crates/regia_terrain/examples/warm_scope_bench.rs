// SPDX-License-Identifier: MPL-2.0
//! ADR-11035: wall time and pipelines created by the old and the new
//! warm calls, one case per process so a case meets the pipeline cache exactly as a launch does.
//!
//! ```text
//! cargo run --release -p regia_terrain --example warm_scope_bench -- <case> [--width W --height H]
//! ```
//!
//! Cases (old API, new API): `scene-full`, `scene-active` (`warm_extracted_scoped` at the window
//! size, then the first window-size frame); `graph-all`, `graph-blend` (one material graph for the
//! HDR target); `cullnone-full`, `cullnone-narrow` (`prewarm_double_sided`,
//! `prewarm_instanced_cull_none`); `terrain-new`, `terrain-runtime` (`TerrainSharedDraw::new` /
//! `new_runtime` with holes). The persistent pipeline cache is the one `REGIA_PIPELINE_CACHE_DIR`
//! names (an empty directory = a cold first launch, the same directory again = a warm start);
//! `REGIA_GPU_INDEX` / `REGIA_GPU_NAME` pick the adapter (DX12 or Vulkan on Windows). Prints one
//! JSON line: `{ case, backend, adapter, ms, first_frame_ms, total_ms, pipelines, pipeline_cache,
//! driver_skipped }`, where `pipelines` counts every pipeline created in the process during the
//! measured step and `pipeline_cache` says whether a persistent cache backed the device.

use std::time::Instant;

use regia_render::{FrameRenderer, GlassPipelineTarget, GraphCode, GraphTarget, RenderDevice, SurfaceGraph};
use regia_terrain::{CdlodConfig, HoleEllipse, HolesMask, TerrainLayers, TerrainMap, TerrainSharedDraw};

fn layers() -> Result<TerrainLayers, String> {
    TerrainLayers::from_ron(
        r#"TerrainLayers(version: 1, wetness_default: 0.0, layers: [
            LayerDesc(name: "ground", albedo: (0.30, 0.28, 0.22), roughness: 0.9, tiling: 4.0,
                slope_min: 0.0, slope_max: 1.6, altitude_min: -1000.0, altitude_max: 5000.0,
                blend_sharpness: 0.15, triplanar: false),
        ])"#,
    )
    .map_err(|e| e.to_string())
}

fn map() -> Result<TerrainMap, String> {
    let n = 257;
    let heights = regia_terrain::synthetic_mountains(n, 2048.0, 220.0, 7);
    TerrainMap::from_heights(n, n, heights, 2048.0, 1.0, 0.0).map_err(|e| e.to_string())
}

fn holes() -> Result<HolesMask, String> {
    HolesMask::new(vec![HoleEllipse {
        center: [1024.0, 1024.0],
        radius: [40.0, 24.0],
        rotation_radians: 0.3,
    }])
    .map_err(|e| e.to_string())
}

/// A sky-sprite-like graph: a flat emissive surface.
fn sky_graph() -> SurfaceGraph {
    SurfaceGraph::from_code(&GraphCode {
        surface: "fn material_surface(in: regia::pbr::surface::SurfaceInput) -> regia::pbr::surface::Surface {\n    \
                  return regia::pbr::surface::Surface(vec3<f32>(0.6, 0.7, 0.9), 1.0, 0.0, 1.0, in.world_normal, \
                  1.0, vec3<f32>(0.4), 0.0);\n}\n"
            .into(),
        vertex: None,
        uv1: false,
    })
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

/// The canonical frame's first window view at `size`, drawn once (base pipelines, not measured).
fn base_frame(renderer: &mut FrameRenderer, device: &RenderDevice) -> Result<(), String> {
    let frame = regia_render::pipeline_warm::canonical_frame();
    let views = frame.window_views();
    let Some((view, _)) = views.first() else {
        return Err("the canonical frame has no window view".into());
    };
    let scene = frame.frame_scene(*view, 64, 64);
    renderer
        .render_offscreen(device, &scene)
        .map(drop)
        .map_err(|e| e.to_string())
}

fn run(case: &str, size: (u32, u32)) -> Result<serde_json::Value, String> {
    let total = Instant::now();
    let device = RenderDevice::headless().map_err(|e| e.to_string())?;
    let info = device.adapter.get_info();
    // Warm workers exist (as in a game): what a narrower warm leaves out can build later.
    let queue = regia_render::PipelineWarmQueue::new(1);
    queue.start(&device);
    let created = regia_render::pipeline_cache::pipelines_created;
    let mut first_frame_ms = None;
    let (ms_step, pipelines) = match case {
        "scene-full" | "scene-active" => {
            let scope = if case == "scene-full" {
                regia_render::SceneWarmScope::Full
            } else {
                regia_render::SceneWarmScope::ActiveFrame
            };
            let frame = regia_render::pipeline_warm::canonical_frame();
            let mut renderer = FrameRenderer::new();
            let (start, before) = (Instant::now(), created());
            renderer
                .warm_extracted_scoped(
                    &device,
                    &frame,
                    (wgpu::TextureFormat::Rgba8UnormSrgb, true),
                    Some(size),
                    scope,
                )
                .map_err(|e| e.to_string())?;
            let step = (ms(start), created() - before);
            let views = frame.window_views();
            let (view, _) = views.first().ok_or("no window view")?;
            let scene = frame.frame_scene(*view, size.0, size.1);
            let first = Instant::now();
            renderer
                .render_offscreen(&device, &scene)
                .map_err(|e| e.to_string())?;
            first_frame_ms = Some(ms(first));
            step
        }
        "graph-all" | "graph-blend" => {
            let mut renderer = FrameRenderer::new();
            base_frame(&mut renderer, &device)?;
            let graph = sky_graph();
            let options = if case == "graph-all" {
                regia_render::GraphWarmOptions::ALL
            } else {
                regia_render::GraphWarmOptions {
                    passes: regia_render::GraphPassMask::ALPHA_BLEND,
                    background_rest: true,
                }
            };
            let (start, before) = (Instant::now(), created());
            renderer
                .prewarm_material_graphs_with(&device, &[&graph], &[GraphTarget::HDR], options)
                .map_err(|e| e.to_string())?;
            (ms(start), created() - before)
        }
        "cullnone-full" | "cullnone-narrow" => {
            let mut renderer = FrameRenderer::new();
            base_frame(&mut renderer, &device)?;
            let (start, before) = (Instant::now(), created());
            if case == "cullnone-full" {
                renderer
                    .prewarm_double_sided(&device, GlassPipelineTarget::HDR)
                    .map_err(|e| e.to_string())?;
            } else {
                renderer
                    .prewarm_instanced_cull_none(&device, GlassPipelineTarget::HDR)
                    .map_err(|e| e.to_string())?;
            }
            (ms(start), created() - before)
        }
        "terrain-new" | "terrain-runtime" => {
            let (map, layers, mask) = (map()?, layers()?, holes()?);
            let (start, before) = (Instant::now(), created());
            let mut draw = if case == "terrain-new" {
                TerrainSharedDraw::new(&device, map, &layers, CdlodConfig::default(), 0)
            } else {
                TerrainSharedDraw::new_runtime(&device, map, &layers, CdlodConfig::default(), 0)
            }
            .map_err(|e| e.to_string())?;
            draw.set_holes(Some(&mask));
            (ms(start), created() - before)
        }
        other => return Err(format!("unknown case {other}")),
    };
    device.wait_idle().map_err(|e| e.to_string())?;
    // Whether a persistent cache backs this device (none on DX12/Metal, or for a skipped driver):
    // without one, "warm" only measures the driver's own shader cache.
    let pipeline_cache = regia_render::pipeline_cache::installed().is_some();
    let driver_skipped = regia_render::pipeline_cache::driver_skipped();
    // A warm start reads what this run compiled.
    if let Some(Err(err)) = regia_render::pipeline_cache::save_installed() {
        eprintln!("warm_scope_bench: pipeline cache save failed: {err}");
    }
    queue.shutdown();
    Ok(serde_json::json!({
        "case": case,
        "backend": format!("{:?}", info.backend),
        "adapter": info.name,
        "ms": ms_step,
        "first_frame_ms": first_frame_ms,
        "total_ms": ms(total),
        "pipelines": pipelines,
        "pipeline_cache": pipeline_cache,
        "driver_skipped": driver_skipped,
    }))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(case) = args.first() else {
        eprintln!("usage: warm_scope_bench <case> [--width W --height H]");
        std::process::exit(2);
    };
    let arg = |name: &str, default: u32| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    match run(case, (arg("--width", 1280), arg("--height", 720))) {
        Ok(line) => println!("{line}"),
        Err(err) => {
            eprintln!("warm_scope_bench {case}: {err}");
            std::process::exit(1);
        }
    }
}
