// SPDX-License-Identifier: MPL-2.0
//! A headless extract publishes the load-time policy before any view renders.

use regia_app::prelude::*;
use regia_render::{
    ExtractedFrame, RenderPlugin, RenderProfilePreset, RenderSettings, RuntimeRenderer, TextureStreaming,
    resident_cap,
};

#[test]
fn extract_publishes_streaming_policy_without_a_view_or_device() {
    let mut app = App::new();
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    let policy = TextureStreaming {
        eager: false,
        budget_mib: 73,
        max_px: 128,
        ..settings.profile.texture_streaming
    };
    settings.profile.texture_streaming = policy;
    app.add_plugins((MinimalPlugins, RenderPlugin { headless: true }))
        .insert_resource(settings);
    app.finish_plugins();

    let wide = TextureStreaming {
        max_px: u32::MAX,
        ..policy
    };
    let counters = regia_render::frame_path_counters_all_threads();
    for requested in [policy, TextureStreaming::OFF, wide, TextureStreaming::DESKTOP_LOW] {
        app.world_mut()
            .resource_mut::<RenderSettings>()
            .profile
            .texture_streaming = requested;
        app.world_mut().run_schedule(Render);
        let extracted = app.world().resource::<ExtractedFrame>();
        let renderer = &app.world().resource::<RuntimeRenderer>().0;
        assert!(extracted.views.is_empty());
        assert_eq!(renderer.frame_index(), 0);
        assert_eq!(extracted.quality.texture_streaming, requested);
        assert_eq!(renderer.texture_budget_bytes(), requested.resident_budget_bytes());
        assert_eq!(renderer.texture_memory().streaming, requested.enabled);
        assert_eq!(resident_cap(), requested.max_px);
        assert_eq!(regia_render::frame_path_counters_all_threads(), counters);
    }
}
