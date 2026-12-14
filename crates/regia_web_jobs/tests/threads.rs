// SPDX-License-Identifier: MPL-2.0
//! Native checks of the worker-job seam under real concurrency (spec 141 § 4). The browser checks of the two
//! wasm artifacts are in `browser_threads.rs`.

use regia_web_jobs::fixture::FixtureGame;
use regia_web_jobs::jobs::ThreadExecutor;
use regia_web_jobs::{CooperativeExecutor, FallbackReason, Phase, Startup, Variant};

fn single(seed: u64) -> regia_web_jobs::fixture::FixtureReport {
    let mut g = FixtureGame::new(seed);
    let mut ex = CooperativeExecutor::new(4);
    for _ in 0..FixtureGame::TICKS * 4 {
        if g.frame(&mut ex) {
            break;
        }
    }
    g.report()
}

/// Same seed on OS worker threads and on the cooperative executor: identical state and installation order.
#[test]
fn web_threads_state_matches_single_native_executors() {
    for seed in [1u64, 7, 0xdead_beef] {
        let mut g = FixtureGame::new(seed);
        let Ok(mut ex) = ThreadExecutor::new(3) else {
            panic!("spawn worker threads")
        };
        for _ in 0..FixtureGame::TICKS {
            g.frame(&mut ex);
        }
        // Joining the threads guarantees every dispatched job finished; one more frame installs the rest.
        assert_eq!(ex.shutdown(), 3);
        let mut idle = CooperativeExecutor::new(1);
        assert!(g.frame(&mut idle), "everything settles after the join");
        let threaded = g.report();
        let run = g.run_facts();
        assert_eq!(threaded, single(seed), "seed {seed}");
        assert_eq!(run.ran_on_main, 0, "every installed job ran on a worker thread");
        assert!(run.executors.iter().all(|&e| e >= 1), "{:?}", run.executors);
        assert!(!threaded.cancelled.is_empty());
        assert!(
            threaded
                .install_order
                .iter()
                .all(|s| !threaded.cancelled.contains(s))
        );
    }
}

/// The three fallback paths each commit single once and allow one game initialization.
#[test]
fn web_threads_fallback_paths_select_single_once() {
    let iso = regia_web_jobs::Capabilities {
        cross_origin_isolated: true,
        shared_memory: true,
        workers: true,
        hardware_concurrency: Some(8.0),
    };
    let plain = regia_web_jobs::Capabilities {
        cross_origin_isolated: false,
        ..iso
    };
    let blocked = regia_web_jobs::Capabilities {
        shared_memory: false,
        ..iso
    };
    for (caps, reason) in [
        (plain, FallbackReason::NotIsolated),
        (blocked, FallbackReason::SharedMemoryBlocked),
    ] {
        let mut s = Startup::new(&caps);
        assert_eq!(s.reason(), Some(reason));
        assert_eq!(s.init_game(), Ok(Variant::Single));
        assert!(s.init_game().is_err());
        assert_eq!(
            (s.single_selected(), s.game_inits(), s.threaded_teardowns()),
            (1, 1, 0)
        );
    }
    let mut s = Startup::new(&iso);
    assert_eq!(s.worker_failed(), Ok(Phase::TearingDownThreaded));
    assert!(s.init_game().is_err(), "no game on the failed shared instance");
    assert_eq!(s.threaded_torn_down(), Ok(Phase::Committed(Variant::Single)));
    assert_eq!(s.init_game(), Ok(Variant::Single));
    assert_eq!(
        (s.single_selected(), s.game_inits(), s.threaded_teardowns()),
        (1, 1, 1)
    );
}

fn faulting_job(_: &[u8], _: &regia_web_jobs::Cancel) -> Result<Vec<u8>, regia_web_jobs::JobError> {
    panic!("regression fixture: this job faults on purpose")
}

fn echo_job(input: &[u8], _: &regia_web_jobs::Cancel) -> Result<Vec<u8>, regia_web_jobs::JobError> {
    Ok(input.to_vec())
}

/// Native fault-recovery check: a job that faults on an executor thread (a panic here, a wasm trap on a Web
/// Worker) must still finish its slot with an error, so later completions install in order behind it.
#[test]
fn a_faulting_job_finishes_with_an_error_and_later_jobs_still_install() {
    let fault = regia_web_jobs::JobKind {
        name: "fault",
        run: faulting_job,
    };
    let echo = regia_web_jobs::JobKind {
        name: "echo",
        run: echo_job,
    };
    let Ok(mut ex) = ThreadExecutor::new(1) else {
        panic!("spawn worker thread")
    };
    let mut q = regia_web_jobs::JobQueue::new(regia_web_jobs::Limits::default());
    assert!(q.submit(&mut ex, fault, vec![0]).is_ok());
    for i in 1..=3u8 {
        assert!(q.submit(&mut ex, echo, vec![i]).is_ok());
    }
    // Joining guarantees every job the thread could run has run (fixed steps, no clock).
    ex.shutdown();
    let mut got = Vec::new();
    q.install_ready(|c| got.push((c.handle.seq, c.kind, c.result.is_ok())));
    assert_eq!(
        got,
        vec![
            (0, "fault", false),
            (1, "echo", true),
            (2, "echo", true),
            (3, "echo", true)
        ],
        "the faulted head installs as an error and does not stall the queue"
    );
    assert_eq!(q.in_flight(), 0);
}
