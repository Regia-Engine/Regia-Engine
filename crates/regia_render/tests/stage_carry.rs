// SPDX-License-Identifier: MPL-2.0
//! Fifty stage changes on one GPU device (ADR-11184): every stage builds the render plugin and
//! renders a small map (meshes, textured materials) into its runtime renderer; the change drops
//! that world and keeps the device. The device is the same one throughout (one wgpu device in the
//! hub), and the live wgpu objects (buffers, textures, views, samplers, bind groups, pipelines)
//! after the last change are what they were after the tenth: nothing a stage made outlives it.
//!
//! `cargo test -p regia_render --test stage_carry` (lavapipe is enough).

use std::sync::Arc;

use regia_app::prelude::*;
use regia_app::stage::{StageHooks, change_stage, install};
use regia_asset::{AssetPlugin, AssetServerSettings};
use regia_platform::LifecycleEvent;
use regia_render::{
    CpuMaterial, CpuMesh, LiveGpuObjects, PipelineWarmQueue, RenderDevice, RenderPlugin, RuntimeRenderer,
};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

const CHANGES: u32 = 50;
/// The change whose live objects are the baseline (the first stages fill device-wide pipeline
/// caches that stay, by design, for the device's life).
const BASELINE: u32 = 10;
/// Live Rust heap slack for device pools and process-wide caches across forty measured changes.
const HEAP_SLACK_BYTES: i64 = 512 << 10;

/// `count` distinct meshes, each with its own textured material (`size`² albedo): what a stage's
/// level leaves in its runtime renderer.
fn map_frame(count: usize, size: u32, seed: usize) -> regia_render::ExtractedFrame {
    let mut frame = regia_render::pipeline_warm::canonical_frame();
    let template = frame.meshes[0].clone();
    frame.meshes.clear();
    for i in 0..count {
        let mut mesh = CpuMesh {
            vertices: template.mesh.vertices.clone(),
            indices: template.mesh.indices.clone(),
        };
        for v in &mut mesh.vertices {
            v.position[0] += (i % 8) as f32 * 0.1;
            v.position[2] += (i / 8) as f32 * 0.1 + seed as f32 * 0.01;
        }
        let mut material = CpuMaterial::default();
        let shade = ((i + seed) % 251) as u8;
        material.albedo = Some(regia_render::LabTexture {
            width: size,
            height: size,
            rgba: [shade, 128, 255 - shade, 255].repeat((size * size) as usize),
        });
        let mut extracted = template.clone();
        extracted.mesh = Arc::new(mesh);
        extracted.material = Arc::new(material);
        frame.meshes.push(extracted);
    }
    frame
}

fn stage_builder(dir: std::path::PathBuf) -> impl FnMut(&str, &mut App) {
    move |_name: &str, app: &mut App| {
        app.add_plugins(MinimalPlugins)
            .add_plugins(AssetPlugin {
                settings: AssetServerSettings {
                    project_root: dir.clone(),
                    platform: "linux".into(),
                    content_dir: None,
                },
            })
            .add_plugins(RenderPlugin { headless: true })
            .init_resource::<regia_platform::AppLifecycle>()
            .add_message::<LifecycleEvent>();
    }
}

/// Renders the stage's map into its runtime renderer (what a level's first frames do).
fn render_map(app: &mut App, seed: usize) {
    let device = app.world().resource::<RenderDevice>().clone();
    let frame = map_frame(16, 32, seed);
    let (view, _) = frame.window_views()[0];
    let scene = frame.frame_scene(view, 96, 54);
    app.world_mut()
        .resource_mut::<RuntimeRenderer>()
        .0
        .render_offscreen(&device, &scene)
        .expect("the map renders");
}

fn live(device: &RenderDevice) -> LiveGpuObjects {
    device.wait_idle().expect("the device goes idle");
    LiveGpuObjects::of(&device.instance).expect("a wgpu-core backend")
}

#[test]
fn fifty_stage_changes_keep_one_device_and_leak_no_gpu_object() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    };
    let dir = regia_test_utils::unique_temp_dir("stage-carry");
    let mut build = stage_builder(dir.clone());
    let mut app = App::new();
    install(&mut app, "menu", 0);
    app.insert_resource(device.clone());
    build("menu", &mut app);
    app.finish_plugins();
    app.world().resource::<PipelineWarmQueue>().set_engine_jobs(false);
    app.update();
    render_map(&mut app, 0);
    let mut baseline = None;
    let mut heap_baseline = None;
    for change in 1..=CHANGES {
        let next = if change.is_multiple_of(2) { "menu" } else { "match" };
        let report = change_stage(&mut app, next, &mut build, StageHooks::default());
        assert!(
            report.carried.iter().any(|n| n.ends_with("::RenderDevice")),
            "the device is carried: {:?}",
            report.carried
        );
        app.world().resource::<PipelineWarmQueue>().set_engine_jobs(false);
        assert_eq!(
            app.world().resource::<RenderDevice>().device_id(),
            device.device_id(),
            "change {change}: the same device"
        );
        app.update();
        render_map(&mut app, change as usize);
        app.update();
        let now = live(&device);
        let heap = alloc_counter::process_live_bytes();
        assert_eq!(now.devices, 1, "change {change}: one device, never a second");
        if change == BASELINE {
            baseline = Some(now);
            heap_baseline = Some(heap);
        }
        if change == CHANGES {
            let base = heap_baseline.expect("the baseline change was measured");
            eprintln!("live Rust heap: change {BASELINE} = {base}, change {change} = {heap}");
            assert!(
                heap <= base + HEAP_SLACK_BYTES,
                "live Rust heap grew by {} bytes across {} changes (slack {HEAP_SLACK_BYTES})",
                heap - base,
                CHANGES - BASELINE,
            );
        }
        if let Some(base) = baseline {
            assert!(
                now.total() <= base.total(),
                "change {change}: live GPU objects grew from {base:?} (change {BASELINE}) to {now:?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
