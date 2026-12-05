// SPDX-License-Identifier: MPL-2.0
//! Regression through the real renderer, shared feedback sampler and telemetry histograms.
use super::*;

#[test]
fn render_once_then_update_only_ticks_aggregate_once() {
    let _serial = super::tests::SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = regia_render::RenderDevice::headless().expect("lavapipe adapter");
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    let scene = empty_scene();
    renderer
        .render_offscreen(&device, &scene)
        .expect("one offscreen render");
    assert!(renderer.cpu_timings().total_ms > 0.0, "a real CPU publication");
    assert_eq!(renderer.cpu_timings().frame_id, Some(renderer.frame_index()));
    assert_ne!(renderer.cpu_timings().sample_id, 0);
    if renderer.gpu_timings().frame_ms > 0.0 {
        assert_eq!(renderer.gpu_timings().frame_id, Some(renderer.frame_index()));
        assert_ne!(renderer.gpu_timings().sample_id, 0);
        assert_ne!(renderer.gpu_timings().sample_id, renderer.cpu_timings().sample_id);
    }
    let has_gpu_sample = renderer.gpu_timings().frame_ms > 0.0;
    if device.capabilities.timestamp_mode.is_timed() {
        assert!(has_gpu_sample, "a supported timed capture must publish GPU data");
    }
    let mut t = Telemetry::new(TelemetryOptions::default());
    t.observe_frame(110.0, 0.11, Some(&renderer), None);
    assert_eq!(t.cpu_hist.count(), 1);
    for tick in 2..=9 {
        t.observe_frame(110.0, f64::from(tick) * 0.11, Some(&renderer), None);
    }
    assert_eq!(
        t.cpu_hist.count(),
        1,
        "eight update-only ticks must not repeat the renderer's CPU sample"
    );
    assert_eq!(
        t.gpu_hist.count(),
        u32::from(has_gpu_sample),
        "a GPU publication counts once too"
    );
    assert_eq!(
        t.live().bound,
        FrameBound::Unknown,
        "a cached sample cannot imply CPU saturation"
    );
    assert_eq!(t.live().cpu_ms, 0.0);
    assert_eq!(t.live().gpu_ms, 0.0);
    assert_eq!(t.pass_frames, u64::from(has_gpu_sample));
    assert_eq!(t.draw_frames, 1);
    t.request_summary("reset_stale_window");
    t.observe_frame(110.0, 1.1, Some(&renderer), None);
    t.observe_frame(110.0, 1.21, Some(&renderer), None);
    assert_eq!(
        t.cpu_hist.count(),
        0,
        "summary reset does not renew cached timings"
    );
    assert_eq!(t.pass_frames, 0);
    let old_cpu_id = renderer.cpu_timings().sample_id;
    renderer
        .render_offscreen(&device, &scene)
        .expect("resumed render");
    assert!(renderer.cpu_timings().sample_id > old_cpu_id);
    t.observe_frame(110.0, 1.32, Some(&renderer), None);
    assert_eq!(
        t.cpu_hist.count(),
        1,
        "a resumed render contributes its new sample"
    );
    assert_eq!(
        t.live().timing.expect("timing").cpu_frame_id,
        Some(renderer.frame_index())
    );
}

fn empty_scene() -> regia_render::FrameScene<'static> {
    regia_render::FrameScene {
        width: 8,
        height: 8,
        eye: [0.0, 0.0, 2.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 10.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 1.0,
        double_sided: false,
        post: None,
        fog: Default::default(),
        directional: regia_render::DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: &[],
        quality: Default::default(),
        meshes: Vec::new(),
    }
}

#[test]
fn asynchronous_gpu_publication_retains_the_submitted_frame() {
    let _serial = super::tests::SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = regia_render::RenderDevice::headless().expect("lavapipe adapter");
    if !device.capabilities.timestamp_mode.is_timed() {
        eprintln!("GPU source-frame test unavailable: adapter lacks timestamp queries");
        return;
    }
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    let scene = empty_scene();
    for frame in 1..=3 {
        let target = renderer
            .begin_offscreen_live(&device, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("asynchronous frame");
        device
            .wait_idle()
            .expect("complete callbacks without a timing sleep");
        assert_eq!(renderer.cpu_timings().frame_id, Some(frame));
        if frame < 3 {
            assert_eq!(
                renderer.gpu_timings().frame_id,
                None,
                "two-render-frame latency remains intact"
            );
        }
        drop(target);
    }
    assert_eq!(
        renderer.gpu_timings().frame_id,
        Some(1),
        "readback at render 3 must still name render 1"
    );
    let mut sampler = FrameSampler::default();
    let first = sampler.sample_at(0.1, 100.0, Some(&renderer));
    let ids = first.timing.expect("timing identities");
    assert_eq!(ids.cpu_frame_id, Some(3));
    assert_eq!(ids.gpu_frame_id, Some(1));
    assert!(ids.cpu_fresh && ids.gpu_fresh);
    let next = sampler.sample_at(0.2, 100.0, Some(&renderer));
    assert_eq!(next.cpu_ms, 0.0);
    assert_eq!(next.gpu_ms, 0.0);
    assert!(!next.timing.expect("timing").gpu_fresh);
}

#[test]
fn telemetry_enables_async_gpu_timings_without_an_agent() {
    let _serial = super::tests::SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = regia_render::RenderDevice::headless().expect("adapter");
    let supported = device.capabilities.timestamp_mode.is_timed();
    let mut app = App::new();
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        Duration::from_millis(16),
    ));
    app.insert_resource(device.clone());
    app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
    app.add_plugins(TelemetryPlugin {
        options: TelemetryOptions {
            summary: false,
            ..Default::default()
        },
    });
    app.update();
    assert_eq!(
        app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
        supported
    );
    let scene = empty_scene();
    for _ in 0..5 {
        {
            let mut r = app.world_mut().resource_mut::<RuntimeRenderer>();
            let _target =
                r.0.begin_offscreen_live(&device, &scene, wgpu::TextureFormat::Rgba8Unorm)
                    .expect("live frame");
        }
        device.wait_idle().expect("complete submissions");
        app.update();
    }
    let t = app.world().resource::<Telemetry>();
    if supported {
        assert!(
            t.gpu_hist.count() > 0,
            "telemetry alone starts async readback: live={:?}, render frame={}, gpu={:?}",
            t.live,
            app.world().resource::<RuntimeRenderer>().0.frame_index(),
            app.world().resource::<RuntimeRenderer>().0.gpu_timings()
        );
        assert!(t.pass_frames > 0, "named passes aggregate without an agent");
    } else {
        assert_eq!(t.live.gpu_timing_reason, Some("timestamp_query_unsupported"));
        assert_eq!(t.gpu_hist.count(), 0);
    }
    // Opt-out does not start a timer, and must not stop a timer another consumer owns.
    app.world_mut().resource_mut::<Telemetry>().opts.gpu_timing = false;
    app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
    app.update();
    assert!(!app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled());
    if supported {
        app.world_mut()
            .resource_mut::<RuntimeRenderer>()
            .0
            .set_gpu_timing(&device, true);
        app.update();
        assert!(app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled());
    }
    app.world_mut().resource_mut::<Telemetry>().opts.gpu_timing = true;
    // A replacement renderer needs timing too (warm/reload/device lifecycle).
    app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
    app.update();
    assert_eq!(
        app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
        supported
    );
}

/// Real asynchronous queries must pair a hitch with its own render, not the delayed latest tick.
#[test]
fn telemetry_started_timer_fills_matching_hitch_gpu_fields() {
    let _serial = super::tests::SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut supported = false;
    let capture = super::tests::capture_held(|| {
        let device = regia_render::RenderDevice::headless().expect("adapter");
        supported = device.capabilities.timestamp_mode.is_timed();
        if !supported {
            eprintln!("hitch timestamp proof unavailable: timestamp_query_unsupported");
            return;
        }
        let mut app = App::new();
        app.insert_resource(device.clone());
        app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        app.insert_resource(Telemetry::new(TelemetryOptions {
            summary: false,
            ..Default::default()
        }));
        app.add_systems(Last, telemetry_gpu_timing);
        app.update();
        let scene = empty_scene();
        let mut t = Telemetry::new(TelemetryOptions {
            summary: false,
            ..Default::default()
        });
        let mut wall = 0.0;
        for frame in 1..=36 {
            let mut renderer = app.world_mut().resource_mut::<RuntimeRenderer>();
            let target = renderer
                .0
                .begin_offscreen_live(&device, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("async render");
            drop(target);
            device.wait_idle().expect("complete callbacks");
            let interval = if frame == 34 { 100.0 } else { 16.0 };
            wall += f64::from(interval) / 1000.0;
            t.observe_frame(interval, wall, Some(&renderer.0), None);
        }
        assert_eq!(t.counts.hitch_events, 1);
    });
    let records = capture.of(target::HITCH);
    // Unsupported adapters explicitly declined above; the activation test covers their reason.
    if !supported {
        return;
    }
    assert_eq!(records.len(), 1);
    let hitch = &records[0].data;
    assert_eq!(hitch["render_timing"]["cpu_frame_id"], 34);
    assert_eq!(hitch["gpu_frame_id"], 34);
    assert!(hitch["gpu_ms"].as_f64().is_some_and(|v| v > 0.0), "{hitch}");
    assert_eq!(hitch["gpu_timing_reason"], Value::Null);
    assert!(
        hitch["top_gpu_passes"].as_array().is_some_and(|p| !p.is_empty()),
        "{hitch}"
    );
}

#[test]
fn review_late_device_opt_out_and_external_timer_refresh_diagnostics() {
    let _serial = super::tests::SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    super::tests::capture_held(|| {
        let device = regia_render::RenderDevice::headless().expect("lavapipe adapter");
        let supported = device.capabilities.timestamp_mode.is_timed();
        let mut app = App::new();
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(16),
        ));
        app.insert_resource(RuntimeRenderer::default());
        app.add_plugins(TelemetryPlugin {
            options: TelemetryOptions {
                gpu_timing: false,
                summary: false,
                ..Default::default()
            },
        });
        app.update();
        app.update();
        assert_eq!(
            app.world().resource::<Telemetry>().live().gpu_timing_reason,
            Some("no_render_device")
        );
        app.insert_resource(device.clone());
        app.update();
        assert!(!app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled());
        let expected = if supported {
            "timing_disabled"
        } else {
            "timestamp_query_unsupported"
        };
        assert_eq!(
            app.world().resource::<Telemetry>().live().gpu_timing_reason,
            Some(expected)
        );
        if supported {
            app.world_mut()
                .resource_mut::<RuntimeRenderer>()
                .0
                .set_gpu_timing(&device, true);
            app.update();
            assert!(app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled());
            assert_eq!(
                app.world().resource::<Telemetry>().live().gpu_timing_reason,
                Some("sample_pending"),
                "an external timer overrides telemetry's opt-out diagnosis"
            );
        }
        app.world_mut().remove_resource::<RuntimeRenderer>();
        app.update();
        assert_eq!(
            app.world().resource::<Telemetry>().live().gpu_timing_reason,
            Some("no_renderer")
        );
        app.world_mut().resource_mut::<Telemetry>().opts.gpu_timing = true;
        app.insert_resource(RuntimeRenderer::default());
        app.update();
        assert_eq!(
            app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
            supported
        );
    });
}

/// Publication identity, rather than a positive duration, establishes that a sample exists.
#[test]
fn review_fresh_zero_gpu_duration_has_no_absence_reason() {
    let _serial = super::tests::SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    super::tests::capture_held(|| {
        let device = regia_render::RenderDevice::headless().expect("lavapipe adapter");
        if !device.capabilities.timestamp_mode.is_timed() {
            return;
        }
        let mut renderer = FrameRenderer::new();
        renderer.set_gpu_timing(&device, true);
        let mut t = Telemetry::new(TelemetryOptions {
            summary: false,
            ..Default::default()
        });
        // The renderer publishes a nonzero sample ID even when two resolved timestamps
        // coincide. FrameSampler marks that publication fresh independently of its duration.
        let sample = FrameSample {
            timing: Some(regia_framework::feedback::RenderTimingSample {
                cpu_frame_id: Some(1),
                gpu_frame_id: Some(1),
                cpu_fresh: true,
                gpu_fresh: true,
                ..Default::default()
            }),
            t_s: 0.016,
            frame_ms: 16.0,
            cpu_ms: 1.0,
            gpu_ms: 0.0,
            ..Default::default()
        };
        live_frame(
            &mut t,
            &sample,
            Some(&renderer),
            &regia_render::FrameWaits::default(),
            FrameInputs::default(),
        );
        assert_eq!(t.live().gpu_sample_ms, Some(0.0));
        assert_eq!(
            t.live().gpu_timing_reason,
            None,
            "a present GPU sample must not simultaneously be reported as sample_pending"
        );
    });
}
