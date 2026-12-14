// SPDX-License-Identifier: MPL-2.0
//! KI-CR-006: compute-pool work started during a play frame is not filed under the play flame context.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use regia_core::profiling::{FrameProfiler, active_flame_context, flame_context};
use regia_core::tasks;
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn ki_cr_006_compute_pool_job_during_play_frame_gets_own_flame_context() {
    let profiler = FrameProfiler::new();
    profiler.set_flame_enabled(true);
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(profiler.clone()));

    let entered_play = Arc::new(Barrier::new(2));
    let job_done = Arc::new(Barrier::new(2));
    let observed_contexts = Arc::new(Mutex::new(Vec::<Option<(u64, &'static str)>>::new()));
    let worker_ran_par_chunk = Arc::new(AtomicBool::new(false));
    let spawned_context = Arc::new(Mutex::new(None::<(u64, &'static str)>));

    let entered_bg = Arc::clone(&entered_play);
    let done_bg = Arc::clone(&job_done);
    let dispatch_bg = dispatch.clone();
    let observed_bg = Arc::clone(&observed_contexts);
    let worker_ran_bg = Arc::clone(&worker_ran_par_chunk);
    let spawned_bg = Arc::clone(&spawned_context);
    let other_thread = std::thread::Builder::new()
        .name("non-play-caller".into())
        .spawn(move || {
            // Wait until the play thread holds the play flame context.
            entered_bg.wait();
            // Two chunks synchronized by a 2-thread barrier deterministically force at least one
            // chunk onto a `regia-compute` worker thread without sleeps or timing assumptions.
            let chunk_barrier = Arc::new(Barrier::new(2));
            let input = [1u32, 2];
            let sum: u32 = tasks::par_chunks(&input, 1, |_idx, chunk| {
                chunk_barrier.wait();
                if std::thread::current()
                    .name()
                    .is_some_and(|n| n.starts_with("regia-compute"))
                {
                    worker_ran_bg.store(true, Ordering::Release);
                }
                observed_bg
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(active_flame_context());
                tracing::dispatcher::with_default(&dispatch_bg, || {
                    let _span = tracing::info_span!("other_compute_work").entered();
                    chunk.iter().sum::<u32>()
                })
            })
            .into_iter()
            .sum();
            assert_eq!(sum, 3);

            let dispatch_task = dispatch_bg.clone();
            let task = tasks::spawn_compute(async move {
                let ctx = active_flame_context();
                tracing::dispatcher::with_default(&dispatch_task, || {
                    let _span = tracing::info_span!("spawned_compute_work").entered();
                });
                ctx
            });
            *spawned_bg.lock().unwrap_or_else(|e| e.into_inner()) = tasks::block_on(task);
            done_bg.wait();
        })
        .expect("spawn caller");

    let play_id;
    let play_chunk_contexts;
    {
        let play = flame_context("pie_frame");
        play_id = play.id();
        entered_play.wait();
        // Stay parked at `job_done` while `other_thread` runs its compute-pool work so the main
        // thread cannot steal `other_thread`'s par_chunks task and a `regia-compute` worker is
        // guaranteed to execute at least one chunk.
        job_done.wait();
        // Work queued FROM the play thread itself keeps the play context id.
        let play_input = [10u32, 20, 30, 40];
        let dispatch_play = dispatch.clone();
        play_chunk_contexts = tasks::par_chunks(&play_input, 1, |_idx, _chunk| {
            let ctx = active_flame_context();
            tracing::dispatcher::with_default(&dispatch_play, || {
                let _span = tracing::info_span!("play_compute_work").entered();
            });
            ctx
        });
    }
    other_thread.join().expect("join caller");

    assert!(
        worker_ran_par_chunk.load(Ordering::Acquire),
        "par_chunks must run at least one chunk on a regia-compute worker thread"
    );

    // Every non-play chunk got its own context id != play_id and name != "pie_frame".
    let observed = observed_contexts.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(observed.len(), 2);
    for ctx in observed.iter() {
        let (ctx_id, ctx_name) = ctx.expect("pool job must have a flame context");
        assert_ne!(
            ctx_id, play_id,
            "non-play pool job must not get the play context id"
        );
        assert_ne!(
            ctx_name, "pie_frame",
            "non-play pool job must not be labeled pie_frame"
        );
    }
    let (spawned_id, spawned_name) = spawned_context
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("spawned compute job must have a flame context");
    assert_ne!(spawned_id, play_id);
    assert_ne!(spawned_name, "pie_frame");

    // Play-thread work kept the play context id.
    for ctx in play_chunk_contexts {
        assert_eq!(ctx, Some((play_id, "pie_frame")));
    }

    profiler.end_frame();
    let graph = profiler.flame_graph(1);
    let play_node = graph.roots.iter().find(|n| n.name == "pie_frame");
    let filed_under_play = play_node.is_some_and(|node| {
        node.children.iter().any(|c| {
            c.name == "other_compute_work"
                || c.name == "spawned_compute_work"
                || c.children
                    .iter()
                    .any(|g| g.name == "other_compute_work" || g.name == "spawned_compute_work")
        })
    });
    assert!(
        !filed_under_play,
        "compute-pool work started by another thread during a play frame was filed under pie_frame: {:?}",
        graph.roots
    );
}
