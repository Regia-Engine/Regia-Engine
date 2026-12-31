// SPDX-License-Identifier: MPL-2.0
//! A frame with a second directional light must reach the renderer on the warm paths.
//! `sync_view_tables`, `FrameRenderer::warm_extracted` and the late-target warm
//! (`FrameRenderer::warm_target_keys`) upload `ExtractedFrame::lights_views` before any draw, so the prepared forward set is the one a live frame of the same scene
//! selects (ADR-16432). One test in its own binary.

use regia_render::pipeline_warm::{WarmTargetKey, canonical_frame};
use regia_render::{
    DirectionalLightUniform, ForwardExtras, FrameRenderer, RenderDevice, ViewTables, sync_view_tables,
};

fn scene_with_a_second_directional() -> regia_render::ExtractedFrame {
    let mut frame = canonical_frame();
    frame
        .lights_views
        .extra_directional
        .push(DirectionalLightUniform::new(
            [0.2, -1.0, 0.3],
            [1.0, 0.9, 0.8],
            20_000.0,
        ));
    frame
}

#[test]
fn warm_paths_prepare_the_live_frames_extra_light_set() {
    let frame = scene_with_a_second_directional();
    let expected = frame.lights_views.uniform();
    assert!(
        expected.view_mode[1] >= 1.0,
        "the scene carries one extra directional light"
    );

    let mut live = FrameRenderer::new();
    live.set_lights_views(&frame.lights_views);
    let live_rows = live.lights_views_uniform();
    assert_eq!(
        live_rows, expected,
        "set_lights_views packs the frame's extra lights"
    );

    let mut synced = FrameRenderer::new();
    sync_view_tables(&mut synced, &frame, ViewTables::default());
    assert_eq!(
        synced.lights_views_uniform(),
        live_rows,
        "sync_view_tables uploads the frame's extra lights, the same rows a live frame uploads"
    );

    let device = RenderDevice::headless().expect("headless device");
    let mut warmed = FrameRenderer::new();
    warmed
        .warm_extracted(&device, &frame, wgpu::TextureFormat::Rgba8Unorm, true)
        .expect("warm the frame");
    assert_eq!(
        warmed.lights_views_uniform(),
        live_rows,
        "warm_extracted uploads the frame's extra lights before it draws"
    );

    let scene = frame.frame_scene(0, 64, 64);
    live.render_offscreen(&device, &scene).expect("live frame");
    let live_used = live.forward_variants_report().used;
    let warm_used = warmed.forward_variants_report().used;
    assert!(
        live_used.contains(ForwardExtras::EXTRA_LIGHTS),
        "the live frame selects the extra-light forward set: {live_used:?}"
    );
    assert!(
        warm_used.contains(ForwardExtras::EXTRA_LIGHTS),
        "the warm prepares the extra-light forward set the live frame uses: warm {warm_used:?}, live {live_used:?}"
    );

    let mut late = FrameRenderer::new();
    let key = WarmTargetKey {
        format: wgpu::TextureFormat::Rgba16Float,
        samples: 1,
    };
    assert_eq!(
        late.warm_target_keys(&device, &frame, &[key])
            .expect("warm the late target"),
        1
    );
    assert_eq!(
        late.lights_views_uniform(),
        live_rows,
        "warm_target_keys uploads the frame's extra lights before it draws"
    );
    let late_used = late.forward_variants_report().used;
    assert!(
        late_used.contains(ForwardExtras::EXTRA_LIGHTS),
        "the late-target warm prepares the extra-light forward set: late {late_used:?}, live {live_used:?}"
    );
}
