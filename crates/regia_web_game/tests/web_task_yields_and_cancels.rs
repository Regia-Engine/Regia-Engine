// SPDX-License-Identifier: MPL-2.0
//! `web_task_yields_and_cancels` (spec 141 § 4, plan W01, ADR-11334), native half.
//!
//! An injected bounded cooperative task makes progress only inside queue turns (one browser turn each),
//! a small poll budget cannot starve a second task, cancellation prevents installation even when the
//! value is already computed, and the crate's runtime source uses no blocking executor, thread or clock
//! read. The browser half (`tests/browser_web_game.rs`) drives a queue from real browser macrotasks.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use regia_web_game::tasks::{CancelToken, LateCompletions, Refused, TaskQueue, oneshot, yield_now};

/// Sets its flag when dropped: proves a cancelled future was dropped (its browser request aborted).
struct DropFlag(Rc<Cell<bool>>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

#[test]
fn web_task_yields_and_cancels() {
    let late = LateCompletions::new();
    let mut queue = TaskQueue::<Vec<String>>::new(late.clone());
    let progress = Rc::new(Cell::new(0u32));
    let worker_progress = progress.clone();
    let worker = queue.spawn(
        CancelToken::new(),
        async move {
            for _ in 0..6 {
                worker_progress.set(worker_progress.get() + 1);
                yield_now().await;
            }
            "worker".to_owned()
        },
        |out: &mut Vec<String>, v| out.push(v),
    );
    assert!(worker.is_ok());
    // A second task that is ready on its first poll: with a budget of one poll per turn it must still
    // run within two turns (round robin), not after the worker finishes.
    let quick = queue.spawn(CancelToken::new(), async { "quick".to_owned() }, |out, v| {
        out.push(v)
    });
    assert!(quick.is_ok());
    // A task with a browser request in flight, cancelled after two turns.
    let dropped = Rc::new(Cell::new(false));
    let guard = DropFlag(dropped.clone());
    let (port, completion) = oneshot::<String>(&late);
    let cancel = CancelToken::new();
    let cancelled = queue.spawn(
        cancel.clone(),
        async move {
            let _guard = guard;
            completion.await
        },
        |out, v| out.push(format!("cancelled:{v}")),
    );
    assert!(cancelled.is_ok());
    // A task whose value is ready but which is cancelled before any turn polls it.
    let ready_cancel = CancelToken::new();
    let ready = queue.spawn(ready_cancel.clone(), async { "ready".to_owned() }, |out, v| {
        out.push(v)
    });
    assert!(ready.is_ok());
    ready_cancel.cancel();

    let mut out = Vec::new();
    let mut progress_per_turn = Vec::new();
    let mut turns = 0;
    while queue.pending() > 0 {
        let report = queue.turn(&mut out, 1);
        assert!(report.polled <= 1, "turn {turns}: {report:?}");
        progress_per_turn.push(progress.get());
        if turns == 2 {
            cancel.cancel();
        }
        turns += 1;
        assert!(turns < 64, "the queue never drained: {queue:?}");
    }
    // The worker yielded six times: it needed at least seven polls, one per turn.
    assert!(turns >= 7, "{turns}");
    assert_eq!(progress.get(), 6);
    let increases = progress_per_turn.windows(2).filter(|w| w[1] > w[0]).count();
    assert_eq!(increases, 5, "{progress_per_turn:?}");
    assert_eq!(out, vec!["quick".to_owned(), "worker".to_owned()]);
    assert!(dropped.get(), "the cancelled task's future was dropped");
    assert_eq!(port.deliver("late".to_owned()), Err(Refused::Closed));
    assert_eq!(late.count(), 1);
    let totals = queue.totals();
    assert_eq!(totals.spawned, 4);
    assert_eq!(totals.installed, 2);
    assert_eq!(totals.cancelled, 2);
    assert_eq!(totals.turns, turns);
}

#[test]
fn a_cancelled_task_whose_value_completes_in_the_same_turn_does_not_install() {
    let mut queue = TaskQueue::<u32>::default();
    let cancel = CancelToken::new();
    let cancel_inside = cancel.clone();
    let spawned = queue.spawn(
        cancel.clone(),
        async move {
            // The work finishes, but the page cancelled it during the same turn.
            cancel_inside.cancel();
            5u32
        },
        |sum: &mut u32, v| *sum += v,
    );
    assert!(spawned.is_ok());
    let mut sum = 0;
    let report = queue.turn(&mut sum, 4);
    assert_eq!((report.polled, report.installed, report.cancelled), (1, 0, 1));
    assert_eq!(sum, 0);
    assert_eq!(queue.pending(), 0);
}

/// Runtime source lines (comments stripped) of this crate.
fn runtime_source() -> Vec<(String, usize, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut lines = Vec::new();
    let mut entries: Vec<_> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries.filter_map(Result::ok).map(|e| e.path()).collect(),
        Err(error) => panic!("read {}: {error}", dir.display()),
    };
    entries.sort();
    for path in entries {
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => panic!("read {}: {error}", path.display()),
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Stop at the unit-test module: tests may use whatever they need natively.
        for (index, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("#[cfg(test)]") {
                break;
            }
            let code = line.split("//").next().unwrap_or("");
            lines.push((name.clone(), index + 1, code.to_owned()));
        }
    }
    lines
}

#[test]
fn the_browser_runtime_uses_no_blocking_executor_thread_or_wall_clock() {
    const FORBIDDEN: &[&str] = &[
        "block_on",
        "thread::spawn",
        "thread::sleep",
        "Instant::now",
        "SystemTime::now",
        "recv()",
        "recv_timeout",
        "Condvar",
        "park(",
        "std::fs::",
        "std::net::",
        "pace_frame",
        "sleep_until",
    ];
    let lines = runtime_source();
    assert!(lines.iter().any(|(file, _, _)| file == "tasks.rs"));
    assert!(lines.iter().any(|(file, _, _)| file == "web.rs"));
    let hits: Vec<String> = lines
        .iter()
        .flat_map(|(file, line, code)| {
            FORBIDDEN
                .iter()
                .filter(|token| code.contains(*token))
                .map(move |token| format!("{file}:{line}: `{token}` in `{}`", code.trim()))
        })
        .collect();
    assert!(
        hits.is_empty(),
        "blocking or clock calls on the browser path:\n{}",
        hits.join("\n")
    );
}
