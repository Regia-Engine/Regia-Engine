// SPDX-License-Identifier: MPL-2.0
//! First-use material residency at frame zero, before the first real view draws.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{
    ExtractedFrame, LabMaterial, LabTexture, RenderDevice, RenderPlugin, RenderProfilePreset, RenderSettings,
    RuntimeRenderer, TextureStreaming, frame_path_counters_all_threads, pipeline_warm::canonical_frame,
};

#[test]
fn material_prewarm_uses_the_published_eager_flag_and_edge_at_frame_zero() {
    let device = RenderDevice::headless().expect("headless GPU");
    let mut app = App::new();
    let settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    app.add_plugins((MinimalPlugins, RenderPlugin { headless: true }))
        .insert_resource(settings)
        .insert_resource(device.clone());
    app.finish_plugins();
    app.world_mut()
        .resource_mut::<RuntimeRenderer>()
        .0
        .set_vram_scaled_budgets(false);
    let mut quad = canonical_frame();
    quad.meshes[0].material = Arc::new(LabMaterial {
        albedo: Some(LabTexture {
            width: 128,
            height: 128,
            rgba: vec![80; 128 * 128 * 4],
        }),
        ..Default::default()
    });
    let mut scene = quad.frame_scene(0, 32, 32);
    let mesh = &mut scene.meshes[0];
    let mut policy = TextureStreaming {
        initial_max_px: 16,
        max_px: 64,
        ..TextureStreaming::DESKTOP_HIGH
    };
    // An unbudgeted first use keeps eager enabled even on a memory-limited integrated adapter.
    for (key, eager, budget_mib, expected_edge) in [(1, true, 0, 64), (2, false, 73, 16)] {
        policy.eager = eager;
        policy.budget_mib = budget_mib;
        app.world_mut()
            .resource_mut::<RenderSettings>()
            .profile
            .texture_streaming = policy;
        let counters = frame_path_counters_all_threads();
        app.world_mut().run_schedule(Render);
        assert_eq!(
            frame_path_counters_all_threads(),
            counters,
            "publishing did GPU work"
        );
        mesh.material_key = key;
        let mut runtime = app.world_mut().resource_mut::<RuntimeRenderer>();
        runtime
            .0
            .prewarm(&device, std::slice::from_ref(mesh), 1)
            .expect("prewarm quad");
        let report = runtime.0.texture_memory();
        assert_eq!(report.frame, 0);
        assert_eq!(report.budget_bytes, policy.resident_budget_bytes());
        let entry = report
            .textures
            .iter()
            .find(|t| t.material_key == key && t.slot == "base_color")
            .expect("quad albedo");
        assert!(entry.streamed, "first use bypassed streaming");
        assert_eq!(
            (entry.resident_width, entry.resident_height),
            (expected_edge, expected_edge)
        );
    }
    scene.quality.texture_streaming = app.world().resource::<ExtractedFrame>().quality.texture_streaming;
    let mut runtime = app.world_mut().resource_mut::<RuntimeRenderer>();
    let budget = runtime.0.texture_budget_bytes();
    runtime.0.render_offscreen(&device, &scene).expect("first draw");
    assert_eq!(runtime.0.frame_index(), 1);
    assert_eq!(runtime.0.texture_budget_bytes(), budget);
}
