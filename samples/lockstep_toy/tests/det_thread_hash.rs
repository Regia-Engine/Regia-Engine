// SPDX-License-Identifier: MIT-0
//! The toy's lockstep rows stay identical at one thread and at 2, 4 and 8.

use lockstep_toy::headless_app;
use regia::app::{ScheduleExecutor, ScheduleExecutorSetting};
use regia::framework::desync_hash::{MAX_TRACE_ROWS, desync_rows};

fn rows(app: &regia::prelude::App) -> Vec<(u64, Vec<u64>)> {
    desync_rows(app.world(), None, MAX_TRACE_ROWS)
        .map(|r| r.rows.into_iter().map(|row| (row.tick, row.words)).collect())
        .unwrap_or_default()
}

fn trace(threads: Option<usize>) -> Vec<Vec<(u64, Vec<u64>)>> {
    let mut app = headless_app(0, 0).expect("app");
    match threads {
        None => {
            app.set_schedule_executor(ScheduleExecutor::SingleThreaded);
        }
        Some(n) => {
            app.set_schedule_executor(ScheduleExecutor::DeterministicParallel);
            app.world_mut()
                .resource_mut::<ScheduleExecutorSetting>()
                .deterministic_threads = n;
        }
    }
    app.finish_plugins();
    let mut out = Vec::with_capacity(64);
    for _ in 0..64 {
        app.update();
        out.push(rows(&app));
    }
    out
}

#[test]
fn sim_hash_matches_at_thread_counts() {
    let reference = trace(None);
    assert!(
        reference.last().is_some_and(|rows| !rows.is_empty()),
        "no lockstep rows"
    );
    for threads in [1usize, 2, 4, 8] {
        let hashes = trace(Some(threads));
        assert_eq!(hashes, reference, "lockstep_toy at {threads} threads diverged");
    }
}
