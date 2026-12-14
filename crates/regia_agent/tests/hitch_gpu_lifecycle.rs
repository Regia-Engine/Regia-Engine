// SPDX-License-Identifier: MPL-2.0
//! An active hitch capture retains its GPU timing request across renderer replacement.
//! The replacement models a game-frame warm returning a renderer without the stand-in's timer.

use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_render::{FrameRenderer, RenderDevice, RuntimeRenderer};
use serde_json::json;

fn set_timing(app: &mut App, enabled: bool) {
    app.world_mut()
        .resource_scope(|world, mut renderer: Mut<RuntimeRenderer>| {
            renderer
                .0
                .set_gpu_timing(world.resource::<RenderDevice>(), enabled);
        });
}

#[test]
fn a_capture_reasserts_gpu_timing_after_replacement_and_restores_the_original_setting() {
    for initially_on in [false, true] {
        let project = regia_test_utils::TempDir::new("hitch-gpu-lifecycle");
        let device = RenderDevice::shared_headless().expect("headless timestamp adapter");
        // Apple GPUs run no frame timer (ADR-10943): `set_gpu_timing(true)` leaves timing off
        // there. Every other backend must time, so the lifecycle below is checked in full.
        let timed = device.capabilities.timestamp_mode.is_timed();
        if !timed {
            assert_eq!(
                device.capabilities.backend,
                wgpu::Backend::Metal,
                "timestamp coverage requires a capable adapter"
            );
            eprintln!(
                "SKIPPED, NOT CHECKED: {} ({:?}) runs no frame timer (ADR-10943); the request \
                 lifecycle is not checked here, only that the capture finishes and leaves timing \
                 off. Run this test on a timestamp adapter (lavapipe, a desktop card).",
                device.capabilities.adapter_name, device.capabilities.backend
            );
        }
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(AgentSettings {
                project_dir: Some(project.path().to_path_buf()),
            })
            .insert_resource(device)
            .insert_resource(RuntimeRenderer::default())
            .add_plugins(AgentPlugin);
        regia_app::enable_fixed_step(&mut app, 60.0);
        app.finish_plugins();
        app.update();
        set_timing(&mut app, initially_on);
        let LocalReply::Pending(reply) = call_local(
            app.world_mut(),
            "play.hitch_report",
            json!({ "seconds": 0.25, "warmup_s": 0.0 }),
            Some("gpu-lifecycle-test"),
        ) else {
            panic!("capture did not start");
        };
        assert_eq!(
            app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
            timed
        );

        app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        assert!(!app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled());
        app.update();
        assert_eq!(
            app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
            timed,
            "the active capture lost its request after renderer replacement"
        );
        let mut finished = false;
        for _ in 0..32 {
            app.update();
            if let Ok(response) = reply.try_recv() {
                assert!(response.error.is_none(), "{:?}", response.error);
                finished = true;
                break;
            }
        }
        assert!(finished, "capture did not finish within fixed steps");
        assert_eq!(
            app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
            initially_on && timed
        );
    }
}
