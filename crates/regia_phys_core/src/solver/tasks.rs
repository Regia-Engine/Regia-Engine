// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/parallel_for.c and src/scheduler.c (mapped onto a host-supplied scoped task executor), MIT licence.
//! Scoped parallel task execution for [`crate::Mode::Fast`] steps.
//!
//! [`crate::Mode::Strict`] never calls a [`TaskExecutor`] and runs with no task pool at all.
//! [`crate::Mode::Fast`] uses a [`TaskExecutor`] only when `worker_count > 1`; every stage merges
//! per-worker outputs in ascending index order so results never depend on thread count.
//!
//! This crate never creates threads. With the optional `parallel` feature, the host registers its
//! own pool-backed executor once with [`set_default_executor`] and [`crate::World::step`] uses it;
//! [`crate::World::step_with`] takes one per call.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Maximum workers supported by the physics world (matches Box3D's `B3_MAX_WORKERS`).
pub const MAX_WORKERS: usize = 64;

/// Scoped parallel task runner (Box3D's `b3StageParallelFor` / `b3Scheduler` mapping).
///
/// Every call completes all spawned work before returning. Implementations must guarantee that up
/// to [`TaskExecutor::max_concurrency`] workers invoked by [`TaskExecutor::run_workers`] can make
/// progress concurrently without deadlocking (even when workers synchronize at a stage barrier).
///
/// The solver's stage session needs one ordering rule on top: worker `0` must never wait for
/// another worker to return before it starts (running it on the calling thread satisfies this). Workers `1..` may start late, be descheduled at any
/// point, or run only after worker `0` has returned: worker `0` claims every block no other worker
/// took, and a worker that starts after the session ends returns at once. An executor that runs a
/// worker `k > 0` to completion before starting worker `0` never terminates.
pub trait TaskExecutor: Sync {
    /// Maximum number of concurrent workers that can make forward progress simultaneously.
    fn max_concurrency(&self) -> usize;

    /// Execute `f(worker_index)` concurrently for `worker_index` in `0..actual`, where
    /// `actual = worker_count.clamp(1, self.max_concurrency())`, waiting until all workers return.
    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync));

    /// Partition `0..item_count` into contiguous blocks of at least `min_range` items (using
    /// Box3D's `32 * worker_count` max-blocks heuristic) and execute `f(start, end, worker_index)`
    /// across at most `worker_count` concurrent tasks.
    fn parallel_for(
        &self,
        item_count: usize,
        min_range: usize,
        worker_count: usize,
        f: &(dyn Fn(usize, usize, usize) + Sync),
    ) {
        if item_count == 0 {
            return;
        }
        let min_range = min_range.max(1);
        let workers = worker_count.clamp(1, self.max_concurrency().max(1));
        if workers <= 1 || item_count <= min_range {
            f(0, item_count, 0);
            return;
        }
        let (block_size, block_count, task_count) = block_partition(item_count, min_range, workers);
        if task_count <= 1 {
            f(0, item_count, 0);
            return;
        }
        let next_block = AtomicUsize::new(0);
        self.run_workers(task_count, &|worker_index| loop {
            let block = next_block.fetch_add(1, Ordering::Relaxed);
            if block >= block_count {
                break;
            }
            let start = block * block_size;
            let end = (start + block_size).min(item_count);
            f(start, end, worker_index);
        });
    }
}

/// Box3D's `b3StageParallelFor` block sizing: target up to 32 blocks per worker so work stealing
/// balances uneven ranges while keeping atomic sync overhead bounded.
#[inline]
pub(crate) fn block_partition(
    item_count: usize,
    min_range: usize,
    worker_count: usize,
) -> (usize, usize, usize) {
    block_partition_with_factor(item_count, min_range, worker_count, 32)
}

/// Partition `item_count` into contiguous blocks of at least `min_range` items, targeting at most
/// `blocks_per_worker * worker_count` blocks to balance work stealing against atomic contention.
#[inline]
pub(crate) fn block_partition_with_factor(
    item_count: usize,
    min_range: usize,
    worker_count: usize,
    blocks_per_worker: usize,
) -> (usize, usize, usize) {
    let min_range = min_range.max(1);
    let workers = worker_count.clamp(1, MAX_WORKERS);
    let max_block_count = blocks_per_worker.max(1).saturating_mul(workers);
    let block_size = if item_count <= min_range.saturating_mul(max_block_count) {
        min_range
    } else {
        item_count.div_ceil(max_block_count)
    };
    let block_count = item_count.div_ceil(block_size);
    let task_count = workers.min(block_count).max(1);
    (block_size, block_count, task_count)
}

/// Single-threaded executor that runs all work inline on the calling thread with no task pool.
#[derive(Clone, Copy, Debug, Default)]
pub struct SerialExecutor;

impl TaskExecutor for SerialExecutor {
    #[inline]
    fn max_concurrency(&self) -> usize {
        1
    }

    #[inline]
    fn run_workers(&self, _worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        f(0);
    }
}

/// The executor [`crate::World::step`] uses for a [`crate::Mode::Fast`] stage that asks for more
/// than one worker; empty until a host calls [`set_default_executor`].
#[cfg(feature = "parallel")]
static DEFAULT_EXECUTOR: std::sync::OnceLock<&'static dyn TaskExecutor> = std::sync::OnceLock::new();

/// Registers the executor that [`crate::World::step`] (and the other entry points without an
/// explicit executor) uses for [`crate::Mode::Fast`] stages with `worker_count > 1`.
///
/// The host owns the thread pool: this crate never creates threads, so a lockstep build links no
/// task runtime. The first registration wins for the life of the process; returns `false` when an
/// executor was already registered (the earlier one stays). Without the `parallel` feature the
/// executor is never used and `Fast` steps run on the calling thread. The state hash is the same
/// bits for every executor and worker count.
#[must_use = "returns false when another executor was already registered"]
pub fn set_default_executor(executor: &'static dyn TaskExecutor) -> bool {
    #[cfg(feature = "parallel")]
    {
        DEFAULT_EXECUTOR.set(executor).is_ok()
    }
    #[cfg(not(feature = "parallel"))]
    {
        let _ = executor;
        false
    }
}

/// Run `f` with the default executor for `Mode::Fast` when the caller called [`crate::World::step`]
/// without an explicit executor.
///
/// When `worker_count <= 1`, the `parallel` feature is off or no host registered an executor with
/// [`set_default_executor`], this uses [`SerialExecutor`]. The registered executor is only handed
/// to `f`; a stage calls it only when it has enough work to split across workers.
#[inline]
pub(crate) fn with_fast_executor<R>(worker_count: usize, f: impl FnOnce(&dyn TaskExecutor) -> R) -> R {
    if worker_count <= 1 {
        return f(&SerialExecutor);
    }
    #[cfg(feature = "parallel")]
    if let Some(executor) = DEFAULT_EXECUTOR.get() {
        return f(*executor);
    }
    f(&SerialExecutor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_partition_covers_every_item() {
        for workers in [1, 2, 4, 8, 16] {
            for items in [1, 3, 16, 100, 1024, 20_000] {
                let (size, count, tasks) = block_partition(items, 8, workers);
                assert!(size >= 8);
                assert!(size * count >= items);
                assert!(tasks >= 1 && tasks <= workers);
            }
        }
    }

    #[test]
    fn serial_executor_covers_full_range() {
        let sum = AtomicUsize::new(0);
        SerialExecutor.parallel_for(100, 7, 8, &|start, end, worker| {
            assert_eq!(worker, 0);
            for i in start..end {
                sum.fetch_add(i, Ordering::Relaxed);
            }
        });
        assert_eq!(sum.load(Ordering::Relaxed), 4950);
    }

    /// Runs worker `0` on the calling thread and workers `1..` on scoped threads.
    struct ScopedThreads(usize);

    impl TaskExecutor for ScopedThreads {
        fn max_concurrency(&self) -> usize {
            self.0
        }

        fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
            let actual = worker_count.clamp(1, self.0);
            std::thread::scope(|scope| {
                for worker in 1..actual {
                    scope.spawn(move || f(worker));
                }
                f(0);
            });
        }
    }

    #[test]
    fn threaded_executor_covers_range_at_every_worker_count() {
        let exec = ScopedThreads(8);
        for workers in [1, 2, 4, 8, 16] {
            let sum = AtomicUsize::new(0);
            let max_worker = AtomicUsize::new(0);
            exec.parallel_for(1_000, 8, workers, &|start, end, worker| {
                max_worker.fetch_max(worker, Ordering::Relaxed);
                let mut local = 0usize;
                for i in start..end {
                    local += i;
                }
                sum.fetch_add(local, Ordering::Relaxed);
            });
            assert_eq!(sum.load(Ordering::Relaxed), 999 * 1000 / 2);
            assert!(max_worker.load(Ordering::Relaxed) < workers.min(exec.max_concurrency()));
        }
    }
}
