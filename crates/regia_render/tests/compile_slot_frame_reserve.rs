// SPDX-License-Identifier: MPL-2.0
//! A frame-path compile does not wait for compile slots that warm workers hold: it takes one
//! slot beyond the budget. A second frame-path compile still waits behind the first, and its
//! wait is counted (`shared_build_waits().slot_count`).
//!
//! One test in its own binary: the compile budget and started warm queues are process-wide.

use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::mpsc;
use std::sync::{Arc, Barrier};

use regia_render::compile_budget::with_compile_slot;
use regia_render::pipeline_warm::{PipelineWarmQueue, WarmTier};
use regia_render::{CompileBudget, CompileBudgetStats, RenderDevice, shared_build_waits};

/// Polls the budget until `done` holds for its stats or `finished` reports the thread ended.
fn settle(
    queue: &PipelineWarmQueue,
    finished: impl Fn() -> bool,
    done: impl Fn(&CompileBudgetStats) -> bool,
) -> CompileBudgetStats {
    loop {
        let stats = queue.compile_budget();
        if done(&stats) || finished() {
            return stats;
        }
        std::thread::yield_now();
    }
}

#[test]
fn frame_path_compile_takes_a_slot_while_warm_workers_hold_the_budget() {
    CompileBudget {
        max_workers: NonZeroUsize::new(2),
        scratch_bytes: NonZeroU64::new(512 << 20),
    }
    .install()
    .expect("first render call");
    let device = RenderDevice::headless().expect("no GPU adapter (install Mesa lavapipe)");
    let queue = PipelineWarmQueue::new(2);
    let (entered, arrivals) = mpsc::channel();
    let release = Arc::new(Barrier::new(3));
    for i in 0..2 {
        let entered = entered.clone();
        let release = Arc::clone(&release);
        queue.push(WarmTier::Map, format!("hold slot {i}"), move |_| {
            with_compile_slot(|| {
                let _ = entered.send(());
                release.wait();
            });
            Ok(())
        });
    }
    drop(entered);
    queue.start(&device);
    arrivals.recv().expect("first warm compile holds a slot");
    arrivals.recv().expect("second warm compile holds a slot");

    let (frame_release, frame_resume) = mpsc::channel::<()>();
    let (with_frame, with_second, frame_waits, second_waits) = std::thread::scope(|s| {
        let frame = s.spawn(move || {
            let before = shared_build_waits();
            with_compile_slot(|| {
                let _ = frame_resume.recv();
            });
            shared_build_waits().since(before)
        });
        let with_frame = settle(
            &queue,
            || frame.is_finished(),
            |st| st.waiting_compiles != 0 || st.active_compiles == 3,
        );
        let second = (with_frame.active_compiles == 3).then(|| {
            s.spawn(|| {
                let before = shared_build_waits();
                with_compile_slot(|| ());
                shared_build_waits().since(before)
            })
        });
        let with_second = second
            .as_ref()
            .map(|second| settle(&queue, || second.is_finished(), |st| st.waiting_compiles != 0));
        // Release everything before asserting so a failure cannot leave a thread blocked.
        release.wait();
        drop(frame_release);
        let frame_waits = frame.join().expect("frame-path compile");
        let second_waits = second.map(|second| second.join().expect("second frame-path compile"));
        (with_frame, with_second, frame_waits, second_waits)
    });
    queue.shutdown();

    assert_eq!(
        (with_frame.active_compiles, with_frame.waiting_compiles),
        (3, 0),
        "the frame-path compile ran beside two warm compiles"
    );
    assert_eq!(frame_waits.slot_count, 0, "the frame-path compile never waited");
    let with_second = with_second.expect("second frame-path compile started");
    assert_eq!(
        (with_second.active_compiles, with_second.waiting_compiles),
        (3, 1),
        "a second frame-path compile waits behind the first"
    );
    assert_eq!(second_waits.map(|w| w.slot_count), Some(1));
    let done = queue.compile_budget();
    assert_eq!((done.active_compiles, done.peak_compiles), (0, 3));
}
