// SPDX-License-Identifier: MPL-2.0
//! KI-WD-007 (ADR-10738, cites ADR-7964): "the prepared configuration must match the first
//! frame". `prepare_terrain` prepared one color format, and the configured draw's grass (and
//! impostor) sets held one format: a frame that drew the terrain into a second target (a
//! render-to-texture camera without post, a registered warm target) compiled the grass there,
//! and again on every switch back. `prepare_terrain_formats` prepares each format a frame draws
//! into and the draw keeps every format's sets. Its own test binary: the pipeline counter is per
//! process. Lavapipe is enough.

use std::sync::Mutex;
use std::time::Duration;

use regia_render::pipeline_cache::pipelines_created;
use regia_render::{PipelineWarmQueue, RenderDevice, WarmTier};
use regia_terrain::{
    CdlodConfig, GrassLayer, GrassMask, GrassMaskInputs, GrassSet, TerrainLayers, TerrainMap,
    TerrainPreparation, TerrainSharedDraw, prepare_terrain, prepare_terrain_formats,
};

/// The pipeline counter is per process: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// The HDR target the frame draws into, and a registered render-to-texture target without post.
const FORMATS: [wgpu::TextureFormat; 2] = [
    wgpu::TextureFormat::Rgba16Float,
    wgpu::TextureFormat::Rgba8UnormSrgb,
];

fn layers() -> TerrainLayers {
    TerrainLayers::from_ron(
        r#"TerrainLayers(version: 1, wetness_default: 0.0, layers: [
            LayerDesc(name: "ground", albedo: (0.30, 0.26, 0.20), roughness: 0.92, tiling: 2.0,
                slope_min: 0.0, slope_max: 1.6, altitude_min: -1000.0, altitude_max: 5000.0,
                blend_sharpness: 0.15, triplanar: false),
        ])"#,
    )
    .unwrap_or_else(|err| panic!("layers: {err}"))
}

/// A configured terrain: a small map with a grass field bound (the configuration the warm job's
/// generic sets do not cover).
fn configured(device: &RenderDevice) -> Result<TerrainSharedDraw, String> {
    let n = 33;
    let heights = (0..n * n).map(|i| 0.25 * ((i % n) as f32 * 0.3).sin()).collect();
    let map = TerrainMap::from_heights(n, n, heights, 64.0, 4.0, -1.0).map_err(|e| e.to_string())?;
    let layers = layers();
    let mut draw = TerrainSharedDraw::new(device, map.clone(), &layers, CdlodConfig::default(), 2)
        .map_err(|e| e.to_string())?;
    let set = GrassSet::summer();
    let mask = GrassMask::build(
        &set,
        &GrassMaskInputs {
            layers: Some(&layers),
            texel_m: 1.0,
            ..GrassMaskInputs::new(&map)
        },
    )
    .map_err(|e| format!("mask: {e}"))?;
    let grass =
        GrassLayer::new(&device.device, &device.queue, set, mask).map_err(|e| format!("grass: {e}"))?;
    draw.set_grass(Some(grass));
    Ok(draw)
}

/// Prepares on a fresh device and queue, then counts the pipelines the first frames' format
/// switches create: the second target, back to the HDR target, the second target again.
fn switches_after(prepare: impl FnOnce(&PipelineWarmQueue) -> TerrainPreparation) -> u64 {
    let device = RenderDevice::headless().expect("lavapipe device");
    let queue = PipelineWarmQueue::new(1);
    queue.set_engine_jobs(false);
    let prepared = prepare(&queue);
    queue.start(&device);
    assert!(queue.wait_tier(WarmTier::Map, Duration::from_secs(600)));
    let mut terrain = prepared.take().expect("finished").expect("prepared terrain");
    let before = pipelines_created();
    // The draw's own per-format step (what a frame's `prepare` runs for its target format).
    for format in [FORMATS[1], FORMATS[0], FORMATS[1]] {
        terrain.prewarm(format);
    }
    let created = pipelines_created() - before;
    queue.shutdown();
    created
}

/// KI-WD-007: a terrain prepared for both formats a frame draws into compiles nothing when the
/// frames switch between them. The control (the v0.7 one-format prepare) compiles on the first
/// switch and again on the way back.
#[test]
fn terrain_prep_driver_compiles_the_prepared_config() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let prepared = switches_after(|queue| prepare_terrain_formats(queue, &FORMATS, configured));
    let control = switches_after(|queue| prepare_terrain(queue, FORMATS[0], configured));
    println!(
        "pipelines created by the format switches: prepared for both {prepared}, one-format prepare {control}"
    );
    assert!(
        control > 0,
        "the control must compile (else this test proves nothing)"
    );
    assert_eq!(
        prepared, 0,
        "the prepared configuration compiled on a format switch"
    );
}

/// An empty format list is a finished, failed preparation, never a hang.
#[test]
fn preparing_no_format_fails() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("lavapipe device");
    let queue = PipelineWarmQueue::new(1);
    queue.set_engine_jobs(false);
    let prepared = prepare_terrain_formats(&queue, &[], configured);
    queue.start(&device);
    assert!(queue.wait_tier(WarmTier::Map, Duration::from_secs(600)));
    assert!(prepared.is_finished());
    assert!(!prepared.is_ready());
    let err = prepared.take().expect("finished").err().expect("an error");
    assert!(err.contains("no color format"), "{err}");
    queue.shutdown();
}
