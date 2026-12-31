// SPDX-License-Identifier: MPL-2.0
//! An ordered, deterministic parallel map and fold for sim code (ADR-16119).
//!
//! A lockstep sim may spread a pure per-item pass (a sensor sweep, a per-unit score, a cost field
//! row) over worker threads only when the result cannot depend on how many workers there are or
//! which of them ran what. This module is the one place that promise is kept:
//!
//! - The input is cut into fixed chunks of [`ChunkSize`] items, chosen by the caller and never
//!   derived from the thread or core count, so the chunk boundaries are the same on every machine.
//! - Every chunk runs its items in index order, and the results come back concatenated in chunk
//!   order, whichever worker finished first.
//! - [`ordered_par_fold`] reduces each chunk left to right, then combines the chunk results left to
//!   right on the calling thread. There is no tree reduction whose shape depends on the worker count.
//! - Every chunk, on whichever thread it runs (a pool worker or the caller), starts under the IEEE
//!   default floating-point environment: the FTZ/DAZ guard ([`crate::fpu::ensure_default_fp_env`])
//!   runs at chunk entry, a changed environment is reported the way [`crate::harness`]'s watch
//!   reports one (a `tracing` warning and a count in [`ChunkFpLog`]), and the thread's own setting is
//!   put back when the chunk ends ([`crate::fpu::restore_fp_env`]), also on unwind.
//! - With no pool, a one-thread pool, or a single chunk, the same chunks run in the same order on
//!   the calling thread, so the serial fallback (wasm32 included) gives the same bits.
//!
//! **The output is bit-identical for any worker count only when the closure is a pure function of
//! `(index, item)`**: no shared mutable state, no interior mutability read across items, no RNG
//! other than one seeded from the index, no clock. The fold's bits also depend on [`ChunkSize`]:
//! float addition is not associative, so `((a + b) + c) + d` and `(a + b) + (c + d)` can differ in
//! the last bit, and a different chunk size groups the items differently. Pick the chunk size once,
//! as part of the sim's definition, like the tick rate.
//!
//! ```
//! use regia_detsim::par::{ordered_par_fold, ordered_par_map, ChunkSize};
//!
//! let speeds: Vec<f32> = (0..1000).map(|i| i as f32 * 0.25).collect();
//! let chunk = ChunkSize::new(64).expect("non-zero");
//! // Per-item work: a pure function of the index and the item.
//! let drag = ordered_par_map(&speeds, chunk, |i, v| v * v * 0.01 + i as f32 * 1e-6);
//! assert_eq!(drag.len(), speeds.len());
//! // A reduction whose bits depend on the chunk size but never on the worker count.
//! let total = ordered_par_fold(&drag, chunk, |_, d| *d, |a, b| a + b, 0.0_f32);
//! assert!(total > 0.0);
//! ```

use std::num::NonZeroUsize;
use std::sync::{Mutex, PoisonError};

use crate::fpu::{self, FpCheckPoint, FpEnvReport};

/// The task pool type [`ChunkWorkers::Pool`] borrows (`bevy_tasks`, the engine's pool).
pub use bevy_tasks::TaskPool;

/// The fixed number of items in one chunk. Chosen by the caller as part of the sim's definition;
/// this module never derives it from the thread or core count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChunkSize(NonZeroUsize);

impl ChunkSize {
    /// A chunk of `items` items; `None` when `items` is zero.
    pub const fn new(items: usize) -> Option<Self> {
        match NonZeroUsize::new(items) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }

    /// A chunk of `items` items.
    pub const fn from_nonzero(items: NonZeroUsize) -> Self {
        Self(items)
    }

    /// The item count.
    pub const fn get(self) -> usize {
        self.0.get()
    }

    /// The number of chunks `len` items split into (the last one may be short).
    pub const fn chunk_count(self, len: usize) -> usize {
        len.div_ceil(self.0.get())
    }
}

/// Where the chunks run. Whatever the choice, the output is the same (for a pure closure).
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub enum ChunkWorkers<'p> {
    /// Every chunk on the calling thread, in order.
    Serial,
    /// The process-wide compute pool (`bevy_tasks::ComputeTaskPool`, the one
    /// `regia_core::tasks::ComputePool` and the app schedule use), or [`ChunkWorkers::Serial`] when
    /// it has not been created yet.
    #[default]
    Compute,
    /// A pool the caller owns.
    Pool(&'p TaskPool),
}

impl<'p> ChunkWorkers<'p> {
    /// The pool to spawn on, or `None` to run on the calling thread. A pool with one thread
    /// runs serially: its one worker would only take turns with the caller.
    fn pool(self) -> Option<&'p TaskPool> {
        let pool: &'p TaskPool = match self {
            Self::Serial => return None,
            Self::Compute => &**bevy_tasks::ComputeTaskPool::try_get()?,
            Self::Pool(pool) => pool,
        };
        (pool.thread_num() > 1).then_some(pool)
    }
}

/// One non-default floating-point environment a chunk found and put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkFpChange {
    /// The chunk index, or `None` for the caller's combine pass of [`OrderedPar::fold`].
    pub chunk: Option<usize>,
    /// [`FpCheckPoint::BeforeStep`]: found at chunk entry, inherited from the thread (the chunk
    /// itself ran under the IEEE default). [`FpCheckPoint::AfterStep`]: found at chunk exit, so the
    /// closure changed it while the chunk ran and part of the chunk may have run under it.
    pub point: FpCheckPoint,
    /// What the guard found (its `raw_before` is the changed register).
    pub report: FpEnvReport,
}

/// What the per-chunk floating-point guard found during one call, gathered on the calling thread in
/// chunk order (so it is the same on every run for the same environment).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChunkFpLog {
    chunks: u64,
    corrections: u64,
    during_chunk: u64,
    first: Option<ChunkFpChange>,
    last: Option<ChunkFpChange>,
}

impl ChunkFpLog {
    /// Chunks run (plus one for the combine pass of a fold over a non-empty input).
    pub const fn chunks(&self) -> u64 {
        self.chunks
    }

    /// Checks that found a non-default environment and put the default back (entry or exit).
    pub const fn corrections(&self) -> u64 {
        self.corrections
    }

    /// Corrections found at chunk exit: the closure changed the environment while the chunk ran.
    /// Non-zero is a desync risk the host should report, as with the harness's during-step count.
    pub const fn during_chunk(&self) -> u64 {
        self.during_chunk
    }

    /// The first change found, if any.
    pub const fn first_change(&self) -> Option<ChunkFpChange> {
        self.first
    }

    /// The latest change found, if any.
    pub const fn last_change(&self) -> Option<ChunkFpChange> {
        self.last
    }

    fn record(&mut self, chunk: Option<usize>, fp: SectionFp) {
        self.chunks += 1;
        for (point, report) in [
            (FpCheckPoint::BeforeStep, fp.entry),
            (FpCheckPoint::AfterStep, fp.exit),
        ] {
            if report.was_default() {
                continue;
            }
            let change = ChunkFpChange { chunk, point, report };
            self.corrections += 1;
            if point == FpCheckPoint::AfterStep {
                self.during_chunk += 1;
            }
            self.first.get_or_insert(change);
            self.last = Some(change);
            tracing::warn!(
                chunk,
                point = point.code(),
                raw = report.raw_before,
                "a sim chunk's floating-point environment changed; ran it under the IEEE default and restored the thread's setting after"
            );
        }
    }
}

/// An output plus what the per-chunk floating-point guard found while producing it.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderedRun<O> {
    /// The map's values in index order, or the fold's value.
    pub output: O,
    /// The guard's findings, in chunk order.
    pub fp: ChunkFpLog,
}

/// The ordered parallel executor: a fixed [`ChunkSize`] and a choice of [`ChunkWorkers`].
///
/// The free functions [`ordered_par_map`], [`ordered_par_map_mut`] and [`ordered_par_fold`] use it
/// with [`ChunkWorkers::Compute`] and drop the [`ChunkFpLog`]; use it directly to pick a pool or to
/// read the log.
#[derive(Debug, Clone, Copy)]
pub struct OrderedPar<'p> {
    chunk: ChunkSize,
    workers: ChunkWorkers<'p>,
}

impl<'p> OrderedPar<'p> {
    /// An executor with `chunk`-item chunks on [`ChunkWorkers::Compute`].
    pub const fn new(chunk: ChunkSize) -> Self {
        Self {
            chunk,
            workers: ChunkWorkers::Compute,
        }
    }

    /// The same executor on `workers`.
    pub const fn with_workers(self, workers: ChunkWorkers<'p>) -> Self {
        Self {
            chunk: self.chunk,
            workers,
        }
    }

    /// The chunk size.
    pub const fn chunk(&self) -> ChunkSize {
        self.chunk
    }

    /// Where the chunks run.
    pub const fn workers(&self) -> ChunkWorkers<'p> {
        self.workers
    }

    /// `f(index, item)` for every item, in index order. `index` is the item's index in `items`.
    pub fn map<T, R, F>(&self, items: &[T], f: F) -> OrderedRun<Vec<R>>
    where
        T: Sync,
        R: Send + 'static,
        F: Fn(usize, &T) -> R + Sync,
    {
        let n = self.chunk.get();
        let parts = self.dispatch(items.chunks(n), &|ci, chunk: &[T]| {
            let base = ci * n;
            chunk
                .iter()
                .enumerate()
                .map(|(j, item)| f(base + j, item))
                .collect::<Vec<R>>()
        });
        Self::concat(items.len(), parts)
    }

    /// `f(index, &mut item)` for every item, in index order, collecting what `f` returns. Each item
    /// is reached by exactly one chunk, so `f` may write its own item and nothing else.
    pub fn map_mut<T, R, F>(&self, items: &mut [T], f: F) -> OrderedRun<Vec<R>>
    where
        T: Send,
        R: Send + 'static,
        F: Fn(usize, &mut T) -> R + Sync,
    {
        let n = self.chunk.get();
        let len = items.len();
        let parts = self.dispatch(items.chunks_mut(n), &|ci, chunk: &mut [T]| {
            let base = ci * n;
            chunk
                .iter_mut()
                .enumerate()
                .map(|(j, item)| f(base + j, item))
                .collect::<Vec<R>>()
        });
        Self::concat(len, parts)
    }

    /// Map each item in place, keeping results in caller-owned `items` and the guard readings
    /// in caller-owned `scratch`. The closure may change only its own item. Item and chunk
    /// indices, floating-point guards and serial fallback match [`Self::map_mut`].
    ///
    /// `scratch` is resized to the fixed chunk count and retains its high-water capacity. No
    /// result vectors are constructed; the task pool may still allocate scoped task bookkeeping.
    /// On a pool, the calling thread and up to one helper task per pool thread claim chunks in
    /// index order until none are left, so the number of tasks does not grow with the item count.
    /// After all chunks finish, their guard logs are merged in index order on the caller.
    /// Per-chunk `par_chunk` spans are trace level; callers can time the whole batch separately.
    pub fn map_in_place<T, F>(&self, items: &mut [T], scratch: &mut Vec<ChunkFpLog>, f: F) -> ChunkFpLog
    where
        T: Send,
        F: Fn(usize, &mut T) + Sync,
    {
        let n = self.chunk.get();
        scratch.resize(self.chunk.chunk_count(items.len()), ChunkFpLog::default());
        scratch.fill(ChunkFpLog::default());
        let caller = tracing::Span::current();
        let of = caller.metadata().map_or("", |m| m.name());
        let run = |ci: usize, chunk: &mut [T], log: &mut ChunkFpLog| {
            let _span = tracing::trace_span!(parent: &caller, "par_chunk", of, index = ci).entered();
            let (_, fp) = guarded(|| {
                for (j, item) in chunk.iter_mut().enumerate() {
                    f(ci * n + j, item);
                }
            });
            log.record(Some(ci), fp);
        };
        let pool = (scratch.len() > 1).then(|| self.workers.pool()).flatten();
        match pool {
            None => {
                for (ci, (chunk, log)) in items.chunks_mut(n).zip(scratch.iter_mut()).enumerate() {
                    run(ci, chunk, log);
                }
            }
            Some(pool) => {
                // Workers claim the next chunk from one shared iterator instead of each chunk being
                // its own task. The calling thread claims too, so a batch whose helpers start late
                // (pool threads busy with other systems) still finishes at about serial speed, and a
                // helper that starts after the last claim returns at once. The lock covers only the
                // claim; every chunk still writes its own slice and log, so the merge below is the
                // same whichever thread ran which chunk.
                let helpers = (scratch.len() - 1).min(pool.thread_num());
                let queue = Mutex::new(items.chunks_mut(n).zip(scratch.iter_mut()).enumerate());
                let claim = || {
                    loop {
                        let next = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
                        let Some((ci, (chunk, log))) = next else {
                            return;
                        };
                        run(ci, chunk, log);
                    }
                };
                let claim = &claim;
                let _ = pool.scope(|scope| {
                    for _ in 0..helpers {
                        scope.spawn(async move { claim() });
                    }
                    // The caller's share runs as a scope-thread task, which the waiting thread polls
                    // before it looks at the shared queue, and whose panic the scope propagates.
                    scope.spawn_on_scope(async move { claim() });
                });
            }
        }
        let mut merged = ChunkFpLog::default();
        for log in scratch.iter() {
            merged.chunks += log.chunks;
            merged.corrections += log.corrections;
            merged.during_chunk += log.during_chunk;
            if merged.first.is_none() {
                merged.first = log.first;
            }
            if log.last.is_some() {
                merged.last = log.last;
            }
        }
        merged
    }

    /// Fold `items` in a fixed shape: each chunk reduces its own values left to right
    /// (`combine(combine(map(i0), map(i1)), map(i2))...`), then the calling thread folds the chunk
    /// values left to right onto `init` (`combine(combine(init, c0), c1)...`). An empty input
    /// returns `init`. The shape depends on the chunk size, never on the worker count.
    pub fn fold<T, R, M, C>(&self, items: &[T], map: M, combine: C, init: R) -> OrderedRun<R>
    where
        T: Sync,
        R: Send + 'static,
        M: Fn(usize, &T) -> R + Sync,
        C: Fn(R, R) -> R + Sync,
    {
        let n = self.chunk.get();
        let parts = self.dispatch(items.chunks(n), &|ci, chunk: &[T]| {
            let base = ci * n;
            chunk.iter().enumerate().fold(None, |acc, (j, item)| {
                let value = map(base + j, item);
                Some(match acc {
                    None => value,
                    Some(acc) => combine(acc, value),
                })
            })
        });
        let mut fp = ChunkFpLog::default();
        let mut partials = Vec::with_capacity(parts.len());
        for (ci, (partial, chunk_fp)) in parts.into_iter().enumerate() {
            fp.record(Some(ci), chunk_fp);
            partials.push(partial);
        }
        if partials.is_empty() {
            return OrderedRun { output: init, fp };
        }
        let (output, combine_fp) = guarded(|| partials.into_iter().flatten().fold(init, &combine));
        fp.record(None, combine_fp);
        OrderedRun { output, fp }
    }

    /// Run `job(chunk_index, chunk)` for every chunk, each under the floating-point guard and a
    /// `par_chunk` span, and return the results in chunk order.
    fn dispatch<C, O, I, J>(&self, chunks: I, job: &J) -> Vec<(O, SectionFp)>
    where
        I: ExactSizeIterator<Item = C>,
        C: Send,
        O: Send + 'static,
        J: Fn(usize, C) -> O + Sync,
    {
        let caller = tracing::Span::current();
        let of = caller.metadata().map_or("", |m| m.name());
        let caller = &caller;
        let run = move |index: usize, chunk: C| {
            let _span = tracing::info_span!(parent: caller, "par_chunk", of, index).entered();
            guarded(|| job(index, chunk))
        };
        let pool = if chunks.len() > 1 {
            self.workers.pool()
        } else {
            None
        };
        match pool {
            None => chunks
                .enumerate()
                .map(|(index, chunk)| run(index, chunk))
                .collect(),
            Some(pool) => {
                let run = &run;
                pool.scope(|scope| {
                    for (index, chunk) in chunks.enumerate() {
                        scope.spawn(async move { run(index, chunk) });
                    }
                })
            }
        }
    }

    /// Concatenate per-chunk value vectors in chunk order and gather their guard findings.
    fn concat<R>(len: usize, parts: Vec<(Vec<R>, SectionFp)>) -> OrderedRun<Vec<R>> {
        let mut output = Vec::with_capacity(len);
        let mut fp = ChunkFpLog::default();
        for (ci, (values, chunk_fp)) in parts.into_iter().enumerate() {
            fp.record(Some(ci), chunk_fp);
            output.extend(values);
        }
        OrderedRun { output, fp }
    }
}

/// `f(index, item)` for every item of `items`, in index order, with `chunk`-item chunks spread over
/// the compute pool (serially when there is none). Bit-identical for any worker count when `f` is a
/// pure function of `(index, item)`; see the [module docs](self).
pub fn ordered_par_map<T, R, F>(items: &[T], chunk: ChunkSize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send + 'static,
    F: Fn(usize, &T) -> R + Sync,
{
    OrderedPar::new(chunk).map(items, f).output
}

/// [`ordered_par_map`] over mutable items: `f` may write the item it is given and returns a value
/// per item. Bit-identical for any worker count when `f` is a pure function of `(index, item)`.
pub fn ordered_par_map_mut<T, R, F>(items: &mut [T], chunk: ChunkSize, f: F) -> Vec<R>
where
    T: Send,
    R: Send + 'static,
    F: Fn(usize, &mut T) -> R + Sync,
{
    OrderedPar::new(chunk).map_mut(items, f).output
}

/// Fold `items` in a shape fixed by `chunk` alone (see [`OrderedPar::fold`]): per-chunk left folds
/// of `map`'s values, then a left fold of the chunk values onto `init` on the calling thread. The
/// bits can change with `chunk` (float addition is not associative) but never with the worker
/// count, when `map` and `combine` are pure.
pub fn ordered_par_fold<T, R, M, C>(items: &[T], chunk: ChunkSize, map: M, combine: C, init: R) -> R
where
    T: Sync,
    R: Send + 'static,
    M: Fn(usize, &T) -> R + Sync,
    C: Fn(R, R) -> R + Sync,
{
    OrderedPar::new(chunk).fold(items, map, combine, init).output
}

/// The guard's two readings around one guarded section.
#[derive(Debug, Clone, Copy)]
struct SectionFp {
    entry: FpEnvReport,
    exit: FpEnvReport,
}

/// Puts the thread's floating-point setting back when dropped, including on unwind.
pub(crate) struct RestoreFpEnv(pub(crate) FpEnvReport);

impl Drop for RestoreFpEnv {
    fn drop(&mut self) {
        fpu::restore_fp_env(&self.0);
    }
}

/// Run `body` under the IEEE default environment and hand the thread its own setting back after.
fn guarded<O>(body: impl FnOnce() -> O) -> (O, SectionFp) {
    let entry = fpu::ensure_default_fp_env();
    let restore = RestoreFpEnv(entry);
    let out = body();
    let exit = fpu::ensure_default_fp_env();
    drop(restore);
    (out, SectionFp { entry, exit })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(n: usize) -> ChunkSize {
        ChunkSize::new(n).expect("non-zero chunk")
    }

    #[test]
    fn chunk_size_rejects_zero_and_counts_chunks() {
        assert_eq!(ChunkSize::new(0), None);
        assert_eq!(chunk(4).get(), 4);
        assert_eq!(chunk(4).chunk_count(0), 0);
        assert_eq!(chunk(4).chunk_count(4), 1);
        assert_eq!(chunk(4).chunk_count(9), 3);
        let nz = NonZeroUsize::MIN;
        assert_eq!(ChunkSize::from_nonzero(nz).get(), 1);
    }

    #[test]
    fn empty_input_gives_empty_map_and_init_fold() {
        let items: [u32; 0] = [];
        let run = OrderedPar::new(chunk(8)).map(&items, |i, v| i as u32 + v);
        assert!(run.output.is_empty());
        assert_eq!(run.fp.chunks(), 0);
        let fold = OrderedPar::new(chunk(8)).fold(&items, |_, v| *v, |a, b| a + b, 7);
        assert_eq!(fold.output, 7);
        assert_eq!(fold.fp.chunks(), 0);
        let mut none: [u32; 0] = [];
        assert!(ordered_par_map_mut(&mut none, chunk(3), |_, v| *v).is_empty());
    }

    #[test]
    fn global_index_crosses_chunk_boundaries() {
        let items: Vec<u32> = (0..23).collect();
        for n in [1, 4, 22, 23, 24, 1000] {
            let out = ordered_par_map(&items, chunk(n), |i, v| (i, *v));
            assert_eq!(out.len(), items.len(), "chunk {n}");
            assert!(out.iter().all(|&(i, v)| i as u32 == v), "chunk {n}: {out:?}");
        }
    }

    #[test]
    fn map_mut_writes_each_item_once() {
        let mut items = vec![1u64; 37];
        let out = ordered_par_map_mut(&mut items, chunk(5), |i, v| {
            *v += i as u64;
            *v * 2
        });
        assert_eq!(items, (1..=37).collect::<Vec<u64>>());
        assert_eq!(out, (1..=37).map(|v| v * 2).collect::<Vec<u64>>());
    }

    #[test]
    fn fold_shape_is_left_to_right_per_chunk_then_across_chunks() {
        // A non-commutative, non-associative combine records the exact shape.
        let items: Vec<u32> = (0..5).collect();
        let fold = OrderedPar::new(chunk(2)).with_workers(ChunkWorkers::Serial).fold(
            &items,
            |i, _| format!("{i}"),
            |a, b| format!("({a}{b})"),
            String::from("s"),
        );
        assert_eq!(fold.output, "(((s(01))(23))4)");
        // One record per chunk plus the combine pass.
        assert_eq!(fold.fp.chunks(), 4);
    }
}
