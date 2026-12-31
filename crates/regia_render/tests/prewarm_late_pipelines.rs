// SPDX-License-Identifier: MPL-2.0
//! After `FrameRenderer::prewarm_passes`, drawing the same frame creates no render pipeline.
//! The scene is a lit quad plus a blended twin and a transmissive twin, with a second
//! directional light, so the warm includes the forward blend variants and the extra-light set
//! (ADR-16432). Twenty serial runs, each on a new renderer. Terrain water shaders are not part
//! of this crate; this is the engine's forward-blend and transmission content.

use std::sync::Arc;

use regia_render::pipeline_cache::pipelines_created;
use regia_render::pipeline_warm::canonical_frame;
use regia_render::{
    ALPHA_BLEND, ALPHA_PREMULTIPLIED, CreateRecord, DirectionalLightUniform, FramePathKind, FrameRenderer,
    RenderDevice, create_buffer, create_seq, recent_creates,
};

const RUNS: usize = 20;
const FRAMES_AFTER_WARM: usize = 8;

fn blend_and_transmit_frame() -> regia_render::ExtractedFrame {
    let mut frame = canonical_frame();
    frame
        .lights_views
        .extra_directional
        .push(DirectionalLightUniform::new(
            [0.2, -1.0, 0.3],
            [1.0, 0.9, 0.8],
            20_000.0,
        ));
    let mut blended = frame.meshes[0].material.as_ref().clone();
    blended.alpha_mode = ALPHA_BLEND;
    frame.meshes[0].material = Arc::new(blended);
    let mut glass = frame.meshes[0].clone();
    let mut transmit = glass.material.as_ref().clone();
    transmit.alpha_mode = ALPHA_PREMULTIPLIED;
    transmit.transmission = 0.4;
    glass.material = Arc::new(transmit);
    frame.meshes.push(glass);
    frame
}

fn pipeline_labels_since(seq: u64) -> Vec<String> {
    let mut ring = create_buffer();
    let n = recent_creates(seq, &mut ring);
    ring[..n]
        .iter()
        .filter(|record| record.kind == FramePathKind::Pipeline)
        .map(CreateRecord::label)
        .map(str::to_owned)
        .collect()
}

#[test]
fn prewarm_passes_then_eight_frames_create_no_pipeline() {
    let device = RenderDevice::headless().expect("headless device");
    let frame = blend_and_transmit_frame();
    let scene = frame.frame_scene(0, 64, 64);
    let mut late = 0usize;
    for run in 1..=RUNS {
        let mut renderer = FrameRenderer::new();
        renderer
            .prewarm_passes(&device, &frame, wgpu::TextureFormat::Rgba8Unorm, true)
            .expect("prewarm");
        let before = pipelines_created();
        let seq = create_seq();
        for _ in 0..FRAMES_AFTER_WARM {
            renderer
                .render_offscreen(&device, &scene)
                .expect("frame after warm");
        }
        let created = pipelines_created().saturating_sub(before);
        let labels = pipeline_labels_since(seq);
        println!("run {run}/{RUNS}: pipeline creates after warm {created}, labels {labels:?}");
        assert!(
            labels.iter().all(|label| !label.is_empty()),
            "a pipeline created after warm-up has an empty label: {labels:?}"
        );
        assert_eq!(
            created, 0,
            "run {run}: drawing the warmed frame created {created} pipelines: {labels:?}"
        );
        // `created` is 0 here. Counted so the log line and a future failure share one number.
        late += usize::try_from(created).unwrap_or(usize::MAX);
    }
    println!("late/{RUNS} = {late}");
}
