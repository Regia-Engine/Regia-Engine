// SPDX-License-Identifier: MPL-2.0
//! KI-RN-018 / ADR-14739 integration coverage for automatic mid-play frame-key deferral at the
//! `RuntimeRenderer` / owned `ExtractedFrame` boundary.
//!
//! All worker synchronization uses deterministic channels (`DeferredWarmHook`) — no sleeps.

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use regia_render::pipeline_warm::canonical_frame;
use regia_render::{
    DeferredFrameSettings, DeferredViewId, DeferredWarmPhase, FrameKeyDeferral, PipelineWarmQueue,
    RenderDevice, RuntimeRenderer,
};

const W: u32 = 160;
const H: u32 = 96;
const FMT_UNORM: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const FMT_SRGB: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// Upper safety bound on deterministic channel rendezvous so a broken test cannot hang a runner.
const CHAN_LIMIT: Duration = Duration::from_secs(120);

/// The shader epoch is process-wide: a test that advances it rejects every other test's in-flight
/// warm, so the tests in this file run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait_for_queue_idle(queue: &PipelineWarmQueue) {
    let (tx, rx) = mpsc::channel();
    queue.push(regia_render::WarmTier::Optional, "deferral barrier", move |_| {
        let _ = tx.send(());
        Ok(())
    });
    rx.recv_timeout(CHAN_LIMIT).expect("queue barrier timed out");
}

#[test]
fn first_target_draws_directly_before_deferral_activates() {
    let _serial = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let mut frame = canonical_frame();
    frame.quality.msaa_samples = 1;
    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    let view = DeferredViewId::Custom(1);

    let (_, effective) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame,
            0,
            FMT_UNORM,
            (W, H),
        )
        .expect("first view draw");
    device.wait_idle().expect("wait idle");

    let expected = DeferredFrameSettings::from_extracted(&frame, FMT_UNORM);
    assert_eq!(effective, expected);
    let status = deferral.view_status(view).expect("status recorded");
    assert_eq!(status.generation, 1);
    assert_eq!(status.applied, Some(expected));
    assert_eq!(status.requested, Some(expected));
    assert!(!status.pending);
    assert_eq!(status.last_error, None);

    queue.shutdown();
}

#[test]
fn a_to_b_to_c_discards_stale_b_and_applies_c_with_zero_frame_thread_creates() {
    let _serial = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    // Two workers so B can be held while C runs and finishes (and stale B finishes afterward).
    let queue = PipelineWarmQueue::new(2);
    queue.start(&device);

    let mut frame_a = canonical_frame();
    frame_a.quality.msaa_samples = 1;
    let settings_a = DeferredFrameSettings::from_extracted(&frame_a, FMT_UNORM);

    let mut frame_b = frame_a.clone();
    frame_b.quality.msaa_samples = 4;
    let settings_b = DeferredFrameSettings::from_extracted(&frame_b, FMT_UNORM);

    let mut frame_c = frame_a.clone();
    frame_c.quality.msaa_samples = 4;
    let settings_c = DeferredFrameSettings::from_extracted(&frame_c, FMT_SRGB);

    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    let view = DeferredViewId::Custom(10);

    // Seed A on the first draw (plus a second steady frame so A's caches are settled).
    for _ in 0..2 {
        let (_, eff) = deferral
            .render_view_offscreen(
                &device,
                Some(&queue),
                &mut runtime,
                view,
                &frame_a,
                0,
                FMT_UNORM,
                (W, H),
            )
            .expect("seed A");
        assert_eq!(eff, settings_a);
    }
    device.wait_idle().expect("wait idle");

    // Gate B at BeforeCompile so we can supersede it with C while B is in flight, then release B
    // after C completes to prove stale B is discarded and never overwrites C.
    let (b_entered_tx, b_entered_rx) = mpsc::channel();
    let (b_release_tx, b_release_rx) = mpsc::channel::<()>();
    let (c_done_tx, c_done_rx) = mpsc::channel();
    let b_release = Arc::new(Mutex::new(Some(b_release_rx)));
    let b_entered = Arc::new(Mutex::new(Some(b_entered_tx)));
    let c_done = Arc::new(Mutex::new(Some(c_done_tx)));

    deferral.set_warm_hook(Some(Arc::new(move |_view, generation, settings, phase| {
        if generation == 2 && settings == settings_b && phase == DeferredWarmPhase::BeforeCompile {
            if let Some(tx) = b_entered.lock().expect("lock").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = b_release.lock().expect("lock").take() {
                let _ = rx.recv_timeout(CHAN_LIMIT);
            }
        }
        if generation == 3
            && settings == settings_c
            && phase == DeferredWarmPhase::AfterCompile
            && let Some(tx) = c_done.lock().expect("lock").take()
        {
            let _ = tx.send(());
        }
        Ok(())
    })));

    // Request B: view keeps drawing A with 0 frame-thread creates while B warms.
    let before_b = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let (_, eff_b) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_b,
            0,
            FMT_UNORM,
            (W, H),
        )
        .expect("frame requesting B");
    let created_b = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before_b;
    assert_eq!(eff_b, settings_a, "while B is pending, view continues drawing A");
    assert_eq!(created_b, 0, "requesting B compiles nothing on the frame thread");
    let status_b = deferral.view_status(view).expect("status");
    assert_eq!(status_b.generation, 2);
    assert!(status_b.pending);
    assert_eq!(status_b.requested, Some(settings_b));
    assert_eq!(status_b.applied, Some(settings_a));

    // Wait deterministically until worker has entered B.
    b_entered_rx.recv_timeout(CHAN_LIMIT).expect("B entered worker");

    // Supersede B with C while B is still held.
    let before_c = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let (_, eff_c_pending) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_c,
            0,
            FMT_SRGB,
            (W, H),
        )
        .expect("frame requesting C");
    let created_c_pending = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before_c;
    assert_eq!(
        eff_c_pending, settings_a,
        "while C is pending, view continues drawing A"
    );
    assert_eq!(created_c_pending, 0);
    let status_c_pending = deferral.view_status(view).expect("status");
    assert_eq!(status_c_pending.generation, 3);
    assert!(status_c_pending.pending);
    assert_eq!(status_c_pending.requested, Some(settings_c));
    assert_eq!(status_c_pending.applied, Some(settings_a));

    // Wait deterministically for C's worker to finish compiling, then adopt C.
    c_done_rx.recv_timeout(CHAN_LIMIT).expect("C finished compile");
    while deferral.poll(&device, &mut runtime) == 0 {
        std::thread::yield_now();
    }

    let status_c = deferral.view_status(view).expect("status");
    assert_eq!(status_c.generation, 3);
    assert!(!status_c.pending);
    assert_eq!(status_c.applied, Some(settings_c));
    assert_eq!(status_c.adopted_count, 1);

    // Release stale B and drain it: B must be discarded and never overwrite C.
    drop(b_release_tx);
    wait_for_queue_idle(&queue);
    while deferral.view_status(view).expect("status").discarded_count == 0 {
        assert_eq!(deferral.poll(&device, &mut runtime), 0);
        std::thread::yield_now();
    }
    let status_after_stale = deferral.view_status(view).expect("status");
    assert_eq!(
        status_after_stale.applied,
        Some(settings_c),
        "stale B never overwrites C"
    );
    assert_eq!(status_after_stale.adopted_count, 1);
    assert!(status_after_stale.discarded_count >= 1);

    // Draw with C applied: must create ZERO pipelines on the frame thread.
    let before_apply = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let (_, eff_applied) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_c,
            0,
            FMT_SRGB,
            (W, H),
        )
        .expect("draw C");
    device.wait_idle().expect("wait idle");
    let created_apply = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before_apply;
    assert_eq!(eff_applied, settings_c);
    assert_eq!(
        created_apply, 0,
        "applying adopted settings C must create 0 pipelines on the frame thread"
    );

    queue.shutdown();
}

#[test]
fn worker_failure_and_shutdown_keep_last_settings_without_sync_fallback() {
    let _serial = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let mut frame_a = canonical_frame();
    frame_a.quality.msaa_samples = 1;
    let settings_a = DeferredFrameSettings::from_extracted(&frame_a, FMT_UNORM);

    let mut frame_b = frame_a.clone();
    frame_b.quality.msaa_samples = 4;
    let settings_b = DeferredFrameSettings::from_extracted(&frame_b, FMT_UNORM);

    let mut frame_c = frame_a.clone();
    frame_c.quality.msaa_samples = 4;
    let settings_c = DeferredFrameSettings::from_extracted(&frame_c, FMT_SRGB);

    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    let view = DeferredViewId::Custom(20);

    // Seed A.
    for _ in 0..2 {
        deferral
            .render_view_offscreen(
                &device,
                Some(&queue),
                &mut runtime,
                view,
                &frame_a,
                0,
                FMT_UNORM,
                (W, H),
            )
            .expect("seed A");
    }
    device.wait_idle().expect("wait idle");

    // Inject deterministic worker failure for B.
    let (fail_tx, fail_rx) = mpsc::channel();
    let fail_tx = Arc::new(Mutex::new(Some(fail_tx)));
    let (c_ok_tx, c_ok_rx) = mpsc::channel();
    let c_ok_tx = Arc::new(Mutex::new(Some(c_ok_tx)));
    deferral.set_warm_hook(Some(Arc::new(move |_view, _gen, settings, phase| {
        if settings == settings_b && phase == DeferredWarmPhase::BeforeCompile {
            if let Some(tx) = fail_tx.lock().expect("lock").take() {
                let _ = tx.send(());
            }
            return Err("injected worker failure".into());
        }
        if settings == settings_c
            && phase == DeferredWarmPhase::AfterCompile
            && let Some(tx) = c_ok_tx.lock().expect("lock").take()
        {
            let _ = tx.send(());
        }
        Ok(())
    })));

    // Request B -> worker fails.
    let (_, eff) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_b,
            0,
            FMT_UNORM,
            (W, H),
        )
        .expect("request B");
    assert_eq!(eff, settings_a);
    fail_rx.recv_timeout(CHAN_LIMIT).expect("failure hook ran");
    wait_for_queue_idle(&queue);
    while deferral.view_status(view).expect("status").pending {
        let _ = deferral.poll(&device, &mut runtime);
        std::thread::yield_now();
    }

    let failed = deferral.view_status(view).expect("status");
    assert_eq!(failed.applied, Some(settings_a), "keeps last usable settings A");
    assert_eq!(failed.requested, Some(settings_b));
    assert!(!failed.pending);
    assert_eq!(failed.last_error.as_deref(), Some("injected worker failure"));
    let gen_after_fail = failed.generation;

    // Repeated frames requesting the failed setting B must NOT retry and must NOT synchronously compile.
    let before_repeat = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    for _ in 0..2 {
        let (_, eff) = deferral
            .render_view_offscreen(
                &device,
                Some(&queue),
                &mut runtime,
                view,
                &frame_b,
                0,
                FMT_UNORM,
                (W, H),
            )
            .expect("repeat failed B");
        assert_eq!(eff, settings_a, "stays on A without sync fallback");
    }
    let created_repeat = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before_repeat;
    assert_eq!(
        created_repeat, 0,
        "no synchronous compilation after worker failure"
    );
    assert_eq!(
        deferral.view_status(view).expect("status").generation,
        gen_after_fail,
        "does not retry failed B until another settings request arrives"
    );

    // A new distinct request C retries, succeeds, and applies with 0 frame-thread creates.
    let (_, eff) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_c,
            0,
            FMT_SRGB,
            (W, H),
        )
        .expect("request C");
    assert_eq!(eff, settings_a);
    c_ok_rx.recv_timeout(CHAN_LIMIT).expect("C finished");
    while deferral.poll(&device, &mut runtime) == 0 {
        std::thread::yield_now();
    }
    let before_c = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let (_, eff_c) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_c,
            0,
            FMT_SRGB,
            (W, H),
        )
        .expect("apply C");
    let created_c = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before_c;
    assert_eq!(eff_c, settings_c);
    assert_eq!(created_c, 0);

    // Queue shutdown: requesting another new setting keeps C without synchronous compilation.
    queue.shutdown();
    let mut frame_d = frame_a.clone();
    frame_d.quality.msaa_samples = 1;
    let before_sd = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let (_, eff_sd) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_d,
            0,
            FMT_SRGB,
            (W, H),
        )
        .expect("after shutdown");
    let created_sd = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before_sd;
    assert_eq!(
        eff_sd, settings_c,
        "keeps last usable settings C after queue shutdown"
    );
    assert_eq!(created_sd, 0, "no synchronous compilation after queue shutdown");
    let status_sd = deferral.view_status(view).expect("status");
    assert!(!status_sd.pending);
    assert!(status_sd.last_error.is_some());
}

#[test]
fn shader_reload_rejects_in_flight_warm_from_old_epoch() {
    let _serial = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let mut frame_a = canonical_frame();
    frame_a.quality.msaa_samples = 1;
    let settings_a = DeferredFrameSettings::from_extracted(&frame_a, FMT_UNORM);

    let mut frame_b = frame_a.clone();
    frame_b.quality.msaa_samples = 4;

    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    let view = DeferredViewId::Custom(30);

    deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_a,
            0,
            FMT_UNORM,
            (W, H),
        )
        .expect("seed A");
    device.wait_idle().expect("wait idle");

    let (compiled_tx, compiled_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let compiled_tx = Arc::new(Mutex::new(Some(compiled_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    deferral.set_warm_hook(Some(Arc::new(move |_view, _gen, _settings, phase| {
        if phase == DeferredWarmPhase::AfterCompile {
            if let Some(tx) = compiled_tx.lock().expect("lock").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.lock().expect("lock").take() {
                let _ = rx.recv_timeout(CHAN_LIMIT);
            }
        }
        Ok(())
    })));

    let (_, eff) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view,
            &frame_b,
            0,
            FMT_UNORM,
            (W, H),
        )
        .expect("request B");
    assert_eq!(eff, settings_a);
    compiled_rx
        .recv_timeout(CHAN_LIMIT)
        .expect("B compiled at old epoch");

    // Advance the global shader epoch while B is still returning.
    regia_render::shader_reload::clear_shader_overrides();
    drop(release_tx);
    wait_for_queue_idle(&queue);

    while deferral.view_status(view).expect("status").pending {
        assert_eq!(
            deferral.poll(&device, &mut runtime),
            0,
            "old-epoch completion must never be adopted"
        );
        std::thread::yield_now();
    }

    let status = deferral.view_status(view).expect("status");
    assert_eq!(status.applied, Some(settings_a));
    assert_eq!(status.adopted_count, 0);
    assert!(status.discarded_count >= 1);
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("shader epoch")),
        "expected shader-epoch rejection error, got {:?}",
        status.last_error
    );

    queue.shutdown();
}

#[test]
fn shader_reload_mid_warm_rewarms_the_request_under_the_new_epoch() {
    let _serial = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let mut frame_a = canonical_frame();
    frame_a.quality.msaa_samples = 1;
    let settings_a = DeferredFrameSettings::from_extracted(&frame_a, FMT_UNORM);
    let mut frame_b = frame_a.clone();
    frame_b.quality.msaa_samples = 4;
    let settings_b = DeferredFrameSettings::from_extracted(&frame_b, FMT_UNORM);

    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    let view = DeferredViewId::Custom(31);
    let draw = |deferral: &mut FrameKeyDeferral,
                runtime: &mut RuntimeRenderer,
                frame: &regia_render::ExtractedFrame| {
        let (_, eff) = deferral
            .render_view_offscreen(&device, Some(&queue), runtime, view, frame, 0, FMT_UNORM, (W, H))
            .expect("view draw");
        eff
    };

    assert_eq!(draw(&mut deferral, &mut runtime, &frame_a), settings_a);
    device.wait_idle().expect("wait idle");

    // Hold B's warm after it compiled, advance the shader epoch, then let it return.
    let (compiled_tx, compiled_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let compiled_tx = Arc::new(Mutex::new(Some(compiled_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    deferral.set_warm_hook(Some(Arc::new(move |_view, _gen, _settings, phase| {
        if phase == DeferredWarmPhase::AfterCompile {
            if let Some(tx) = compiled_tx.lock().expect("lock").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.lock().expect("lock").take() {
                let _ = rx.recv_timeout(CHAN_LIMIT);
            }
        }
        Ok(())
    })));
    assert_eq!(draw(&mut deferral, &mut runtime, &frame_b), settings_a);
    compiled_rx
        .recv_timeout(CHAN_LIMIT)
        .expect("B compiled at old epoch");
    regia_render::shader_reload::clear_shader_overrides();
    drop(release_tx);
    wait_for_queue_idle(&queue);
    while deferral.view_status(view).expect("status").pending {
        assert_eq!(deferral.poll(&device, &mut runtime), 0);
        std::thread::yield_now();
    }
    let rejected = deferral.view_status(view).expect("status");
    assert_eq!(rejected.applied, Some(settings_a));
    assert_eq!(rejected.adopted_count, 0);

    // The next frame still asking for B warms it again under the new epoch.
    deferral.set_warm_hook(None);
    assert_eq!(
        draw(&mut deferral, &mut runtime, &frame_b),
        settings_a,
        "B stays deferred while it warms again"
    );
    let requeued = deferral.view_status(view).expect("status");
    assert!(
        requeued.pending,
        "a shader reload must not latch B as failed: {requeued:?}"
    );
    assert!(requeued.generation > rejected.generation);
    wait_for_queue_idle(&queue);
    while deferral.view_status(view).expect("status").pending {
        deferral.poll(&device, &mut runtime);
        std::thread::yield_now();
    }
    let adopted = deferral.view_status(view).expect("status");
    assert_eq!(adopted.applied, Some(settings_b));
    assert_eq!(adopted.adopted_count, 1);
    assert_eq!(adopted.last_error, None);
    assert_eq!(draw(&mut deferral, &mut runtime, &frame_b), settings_b);

    queue.shutdown();
}

#[test]
fn window_view_format_change_applies_directly_and_other_settings_defer() {
    let _serial = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let mut frame = canonical_frame();
    frame.quality.msaa_samples = 1;
    let runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    let view = DeferredViewId::Window {
        window: regia_ecs::prelude::Entity::from_raw_u32(7).expect("entity index"),
        view_index: 0,
    };

    let unorm = deferral.resolve_view(&device, Some(&queue), &runtime, view, &frame, 0, FMT_UNORM);
    assert_eq!(unorm, DeferredFrameSettings::from_extracted(&frame, FMT_UNORM));

    // The swapchain now has another format: the old settings cannot draw into it.
    let srgb_settings = DeferredFrameSettings::from_extracted(&frame, FMT_SRGB);
    let srgb = deferral.resolve_view(&device, Some(&queue), &runtime, view, &frame, 0, FMT_SRGB);
    assert_eq!(
        srgb, srgb_settings,
        "a window format change draws in the surface format"
    );
    let status = deferral.view_status(view).expect("status");
    assert!(
        !status.pending,
        "no background warm for a format the surface already fixed"
    );
    assert_eq!(status.applied, Some(srgb_settings));

    // A sample-count change on the same surface format still defers.
    let mut frame_msaa = frame.clone();
    frame_msaa.quality.msaa_samples = 4;
    let deferred = deferral.resolve_view(&device, Some(&queue), &runtime, view, &frame_msaa, 0, FMT_SRGB);
    assert_eq!(deferred, srgb_settings);
    let status = deferral.view_status(view).expect("status");
    assert!(status.pending);
    assert_eq!(
        status.requested,
        Some(DeferredFrameSettings::from_extracted(&frame_msaa, FMT_SRGB))
    );

    wait_for_queue_idle(&queue);
    queue.shutdown();
}

#[test]
fn two_independent_views_track_generations_and_apply_independently() {
    let _serial = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let queue = PipelineWarmQueue::new(2);
    queue.start(&device);

    let mut frame_a = canonical_frame();
    frame_a.quality.msaa_samples = 1;
    let settings_a = DeferredFrameSettings::from_extracted(&frame_a, FMT_UNORM);

    let mut frame_b = frame_a.clone();
    frame_b.quality.msaa_samples = 4;
    let settings_b = DeferredFrameSettings::from_extracted(&frame_b, FMT_UNORM);

    let mut frame_c = frame_a.clone();
    frame_c.quality.msaa_samples = 1;
    let settings_c = DeferredFrameSettings::from_extracted(&frame_c, FMT_SRGB);

    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    let view_1 = DeferredViewId::Custom(101);
    let view_2 = DeferredViewId::Custom(102);

    // Seed both views at A.
    for _ in 0..2 {
        deferral
            .render_view_offscreen(
                &device,
                Some(&queue),
                &mut runtime,
                view_1,
                &frame_a,
                0,
                FMT_UNORM,
                (W, H),
            )
            .expect("seed v1");
        deferral
            .render_view_offscreen(
                &device,
                Some(&queue),
                &mut runtime,
                view_2,
                &frame_a,
                0,
                FMT_UNORM,
                (W, H),
            )
            .expect("seed v2");
    }
    device.wait_idle().expect("wait idle");

    // Hold view_1's B while view_2 transitions to C and completes independently.
    let (v1_enter_tx, v1_enter_rx) = mpsc::channel();
    let (v1_release_tx, v1_release_rx) = mpsc::channel::<()>();
    let (v2_done_tx, v2_done_rx) = mpsc::channel();
    let v1_enter_tx = Arc::new(Mutex::new(Some(v1_enter_tx)));
    let v1_release_rx = Arc::new(Mutex::new(Some(v1_release_rx)));
    let v2_done_tx = Arc::new(Mutex::new(Some(v2_done_tx)));
    deferral.set_warm_hook(Some(Arc::new(move |view, _gen, _settings, phase| {
        if view == view_1 && phase == DeferredWarmPhase::BeforeCompile {
            if let Some(tx) = v1_enter_tx.lock().expect("lock").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = v1_release_rx.lock().expect("lock").take() {
                let _ = rx.recv_timeout(CHAN_LIMIT);
            }
        }
        if view == view_2
            && phase == DeferredWarmPhase::AfterCompile
            && let Some(tx) = v2_done_tx.lock().expect("lock").take()
        {
            let _ = tx.send(());
        }
        Ok(())
    })));

    let (_, eff_1) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view_1,
            &frame_b,
            0,
            FMT_UNORM,
            (W, H),
        )
        .expect("v1 request B");
    assert_eq!(eff_1, settings_a);
    v1_enter_rx.recv_timeout(CHAN_LIMIT).expect("v1 entered worker");

    let (_, eff_2) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view_2,
            &frame_c,
            0,
            FMT_SRGB,
            (W, H),
        )
        .expect("v2 request C");
    assert_eq!(eff_2, settings_a);
    v2_done_rx.recv_timeout(CHAN_LIMIT).expect("v2 compiled C");

    while deferral.view_status(view_2).expect("v2").applied != Some(settings_c) {
        let _ = deferral.poll(&device, &mut runtime);
        std::thread::yield_now();
    }
    // View 2 applied C while View 1 is still pending on B and drawing A.
    let s1 = deferral.view_status(view_1).expect("v1");
    let s2 = deferral.view_status(view_2).expect("v2");
    assert!(s1.pending);
    assert_eq!(s1.applied, Some(settings_a));
    assert!(!s2.pending);
    assert_eq!(s2.applied, Some(settings_c));

    // Release View 1 and let it complete.
    drop(v1_release_tx);
    while deferral.view_status(view_1).expect("v1").applied != Some(settings_b) {
        let _ = deferral.poll(&device, &mut runtime);
        std::thread::yield_now();
    }

    // Both views draw their newly adopted settings with 0 frame-thread creates.
    let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let (_, eff_1_done) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view_1,
            &frame_b,
            0,
            FMT_UNORM,
            (W, H),
        )
        .expect("v1 draw B");
    let (_, eff_2_done) = deferral
        .render_view_offscreen(
            &device,
            Some(&queue),
            &mut runtime,
            view_2,
            &frame_c,
            0,
            FMT_SRGB,
            (W, H),
        )
        .expect("v2 draw C");
    let created = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before;
    assert_eq!(eff_1_done, settings_b);
    assert_eq!(eff_2_done, settings_c);
    assert_eq!(
        created, 0,
        "both independent views draw adopted pipelines with 0 creates"
    );

    queue.shutdown();
}
