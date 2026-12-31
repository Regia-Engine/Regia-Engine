// SPDX-License-Identifier: MPL-2.0
//! Hand-offs that land at a chosen pipeline of a cold frame warm. The warm thread waits at that
//! pipeline (`TestPause`) while the test asks, so no check depends on a clock.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use super::super::{PauseEvent, WarmTier, canonical_frame, warm_cancelled};
use super::*;
use crate::frame_stats::{FramePathCounters, counters};
use crate::{FrameRenderer, PipelineWarmQueue, RenderDevice};

/// Bounds a hang only.
const HANG: Duration = Duration::from_secs(300);
/// Size of the window the host presents.
const WINDOW: (u32, u32) = (160, 96);
/// Frames of the first visit.
const VISIT: usize = 8;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// One presented frame: its pixels, and what drawing it created on the frame thread.
struct Shown {
    pixels: Vec<u8>,
    cost: FramePathCounters,
}

fn visit(device: &RenderDevice, renderer: &mut FrameRenderer) -> Vec<Shown> {
    let frame = canonical_frame();
    let (view, _) = frame.window_views()[0];
    let scene = frame.frame_scene(view, WINDOW.0, WINDOW.1);
    (0..VISIT)
        .map(|_| {
            let before = counters();
            let pixels = renderer
                .render_offscreen(device, &scene)
                .expect("visit frame")
                .pixels;
            Shown {
                pixels,
                cost: counters().since(before),
            }
        })
        .collect()
}

fn game_frame_warm(renderer: &mut FrameRenderer, device: &RenderDevice) -> Result<(), String> {
    renderer
        .warm_extracted_at(device, &canonical_frame(), FORMAT, true, Some(WINDOW))
        .map_err(|e| e.to_string())
}

/// Makes the warm thread of `queue` stop before it creates pipeline `at`: it reports there, then
/// waits until the returned sender is dropped.
fn pause_at(queue: &PipelineWarmQueue, at: u64) -> (Receiver<PauseEvent>, Sender<()>) {
    let (events_tx, events) = channel();
    let (resume, resume_rx) = channel();
    let pause = &queue.shared.cancel.pause;
    *pause.meeting.lock().expect("pause") = Some((events_tx, resume_rx));
    pause.at.store(at, Ordering::Relaxed);
    (events, resume)
}

fn queue(unwind: bool) -> PipelineWarmQueue {
    let queue = PipelineWarmQueue::new(1);
    queue.shared.isolated.store(true, Ordering::Relaxed);
    queue.set_cancel_unwinds(unwind);
    queue
}

/// A warm that nobody asks back: its visit is what every hand-off is held to. Returns the
/// pipelines the warm created and the visit.
fn uninterrupted(device: &RenderDevice) -> (u64, Vec<Shown>) {
    let queue = queue(true);
    let warm = queue.warm_renderer(WarmTier::Map, "whole", FrameRenderer::new(), game_frame_warm);
    queue.start(device);
    assert!(queue.wait_tier(WarmTier::Map, HANG));
    assert_eq!(warm.handoff(), WarmHandoff::Complete);
    let mut runtime = FrameRenderer::new();
    let back = warm.take_into(&mut runtime).expect("the renderer is back");
    assert_eq!((back.installed, back.error), (true, None));
    assert_eq!(queue.handoffs(), WarmHandoffStats::default());
    queue.shutdown();
    (back.pipelines, visit(device, &mut runtime))
}

/// Asks for the renderer back right before pipeline `at` of its warm. The host presents its
/// first picture until the renderer is back, then the scene.
fn handed_off_at(device: &RenderDevice, at: u64, unwind: bool, whole: &(u64, Vec<Shown>)) {
    let what = format!("hand-off before pipeline {at}, unwinding builds: {unwind}");
    let first_picture = vec![7_u8; whole.1[0].pixels.len()];
    let queue = queue(unwind);
    let (events, resume) = pause_at(&queue, at);
    let warm = queue.warm_renderer(WarmTier::Map, "asked back", FrameRenderer::new(), game_frame_warm);
    queue.start(device);
    assert_eq!(events.recv_timeout(HANG), Ok(PauseEvent::Reached), "{what}");

    let mut runtime = FrameRenderer::new();
    let mut presented = vec![first_picture.clone()];
    assert_eq!(warm.request_handoff(&queue), WarmHandoff::Warming, "{what}");
    assert_eq!(warm.request_handoff(&queue), WarmHandoff::Warming, "asking twice");
    assert_eq!((queue.handoffs().requested, queue.handoffs().warming), (1, 1));
    // The worker is inside a frame: the renderer must not come back yet.
    assert!(
        warm.take_into(&mut runtime).is_none(),
        "{what}: returned mid-frame"
    );
    presented.push(first_picture.clone());
    drop(resume);
    assert!(
        queue.wait_tier(WarmTier::Map, HANG),
        "{what}: {}",
        queue.describe()
    );

    let back = warm.take_into(&mut runtime).expect("the renderer is back");
    assert!(back.installed, "{what}: the renderer was lost ({:?})", back.error);
    assert_eq!(back.state, WarmHandoff::FrameReady, "{what}");
    assert_eq!(back.error, None, "{what}");
    assert!(
        back.pipelines < whole.0,
        "{what}: nothing was dropped ({} of {} pipelines)",
        back.pipelines,
        whole.0
    );
    let shown = visit(device, &mut runtime);
    let slow: Vec<usize> = (0..VISIT).filter(|&i| shown[i].cost.pipelines != 0).collect();
    println!(
        "{what}: warm built {} of {}; visit frames that compiled: {slow:?}",
        back.pipelines, whole.0
    );
    assert!(
        slow.is_empty(),
        "{what}: visit frames {slow:?} compiled pipelines"
    );
    for (i, (got, want)) in shown.iter().zip(&whole.1).enumerate() {
        assert!(
            got.cost.textures <= want.cost.textures && got.cost.inline_bakes <= want.cost.inline_bakes,
            "{what}: visit frame {i} did work the warm left over: {:?}, not {:?}",
            got.cost,
            want.cost
        );
    }
    presented.extend(shown.into_iter().map(|s| s.pixels));
    for (i, pixels) in presented.iter().enumerate() {
        let is_whole = if i < 2 {
            *pixels == first_picture
        } else {
            *pixels == whole.1[i - 2].pixels
        };
        assert!(is_whole, "{what}: presented frame {i} is partial");
    }

    assert!(warm.take_into(&mut runtime).is_none(), "handed back once");
    let stats = queue.handoffs();
    assert_eq!((stats.requested, stats.frame_ready, stats.warming), (1, 1, 0));
    let map = &queue.progress().tiers[WarmTier::Map as usize];
    assert_eq!((map.jobs_done, map.jobs_failed), (1, 0), "not a failed job");
    queue.shutdown();
}

/// Wherever in the warm the request lands, no partial frame is presented and no frame of the
/// first visit compiles a pipeline: inside the first warm frame (its first pipeline, its middle)
/// and among the later variants, in builds that unwind on a panic and in shipping builds.
#[test]
fn a_handoff_mid_warm_presents_only_whole_frames_and_the_visit_compiles_nothing() {
    let device = crate::device::test_device();
    let whole = uninterrupted(&device);
    assert!(whole.1.iter().all(|s| s.cost.pipelines == 0));
    for at in [1, 12, whole.0 * 3 / 4] {
        for unwind in [true, false] {
            handed_off_at(&device, at, unwind, &whole);
        }
    }
}

/// A job no worker has started gives its renderer back at once, with what was installed on it
/// and on the stand-in, and never runs.
#[test]
fn a_queued_warm_is_handed_back_at_once_and_never_runs() {
    let queue = queue(true);
    let mut renderer = FrameRenderer::new();
    renderer.set_warm_decals(true);
    let warm = queue.warm_renderer(WarmTier::Map, "queued", renderer, |_, _| {
        panic!("a dropped job must not run")
    });
    assert_eq!(warm.handoff(), WarmHandoff::Warming);
    assert_eq!(warm.request_handoff(&queue), WarmHandoff::Unwarmed);
    let mut stand_in = FrameRenderer::new();
    stand_in.set_warm_materials("streamed", vec![std::sync::Arc::default()]);
    let back = warm.take_into(&mut stand_in).expect("back at once");
    assert_eq!((back.state, back.installed), (WarmHandoff::Unwarmed, true));
    assert!(!back.state.is_frame_warm(), "the host has to warm it again");
    assert_eq!(
        stand_in.warm_materials("streamed").len(),
        1,
        "stand-in installs move over"
    );
    let stats = queue.handoffs();
    assert_eq!((stats.requested, stats.unwarmed), (1, 1));
}

/// Runs a warm closure that waits for the request, and returns the queue, its handle and what
/// `take` gives once the job ended.
fn custom(
    device: &RenderDevice,
    warm: impl FnOnce(&mut FrameRenderer, &RenderDevice) -> Result<(), String> + Send + 'static,
    after_request: impl FnOnce(&PipelineWarmQueue),
) -> (PipelineWarmQueue, RendererWarm) {
    let queue = queue(false);
    let (started_tx, started) = channel();
    let (go, wait) = channel::<()>();
    let handle = queue.warm_renderer(WarmTier::Map, "custom", FrameRenderer::new(), move |r, d| {
        let _ = started_tx.send(());
        let _ = wait.recv();
        warm(r, d)
    });
    queue.start(device);
    started.recv_timeout(HANG).expect("the job runs");
    assert_eq!(handle.request_handoff(&queue), WarmHandoff::Warming);
    after_request(&queue);
    drop(go);
    let deadline = std::time::Instant::now() + HANG;
    while handle.handoff() == WarmHandoff::Warming {
        assert!(std::time::Instant::now() < deadline, "{}", queue.describe());
        std::thread::sleep(Duration::from_millis(1));
    }
    (queue, handle)
}

/// A custom warm sees the request between its whole steps, not inside one, and the host is told
/// that the scene is not warm. A closure that reports `Ok` anyway does not hide that.
#[test]
fn a_custom_warm_stops_between_its_steps_and_reports_partial() {
    let device = crate::device::test_device();
    for result in [Ok(()), Err("stopped".to_string())] {
        let (queue, warm) = custom(
            &device,
            move |_, _| {
                {
                    let _outer = whole_step();
                    let _inner = whole_step();
                    assert!(!warm_cancelled(), "a whole step is never cut short");
                }
                assert!(warm_cancelled(), "between two steps the request is seen");
                result
            },
            |_| {},
        );
        assert!(queue.wait_tier(WarmTier::Map, HANG));
        let warmed = warm.take().expect("back");
        assert!(warmed.renderer.is_some());
        assert_eq!(warm.handoff(), WarmHandoff::Partial);
        assert_eq!(queue.handoffs().partial, 1);
        queue.shutdown();
    }
}

/// A closure that ignores errors and warms one scene after another ends with the scene it was on.
#[test]
fn a_later_scene_of_the_same_job_is_not_warmed_after_a_handoff() {
    let device = crate::device::test_device();
    let (queue, warm) = custom(
        &device,
        |renderer, device| {
            game_frame_warm(renderer, device).expect_err("ends early");
            let before = crate::pipeline_cache::pipelines_created_on_this_thread();
            let second = game_frame_warm(renderer, device);
            assert_eq!(crate::pipeline_cache::pipelines_created_on_this_thread(), before);
            second
        },
        |_| {},
    );
    assert_eq!(warm.handoff(), WarmHandoff::FrameReady);
    queue.shutdown();
}

/// A quit while the host waits can stop the warm inside a frame, so that renderer is dropped
/// whole instead of being returned.
#[test]
fn a_quit_during_a_handoff_returns_no_half_drawn_renderer() {
    let device = crate::device::test_device();
    let (queue, warm) = custom(&device, game_frame_warm, |queue| {
        super::super::signal_shutdown(&queue.shared);
    });
    let mut runtime = FrameRenderer::new();
    let back = warm.take_into(&mut runtime).expect("the job ended");
    assert_eq!((back.state, back.installed), (WarmHandoff::Failed, false));
    assert!(back.error.is_some());
    assert_eq!(queue.handoffs().failed, 1);
    queue.shutdown();
}

/// Asking after the warm finished changes nothing and is counted once.
#[test]
fn a_finished_warm_is_handed_over_complete() {
    let device = crate::device::test_device();
    let queue = queue(true);
    let warm = queue.warm_renderer(WarmTier::Map, "done", FrameRenderer::new(), |_, _| Ok(()));
    queue.start(&device);
    assert!(queue.wait_tier(WarmTier::Map, HANG));
    assert_eq!(warm.request_handoff(&queue), WarmHandoff::Complete);
    assert_eq!(warm.request_handoff(&queue), WarmHandoff::Complete);
    assert!(
        warm.take()
            .is_some_and(|w| w.renderer.is_some() && w.error.is_none())
    );
    let stats = queue.handoffs();
    assert_eq!((stats.requested, stats.complete), (1, 1));
    queue.shutdown();
}
