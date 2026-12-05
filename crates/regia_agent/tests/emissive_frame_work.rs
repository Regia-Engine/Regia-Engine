// SPDX-License-Identifier: MPL-2.0
//! Nonzero emissive frame-thread work survives the stats snapshot and agent dispatcher.
//! The complete control does real fit/trace/gather work; a cached second draw adds none.

use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_render::{FrameQuality, FrameRenderer, RenderDevice, RuntimeRenderer};
use serde_json::json;

#[test]
fn the_dispatcher_exposes_the_renderers_nonzero_frame_thread_work() {
    let project = regia_test_utils::TempDir::new("emissive-frame-work");
    let device = RenderDevice::shared_headless().expect("headless GPU");
    let mut scene = regia_test_utils::scenes::primitives_row_scene();
    scene.width = 64;
    scene.height = 64;
    for material in &mut scene.materials {
        material.emissive = [1.0, 0.6, 0.3];
        material.emissive_intensity = 2000.0;
    }
    let mut quality = FrameQuality::LAB;
    quality.emissive_lights = 64;
    let frame = scene.as_frame_scene_with_quality(quality);
    let mut renderer = FrameRenderer::new();
    renderer
        .render_offscreen(&device, &frame)
        .expect("complete control");
    let first = renderer.emissive_fit_stats();
    assert!(first.frame_thread_fits > 0, "{first:?}");
    assert!(first.frame_thread_probes > 0, "{first:?}");
    assert!(first.frame_thread_gathered > 0, "{first:?}");
    renderer
        .render_offscreen(&device, &frame)
        .expect("cached control");
    let cached = renderer.emissive_fit_stats().since(&first);
    assert_eq!(
        (
            cached.frame_thread_fits,
            cached.frame_thread_probes,
            cached.frame_thread_gathered
        ),
        (0, 0, 0)
    );

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(AgentSettings {
            project_dir: Some(project.path().to_path_buf()),
        })
        .add_plugins(AgentPlugin);
    app.finish_plugins();
    app.insert_resource(RuntimeRenderer(renderer));
    let LocalReply::Done(Ok(report)) = call_local(
        app.world_mut(),
        "render.emissive_lights",
        json!({}),
        Some("emissive-work-test"),
    ) else {
        panic!("render.emissive_lights did not answer");
    };
    for (field, count) in [
        ("frame_thread_fits", first.frame_thread_fits),
        ("frame_thread_probes", first.frame_thread_probes),
        ("frame_thread_gathered", first.frame_thread_gathered),
    ] {
        assert_eq!(report["fit_cache"][field], json!(count), "{field}: {report}");
    }
}
