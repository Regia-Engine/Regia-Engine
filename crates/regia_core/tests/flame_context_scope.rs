// SPDX-License-Identifier: MPL-2.0
//! KI-CR-006 for `tasks::scope`: scope tasks a non-play thread queues during a play frame get the
//! caller's own flame context, not the play one. A separate test binary from
//! `flame_context_pool.rs`, because the play context stack is process-wide.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};

use regia_core::profiling::{FrameProfiler, active_flame_context, flame_context};
use regia_core::tasks;
use tracing_subscriber::layer::SubscriberExt;

/// `active_flame_context` with an owned name: a `&'static str` in a scope task's output type
/// makes inference demand `'static` borrows from the scope closure.
fn owned_context() -> Option<(u64, String)> {
    active_flame_context().map(|(id, name)| (id, name.to_owned()))
}

#[test]
fn ki_cr_006_scope_job_during_play_frame_gets_own_flame_context() {
    let profiler = FrameProfiler::new();
    profiler.set_flame_enabled(true);
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(profiler.clone()));

    let entered_play = Arc::new(Barrier::new(2));
    let job_done = Arc::new(Barrier::new(2));

    let entered_bg = Arc::clone(&entered_play);
    let done_bg = Arc::clone(&job_done);
    let dispatch_bg = dispatch.clone();
    let other_thread = std::thread::Builder::new()
        .name("non-play-scope-caller".into())
        .spawn(move || {
            entered_bg.wait();
            // Two tasks that meet at a 2-thread barrier run on two threads at once, so at least
            // one of them runs on a `regia-compute` worker, without sleeps or timing assumptions.
            let task_barrier = Barrier::new(2);
            let worker_ran = AtomicBool::new(false);
            let nested = AtomicBool::new(false);
            let contexts = tasks::scope(|scope| {
                for index in 0..2u32 {
                    let (task_barrier, worker_ran, dispatch) = (&task_barrier, &worker_ran, &dispatch_bg);
                    scope.spawn(async move {
                        task_barrier.wait();
                        if std::thread::current()
                            .name()
                            .is_some_and(|n| n.starts_with("regia-compute"))
                        {
                            worker_ran.store(true, Ordering::Release);
                        }
                        let ctx = owned_context();
                        tracing::dispatcher::with_default(dispatch, || {
                            let _span = tracing::info_span!("other_scope_work", index).entered();
                        });
                        (index, ctx)
                    });
                }
                // A task that spawns a child on the same scope: the child keeps the context.
                let nested = &nested;
                scope.spawn(async move {
                    scope.spawn(async move {
                        nested.store(true, Ordering::Release);
                        (3, owned_context())
                    });
                    (2, owned_context())
                });
            });
            done_bg.wait();
            (
                contexts,
                worker_ran.load(Ordering::Acquire),
                nested.load(Ordering::Acquire),
            )
        })
        .expect("spawn caller");

    let play_id;
    {
        let play = flame_context("pie_frame");
        play_id = play.id();
        entered_play.wait();
        // Parked here while the other thread runs its scope, so this thread runs none of its tasks.
        job_done.wait();
    }
    let (mut contexts, worker_ran, nested) = other_thread.join().expect("join caller");
    contexts.sort_by_key(|&(index, _)| index);

    assert!(
        worker_ran,
        "the scope must run at least one task on a regia-compute worker thread"
    );
    assert!(nested, "the nested task ran");
    assert_eq!(contexts.len(), 4, "{contexts:?}");
    let first_id = contexts[0]
        .1
        .as_ref()
        .expect("scope task must have a flame context")
        .0;
    for (index, ctx) in &contexts {
        let (ctx_id, ctx_name) = ctx.as_ref().expect("scope task must have a flame context");
        let ctx_id = *ctx_id;
        assert_ne!(ctx_id, play_id, "task {index} got the play context id");
        assert_ne!(ctx_name, "pie_frame", "task {index} was labeled pie_frame");
        assert_eq!(
            ctx_id, first_id,
            "every task of one scope shares the caller's context"
        );
    }

    profiler.end_frame();
    let graph = profiler.flame_graph(1);
    let filed_under_play = graph.roots.iter().filter(|n| n.name == "pie_frame").any(|node| {
        node.children
            .iter()
            .any(|c| c.name == "other_scope_work" || c.children.iter().any(|g| g.name == "other_scope_work"))
    });
    assert!(
        !filed_under_play,
        "scope work started by another thread during a play frame was filed under pie_frame: {:?}",
        graph.roots
    );
}
