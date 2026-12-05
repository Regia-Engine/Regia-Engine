// SPDX-License-Identifier: MPL-2.0
//! Competing fork trees share extra threads without waiting for a sibling's reservation.

use regia_render::pipeline_warm::join;
use regia_render::{CompileBudget, PipelineWarmQueue};
use std::num::{NonZeroU64, NonZeroUsize};

#[test]
fn occupied_helper_runs_competing_work_inline_and_returns_after_unwind() {
    CompileBudget {
        max_workers: NonZeroUsize::new(2),
        scratch_bytes: NonZeroU64::new(512 << 20),
    }
    .install()
    .expect("first render call");
    let queue = PipelineWarmQueue::default();
    let (held, holding) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            join(
                || (),
                move || {
                    held.send(()).expect("test receiver");
                    released.recv().expect("release helper");
                },
            )
        });
        holding.recv().expect("first helper entered");
        let caller = std::thread::current().id();
        let current = || std::thread::current().id();
        let second = join(current, current);
        let occupied = queue.compile_budget();
        release.send(()).expect("waiting helper");
        first.join().expect("first tree");
        assert_eq!(occupied.active_fork_helpers, 1);
        assert_eq!(second, (caller, caller));
    });
    assert!(std::panic::catch_unwind(|| join(|| (), || panic!("helper unwinds"))).is_err());
    let stats = queue.compile_budget();
    assert_eq!((stats.peak_fork_helpers, stats.active_fork_helpers), (1, 0));
    assert!(CompileBudget::default().install().is_err());

    let (entered, arrivals) = std::sync::mpsc::channel();
    let releases = std::sync::Barrier::new(3);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let entered = entered.clone();
            let releases = &releases;
            scope.spawn(move || {
                regia_render::compile_budget::with_compile_slot(|| {
                    let caller = std::thread::current().id();
                    let ids = join(current_id, current_id);
                    entered.send((caller, ids)).expect("test receiver");
                    releases.wait();
                })
            });
        }
        drop(entered);
        let callers = [
            arrivals.recv().expect("first compile"),
            arrivals.recv().expect("second compile"),
        ];
        let third = scope.spawn(|| {
            // The stand-alone shader preprocessing path competes for the same scratch.
            matches!(
                regia_render::wgsl_source("@compute @workgroup_size(1) fn main() {}"),
                wgpu::ShaderSource::Wgsl(_)
            )
        });
        let occupied = loop {
            let stats = queue.compile_budget();
            if stats.waiting_compiles != 0 || third.is_finished() {
                break stats;
            }
            std::thread::yield_now();
        };
        releases.wait();
        for (caller, ids) in callers {
            assert_eq!(ids, (caller, caller));
        }
        assert!(third.join().expect("stand-alone shader preprocess"));
        assert_eq!((occupied.active_compiles, occupied.waiting_compiles), (2, 1));
        assert_eq!(occupied.reserved_scratch_bytes, 512 << 20);
    });
    assert!(
        std::panic::catch_unwind(|| regia_render::compile_budget::with_compile_slot(|| panic!(
            "compiler unwind"
        )))
        .is_err()
    );
    let final_stats = queue.compile_budget();
    assert_eq!(
        (
            final_stats.peak_compiles,
            final_stats.active_compiles,
            final_stats.waiting_compiles
        ),
        (2, 0, 0)
    );
}

fn current_id() -> std::thread::ThreadId {
    std::thread::current().id()
}
