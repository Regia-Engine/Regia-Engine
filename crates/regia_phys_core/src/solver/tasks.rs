// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/parallel_for.c and src/scheduler.c (mapped onto bevy_tasks scoped tasks), MIT licence.
//! Scoped parallel task execution for [`crate::Mode::Fast`] steps.
//!
//! [`crate::Mode::Strict`] never calls a [`TaskExecutor`] and runs with no task pool at all.
//! [`crate::Mode::Fast`] uses a [`TaskExecutor`] only when `worker_count > 1`; every stage merges
//! per-worker outputs in ascending index order so results never depend on thread count.
//!
//! When the optional `parallel` feature is enabled, `BevyTaskExecutor` executes scoped tasks on
//! an existing `bevy_tasks::TaskPool` without creating any extra thread pool.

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
/// another worker to return before it starts (running it on the calling thread, as
/// `BevyTaskExecutor` does, satisfies this). Workers `1..` may start late, be descheduled at any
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

/// Scoped task executor backed by an existing `bevy_tasks::TaskPool` (no new thread pool).
///
/// Worker `0` runs on the calling thread while workers `1..actual` run as scoped tasks on the
/// pool; all tasks finish before `run_workers` returns.
#[cfg(feature = "parallel")]
#[derive(Clone, Copy)]
pub struct BevyTaskExecutor<'a> {
    pool: &'a bevy_tasks::TaskPool,
}

#[cfg(feature = "parallel")]
impl<'a> BevyTaskExecutor<'a> {
    /// Wrap `pool` as a [`TaskExecutor`].
    #[must_use]
    pub const fn new(pool: &'a bevy_tasks::TaskPool) -> Self {
        Self { pool }
    }
}

#[cfg(feature = "parallel")]
impl TaskExecutor for BevyTaskExecutor<'_> {
    #[inline]
    fn max_concurrency(&self) -> usize {
        // det-scan: allow(arch_cfg): bevy_tasks runs single-threaded on wasm32
        #[cfg(target_arch = "wasm32")]
        {
            1
        }
        // det-scan: allow(arch_cfg): bevy_tasks runs multi-threaded on native targets
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Calling thread (worker 0) plus `pool.thread_num()` pool workers.
            self.pool.thread_num().saturating_add(1).clamp(1, MAX_WORKERS)
        }
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let actual = worker_count.clamp(1, self.max_concurrency());
        if actual <= 1 {
            f(0);
            return;
        }
        // det-scan: allow(arch_cfg): bevy_tasks multi-threaded scope is native-only
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.scope(|scope| {
                for worker_index in 1..actual {
                    scope.spawn(async move {
                        f(worker_index);
                    });
                }
                f(0);
            });
        }
        // det-scan: allow(arch_cfg): wasm32 fallback runs single-threaded
        #[cfg(target_arch = "wasm32")]
        {
            f(0);
        }
    }
}

/// Resolves the global pool only when a stage asks for concurrent work.
#[cfg(feature = "parallel")]
struct DefaultPool;

#[cfg(feature = "parallel")]
impl DefaultPool {
    fn executor() -> BevyTaskExecutor<'static> {
        let pool = bevy_tasks::ComputeTaskPool::get_or_init(|| {
            let threads = std::thread::available_parallelism()
                .map_or(1, usize::from)
                .clamp(1, MAX_WORKERS);
            bevy_tasks::TaskPoolBuilder::new()
                .num_threads(threads)
                .thread_name("regia-phys-compute".to_owned())
                .build()
        });
        BevyTaskExecutor::new(pool)
    }
}

#[cfg(feature = "parallel")]
impl TaskExecutor for DefaultPool {
    fn max_concurrency(&self) -> usize {
        Self::executor().max_concurrency()
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        Self::executor().run_workers(worker_count, f);
    }
}

/// Run `f` with the default executor for `Mode::Fast` when the caller called [`crate::World::step`]
/// without an explicit executor.
///
/// When `worker_count <= 1` or the `parallel` feature is off, this uses [`SerialExecutor`] without
/// touching or initializing any task pool. When `parallel` is enabled and `worker_count > 1`, it
/// resolves `bevy_tasks::ComputeTaskPool` on the first parallel stage, initializing it once with
/// the hardware thread count if the engine has not initialized it yet.
#[inline]
pub(crate) fn with_fast_executor<R>(worker_count: usize, f: impl FnOnce(&dyn TaskExecutor) -> R) -> R {
    if worker_count <= 1 {
        return f(&SerialExecutor);
    }
    #[cfg(feature = "parallel")]
    {
        f(&DefaultPool)
    }
    #[cfg(not(feature = "parallel"))]
    {
        f(&SerialExecutor)
    }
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

    #[cfg(feature = "parallel")]
    #[test]
    fn bevy_task_executor_covers_range_at_every_worker_count() {
        let pool = bevy_tasks::TaskPoolBuilder::new().num_threads(8).build();
        let exec = BevyTaskExecutor::new(&pool);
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
