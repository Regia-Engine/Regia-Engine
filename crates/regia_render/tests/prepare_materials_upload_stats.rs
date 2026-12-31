// SPDX-License-Identifier: MPL-2.0
//! Material preparation before the first draw ([`FrameRenderer::prepare_materials`]) and the
//! renderer's cumulative upload counters ([`FrameRenderer::upload_stats`]).
//!
//! A prepared material's first frame builds no texture stream and uploads no material bytes;
//! a new texture material's first draw raises the texture byte counter by what it wrote.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use regia_render::{
    FrameRenderer, LabMaterial, LabTexture, RenderDevice, TextureStreaming, pipeline_warm::canonical_frame,
    shading_model::material_key,
};

/// One GPU test at a time: lavapipe is shared, and the span counter is per thread.
static SERIAL_GPU: Mutex<()> = Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// Counts spans named `name` created while it is the thread's subscriber.
struct SpanCounter {
    name: &'static str,
    hits: Arc<AtomicUsize>,
    next: AtomicUsize,
}

impl tracing::Subscriber for SpanCounter {
    fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
        // Ask per call: another dispatcher in this process must not cache a "never".
        tracing::subscriber::Interest::sometimes()
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_span() && metadata.name() == self.name
    }

    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        if attrs.metadata().name() == self.name {
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
        tracing::span::Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed) as u64 + 1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, _: &tracing::Event<'_>) {}

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// Runs `body` and returns how many `name` spans it created on this thread.
fn count_spans(name: &'static str, body: impl FnOnce()) -> usize {
    // A second live dispatcher keeps callsite interest from being cached for one subscriber.
    let _union = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = SpanCounter {
        name,
        hits: hits.clone(),
        next: AtomicUsize::new(0),
    };
    tracing::subscriber::with_default(counter, body);
    hits.load(Ordering::Relaxed)
}

/// A material with a `edge` × `edge` RGBA8 base color map.
fn textured(edge: u32, value: u8) -> Arc<LabMaterial> {
    Arc::new(LabMaterial {
        albedo: Some(LabTexture {
            width: edge,
            height: edge,
            rgba: vec![value; (edge * edge * 4) as usize],
        }),
        ..Default::default()
    })
}

/// Streaming on, with low first-use and resident caps so the stream has levels to hold back.
fn streaming() -> TextureStreaming {
    TextureStreaming {
        initial_max_px: 16,
        max_px: 64,
        ..TextureStreaming::DESKTOP_HIGH
    }
}

/// Renders the canonical quad drawn with `material` under `policy` and returns how many
/// `material_stream_new` spans that frame created.
fn first_frame_streams(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    material: &Arc<LabMaterial>,
    policy: TextureStreaming,
) -> usize {
    let mut frame = canonical_frame();
    frame.meshes[0].material = material.clone();
    let mut scene = frame.frame_scene(0, 32, 32);
    scene.quality.texture_streaming = policy;
    assert_eq!(scene.meshes[0].material_key, material_key(material));
    count_spans("material_stream_new", || {
        renderer.render_offscreen(device, &scene).expect("first frame");
    })
}

#[test]
fn prepared_material_first_frame_builds_no_stream_and_uploads_no_material_bytes() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let policy = streaming();

    // Unprepared: the first frame drawing the material builds its stream.
    let mut cold = FrameRenderer::new();
    cold.set_vram_scaled_budgets(false);
    cold.publish_texture_streaming_policy(Some(&device), policy);
    let material = textured(128, 80);
    let before = cold.upload_stats();
    assert!(
        first_frame_streams(&mut cold, &device, &material, policy) >= 1,
        "the unprepared first draw built no stream"
    );
    let cold_delta = cold.upload_stats().since(&before);
    assert_eq!(cold_delta.material_uploads, 1);
    assert!(cold_delta.material_bytes > 0, "{cold_delta:?}");

    // Prepared: the stream, textures and bind group exist before the first frame.
    let mut warm = FrameRenderer::new();
    warm.set_vram_scaled_budgets(false);
    warm.publish_texture_streaming_policy(Some(&device), policy);
    let material = textured(128, 90);
    let key = material_key(&material);
    let prepared = count_spans("material_stream_new", || {
        warm.prepare_materials(&device, std::slice::from_ref(&material))
            .expect("prepare");
    });
    assert_eq!(prepared, 1, "prepare built no stream");
    assert_eq!(warm.frame_index(), 0, "prepare ran a frame");
    let report = warm.texture_memory();
    let entry = report
        .textures
        .iter()
        .find(|t| t.material_key == key && t.slot == "base_color")
        .expect("prepared albedo");
    assert!(entry.streamed, "prepare bypassed streaming");
    let prepared_stats = warm.upload_stats();
    assert_eq!(prepared_stats.material_uploads, 1);
    assert!(prepared_stats.material_bytes > 0, "{prepared_stats:?}");

    let before = warm.upload_stats();
    assert_eq!(
        first_frame_streams(&mut warm, &device, &material, policy),
        0,
        "the prepared material built a stream on its first frame"
    );
    let delta = warm.upload_stats().since(&before);
    assert_eq!(delta.material_uploads, 0, "{delta:?}");
    assert_eq!(delta.material_bytes, 0, "{delta:?}");
    assert_eq!(warm.cache_stats().material_uploads, 1);
}

#[test]
fn a_new_one_mib_texture_material_raises_texture_bytes_by_its_upload() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut renderer = FrameRenderer::new();
    renderer.set_vram_scaled_budgets(false);
    let policy = TextureStreaming::OFF;
    // A first frame without the texture: the renderer's own start-up work is not the material's.
    first_frame_streams(&mut renderer, &device, &Arc::new(LabMaterial::default()), policy);

    let material = textured(512, 120);
    assert_eq!(material.albedo.as_ref().map(|t| t.rgba.len()), Some(1 << 20));
    let before = renderer.upload_stats();
    first_frame_streams(&mut renderer, &device, &material, policy);
    let delta = renderer.upload_stats().since(&before);

    let key = material_key(&material);
    let resident: u64 = renderer
        .texture_memory()
        .textures
        .iter()
        .filter(|t| t.material_key == key)
        .map(|t| t.gpu_bytes)
        .sum();
    assert!(delta.texture_bytes >= 1 << 20, "{delta:?}");
    assert_eq!(delta.texture_bytes, resident, "{delta:?}");
    assert_eq!(delta.material_uploads, 1, "{delta:?}");
    assert!(delta.material_bytes >= delta.texture_bytes, "{delta:?}");
    assert!(delta.texture_upload_cpu_ns > 0, "{delta:?}");
    assert!(delta.material_upload_cpu_ns > 0, "{delta:?}");
    // Reading the counters is a copy: no frame ran, nothing moved.
    assert_eq!(renderer.upload_stats(), renderer.upload_stats());
}
