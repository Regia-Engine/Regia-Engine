// SPDX-License-Identifier: MPL-2.0
//! Many [`DetSpatial`] queries in one call, on one thread or many (ADR-16072).
//!
//! Fill a [`SpatialBatch`] with [`SpatialQuery`] values, run it against an index, read the answers
//! back by query number. Each query applies a standard exact test (documented on its constructor)
//! and an optional host filter, so the answer is a list of [`SpatialHit`] instead of candidates.
//!
//! The work is cut into chunks of [`BATCH_CHUNK`] queries, whatever the worker count, and a
//! [`TaskExecutor`] runs the chunks in any order on any thread. A query's answer depends only on
//! the index and the query, and answers are merged in query order, so every executor gives the same
//! bits: a lockstep step may pass [`crate::SerialExecutor`] on one machine and a thread pool on
//! another. The sums in [`SpatialBatch::stats`] are the same too.
//!
//! ```
//! use regia_phys_core::SerialExecutor;
//! use regia_phys_core::broadphase::{BroadBody, BroadphaseConfig};
//! use regia_phys_core::spatial::{DetSpatial, SpatialRow};
//! use regia_phys_core::spatial_batch::{SpatialBatch, SpatialQuery};
//!
//! let at = |x: f32| BroadBody::new([x, 0.0, 0.0], 1.0, [0.0, 2.0]);
//! let rows: Vec<SpatialRow> = (0..4)
//!     .map(|slot| SpatialRow { slot, body: at(slot as f32 * 10.0), group_mask: 1, flags: 0 })
//!     .collect();
//! let mut index = DetSpatial::new(BroadphaseConfig::default());
//! index.build(&rows).unwrap();
//!
//! let mut batch = SpatialBatch::new();
//! let near = batch.push(SpatialQuery::nearest(at(0.0), 50.0, 1).excluding(0));
//! let shot = batch.push(SpatialQuery::segment_first(at(0.0), [40.0, 0.0], 0.0, 1).excluding(0));
//! batch.run(&index, &SerialExecutor);
//! assert_eq!(batch.first(near).map(|hit| hit.slot), Some(1));
//! assert_eq!(batch.first(shot).map(|hit| hit.slot), Some(1));
//! ```

use std::ops::{ControlFlow, Range};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::broadphase::BroadBody;
use crate::float::{det_clamp, det_max, total_cmp};
use crate::linalg::sqrt;
use crate::solver::tasks::{MAX_WORKERS, TaskExecutor};
use crate::spatial::{DetSpatial, QueryScratch, SpatialReader, SpatialRow, SpatialStats};

/// Queries per work chunk. Fixed, so the chunks (and the counters each one sums) do not depend on
/// the machine.
pub const BATCH_CHUNK: usize = 16;

/// One answer row of a query.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialHit {
    /// The row's slot.
    pub slot: usize,
    /// Nearest, radius and sector queries: the squared XZ distance from the query point to the
    /// row's center. Segment and sweep queries: the fraction of the path, 0 to 1, at first contact.
    pub measure: f32,
}

/// The geometry of a [`SpatialQuery`].
#[derive(Debug, Clone, Copy, PartialEq)]
enum Shape {
    Nearest {
        point: BroadBody,
        max_r: f32,
    },
    Within {
        center: BroadBody,
        r: f32,
    },
    Sector {
        apex: BroadBody,
        dir: [f32; 2],
        cos_half: f32,
        r: f32,
    },
    Segment {
        from: BroadBody,
        to: [f32; 2],
        r: f32,
        all: bool,
    },
    Sweep {
        from: BroadBody,
        to: [f32; 3],
        r: f32,
    },
}

/// One query of a [`SpatialBatch`].
///
/// `mask` and the index's [`crate::broadphase::FloorRule`] filter as they do on [`DetSpatial`].
/// A row whose distance to the query is NaN is never a hit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialQuery {
    shape: Shape,
    mask: u64,
    exclude: Option<usize>,
}

impl SpatialQuery {
    fn new(shape: Shape, mask: u64) -> Self {
        Self {
            shape,
            mask,
            exclude: None,
        }
    }
    /// The row whose center is nearest to `point` on XZ, at most `max_r` away. Equal distances
    /// choose the lowest slot. One hit or none, as [`DetSpatial::nearest`].
    pub fn nearest(point: BroadBody, max_r: f32, mask: u64) -> Self {
        Self::new(Shape::Nearest { point, max_r }, mask)
    }
    /// Every row whose disc touches the disc of radius `r` at `center`
    /// (`distance² <= (r + row.radius)²`), in ascending slot order.
    pub fn within(center: BroadBody, r: f32, mask: u64) -> Self {
        Self::new(Shape::Within { center, r }, mask)
    }
    /// Every row inside the cone at `apex` around `dir` (any length whose square is finite) with half-angle cosine
    /// `cos_half`, in ascending slot order: its disc is in reach as for [`Self::within`] and its
    /// center is inside the angle. A zero `dir` has no angle and accepts the whole disc; a NaN in
    /// `dir` or `cos_half` accepts nothing but a row centered on the apex.
    pub fn sector(apex: BroadBody, dir: [f32; 2], cos_half: f32, r: f32, mask: u64) -> Self {
        Self::new(
            Shape::Sector {
                apex,
                dir,
                cos_half,
                r,
            },
            mask,
        )
    }
    /// The first row a disc of radius `r` touches moving on XZ from `from` to `to` (`r` 0 is a
    /// line of fire). Equal contact fractions choose the lowest slot. One hit or none. `from` also
    /// gives the height band for the floor rule.
    pub fn segment_first(from: BroadBody, to: [f32; 2], r: f32, mask: u64) -> Self {
        Self::new(
            Shape::Segment {
                from,
                to,
                r,
                all: false,
            },
            mask,
        )
    }
    /// Every row [`Self::segment_first`] could report, in order along the path, then by slot.
    pub fn segment_all(from: BroadBody, to: [f32; 2], r: f32, mask: u64) -> Self {
        Self::new(
            Shape::Segment {
                from,
                to,
                r,
                all: true,
            },
            mask,
        )
    }
    /// The first row sphere (the row's `pos` and `radius`) a sphere of radius `r` touches moving in
    /// 3D from `from` to `to`. Equal contact fractions choose the lowest slot. One hit or none. The
    /// test is three-dimensional already, so the floor rule does not apply.
    pub fn swept_sphere(from: [f32; 3], to: [f32; 3], r: f32, mask: u64) -> Self {
        // The largest finite band overlaps every row's band.
        let from = BroadBody::new(from, 0.0, [f32::MIN, f32::MAX]);
        Self::new(Shape::Sweep { from, to, r }, mask)
    }
    /// Never report `slot`: the unit asking the question.
    pub fn excluding(mut self, slot: usize) -> Self {
        self.exclude = Some(slot);
        self
    }

    /// Append this query's answer to `out`.
    fn answer(
        &self,
        reader: &mut SpatialReader<'_>,
        index: &DetSpatial,
        accept: impl Fn(&SpatialRow) -> bool,
        out: &mut Vec<SpatialHit>,
    ) {
        let mask = self.mask;
        // The row of a candidate the host may see. Candidates are always live slots.
        let open = |slot: usize| index.row(slot).filter(|_| self.exclude != Some(slot));
        let start = out.len();
        match self.shape {
            Shape::Nearest { point, max_r } => {
                // The host filter runs only for rows that would win or tie.
                let mut best = max_r * max_r;
                let found = reader.nearest(point, mask, max_r, |slot| match open(slot) {
                    Some(row) => {
                        let d = distance_sq(&point, row);
                        if d <= best && accept(row) {
                            best = d;
                            d
                        } else {
                            f32::NAN
                        }
                    }
                    None => f32::NAN,
                });
                if let Some(slot) = found {
                    out.push(SpatialHit { slot, measure: best });
                }
            }
            Shape::Within { center, r } => {
                let _ = reader.within(center, r, mask, |slot| {
                    if let Some(row) = open(slot) {
                        let d = distance_sq(&center, row);
                        if in_reach(d, r, row) && accept(row) {
                            out.push(SpatialHit { slot, measure: d });
                        }
                    }
                    ControlFlow::Continue(())
                });
            }
            Shape::Sector {
                apex,
                dir,
                cos_half,
                r,
            } => {
                let len = sqrt(dir[0] * dir[0] + dir[1] * dir[1]);
                let _ = reader.within_sector(apex, dir, cos_half, r, mask, |slot| {
                    if let Some(row) = open(slot) {
                        let d = distance_sq(&apex, row);
                        if in_reach(d, r, row) {
                            let dx = row.body.pos[0] - apex.pos[0];
                            let dz = row.body.pos[2] - apex.pos[2];
                            let inside = d == 0.0 || dx * dir[0] + dz * dir[1] >= cos_half * (sqrt(d) * len);
                            if inside && accept(row) {
                                out.push(SpatialHit { slot, measure: d });
                            }
                        }
                    }
                    ControlFlow::Continue(())
                });
            }
            Shape::Segment { from, to, r, all } => {
                let a = [from.pos[0], from.pos[2]];
                let mut first = First::default();
                let _ = reader.along_segment(from, to, r, mask, |slot| {
                    if let Some(row) = open(slot) {
                        let p = [row.body.pos[0], row.body.pos[2]];
                        if let Some(t) = contact_fraction(a, to, p, r + row.body.radius) {
                            let hit = SpatialHit { slot, measure: t };
                            if all {
                                if accept(row) {
                                    out.push(hit);
                                }
                            } else {
                                first.offer(hit, || accept(row));
                            }
                        }
                    }
                    ControlFlow::Continue(())
                });
                out.extend(first.0);
                if all {
                    out[start..]
                        .sort_unstable_by(|a, b| total_cmp(a.measure, b.measure).then(a.slot.cmp(&b.slot)));
                }
            }
            Shape::Sweep { from, to, r } => {
                let mut first = First::default();
                let _ = reader.along_segment(from, [to[0], to[2]], r, mask, |slot| {
                    if let Some(row) = open(slot)
                        && let Some(t) = contact_fraction(from.pos, to, row.body.pos, r + row.body.radius)
                    {
                        first.offer(SpatialHit { slot, measure: t }, || accept(row));
                    }
                    ControlFlow::Continue(())
                });
                out.extend(first.0);
            }
        }
    }
}

/// The earliest accepted hit. Candidates arrive in ascending slot order, so a strict comparison
/// keeps the lowest slot on a tie.
#[derive(Default)]
struct First(Option<SpatialHit>);

impl First {
    fn offer(&mut self, hit: SpatialHit, accept: impl FnOnce() -> bool) {
        if self.0.is_none_or(|best| hit.measure < best.measure) && accept() {
            self.0 = Some(hit);
        }
    }
}

fn distance_sq(from: &BroadBody, row: &SpatialRow) -> f32 {
    let dx = row.body.pos[0] - from.pos[0];
    let dz = row.body.pos[2] - from.pos[2];
    dx * dx + dz * dz
}

fn in_reach(distance_sq: f32, r: f32, row: &SpatialRow) -> bool {
    let reach = r + row.body.radius;
    distance_sq <= reach * reach
}

/// Where a ball of radius `reach` around a point moving from `a` to `b` first contains `p`, as a
/// fraction of the path, or `None` when it never does.
///
/// Whether it does is the closest-point test the index's envelope covers
/// ([`DetSpatial::along_segment`]); the fraction is the lower root of
/// `|a + t (b - a) - p|² = reach²`, clamped to the path.
fn contact_fraction<const N: usize>(a: [f32; N], b: [f32; N], p: [f32; N], reach: f32) -> Option<f32> {
    let path = sub(b, a);
    let to_row = sub(p, a);
    let reach_sq = reach * reach;
    if dot(to_row, to_row) <= reach_sq {
        return Some(0.0);
    }
    let len_sq = dot(path, path);
    let foot = dot(to_row, path) / len_sq;
    // A path without length stays at its start, which is out of reach.
    if foot.is_nan() {
        return None;
    }
    let off_path_sq = |t: f32| {
        let off = sub(to_row, path.map(|d| t * d));
        dot(off, off)
    };
    let closest = det_clamp(foot, 0.0, 1.0);
    let touches = off_path_sq(closest) <= reach_sq;
    if !touches {
        return None;
    }
    // The chord the ball cuts from the line through the path, from the unclamped foot point.
    let half_chord = sqrt(det_max(reach_sq - off_path_sq(foot), 0.0) / len_sq);
    let t = det_clamp(foot - half_chord, 0.0, closest);
    Some(if t.is_nan() { closest } else { t })
}

fn sub<const N: usize>(a: [f32; N], b: [f32; N]) -> [f32; N] {
    std::array::from_fn(|i| a[i] - b[i])
}

fn dot<const N: usize>(a: [f32; N], b: [f32; N]) -> f32 {
    let mut sum = 0.0;
    for (x, y) in a.iter().zip(&b) {
        sum += x * y;
    }
    sum
}

/// One chunk's reusable buffers.
#[derive(Debug, Default)]
struct Chunk {
    scratch: QueryScratch,
    hits: Vec<SpatialHit>,
    /// End of each query's hits in `hits`.
    ends: Vec<usize>,
}

/// Queries to run together and, after [`Self::run`], their answers in query order.
///
/// Keep the batch and call [`Self::clear`] each tick: its buffers are reused, so a warm batch
/// allocates nothing on the calling thread beyond what the executor does.
#[derive(Debug, Default)]
pub struct SpatialBatch {
    queries: Vec<SpatialQuery>,
    chunks: Vec<Mutex<Chunk>>,
    hits: Vec<SpatialHit>,
    /// End of each answered query's hits in `hits`.
    ends: Vec<usize>,
    stats: SpatialStats,
}

impl SpatialBatch {
    /// An empty batch.
    pub fn new() -> Self {
        Self::default()
    }
    /// Forget the queries and answers, keeping the buffers.
    pub fn clear(&mut self) {
        self.queries.clear();
        self.hits.clear();
        self.ends.clear();
        self.stats = SpatialStats::default();
    }
    /// Add a query and return its number, the argument of [`Self::hits`] and [`Self::first`].
    pub fn push(&mut self, query: SpatialQuery) -> usize {
        self.queries.push(query);
        self.queries.len() - 1
    }
    /// Queries in the batch.
    pub fn len(&self) -> usize {
        self.queries.len()
    }
    /// True when the batch holds no query.
    pub fn is_empty(&self) -> bool {
        self.queries.is_empty()
    }
    /// The queries, in the order they were pushed.
    pub fn queries(&self) -> &[SpatialQuery] {
        &self.queries
    }
    /// Answer every query against `index` on `executor`'s workers, replacing earlier answers.
    pub fn run(&mut self, index: &DetSpatial, executor: &dyn TaskExecutor) {
        self.run_filtered(index, executor, |_, _| true);
    }
    /// [`Self::run`] with a host filter: `accept(query, row)` is asked about rows that pass the
    /// query's exact test and decides whether they count (an ally in the line of fire, a cloaked
    /// unit). It runs on worker threads, in no fixed order and not for every such row, so it must
    /// depend only on its arguments and on state nothing changes during the call.
    pub fn run_filtered(
        &mut self,
        index: &DetSpatial,
        executor: &dyn TaskExecutor,
        accept: impl Fn(usize, &SpatialRow) -> bool + Sync,
    ) {
        let _span = tracing::trace_span!("spatial_batch", queries = self.queries.len()).entered();
        self.hits.clear();
        self.ends.clear();
        self.stats = SpatialStats::default();
        let count = self.queries.len().div_ceil(BATCH_CHUNK);
        if self.chunks.len() < count {
            self.chunks.resize_with(count, Mutex::default);
        }
        let queries = &self.queries;
        let chunks = &self.chunks[..count];
        let run_chunk = |number: usize| {
            let start = number * BATCH_CHUNK;
            let end = (start + BATCH_CHUNK).min(queries.len());
            // Each chunk is claimed once, so its lock never waits. A poisoned chunk only means an
            // earlier host filter panicked; every field is reset before use.
            let mut chunk = chunks[number].lock().unwrap_or_else(PoisonError::into_inner);
            chunk.run(index, start..end, queries, &accept);
        };
        let workers = count.min(executor.max_concurrency()).min(MAX_WORKERS);
        if workers <= 1 {
            (0..count).for_each(run_chunk);
        } else {
            let next = AtomicUsize::new(0);
            executor.run_workers(workers, &|_| {
                loop {
                    let number = next.fetch_add(1, Ordering::Relaxed);
                    if number >= count {
                        break;
                    }
                    run_chunk(number);
                }
            });
        }
        for chunk in &mut self.chunks[..count] {
            let chunk = chunk.get_mut().unwrap_or_else(PoisonError::into_inner);
            let base = self.hits.len();
            self.hits.extend_from_slice(&chunk.hits);
            self.ends.extend(chunk.ends.iter().map(|end| base + end));
            self.stats.add_counters(&chunk.scratch.take_stats());
        }
    }
    /// The answer of query `query`: empty when it found nothing, when the number is out of range
    /// or when the batch has not run since the query was pushed.
    pub fn hits(&self, query: usize) -> &[SpatialHit] {
        let Some(&end) = self.ends.get(query) else {
            return &[];
        };
        let start = match query {
            0 => 0,
            _ => self.ends[query - 1],
        };
        &self.hits[start..end]
    }
    /// The first hit of query `query`: the whole answer of a nearest, first-along or sweep query.
    pub fn first(&self, query: usize) -> Option<SpatialHit> {
        self.hits(query).first().copied()
    }
    /// The counters the last run moved, summed over its queries. The same for every executor.
    /// [`DetSpatial::absorb_stats`] adds them to the index's own.
    pub fn stats(&self) -> SpatialStats {
        self.stats
    }
}

impl Chunk {
    fn run(
        &mut self,
        index: &DetSpatial,
        range: Range<usize>,
        queries: &[SpatialQuery],
        accept: &(impl Fn(usize, &SpatialRow) -> bool + Sync),
    ) {
        self.hits.clear();
        self.ends.clear();
        self.scratch.take_stats();
        let mut reader = index.reader(&mut self.scratch);
        for number in range {
            queries[number].answer(&mut reader, index, |row| accept(number, row), &mut self.hits);
            self.ends.push(self.hits.len());
        }
    }
}
