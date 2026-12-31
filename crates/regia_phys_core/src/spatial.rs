// SPDX-License-Identifier: MPL-2.0
//! Reusable, conservative XZ queries in caller array-slot order (ADR-8318).
//!
//! Build once per tick. [`DetSpatial::within`] only prunes: retain the game's exact
//! float distance test in the callback. Candidates may lie outside the radius.
//! The query center is a [`BroadBody`] so the same [`crate::broadphase::FloorRule`] as the collision
//! pass can filter height bands; its `radius` is ignored in favor of the explicit
//! query radius. A mask matches when it shares any bit with the row's group mask.
//!
//! Original uniform-grid implementation, based on Ericson, *Real-Time Collision
//! Detection*, chapter 7. Shared geometry and rounding envelope come from Regia's
//! broadphase. No hash containers, platform float operations or new dependencies.
//!
//! Segment and shape queries (ADR-8478): [`DetSpatial::along_segment`] walks the cells
//! a padded capsule covers (an original cell walk after Amanatides and Woo, "A Fast
//! Voxel Traversal Algorithm for Ray Tracing", Eurographics 1987);
//! [`DetSpatial::within_sector`] and [`DetSpatial::within_box`] prune by a padded
//! bounding box. All three visit candidates in ascending slot order, like `within`.
//! [`DetSpatial::build_from`] builds from any slice through a projection, for example
//! a lag-compensation rewind index over the game's own history rows.

use std::ops::ControlFlow;

use crate::broadphase::{
    BroadBody, BroadphaseConfig, DetBroadphase, FloorRule, GridGeometry, bodies_on_different_floors,
    query_pad,
};
use crate::debug::{
    DebugCapture, DebugCaptureStats, DebugKind, DebugSink, DebugSource, DebugWhat, GridShape,
};
use crate::float::{det_clamp, det_clamp_f64, det_max, det_min};

const NONE: usize = usize::MAX;
/// Segment endpoints farther than this many cells from the grid origin scan every cell:
/// the cell walk's f64 rounding stays far below its 1/1024-cell allowance inside it.
const WALK_LIMIT: f64 = (1_u64 << 30) as f64;

/// One host-array row; slots must form a permutation of `0..rows.len()`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialRow {
    /// Caller array index, never an entity id. Input order need not equal slot order.
    pub slot: usize,
    /// Position, radius, absolute height band and underground status.
    pub body: BroadBody,
    /// Team bits or other host-defined groups. Zero matches no query mask.
    pub group_mask: u64,
    /// Opaque host flags; preserved by the index, never interpreted as group bits.
    pub flags: u32,
}

/// Invalid row-slot permutation or an update to an absent slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpatialError;
impl SpatialError {
    /// Stable lowercase code for host agent rows.
    pub fn code(self) -> &'static str {
        "spatial_slot"
    }
}
impl std::fmt::Display for SpatialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("spatial_slot: slots must be a permutation of the row array indices")
    }
}
impl std::error::Error for SpatialError {}

/// Counters since construction or [`DetSpatial::reset_stats`]. No wall-clock reads.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SpatialStats {
    /// Successful builds.
    pub builds: u64,
    /// Range, nearest or first-k calls (a first-k call counts once).
    pub queries: u64,
    /// Mask/band-matching candidates delivered to a callback or nearest metric.
    pub candidates: u64,
    /// Selected nearest results and exact first-k predicate hits. Plain range
    /// callbacks cannot report exact hits, so those calls do not increment this.
    pub hits: u64,
    /// Updates that change a row's cell or wild-list membership.
    pub refiles: u64,
    /// Current rows with non-finite position, radius or height band (a gauge).
    pub wild_rows: usize,
    /// [`DetSpatial::along_segment`] calls, including those from
    /// [`DetSpatial::first_along_segment`]. Not counted in `queries`.
    pub segment_queries: u64,
    /// [`DetSpatial::within_sector`] and [`DetSpatial::within_box`] calls. Not counted
    /// in `queries`.
    pub shape_queries: u64,
    /// Chebyshev cell rings [`DetSpatial::nearest`] walked (ring 0, the point's own cell,
    /// counts). Rings past the early-out (ADR-8875) are not walked and do not count.
    pub nearest_rings: u64,
    /// Grid cells, plus the wild and large lists when not empty, whose rows
    /// [`DetSpatial::first_k_within`] and [`DetSpatial::first_k_within_by`] gathered. The gather
    /// stops once the k-th hit lies in a slot range every remaining list starts after
    /// (ADR-8875), so a small `k` usually leaves cells unread.
    pub first_k_lists: u64,
    /// Grid cells whose lists segment, sector and box queries gathered (the wild list
    /// is not a cell). Range and nearest queries do not add to it.
    pub cells_walked: u64,
    /// Rows outside the config's `world_bounds` at the last build (a gauge, ADR-8837). They
    /// are filed in the grid's edge cells, so they no longer stretch the grid.
    pub outlier_rows: usize,
    /// Current rows whose `|radius|` is above the config's large threshold (a gauge,
    /// ADR-8837). They are always candidates, like wild rows, so they no longer widen
    /// every query's reach.
    pub large_rows: usize,
    /// Rows a range, first-k, segment or shape gather marked as candidates: rows sharing a bit
    /// with the query mask, before the floor rule (ADR-10175). Each gather of a list counts its
    /// rows again (a [`DetSpatial::within_mut`] regather after a refile, a cell two segment pieces
    /// reach); a first-k gather that stops early (ADR-8875) counts only the lists it read.
    /// [`DetSpatial::nearest`] and [`DetSpatial::any_within`] do not add to it.
    pub marked: u64,
}

impl SpatialStats {
    /// Add `other`'s counters to these. The gauges (`wild_rows`, `outlier_rows`, `large_rows`)
    /// describe one index and are left as they are.
    pub fn add_counters(&mut self, other: &Self) {
        let Self {
            builds,
            queries,
            candidates,
            hits,
            refiles,
            wild_rows: _,
            segment_queries,
            shape_queries,
            nearest_rings,
            first_k_lists,
            cells_walked,
            outlier_rows: _,
            large_rows: _,
            marked,
        } = *other;
        self.builds += builds;
        self.queries += queries;
        self.candidates += candidates;
        self.hits += hits;
        self.refiles += refiles;
        self.segment_queries += segment_queries;
        self.shape_queries += shape_queries;
        self.nearest_rings += nearest_rings;
        self.first_k_lists += first_k_lists;
        self.cells_walked += cells_walked;
        self.marked += marked;
    }
}

/// A row's place in its cell list. `mask` copies the row's `group_mask` (fixed until the next
/// build) so a gather can skip rows no query mask matches without reading the row (ADR-10175).
#[derive(Debug, Clone, Copy)]
struct Link {
    prev: usize,
    next: usize,
    cell: usize,
    mask: u64,
}

/// One row of a packed cell: the slot and its group mask (ADR-10175).
#[derive(Debug, Clone, Copy)]
struct Member {
    slot: usize,
    mask: u64,
}

/// The index itself: everything a query reads and no query writes, so any number of threads may
/// query one grid at a time.
#[derive(Debug, Clone)]
struct Grid {
    config: BroadphaseConfig,
    geometry: GridGeometry,
    rows: Vec<SpatialRow>,
    links: Vec<Link>,
    heads: Vec<usize>,
    /// Lowest slot in each list (`NONE` when empty), for the first-k early stop (ADR-8875).
    list_min: Vec<usize>,
    /// Packed copy of the cell lists made by the last build (ADR-10175): cell `c`'s rows are
    /// `members[pack_first[c]..pack_first[c + 1]]`, in the same order as its list; the wild
    /// list is packed cell `pack_wild` and the large list `pack_wild + 1`. Valid while `packed`;
    /// the first refile clears it.
    members: Vec<Member>,
    pack_first: Vec<u32>,
    pack_wild: usize,
    packed: bool,
    /// Largest `band[0]` and smallest `band[1]` over the rows of the last build, NaN skipped
    /// (bands are fixed until the next build). A query band that reaches both overlaps every row's
    /// band, so no row can be on another floor and the per-row floor test is skipped (ADR-10175).
    band_lo_max: f32,
    band_hi_min: f32,
    max_radius: f32,
    revision: u64,
    /// Rows in the wild list now ([`SpatialStats::wild_rows`]).
    wild_rows: usize,
    /// Rows in the large list now ([`SpatialStats::large_rows`]).
    large_rows: usize,
    /// Rows outside `world_bounds` at the last build ([`SpatialStats::outlier_rows`]).
    outlier_rows: usize,
}

/// The buffers and counters one query at a time writes ([`DetSpatial::reader`]).
///
/// Keep one per thread (or per work chunk) and reuse it: the buffers grow to the largest index
/// they served and then queries allocate nothing; [`Self::reserve_for`] grows them up front. A
/// scratch holds no state between queries except its counters, so one scratch may serve any
/// number of indices, rebuilt or not, in any order.
#[derive(Debug, Clone, Default)]
pub struct QueryScratch {
    /// One bit per slot: the candidates of the gather in progress.
    candidate_bits: Vec<u64>,
    /// The first-k query's non-empty lists by lowest slot (at most `max_cells + 2`).
    order: Vec<usize>,
    /// Query mask of the gather in progress: rows sharing no bit are never marked.
    gather_mask: u64,
    /// [`Grid::floor_free`] for the nearest query in progress.
    nearest_floor_free: bool,
    stats: SpatialStats,
}

impl QueryScratch {
    /// An empty scratch with zero counters.
    pub fn new() -> Self {
        Self::default()
    }
    /// Grow the buffers to what any query on `index` needs, so later queries on it do not allocate.
    pub fn reserve_for(&mut self, index: &DetSpatial) {
        self.reserve_grid(&index.grid);
    }
    /// The counters of every query run with this scratch since it was made or last drained.
    /// `builds`, `refiles` and the row gauges belong to the index and stay zero here.
    pub fn stats(&self) -> SpatialStats {
        self.stats
    }
    /// Return the counters and set them to zero. [`DetSpatial::absorb_stats`] adds them to an index.
    pub fn take_stats(&mut self) -> SpatialStats {
        std::mem::take(&mut self.stats)
    }
    fn reserve_grid(&mut self, grid: &Grid) {
        self.order.clear();
        self.order.reserve(grid.config.max_cells + 2);
        self.candidate_bits.resize(grid.rows.len().div_ceil(64), 0);
    }
}

/// Uniform grid with fixed per-row links, reusable candidate buffers and counters.
///
/// Build allocates only when the row high-water mark grows (cell storage is sized
/// to `max_cells` on the first build). Updates and queries allocate nothing;
/// caller-owned output vectors must have enough capacity. Wrap each query batch
/// in the host's tick profiling span; this crate has no logging dependency.
///
/// The query methods here take `&mut self` because they write the index's own scratch. To query
/// one index from several threads, or to nest queries, give each caller a [`QueryScratch`] and
/// go through [`Self::reader`]; [`crate::spatial_batch`] runs many queries that way in one call.
#[derive(Debug, Clone)]
pub struct DetSpatial {
    grid: Grid,
    /// Buffers and cumulative counters of the `&mut self` queries, plus `builds` and `refiles`.
    scratch: QueryScratch,
    seen: Vec<bool>,
    /// [`Self::within_mut`]'s candidate list: it resumes by slot after a refile.
    candidates: Vec<usize>,
    staging: Vec<SpatialRow>,
    /// Debug capture (ADR-8562): `None` (the default) does no debug work and allocates nothing.
    debug: Option<Box<SpatialCapture>>,
}

/// Read-only queries on a shared [`DetSpatial`] with a caller-owned [`QueryScratch`]
/// ([`DetSpatial::reader`]).
///
/// Every method returns exactly what the `DetSpatial` method of the same name returns, visiting
/// the same slots in the same order, and moves the same counters, in the scratch instead of the
/// index. Debug capture records only the index's own `&mut self` queries.
#[derive(Debug)]
pub struct SpatialReader<'a> {
    grid: &'a Grid,
    scratch: &'a mut QueryScratch,
    debug: Option<&'a mut SpatialCapture>,
}

/// Hits kept inline per recorded query; a query with more keeps the first ones and its total.
const QUERY_HITS: usize = 16;

/// One recorded query: its shape and the slots it handed back (ADR-8562).
#[derive(Debug, Clone, Copy)]
struct QueryRecord {
    center: [f32; 3],
    r: f32,
    hits: [u32; QUERY_HITS],
    kept: u8,
    total: u32,
}

impl QueryRecord {
    const EMPTY: Self = Self {
        center: [0.0; 3],
        r: 0.0,
        hits: [0; QUERY_HITS],
        kept: 0,
        total: 0,
    };

    fn hit(&mut self, slot: usize) {
        if usize::from(self.kept) < QUERY_HITS {
            self.hits[usize::from(self.kept)] = u32::try_from(slot).unwrap_or(u32::MAX);
            self.kept += 1;
        }
        self.total = self.total.saturating_add(1);
    }
}

/// The query ring, kept only while debug capture is on. A fixed array: recording allocates nothing.
#[derive(Debug, Clone)]
struct SpatialCapture {
    caps: DebugCapture,
    ring: Vec<QueryRecord>,
    /// Index of the newest record.
    last: usize,
    /// Records written, saturating at the ring length.
    filled: usize,
}

impl SpatialCapture {
    fn new(caps: DebugCapture) -> Self {
        Self {
            caps,
            ring: vec![QueryRecord::EMPTY; caps.queries],
            last: 0,
            filled: 0,
        }
    }

    fn begin(&mut self, center: [f32; 3], r: f32) {
        if self.ring.is_empty() {
            return;
        }
        self.last = if self.filled == 0 {
            0
        } else {
            (self.last + 1) % self.ring.len()
        };
        self.filled = (self.filled + 1).min(self.ring.len());
        self.ring[self.last] = QueryRecord {
            center,
            r,
            ..QueryRecord::EMPTY
        };
    }

    fn hit(&mut self, slot: usize) {
        if let Some(record) = self.ring.get_mut(self.last)
            && self.filled > 0
        {
            record.hit(slot);
        }
    }

    fn set_hits(&mut self, slots: &[usize]) {
        if let Some(record) = self.ring.get_mut(self.last)
            && self.filled > 0
        {
            record.kept = 0;
            record.total = 0;
            for &slot in slots {
                record.hit(slot);
            }
        }
    }

    /// Records oldest first.
    fn records(&self) -> impl Iterator<Item = &QueryRecord> {
        let len = self.ring.len();
        let first = (self.last + len + 1 - self.filled) % len.max(1);
        (0..self.filled).map(move |i| &self.ring[(first + i) % len])
    }
}

impl Default for DetSpatial {
    fn default() -> Self {
        Self::new(BroadphaseConfig::default())
    }
}
impl DetSpatial {
    /// Use the pair grid's settings and normalization. `margin` is unused: each
    /// explicit update is immediately visible. A 40 m cell is useful for 80 m queries.
    pub fn new(config: BroadphaseConfig) -> Self {
        let config = DetBroadphase::new(config).config();
        Self {
            grid: Grid {
                config,
                geometry: GridGeometry::new(config, [0.0; 2], [0.0; 2]),
                rows: Vec::new(),
                links: Vec::new(),
                heads: Vec::new(),
                list_min: Vec::new(),
                members: Vec::new(),
                pack_first: Vec::new(),
                pack_wild: 0,
                packed: false,
                band_lo_max: f32::NEG_INFINITY,
                band_hi_min: f32::INFINITY,
                max_radius: 0.0,
                revision: 0,
                wild_rows: 0,
                large_rows: 0,
                outlier_rows: 0,
            },
            scratch: QueryScratch::default(),
            seen: Vec::new(),
            candidates: Vec::new(),
            staging: Vec::new(),
            debug: None,
        }
    }
    /// Normalized settings; `margin` has no effect on this index.
    pub fn config(&self) -> BroadphaseConfig {
        self.grid.config
    }
    /// Copy the profiler counters without resetting them.
    pub fn stats(&self) -> SpatialStats {
        SpatialStats {
            wild_rows: self.grid.wild_rows,
            outlier_rows: self.grid.outlier_rows,
            large_rows: self.grid.large_rows,
            ..self.scratch.stats
        }
    }
    /// Reset cumulative counters, preserving the current wild-row, outlier and large-row gauges.
    pub fn reset_stats(&mut self) {
        self.scratch.stats = SpatialStats::default();
    }
    /// Add the counters of queries that ran through [`Self::reader`] (a [`QueryScratch::take_stats`]
    /// or a batch's stats) to this index's own, so its readout covers them. Gauges are not added.
    pub fn absorb_stats(&mut self, stats: &SpatialStats) {
        self.scratch.stats.add_counters(stats);
    }
    /// Query this index through a shared reference with the caller's `scratch`. Any number of
    /// readers, each with its own scratch, may run at once on as many threads.
    pub fn reader<'a>(&'a self, scratch: &'a mut QueryScratch) -> SpatialReader<'a> {
        SpatialReader {
            grid: &self.grid,
            scratch,
            debug: None,
        }
    }
    /// The reader of the `&mut self` queries: the index's own scratch and debug ring.
    fn own_reader(&mut self) -> SpatialReader<'_> {
        SpatialReader {
            grid: &self.grid,
            scratch: &mut self.scratch,
            debug: self.debug.as_deref_mut(),
        }
    }
    /// Current row for a slot, including any explicit updates.
    pub fn row(&self, slot: usize) -> Option<&SpatialRow> {
        self.grid.rows.get(slot)
    }

    /// Replace all rows and reuse buffers. Invalid/duplicate slots return
    /// `spatial_slot` and leave the previous index and stats intact.
    pub fn build(&mut self, rows: &[SpatialRow]) -> Result<(), SpatialError> {
        self.seen.clear();
        self.seen.resize(rows.len(), false);
        for row in rows {
            let Some(seen) = self.seen.get_mut(row.slot) else {
                return Err(SpatialError);
            };
            if *seen {
                return Err(SpatialError);
            }
            *seen = true;
        }
        // The grid spans the tame rows inside `world_bounds` that are not large; outliers clamp
        // into its edge cells (cell indices are monotone, so every query stays conservative)
        // and large rows go to their own always-candidate list (ADR-8837).
        let mut lo = [f32::INFINITY; 2];
        let mut hi = [f32::NEG_INFINITY; 2];
        self.grid.max_radius = 0.0;
        let mut outliers = 0;
        self.grid.band_lo_max = f32::NEG_INFINITY;
        self.grid.band_hi_min = f32::INFINITY;
        for row in rows {
            let b = &row.body;
            // Every row's band counts, large ones included (ADR-10175). NaN never compares
            // greater or smaller, so NaN bands stay out (they are never apart).
            if b.band[0] > self.grid.band_lo_max {
                self.grid.band_lo_max = b.band[0];
            }
            if b.band[1] < self.grid.band_hi_min {
                self.grid.band_hi_min = b.band[1];
            }
            if self.grid.is_large(b) {
                continue;
            }
            if tame(b) {
                if self.grid.config.is_outside(b.pos[0], b.pos[2]) {
                    outliers += 1;
                } else {
                    lo = [det_min(lo[0], b.pos[0]), det_min(lo[1], b.pos[2])];
                    hi = [det_max(hi[0], b.pos[0]), det_max(hi[1], b.pos[2])];
                }
            }
            if b.radius.is_finite() {
                self.grid.max_radius = det_max(self.grid.max_radius, abs(b.radius));
            }
        }
        if lo[0] > hi[0] {
            lo = [0.0; 2];
            hi = [0.0; 2];
        }
        self.grid.geometry = GridGeometry::new(self.grid.config, lo, hi);
        self.grid.heads.resize(self.grid.config.max_cells + 2, NONE);
        self.grid.list_min.resize(self.grid.config.max_cells + 2, NONE);
        // Only the geometry's cells and the wild and large lists are ever read (`dims` fit
        // `max_cells`), so reset those instead of all `max_cells + 2` lists every build (ADR-10175).
        let used = (self.grid.geometry.dims[0] * self.grid.geometry.dims[1]) as usize;
        self.grid.heads[..used].fill(NONE);
        self.grid.list_min[..used].fill(NONE);
        for list in [self.grid.config.max_cells, self.grid.config.max_cells + 1] {
            self.grid.heads[list] = NONE;
            self.grid.list_min[list] = NONE;
        }
        self.grid.rows.clear();
        self.grid.rows.extend_from_slice(rows);
        for row in rows {
            self.grid.rows[row.slot] = *row;
        }
        self.grid.links.clear();
        self.grid.links.resize(
            rows.len(),
            Link {
                prev: NONE,
                next: NONE,
                cell: NONE,
                mask: 0,
            },
        );
        self.candidates.clear();
        self.candidates.reserve(rows.len());
        self.scratch.reserve_grid(&self.grid);
        self.grid.wild_rows = 0;
        self.grid.large_rows = 0;
        self.grid.outlier_rows = outliers;
        for slot in 0..rows.len() {
            let cell = self.grid.destination(&self.grid.rows[slot].body);
            self.grid.file(slot, cell);
        }
        self.grid.pack(used);
        self.scratch.stats.builds += 1;
        self.grid.revision = self.grid.revision.wrapping_add(1);
        Ok(())
    }

    /// [`Self::build`] from any slice: `to_row(index, item)` projects each element to a
    /// row, so the game's own row type (for example its history rows for a past tick)
    /// needs no intermediate vector. The projected slots must form a permutation of
    /// `0..items.len()`, exactly as for `build`; otherwise `spatial_slot` is returned
    /// and the previous index and stats are kept.
    ///
    /// Lag compensation: keep a second `DetSpatial` and build it from the history rows
    /// of the rewind tick, then run [`Self::along_segment`] on it. Regia stores no
    /// history. The cost is one build (linear in rows) per distinct rewind tick per
    /// tick; cache the index by rewind tick in the caller and reuse it for every shot
    /// that rewinds to the same tick. A projection is called once per item; it allocates
    /// only when the row high-water mark grows.
    pub fn build_from<T>(
        &mut self,
        items: &[T],
        mut to_row: impl FnMut(usize, &T) -> SpatialRow,
    ) -> Result<(), SpatialError> {
        let mut staging = std::mem::take(&mut self.staging);
        staging.clear();
        staging.extend(items.iter().enumerate().map(|(index, item)| to_row(index, item)));
        let result = self.build(&staging);
        self.staging = staging;
        result
    }

    /// Immediately move a slot to XZ `pos`, including movement outside the build
    /// bounds or to/from non-finite coordinates. An absent slot returns `spatial_slot`.
    ///
    /// Like the pair visitor, a mutable query visitor may change XZ only. Update
    /// the host row and call this method before continuing the pass. Radius, Y,
    /// band, underground status, masks and flags remain fixed until the next build.
    pub fn update(&mut self, slot: usize, pos: [f32; 2]) -> Result<(), SpatialError> {
        let Some(row) = self.grid.rows.get_mut(slot) else {
            return Err(SpatialError);
        };
        row.body.pos[0] = pos[0];
        row.body.pos[2] = pos[1];
        let cell = self.grid.destination(&self.grid.rows[slot].body);
        if cell != self.grid.links[slot].cell {
            // The packed copy no longer matches the lists; queries walk the lists until the next build.
            self.grid.packed = false;
            self.grid.unfile(slot);
            self.grid.file(slot, cell);
            self.scratch.stats.refiles += 1;
            self.grid.revision = self.grid.revision.wrapping_add(1);
        }
        Ok(())
    }

    /// Visit conservative candidates in ascending slot order, once each, stopping
    /// immediately on `Break`. Apply the exact distance predicate in `visit`.
    ///
    /// The envelope covers squared XZ disc distance against `(r + row.radius)^2`
    /// using f32 subtraction/products/addition (either strict or inclusive). Wild
    /// rows are always candidates subject to the same mask and floor filter.
    /// Custom scores are safe only after applying that geometric acceptance test.
    pub fn within(
        &mut self,
        center: BroadBody,
        r: f32,
        mask: u64,
        visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.own_reader().within(center, r, mask, visit)
    }

    /// Ordered query that permits [`Self::update`] inside the visitor. After a
    /// refile, regather slots strictly after the last visited slot. Moves never
    /// revisit an earlier slot. This matches a linear scan that updates rows at
    /// its accepted visits; do not attach side effects to rejected candidates.
    ///
    /// The center and query radius are fixed for the call. The visitor may update
    /// any row's XZ and external state, but may not build, nest queries, or change
    /// other row fields. Read-only `row`/`stats` access is permitted.
    pub fn within_mut(
        &mut self,
        center: BroadBody,
        r: f32,
        mask: u64,
        mut visit: impl FnMut(&mut Self, usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.scratch.stats.queries += 1;
        if let Some(d) = self.debug.as_deref_mut() {
            d.begin(center.pos, r);
        }
        self.list_candidates(&center, r, mask);
        let mut at = 0;
        while let Some(&slot) = self.candidates.get(at) {
            at += 1;
            if !self.grid.matches(slot, &center, mask) {
                continue;
            }
            self.scratch.stats.candidates += 1;
            if let Some(d) = self.debug.as_deref_mut() {
                d.hit(slot);
            }
            let revision = self.grid.revision;
            visit(self, slot)?;
            if revision != self.grid.revision {
                self.list_candidates(&center, r, mask);
                at = self.candidates.partition_point(|&s| s <= slot);
            }
        }
        ControlFlow::Continue(())
    }

    /// The first `k` conservative candidates in slot order, replacing `out`.
    /// Candidates are not exact hits; use [`Self::first_k_within_by`] to supply
    /// the game's exact predicate. Reserve output capacity to avoid allocation.
    pub fn first_k_within(&mut self, center: BroadBody, r: f32, mask: u64, k: usize, out: &mut Vec<usize>) {
        self.own_reader().first_k_within(center, r, mask, k, out)
    }

    /// First `k` exact hits in ascending slot order, replacing `out`. `accept`
    /// retains the host's exact geometric predicate; stop at the kth acceptance.
    pub fn first_k_within_by(
        &mut self,
        center: BroadBody,
        r: f32,
        mask: u64,
        k: usize,
        out: &mut Vec<usize>,
        accept: impl FnMut(usize) -> bool,
    ) {
        self.own_reader()
            .first_k_within_by(center, r, mask, k, out, accept)
    }

    /// Visit every slot whose disc may touch the capsule from `from` to `to` with
    /// radius `r`, in ascending slot order (not in order along the segment), once
    /// each, stopping on `Break`. Apply the exact capsule test in `visit`.
    ///
    /// `from` gives the start point (its XZ) and the height band and underground flag
    /// for the floor rule; its `radius` is ignored. `to` is the XZ end point. A
    /// projectile's "first entity hit in entity order" is
    /// [`Self::first_along_segment`].
    ///
    /// The envelope covers the closest-point test in f32 (`t = dot(p - a, b - a) /
    /// |b - a|²` clamped to `[0, 1]`, squared distance from `p` to `a + t (b - a)`,
    /// against `(r + row.radius)²`, strict or inclusive). A NaN `t` (zero length or an
    /// overflow) must select an endpoint. The index pads the capsule by
    /// `(reach + |dx| + |dz|) / 256 + max|coordinate| / 262144 + 0.001` and walks every
    /// cell within that distance, so long segments and radii larger than a cell lose
    /// no candidates. Non-finite endpoints or radius, an overflowed padded reach or
    /// reach squared, and endpoints more than 2^30 cells from the grid scan every
    /// cell. Wild rows are always candidates; mask and floor rule always apply.
    pub fn along_segment(
        &mut self,
        from: BroadBody,
        to: [f32; 2],
        r: f32,
        mask: u64,
        visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.own_reader().along_segment(from, to, r, mask, visit)
    }

    /// The lowest slot along the segment that `accept` (the game's exact capsule test)
    /// accepts, or `None`. Candidates and envelope as [`Self::along_segment`]; the walk
    /// stops at the first acceptance.
    pub fn first_along_segment(
        &mut self,
        from: BroadBody,
        to: [f32; 2],
        r: f32,
        mask: u64,
        accept: impl FnMut(usize) -> bool,
    ) -> Option<usize> {
        self.own_reader().first_along_segment(from, to, r, mask, accept)
    }

    /// Visit candidates for the sector at `apex` around `dir` (any non-zero length)
    /// with half-angle cosine `cos_half` and radius `r`, in ascending slot order. The
    /// index prunes by the sector's padded bounding box and culls grid cells outside the
    /// padded sector radius (and side half-planes for convex sectors); `visit` must apply
    /// the exact cone test, including the distance test against `r + row.radius`. `apex`
    /// supplies the floor-rule band.
    ///
    /// `cos_half` is clamped to `[-1, 1]` for the box (`-1` is a full disc). A zero,
    /// subnormal-length or non-finite `dir`, or a NaN `cos_half`, prunes by the
    /// bounding circle as [`Self::within`] does. The box pad `reach / 256` covers an
    /// angular rounding of the caller's cone test up to about 1/256 radian.
    pub fn within_sector(
        &mut self,
        apex: BroadBody,
        dir: [f32; 2],
        cos_half: f32,
        r: f32,
        mask: u64,
        visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.own_reader()
            .within_sector(apex, dir, cos_half, r, mask, visit)
    }

    /// Like [`Self::within_sector`], visiting each conservative candidate once in grid-cell
    /// order without building or scanning the sorting bitset (ADR-17294).
    ///
    /// Use this only for order-free reductions (such as commutative counts or `(distance, slot)`
    /// minimums). Because every row sits in exactly one list, no slot is visited twice.
    pub fn within_sector_unordered(
        &mut self,
        apex: BroadBody,
        dir: [f32; 2],
        cos_half: f32,
        r: f32,
        mask: u64,
        visit: impl FnMut(usize),
    ) {
        self.own_reader()
            .within_sector_unordered(apex, dir, cos_half, r, mask, visit);
    }

    /// Visit candidates for the XZ box with corners `min` and `max` (sorted per axis,
    /// so inverted corners mean the same box), in ascending slot order. The index pads
    /// the box by the largest row radius plus a rounding pad; `visit` applies the exact
    /// box test. `probe` supplies only the floor-rule band and underground flag. A NaN
    /// corner scans every cell.
    pub fn within_box(
        &mut self,
        probe: BroadBody,
        min: [f32; 2],
        max: [f32; 2],
        mask: u64,
        visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.own_reader().within_box(probe, min, max, mask, visit)
    }

    /// Nearest row by the caller's pure squared XZ distance, with `d <= max_r²`.
    /// NaN distances do not win; equal distances choose the lowest slot, including
    /// equality at the radius. Negative/NaN `max_r` returns `None`.
    ///
    /// Cells are visited in expanding Chebyshev rings, then wild and large rows. `dist_fn`
    /// must compute the squared XZ distance from this center to the current row, f32 as
    /// the game writes it (and may return NaN to reject a row); it must not have
    /// order-dependent effects. A score is safe when it is never below the squared XZ
    /// distance from the center to the row's disc: the center distance, the distance to
    /// the disc, or a larger penalized value. Arbitrary priority scores require
    /// [`Self::within`] and a host reduction. The result uses only callback floats, never
    /// a recomputed result distance.
    ///
    /// The walk stops at the first ring whose rows all lie farther than the incumbent
    /// (ADR-8875): such rows can neither win nor tie, so the result (the lowest slot
    /// among equal scores included) equals a linear scan's, but `dist_fn` is not called
    /// for them. [`SpatialStats::nearest_rings`] counts the rings walked.
    pub fn nearest(
        &mut self,
        point: BroadBody,
        mask: u64,
        max_r: f32,
        dist_fn: impl FnMut(usize) -> f32,
    ) -> Option<usize> {
        self.own_reader().nearest(point, mask, max_r, dist_fn)
    }

    /// Like [`Self::nearest`], seeded with a caller-supplied candidate slot (for example last
    /// tick's winner) and tightening the ring early-out with the distance to the point's own cell
    /// edges so ring 1 stops early when the incumbent already lies inside that cell (ADR-17294).
    ///
    /// The returned slot is bit-identical to [`Self::nearest`], including equal-distance
    /// lowest-slot ties and NaN handling.
    pub fn nearest_with_hint(
        &mut self,
        point: BroadBody,
        mask: u64,
        max_r: f32,
        hint: Option<usize>,
        dist_fn: impl FnMut(usize) -> f32,
    ) -> Option<usize> {
        self.own_reader()
            .nearest_with_hint(point, mask, max_r, hint, dist_fn)
    }

    /// Read-only probe: true when `accept` returns true for any conservative candidate of the same
    /// envelope as [`Self::within`]. Candidates come cell by cell (not in slot order), each once,
    /// and the walk stops at the first acceptance. No counters move and no buffer is touched, so
    /// shared (`&self`) callers can ask from several places; use it only for order-free questions
    /// whose `accept` has no order-dependent effects (fog of war's "does any watcher see this").
    pub fn any_within(
        &self,
        center: BroadBody,
        r: f32,
        mask: u64,
        mut accept: impl FnMut(usize) -> bool,
    ) -> bool {
        if self.grid.rows.is_empty() || self.grid.heads.is_empty() {
            return false;
        }
        let [x0, x1, z0, z1] = self.grid.bounds(&center, r);
        let free = self.grid.floor_free(&center);
        for z in z0..=z1 {
            for x in x0..=x1 {
                if self.grid.any_in_cell(
                    (z * self.grid.geometry.dims[0] + x) as usize,
                    &center,
                    mask,
                    free,
                    &mut accept,
                ) {
                    return true;
                }
            }
        }
        self.grid
            .any_in_cell(self.grid.config.max_cells, &center, mask, free, &mut accept)
            || self
                .grid
                .any_in_cell(self.grid.large_list(), &center, mask, free, &mut accept)
    }

    /// Turn debug capture on with these caps, or off with `None` (ADR-8562). Off by default.
    ///
    /// Turning it on allocates the query ring (`caps.queries` records) now; queries after it
    /// record their center, radius and hits into the ring without allocating. Capture only reads:
    /// every answer, visit order and counter is unchanged.
    pub fn set_debug_capture(&mut self, capture: Option<DebugCapture>) {
        match capture {
            None => self.debug = None,
            Some(caps) => {
                if self.debug.as_ref().is_none_or(|d| d.caps != caps) {
                    self.debug = Some(Box::new(SpatialCapture::new(caps)));
                }
            }
        }
    }

    /// The capture caps, `None` while capture is off.
    pub fn debug_capture(&self) -> Option<DebugCapture> {
        self.debug.as_ref().map(|d| d.caps)
    }

    /// What the capture holds (all zero while capture is off). `cells` counts the cells in use now.
    pub fn debug_capture_stats(&self) -> DebugCaptureStats {
        let Some(d) = self.debug.as_deref() else {
            return DebugCaptureStats::default();
        };
        let mut cells = 0;
        self.grid.for_each_cell_in_use(|_, _| cells += 1);
        DebugCaptureStats {
            cells,
            queries: d.filled,
            ..DebugCaptureStats::default()
        }
    }

    /// Draw the index into `sink` (ADR-8562): with [`DebugWhat::GRID`] the grid bounds and the
    /// outline of each cell in use now, with [`DebugWhat::OCCUPANCY`] each such cell's row count,
    /// and with [`DebugWhat::QUERIES`] the last queries of the ring, oldest first: a circle of the
    /// query radius around its center and a line from the center to each hit (the delivered
    /// candidates of a range query, the exact hits of `first_k_within_by`, the result of
    /// `nearest`; at most 16 per query). Draws nothing while capture is off. Reads state only.
    pub fn debug_emit(&self, sink: &mut dyn DebugSink, what: DebugWhat) {
        let Some(d) = self.debug.as_deref() else {
            return;
        };
        if (what.contains(DebugWhat::GRID) || what.contains(DebugWhat::OCCUPANCY))
            && !self.grid.rows.is_empty()
        {
            let mut y = f32::INFINITY;
            for row in self.grid.rows.iter().filter(|row| tame(&row.body)) {
                y = det_min(y, row.body.pos[1]);
            }
            let g = &self.grid.geometry;
            if let Some(grid) = GridShape::new(g.origin, g.inv_cell, g.dims, y) {
                if what.contains(DebugWhat::GRID) {
                    grid.emit_bounds(sink);
                }
                let mut left = d.caps.cells;
                self.grid.for_each_cell_in_use(|cell, count| {
                    if left > 0 {
                        left -= 1;
                        grid.emit_cell(sink, what, cell as u64, count);
                    }
                });
            }
        }
        if what.contains(DebugWhat::QUERIES) {
            for record in d.records() {
                if record.r.is_finite() && record.r >= 0.0 {
                    sink.circle(DebugKind::Query, record.center, record.r);
                }
                for &slot in &record.hits[..usize::from(record.kept)] {
                    if let Some(row) = self.grid.rows.get(slot as usize) {
                        sink.line(DebugKind::QueryHit, record.center, row.body.pos);
                    }
                }
            }
        }
    }

    /// Range gather into the `candidates` list ([`Self::within_mut`], which regathers after a
    /// refile and resumes by slot).
    fn list_candidates(&mut self, center: &BroadBody, r: f32, mask: u64) {
        self.candidates.clear();
        if !self.own_reader().gather_range(center, r, mask) {
            return;
        }
        // Enumerating word bits produces ascending slots without sorting each query.
        for (word_index, &bits) in self.scratch.candidate_bits.iter().enumerate() {
            let mut remaining = bits;
            while remaining != 0 {
                self.candidates
                    .push(word_index * 64 + remaining.trailing_zeros() as usize);
                remaining &= remaining - 1;
            }
        }
    }
}

impl SpatialReader<'_> {
    /// Current row for a slot ([`DetSpatial::row`]).
    pub fn row(&self, slot: usize) -> Option<&SpatialRow> {
        self.grid.rows.get(slot)
    }

    /// [`DetSpatial::within`] through a shared index.
    pub fn within(
        &mut self,
        center: BroadBody,
        r: f32,
        mask: u64,
        mut visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.scratch.stats.queries += 1;
        if let Some(d) = self.debug.as_deref_mut() {
            d.begin(center.pos, r);
        }
        // The marked slots are visited straight from the bitset (ADR-8875): the same ascending
        // sequence `gather` would list, without writing the candidate list first.
        self.gather_range(&center, r, mask);
        self.visit_marked(0, self.grid.rows.len(), &center, true, &mut visit)
    }

    /// [`DetSpatial::first_k_within`] through a shared index.
    pub fn first_k_within(&mut self, center: BroadBody, r: f32, mask: u64, k: usize, out: &mut Vec<usize>) {
        out.clear();
        self.first_k_visit(&center, r, mask, |slot| {
            if out.len() < k {
                out.push(slot);
            }
            if out.len() == k {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
    }

    /// [`DetSpatial::first_k_within_by`] through a shared index.
    pub fn first_k_within_by(
        &mut self,
        center: BroadBody,
        r: f32,
        mask: u64,
        k: usize,
        out: &mut Vec<usize>,
        mut accept: impl FnMut(usize) -> bool,
    ) {
        out.clear();
        self.first_k_visit(&center, r, mask, |slot| {
            if out.len() == k {
                return ControlFlow::Break(());
            }
            if accept(slot) {
                out.push(slot);
            }
            if out.len() == k {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        self.scratch.stats.hits += out.len() as u64;
        if let Some(d) = self.debug.as_deref_mut() {
            // Exact hits replace the conservative candidates `within` recorded.
            d.set_hits(out);
        }
    }

    /// [`DetSpatial::along_segment`] through a shared index.
    pub fn along_segment(
        &mut self,
        from: BroadBody,
        to: [f32; 2],
        r: f32,
        mask: u64,
        mut visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.scratch.stats.segment_queries += 1;
        if self.begin_gather(mask) {
            match self.grid.segment_walk(&from, to, r) {
                Some(walk) => self.walk_segment(walk),
                None => self.gather_rect(self.grid.all_cells()),
            }
            self.gather_free_lists();
        }
        self.visit_marked(0, self.grid.rows.len(), &from, false, &mut visit)
    }

    /// [`DetSpatial::first_along_segment`] through a shared index.
    pub fn first_along_segment(
        &mut self,
        from: BroadBody,
        to: [f32; 2],
        r: f32,
        mask: u64,
        mut accept: impl FnMut(usize) -> bool,
    ) -> Option<usize> {
        let mut found = None;
        let _ = self.along_segment(from, to, r, mask, |slot| {
            if accept(slot) {
                found = Some(slot);
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        if found.is_some() {
            self.scratch.stats.hits += 1;
        }
        found
    }

    /// [`DetSpatial::within_sector`] through a shared index.
    pub fn within_sector(
        &mut self,
        apex: BroadBody,
        dir: [f32; 2],
        cos_half: f32,
        r: f32,
        mask: u64,
        mut visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.scratch.stats.shape_queries += 1;
        if self.begin_gather(mask) {
            if let Some(cull) = self.grid.sector_cull(&apex, dir, cos_half, r) {
                self.gather_sector(&cull);
            } else {
                let bounds = self.grid.sector_bounds(&apex, dir, cos_half, r);
                self.gather_rect(bounds);
            }
            self.gather_free_lists();
        }
        self.visit_marked(0, self.grid.rows.len(), &apex, false, &mut visit)
    }

    /// [`DetSpatial::within_sector_unordered`] through a shared index (ADR-17294).
    pub fn within_sector_unordered(
        &mut self,
        apex: BroadBody,
        dir: [f32; 2],
        cos_half: f32,
        r: f32,
        mask: u64,
        mut visit: impl FnMut(usize),
    ) {
        self.scratch.stats.shape_queries += 1;
        if self.grid.rows.is_empty() {
            return;
        }
        let free = self.grid.floor_free(&apex);
        let mut marked = 0_u64;
        let mut delivered = 0_u64;
        if let Some(cull) = self.grid.sector_cull(&apex, dir, cos_half, r) {
            let [x0, x1, z0, z1] = cull.bounds;
            if x0 <= x1 && z0 <= z1 {
                let dims0 = self.grid.geometry.dims[0];
                let packed = self.grid.packed;
                let mut walked = 0_u64;
                for z in z0..=z1 {
                    let Some((lo_x, hi_x)) = cull.row_x_bounds(z) else {
                        continue;
                    };
                    let mut run_x0 = lo_x;
                    while run_x0 <= hi_x && !cull.cell_overlaps(run_x0, z) {
                        run_x0 += 1;
                    }
                    if run_x0 > hi_x {
                        continue;
                    }
                    let mut run_x1 = hi_x;
                    while run_x1 > run_x0 && !cull.cell_overlaps(run_x1, z) {
                        run_x1 -= 1;
                    }
                    let row = z * dims0;
                    if packed {
                        let span = self.grid.pack_first[(row + run_x0) as usize] as usize
                            ..self.grid.pack_first[(row + run_x1 + 1) as usize] as usize;
                        let (m, d) = self.visit_members_unordered(span, &apex, mask, free, &mut visit);
                        marked += m;
                        delivered += d;
                    } else {
                        for x in run_x0..=run_x1 {
                            let (m, d) =
                                self.visit_cell_unordered((row + x) as usize, &apex, mask, free, &mut visit);
                            marked += m;
                            delivered += d;
                        }
                    }
                    walked += (run_x1 - run_x0 + 1) as u64;
                }
                self.scratch.stats.cells_walked += walked;
            }
        } else {
            let [x0, x1, z0, z1] = self.grid.sector_bounds(&apex, dir, cos_half, r);
            if x0 <= x1 && z0 <= z1 {
                let dims0 = self.grid.geometry.dims[0];
                if self.grid.packed {
                    for z in z0..=z1 {
                        let row = z * dims0;
                        let span = self.grid.pack_first[(row + x0) as usize] as usize
                            ..self.grid.pack_first[(row + x1 + 1) as usize] as usize;
                        let (m, d) = self.visit_members_unordered(span, &apex, mask, free, &mut visit);
                        marked += m;
                        delivered += d;
                    }
                } else {
                    for z in z0..=z1 {
                        let row = z * dims0;
                        for x in x0..=x1 {
                            let (m, d) =
                                self.visit_cell_unordered((row + x) as usize, &apex, mask, free, &mut visit);
                            marked += m;
                            delivered += d;
                        }
                    }
                }
                self.scratch.stats.cells_walked += ((x1 - x0 + 1) * (z1 - z0 + 1)) as u64;
            }
        }
        let (m_wild, d_wild) =
            self.visit_cell_unordered(self.grid.config.max_cells, &apex, mask, free, &mut visit);
        let (m_large, d_large) =
            self.visit_cell_unordered(self.grid.large_list(), &apex, mask, free, &mut visit);
        self.scratch.stats.marked += marked + m_wild + m_large;
        self.scratch.stats.candidates += delivered + d_wild + d_large;
    }

    /// [`DetSpatial::within_box`] through a shared index.
    pub fn within_box(
        &mut self,
        probe: BroadBody,
        min: [f32; 2],
        max: [f32; 2],
        mask: u64,
        mut visit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.scratch.stats.shape_queries += 1;
        if self.begin_gather(mask) {
            let bounds = self.grid.box_bounds(min, max);
            self.gather_rect(bounds);
            self.gather_free_lists();
        }
        self.visit_marked(0, self.grid.rows.len(), &probe, false, &mut visit)
    }

    /// [`DetSpatial::nearest`] through a shared index.
    pub fn nearest(
        &mut self,
        point: BroadBody,
        mask: u64,
        max_r: f32,
        mut dist_fn: impl FnMut(usize) -> f32,
    ) -> Option<usize> {
        self.scratch.stats.queries += 1;
        if max_r.is_nan() || max_r < 0.0 || self.grid.rows.is_empty() {
            return None;
        }
        if let Some(d) = self.debug.as_deref_mut() {
            d.begin(point.pos, max_r);
        }
        let bounds = self.grid.bounds(&point, max_r);
        let cx = self.grid.geometry.coord(point.pos[0], 0);
        let cz = self.grid.geometry.coord(point.pos[2], 1);
        let rings = (cx - bounds[0])
            .max(bounds[1] - cx)
            .max(cz - bounds[2])
            .max(bounds[3] - cz);
        let mut best = None;
        let mut best_d = max_r * max_r;
        // Ring early-out (ADR-8875): every row in ring k or beyond lies farther than `RingCut`'s
        // floor for ring k, so once that floor squared is above the incumbent, no later row can
        // win or tie. Wild and large rows are not in the rings and are always tested below.
        let cut = self.grid.ring_cut(&point);
        self.scratch.nearest_floor_free = self.grid.floor_free(&point);
        for ring in 0..=rings {
            if let Some(cut) = cut
                && cut.excludes(ring, best_d)
            {
                break;
            }
            self.scratch.stats.nearest_rings += 1;
            ring_spans(bounds, [cx, cz], ring, |z, xa, xb| {
                self.nearest_span([z, xa, xb], &point, mask, &mut dist_fn, &mut best, &mut best_d);
            });
        }
        for list in [self.grid.config.max_cells, self.grid.large_list()] {
            self.nearest_list(list, &point, mask, &mut dist_fn, &mut best, &mut best_d);
        }
        if let Some(slot) = best {
            self.scratch.stats.hits += 1;
            if let Some(d) = self.debug.as_deref_mut() {
                d.hit(slot);
            }
        }
        best
    }

    /// [`DetSpatial::nearest_with_hint`] through a shared index (ADR-17294).
    pub fn nearest_with_hint(
        &mut self,
        point: BroadBody,
        mask: u64,
        max_r: f32,
        hint: Option<usize>,
        mut dist_fn: impl FnMut(usize) -> f32,
    ) -> Option<usize> {
        self.scratch.stats.queries += 1;
        if max_r.is_nan() || max_r < 0.0 || self.grid.rows.is_empty() {
            return None;
        }
        if let Some(d) = self.debug.as_deref_mut() {
            d.begin(point.pos, max_r);
        }
        let bounds = self.grid.bounds(&point, max_r);
        let cx = self.grid.geometry.coord(point.pos[0], 0);
        let cz = self.grid.geometry.coord(point.pos[2], 1);
        let rings = (cx - bounds[0])
            .max(bounds[1] - cx)
            .max(cz - bounds[2])
            .max(bounds[3] - cz);
        let mut best = None;
        let mut best_d = max_r * max_r;
        let cut = self.grid.ring_cut(&point);
        self.scratch.nearest_floor_free = self.grid.floor_free(&point);
        if let Some(slot) = hint
            && slot < self.grid.rows.len()
            && self.grid.links[slot].mask & mask != 0
            && self
                .grid
                .same_floor(self.scratch.nearest_floor_free, slot, &point)
        {
            self.scratch.stats.candidates += 1;
            let d = dist_fn(slot);
            if d <= best_d {
                best = Some(slot);
                best_d = d;
            }
        }
        let edge_dist = cut.map_or(0.0, |_| self.grid.cell_edge_dist(&point, cx, cz));
        for ring in 0..=rings {
            if let Some(cut) = cut
                && cut.excludes_with_edge(ring, best_d, edge_dist)
            {
                break;
            }
            self.scratch.stats.nearest_rings += 1;
            ring_spans(bounds, [cx, cz], ring, |z, xa, xb| {
                self.nearest_span([z, xa, xb], &point, mask, &mut dist_fn, &mut best, &mut best_d);
            });
        }
        for list in [self.grid.config.max_cells, self.grid.large_list()] {
            self.nearest_list(list, &point, mask, &mut dist_fn, &mut best, &mut best_d);
        }
        if let Some(slot) = best {
            self.scratch.stats.hits += 1;
            if let Some(d) = self.debug.as_deref_mut() {
                d.hit(slot);
            }
        }
        best
    }

    /// [`Self::within`]'s visit (same candidates, same ascending slot order, same counters and
    /// debug records) with a gather that stops early (ADR-8875): the lists in the query's cell
    /// rectangle (plus the wild and large lists) are read in ascending order of their lowest slot.
    /// After reading list `i`, every candidate below the next list's lowest slot is already
    /// marked, so those slots are visited before the next list is read. A `Break` from `visit`
    /// (the k-th hit) leaves the remaining lists unread.
    fn first_k_visit(
        &mut self,
        center: &BroadBody,
        r: f32,
        mask: u64,
        mut visit: impl FnMut(usize) -> ControlFlow<()>,
    ) {
        self.scratch.stats.queries += 1;
        if let Some(d) = self.debug.as_deref_mut() {
            d.begin(center.pos, r);
        }
        if !self.begin_gather(mask) {
            return;
        }
        let mut order = std::mem::take(&mut self.scratch.order);
        order.clear();
        let [x0, x1, z0, z1] = self.grid.bounds(center, r);
        for z in z0..=z1 {
            for x in x0..=x1 {
                let cell = (z * self.grid.geometry.dims[0] + x) as usize;
                if self.grid.list_min[cell] != NONE {
                    order.push(cell);
                }
            }
        }
        for list in [self.grid.config.max_cells, self.grid.large_list()] {
            if self.grid.list_min[list] != NONE {
                order.push(list);
            }
        }
        // A slot sits in one list, so the lowest slots are distinct: the order is total.
        order.sort_unstable_by_key(|&list| self.grid.list_min[list]);
        let mut from = 0;
        for (i, &list) in order.iter().enumerate() {
            self.gather_cell(list);
            self.scratch.stats.first_k_lists += 1;
            let until = order
                .get(i + 1)
                .map_or(self.grid.rows.len(), |&next| self.grid.list_min[next]);
            if self
                .visit_marked(from, until, center, true, &mut visit)
                .is_break()
            {
                break;
            }
            from = until;
        }
        self.scratch.order = order;
    }
    /// Cells `xa..=xb` of grid row `z`, in ascending x. While the lists are packed they are one
    /// contiguous member span in the same order as cell by cell (ADR-10902).
    fn nearest_span(
        &mut self,
        [z, xa, xb]: [i64; 3],
        point: &BroadBody,
        mask: u64,
        dist_fn: &mut impl FnMut(usize) -> f32,
        best: &mut Option<usize>,
        best_d: &mut f32,
    ) {
        let row = z * self.grid.geometry.dims[0];
        if self.grid.packed {
            let span = self.grid.pack_first[(row + xa) as usize] as usize
                ..self.grid.pack_first[(row + xb + 1) as usize] as usize;
            self.nearest_members(span, point, mask, dist_fn, best, best_d);
            return;
        }
        for x in xa..=xb {
            self.nearest_list((row + x) as usize, point, mask, dist_fn, best, best_d);
        }
    }
    /// The nearest test over packed members `span`, in member order.
    fn nearest_members(
        &mut self,
        span: std::ops::Range<usize>,
        point: &BroadBody,
        mask: u64,
        dist_fn: &mut impl FnMut(usize) -> f32,
        best: &mut Option<usize>,
        best_d: &mut f32,
    ) {
        let free = self.scratch.nearest_floor_free;
        let mut delivered = 0_u64;
        for m in &self.grid.members[span] {
            if m.mask & mask != 0 && self.grid.same_floor(free, m.slot, point) {
                delivered += 1;
                let d = dist_fn(m.slot);
                if d <= *best_d && (best.is_none() || d < *best_d || best.is_some_and(|old| m.slot < old)) {
                    *best = Some(m.slot);
                    *best_d = d;
                }
            }
        }
        self.scratch.stats.candidates += delivered;
    }
    fn nearest_list(
        &mut self,
        cell: usize,
        point: &BroadBody,
        mask: u64,
        dist_fn: &mut impl FnMut(usize) -> f32,
        best: &mut Option<usize>,
        best_d: &mut f32,
    ) {
        if self.grid.packed {
            self.nearest_members(self.grid.packed_range(cell), point, mask, dist_fn, best, best_d);
            return;
        }
        let mut slot = self.grid.heads[cell];
        while slot != NONE {
            let link = self.grid.links[slot];
            if link.mask & mask != 0 && self.grid.same_floor(self.scratch.nearest_floor_free, slot, point) {
                self.scratch.stats.candidates += 1;
                let d = dist_fn(slot);
                if d <= *best_d && (best.is_none() || d < *best_d || best.is_some_and(|old| slot < old)) {
                    *best = Some(slot);
                    *best_d = d;
                }
            }
            slot = link.next;
        }
    }
    /// Mark the candidates of a range query; false when there are no rows.
    fn gather_range(&mut self, center: &BroadBody, r: f32, mask: u64) -> bool {
        if !self.begin_gather(mask) {
            return false;
        }
        let bounds = self.grid.bounds(center, r);
        self.gather_cells(bounds);
        self.gather_free_lists();
        true
    }
    /// Clear the candidate set and arm the gather for `mask`; false when there are no rows
    /// (nothing to gather). Sizes the bitset to this index, so a scratch may come from another one.
    fn begin_gather(&mut self, mask: u64) -> bool {
        if self.grid.rows.is_empty() {
            return false;
        }
        self.scratch
            .candidate_bits
            .resize(self.grid.rows.len().div_ceil(64), 0);
        self.scratch.candidate_bits.fill(0);
        self.scratch.gather_mask = mask;
        true
    }
    /// Visit the marked slots in `[from, until)` in ascending order (the bit words enumerate them
    /// sorted), applying the floor rule and counting each delivered candidate. The gather already
    /// applied the mask (ADR-10175). Reading the bits in place, instead of first listing every slot,
    /// lets a `Break` skip the rest (ADR-8875). `record` adds each delivered slot to the debug query
    /// ring (range and first-k queries only).
    fn visit_marked(
        &mut self,
        from: usize,
        until: usize,
        probe: &BroadBody,
        record: bool,
        visit: &mut impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let free = self.grid.floor_free(probe);
        // Hoisted out of the per-candidate loop (ADR-10902): the visitor cannot reach `self`, so
        // the delivered count is added once on every exit and the debug ring is asked about once.
        let record = record && self.debug.is_some();
        let mut delivered = 0_u64;
        let mut flow = ControlFlow::Continue(());
        let mut at = from;
        if free && !record {
            'words_fast: while at < until {
                let word = at / 64;
                let base = word * 64;
                let mut bits = self.scratch.candidate_bits[word] >> (at - base) << (at - base);
                if until - base < 64 {
                    bits &= (1_u64 << (until - base)) - 1;
                }
                while bits != 0 {
                    let slot = base + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    delivered += 1;
                    if visit(slot).is_break() {
                        flow = ControlFlow::Break(());
                        break 'words_fast;
                    }
                }
                at = base + 64;
            }
        } else {
            'words: while at < until {
                let word = at / 64;
                let base = word * 64;
                let mut bits = self.scratch.candidate_bits[word] >> (at - base) << (at - base);
                if until - base < 64 {
                    bits &= (1_u64 << (until - base)) - 1;
                }
                while bits != 0 {
                    let slot = base + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if !self.grid.same_floor(free, slot, probe) {
                        continue;
                    }
                    delivered += 1;
                    if record && let Some(d) = self.debug.as_deref_mut() {
                        d.hit(slot);
                    }
                    if visit(slot).is_break() {
                        flow = ControlFlow::Break(());
                        break 'words;
                    }
                }
                at = base + 64;
            }
        }
        self.scratch.stats.candidates += delivered;
        flow
    }
    /// Gather an inclusive cell rectangle (range queries; walked cells are not counted).
    fn gather_cells(&mut self, rect: [i64; 4]) {
        self.gather_rows(rect);
    }
    /// Mark every row of an inclusive cell rectangle. While the lists are packed, a rectangle row
    /// `x0..=x1` of cells is one contiguous member span (cells pack in index order), so each row
    /// of cells is marked in one pass instead of cell by cell (ADR-10902). Marking ORs bits and
    /// counts matches, so the marked set and `marked` are the same in any order.
    fn gather_rows(&mut self, [x0, x1, z0, z1]: [i64; 4]) {
        if !self.grid.packed {
            for z in z0..=z1 {
                for x in x0..=x1 {
                    self.gather_cell((z * self.grid.geometry.dims[0] + x) as usize);
                }
            }
            return;
        }
        if x0 > x1 {
            return;
        }
        let dims0 = self.grid.geometry.dims[0];
        for z in z0..=z1 {
            let row = z * dims0;
            let span = self.grid.pack_first[(row + x0) as usize] as usize
                ..self.grid.pack_first[(row + x1 + 1) as usize] as usize;
            self.gather_members(span);
        }
    }
    /// Mark the packed members in `span` that share a bit with `gather_mask`. Branch-free per
    /// member: a member whose mask misses ORs zero and counts zero (ADR-10902).
    fn gather_members(&mut self, span: std::ops::Range<usize>) {
        let mask = self.scratch.gather_mask;
        let bits = &mut self.scratch.candidate_bits;
        let mut marked = 0_u64;
        for m in &self.grid.members[span] {
            let hit = u64::from(m.mask & mask != 0);
            bits[m.slot / 64] |= hit << (m.slot % 64);
            marked += hit;
        }
        self.scratch.stats.marked += marked;
    }
    /// Visit packed members in `span` directly without building a sorting bitset (ADR-17294),
    /// returning `(marked, delivered)` so [`SpatialStats::marked`] matches [`Self::within_sector`].
    #[inline]
    fn visit_members_unordered(
        &self,
        span: std::ops::Range<usize>,
        probe: &BroadBody,
        mask: u64,
        free: bool,
        visit: &mut impl FnMut(usize),
    ) -> (u64, u64) {
        let mut delivered = 0_u64;
        if free {
            for m in &self.grid.members[span] {
                if m.mask & mask != 0 {
                    delivered += 1;
                    visit(m.slot);
                }
            }
            return (delivered, delivered);
        }
        let mut marked = 0_u64;
        for m in &self.grid.members[span] {
            if m.mask & mask != 0 {
                marked += 1;
                if self.grid.same_floor(false, m.slot, probe) {
                    delivered += 1;
                    visit(m.slot);
                }
            }
        }
        (marked, delivered)
    }

    /// Visit one cell list directly without building a sorting bitset (ADR-17294), returning
    /// `(marked, delivered)`.
    fn visit_cell_unordered(
        &self,
        cell: usize,
        probe: &BroadBody,
        mask: u64,
        free: bool,
        visit: &mut impl FnMut(usize),
    ) -> (u64, u64) {
        if self.grid.packed {
            return self.visit_members_unordered(self.grid.packed_range(cell), probe, mask, free, visit);
        }
        let mut marked = 0_u64;
        let mut delivered = 0_u64;
        let mut slot = self.grid.heads[cell];
        while slot != NONE {
            let link = self.grid.links[slot];
            if link.mask & mask != 0 {
                marked += 1;
                if self.grid.same_floor(free, slot, probe) {
                    delivered += 1;
                    visit(slot);
                }
            }
            slot = link.next;
        }
        (marked, delivered)
    }

    /// Gather the wild and large lists, whose rows are candidates of every query (ADR-8837).
    fn gather_free_lists(&mut self) {
        self.gather_cell(self.grid.config.max_cells);
        self.gather_cell(self.grid.large_list());
    }
    /// Gather an inclusive cell rectangle (shape queries; counts walked cells).
    fn gather_rect(&mut self, [x0, x1, z0, z1]: [i64; 4]) {
        self.gather_rows([x0, x1, z0, z1]);
        if x0 <= x1 && z0 <= z1 {
            self.scratch.stats.cells_walked += ((x1 - x0 + 1) * (z1 - z0 + 1)) as u64;
        }
    }
    /// Gather only the cells inside `cull.bounds` whose padded bounds intersect the sector
    /// (ADR-17294). Because the padded sector (or circle for reflex cones) is convex, each grid
    /// row's passing cells form one contiguous run `run_x0..=run_x1`, keeping packed reads
    /// contiguous and giving identical counters on packed and list grids.
    fn gather_sector(&mut self, cull: &SectorCull) {
        let [x0, x1, z0, z1] = cull.bounds;
        if x0 > x1 || z0 > z1 {
            return;
        }
        let dims0 = self.grid.geometry.dims[0];
        let packed = self.grid.packed;
        let mut walked = 0_u64;
        for z in z0..=z1 {
            let Some((lo_x, hi_x)) = cull.row_x_bounds(z) else {
                continue;
            };
            let mut run_x0 = lo_x;
            while run_x0 <= hi_x && !cull.cell_overlaps(run_x0, z) {
                run_x0 += 1;
            }
            if run_x0 > hi_x {
                continue;
            }
            let mut run_x1 = hi_x;
            while run_x1 > run_x0 && !cull.cell_overlaps(run_x1, z) {
                run_x1 -= 1;
            }
            let row = z * dims0;
            if packed {
                let span = self.grid.pack_first[(row + run_x0) as usize] as usize
                    ..self.grid.pack_first[(row + run_x1 + 1) as usize] as usize;
                self.gather_members(span);
            } else {
                for x in run_x0..=run_x1 {
                    self.gather_cell((row + x) as usize);
                }
            }
            walked += (run_x1 - run_x0 + 1) as u64;
        }
        self.scratch.stats.cells_walked += walked;
    }
    /// Gather every cell within `k` cells of the walk over the segment clamped to the
    /// grid. Rows outside the build bounds live in the clamped edge cells, and clamping
    /// is 1-Lipschitz, so the clamped walk keeps every candidate. The clamped segment is
    /// straight between the points where it crosses the grid's outer lines.
    fn walk_segment(&mut self, w: SegmentWalk) {
        let dims = self.grid.geometry.dims;
        let size = [dims[0] as f64, dims[1] as f64];
        let mut ts = [0.0_f64, 1.0, 1.0, 1.0, 1.0, 1.0];
        let mut n = 2;
        for axis in [0_usize, 1] {
            let du = w.b[axis] - w.a[axis];
            if du != 0.0 {
                for edge in [0.0, size[axis]] {
                    let t = (edge - w.a[axis]) / du;
                    if t > 0.0 && t < 1.0 {
                        ts[n] = t;
                        n += 1;
                    }
                }
            }
        }
        // Insertion sort of at most six finite parameters.
        for i in 1..n {
            let mut j = i;
            while j > 0 && ts[j - 1] > ts[j] {
                ts.swap(j - 1, j);
                j -= 1;
            }
        }
        let at = |t: f64| {
            let p = if t >= 1.0 {
                w.b
            } else {
                [w.a[0] + t * (w.b[0] - w.a[0]), w.a[1] + t * (w.b[1] - w.a[1])]
            };
            [
                det_clamp_f64(p[0], 0.0, size[0]),
                det_clamp_f64(p[1], 0.0, size[1]),
            ]
        };
        let mut p = at(ts[0]);
        let mut cur = [cell_of(p[0], dims[0]), cell_of(p[1], dims[1])];
        let k = w.k;
        self.gather_rect([
            (cur[0] - k).max(0),
            (cur[0] + k).min(dims[0] - 1),
            (cur[1] - k).max(0),
            (cur[1] + k).min(dims[1] - 1),
        ]);
        for &t in &ts[1..n] {
            let q = at(t);
            self.walk_piece(p, q, &mut cur, k);
            p = q;
        }
    }
    /// Amanatides-Woo cell walk from `p` to `q` (cell units, inside the grid box),
    /// starting in `cur`, gathering the leading strip of the window at each step.
    /// Steps are forced toward the end cell, so the walk always terminates there.
    fn walk_piece(&mut self, p: [f64; 2], q: [f64; 2], cur: &mut [i64; 2], k: i64) {
        let dims = self.grid.geometry.dims;
        let end = [cell_of(q[0], dims[0]), cell_of(q[1], dims[1])];
        let d = [q[0] - p[0], q[1] - p[1]];
        let step = |axis: usize, cur: &[i64; 2]| if end[axis] > cur[axis] { 1 } else { -1 };
        // Parameter at which the walk leaves the current cell on `axis`. Recomputed from
        // the start point each step, so no error accumulates along long walks.
        let leave = |axis: usize, cur: &[i64; 2]| {
            let edge = if step(axis, cur) > 0 {
                cur[axis] + 1
            } else {
                cur[axis]
            };
            (edge as f64 - p[axis]) / d[axis]
        };
        while *cur != end {
            let axis = if cur[0] == end[0] {
                1
            } else if cur[1] == end[1] || leave(0, cur) <= leave(1, cur) {
                0
            } else {
                1
            };
            let s = step(axis, cur);
            cur[axis] += s;
            let lead = cur[axis] + s * k;
            if lead < 0 || lead >= dims[axis] {
                continue;
            }
            let other = 1 - axis;
            let lo = (cur[other] - k).max(0);
            let hi = (cur[other] + k).min(dims[other] - 1);
            for o in lo..=hi {
                let (x, z) = if axis == 0 { (lead, o) } else { (o, lead) };
                self.gather_cell((z * dims[0] + x) as usize);
            }
            self.scratch.stats.cells_walked += (hi - lo + 1) as u64;
        }
    }
    /// Mark the cell's rows that share a bit with `gather_mask`.
    fn gather_cell(&mut self, cell: usize) {
        if self.grid.packed {
            self.gather_members(self.grid.packed_range(cell));
            return;
        }
        let mask = self.scratch.gather_mask;
        let mut marked = 0;
        let mut slot = self.grid.heads[cell];
        while slot != NONE {
            let link = &self.grid.links[slot];
            if link.mask & mask != 0 {
                self.scratch.candidate_bits[slot / 64] |= 1 << (slot % 64);
                marked += 1;
            }
            slot = link.next;
        }
        self.scratch.stats.marked += marked;
    }
}

impl Grid {
    fn any_in_cell(
        &self,
        cell: usize,
        center: &BroadBody,
        mask: u64,
        free: bool,
        accept: &mut impl FnMut(usize) -> bool,
    ) -> bool {
        let Some(&head) = self.heads.get(cell) else {
            return false;
        };
        if self.packed {
            return self.members[self.packed_range(cell)]
                .iter()
                .any(|m| m.mask & mask != 0 && self.same_floor(free, m.slot, center) && accept(m.slot));
        }
        let mut slot = head;
        while slot != NONE {
            let link = &self.links[slot];
            if link.mask & mask != 0 && self.same_floor(free, slot, center) && accept(slot) {
                return true;
            }
            slot = link.next;
        }
        false
    }

    /// Each grid cell holding at least one row now: `(cell index, rows)`, ascending. The wild list
    /// is not a cell and is skipped.
    fn for_each_cell_in_use(&self, mut visit: impl FnMut(usize, u64)) {
        let total = (self.geometry.dims[0] * self.geometry.dims[1]) as usize;
        for (cell, &head) in self.heads.iter().take(total).enumerate() {
            let mut count = 0_u64;
            let mut slot = head;
            while slot != NONE {
                count += 1;
                slot = self.links[slot].next;
            }
            if count > 0 {
                visit(cell, count);
            }
        }
    }

    /// The ring early-out's inputs for this point, or `None` (no early-out) for a point that is
    /// not tame or a grid without finite cells (ADR-8875).
    fn ring_cut(&self, point: &BroadBody) -> Option<RingCut> {
        let inv = self.geometry.inv_cell;
        if !tame(point) || !inv.is_finite() || inv <= 0.0 || !self.max_radius.is_finite() {
            return None;
        }
        let cell = 1.0 / inv;
        let g = &self.geometry;
        let big = det_max(
            det_max(abs(point.pos[0]), abs(point.pos[2])),
            det_max(abs(g.origin[0]), abs(g.origin[1])),
        );
        cell.is_finite().then_some(RingCut {
            cell,
            max_radius: self.max_radius,
            big,
        })
    }
    fn matches(&self, slot: usize, center: &BroadBody, mask: u64) -> bool {
        let row = &self.rows[slot];
        row.group_mask & mask != 0 && !bodies_on_different_floors(self.config.floor_rule, center, &row.body)
    }
    /// The list after the wild list (`max_cells`): rows whose `|radius|` is above the large
    /// threshold (ADR-8837).
    fn large_list(&self) -> usize {
        self.config.max_cells + 1
    }
    /// A row whose finite `|radius|` is above the large threshold.
    fn is_large(&self, body: &BroadBody) -> bool {
        body.radius.is_finite() && abs(body.radius) > self.config.large_threshold()
    }
    /// The floor-rule half of [`Self::matches`], for paths that already checked the mask. `free`
    /// is [`Self::floor_free`] for `center`: true skips the row read.
    fn same_floor(&self, free: bool, slot: usize, center: &BroadBody) -> bool {
        free || !bodies_on_different_floors(self.config.floor_rule, center, &self.rows[slot].body)
    }
    /// True when no row of the last build can be on another floor than `center`: the rule is
    /// `Never`, or `center`'s band overlaps every row's band. For a row band `b`,
    /// `center.band[1] >= band_lo_max >= b[0]` and `b[1] >= band_hi_min >= center.band[0]`, so
    /// neither "apart" comparison of [`bodies_on_different_floors`] holds; NaN rows never are apart,
    /// and a NaN in `center` fails this test and keeps the per-row check.
    fn floor_free(&self, center: &BroadBody) -> bool {
        match self.config.floor_rule {
            FloorRule::Never => true,
            FloorRule::Bands | FloorRule::UndergroundOnly => {
                center.band[1] >= self.band_lo_max && self.band_hi_min >= center.band[0]
            }
        }
    }
    fn destination(&self, body: &BroadBody) -> usize {
        if !tame(body) {
            self.config.max_cells
        } else if self.is_large(body) {
            self.large_list()
        } else {
            self.geometry.index(body.pos)
        }
    }
    fn file(&mut self, slot: usize, cell: usize) {
        let next = self.heads[cell];
        if next != NONE {
            self.links[next].prev = slot;
        }
        self.heads[cell] = slot;
        self.links[slot] = Link {
            prev: NONE,
            next,
            cell,
            mask: self.rows[slot].group_mask,
        };
        self.list_min[cell] = self.list_min[cell].min(slot);
        if cell == self.config.max_cells {
            self.wild_rows += 1;
        } else if cell == self.large_list() {
            self.large_rows += 1;
        }
    }
    fn unfile(&mut self, slot: usize) {
        let Link { prev, next, cell, .. } = self.links[slot];
        if prev == NONE {
            self.heads[cell] = next;
        } else {
            self.links[prev].next = next;
        }
        if next != NONE {
            self.links[next].prev = prev;
        }
        if self.list_min[cell] == slot {
            let mut low = NONE;
            let mut at = self.heads[cell];
            while at != NONE {
                low = low.min(at);
                at = self.links[at].next;
            }
            self.list_min[cell] = low;
        }
        if cell == self.config.max_cells {
            self.wild_rows -= 1;
        } else if cell == self.large_list() {
            self.large_rows -= 1;
        }
    }
    fn bounds(&self, center: &BroadBody, r: f32) -> [i64; 4] {
        let reach = abs(r) + self.max_radius;
        if !tame(center) || !reach.is_finite() || !(reach * reach).is_finite() {
            return [0, self.geometry.dims[0] - 1, 0, self.geometry.dims[1] - 1];
        }
        let x = center.pos[0];
        let z = center.pos[2];
        let px = query_pad(reach, x);
        let pz = query_pad(reach, z);
        [
            self.geometry.coord(x - reach - px, 0),
            self.geometry.coord(x + reach + px, 0),
            self.geometry.coord(z - reach - pz, 1),
            self.geometry.coord(z + reach + pz, 1),
        ]
    }
    fn all_cells(&self) -> [i64; 4] {
        [0, self.geometry.dims[0] - 1, 0, self.geometry.dims[1] - 1]
    }
    /// Cell rectangle of the world box `[lo - pad, hi + pad]`. Monotone `coord` keeps it
    /// conservative; infinities clamp to the grid edge. A NaN scans every cell.
    fn padded_rect(&self, lo: [f32; 2], hi: [f32; 2], pad: f32) -> [i64; 4] {
        if lo.iter().chain(&hi).any(|v| v.is_nan()) || pad.is_nan() {
            return self.all_cells();
        }
        let g = &self.geometry;
        [
            g.coord(lo[0] - pad, 0),
            g.coord(hi[0] + pad, 0),
            g.coord(lo[1] - pad, 1),
            g.coord(hi[1] + pad, 1),
        ]
    }
    fn box_bounds(&self, min: [f32; 2], max: [f32; 2]) -> [i64; 4] {
        if min.iter().chain(&max).any(|v| v.is_nan()) {
            return self.all_cells();
        }
        let lo = [det_min(min[0], max[0]), det_min(min[1], max[1])];
        let hi = [det_max(min[0], max[0]), det_max(min[1], max[1])];
        let big = det_max(det_max(abs(lo[0]), abs(lo[1])), det_max(abs(hi[0]), abs(hi[1])));
        let pad = self.max_radius + query_pad(self.max_radius, big);
        self.padded_rect(lo, hi, pad)
    }
    fn sector_bounds(&self, apex: &BroadBody, dir: [f32; 2], cos_half: f32, r: f32) -> [i64; 4] {
        let reach = abs(r) + self.max_radius;
        let len2 = dir[0] * dir[0] + dir[1] * dir[1];
        let sharp = tame(apex)
            && reach.is_finite()
            && (reach * reach).is_finite()
            && len2.is_finite()
            && len2 >= f32::MIN_POSITIVE
            && !cos_half.is_nan();
        if !sharp {
            return self.bounds(apex, r);
        }
        let len = crate::linalg::sqrt(len2);
        let u = [dir[0] / len, dir[1] / len];
        let c = det_clamp(cos_half, -1.0, 1.0);
        let s = crate::linalg::sqrt(det_max(1.0 - c * c, 0.0));
        let ra = abs(r);
        // The two edge rays (rotate u by -half and +half) and the apex bound the box;
        // an axis extreme joins it when that axis direction lies inside the cone.
        let edges = [
            [ra * (u[0] * c - u[1] * s), ra * (u[1] * c + u[0] * s)],
            [ra * (u[0] * c + u[1] * s), ra * (u[1] * c - u[0] * s)],
        ];
        let mut lo = [0.0_f32; 2];
        let mut hi = [0.0_f32; 2];
        for axis in [0_usize, 1] {
            for e in &edges {
                lo[axis] = det_min(lo[axis], e[axis]);
                hi[axis] = det_max(hi[axis], e[axis]);
            }
            if u[axis] >= c {
                hi[axis] = ra;
            }
            if -u[axis] >= c {
                lo[axis] = -ra;
            }
        }
        let p = [apex.pos[0], apex.pos[2]];
        let big = det_max(abs(p[0]), abs(p[1]));
        let pad = self.max_radius + query_pad(reach, big);
        self.padded_rect([p[0] + lo[0], p[1] + lo[1]], [p[0] + hi[0], p[1] + hi[1]], pad)
    }
    /// Conservative per-cell sector culler for [`SpatialReader::within_sector`], or `None` when
    /// degenerate coordinates or non-finite bounds require scanning the full bounding rectangle.
    fn sector_cull(&self, apex: &BroadBody, dir: [f32; 2], cos_half: f32, r: f32) -> Option<SectorCull> {
        let inv = self.geometry.inv_cell;
        let reach = abs(r) + self.max_radius;
        if !tame(apex)
            || !inv.is_finite()
            || inv <= 0.0
            || !self.max_radius.is_finite()
            || !reach.is_finite()
            || !(reach * reach).is_finite()
        {
            return None;
        }
        let cell = 1.0_f64 / f64::from(inv);
        if !cell.is_finite() {
            return None;
        }
        let bounds = self.sector_bounds(apex, dir, cos_half, r);
        let p = [f64::from(apex.pos[0]), f64::from(apex.pos[2])];
        let big = det_max(abs(apex.pos[0]), abs(apex.pos[2]));
        let big_grid = det_max(
            big,
            det_max(abs(self.geometry.origin[0]), abs(self.geometry.origin[1])),
        );
        let base_pad = f64::from(self.max_radius) + f64::from(query_pad(reach, big));
        let slack = cell * 1.0e-4 + (f64::from(big_grid) + f64::from(reach)) * 1.0e-5 + 1.0e-4;
        let pad = base_pad + slack;
        let padded_r = f64::from(abs(r)) + pad;
        let padded_r_sq = padded_r * padded_r;
        if !padded_r_sq.is_finite() {
            return None;
        }
        let len2 = dir[0] * dir[0] + dir[1] * dir[1];
        let sharp = len2.is_finite() && len2 >= f32::MIN_POSITIVE && !cos_half.is_nan();
        let planes = if sharp && cos_half >= 0.0 {
            let d0 = f64::from(dir[0]);
            let d1 = f64::from(dir[1]);
            let len = crate::det_math::DetMath::sqrt_f64(&crate::det_math::PinnedLibm, d0 * d0 + d1 * d1);
            let u = [d0 / len, d1 / len];
            let c = f64::from(det_clamp(cos_half, 0.0, 1.0));
            let s2 = 1.0 - c * c;
            let s = crate::det_math::DetMath::sqrt_f64(
                &crate::det_math::PinnedLibm,
                if s2 > 0.0 { s2 } else { 0.0 },
            );
            let n1 = [u[1] * c + u[0] * s, -u[0] * c + u[1] * s];
            let n2 = [-u[1] * c + u[0] * s, u[0] * c + u[1] * s];
            let inv_of = |nx: f64| {
                if nx > 1.0e-12 || nx < -1.0e-12 {
                    1.0 / nx
                } else {
                    0.0
                }
            };
            Some(SectorPlanes {
                normals: [u, n1, n2],
                inv_nx: [inv_of(u[0]), inv_of(n1[0]), inv_of(n2[0])],
                pad,
            })
        } else {
            None
        };
        Some(SectorCull {
            bounds,
            origin: [
                f64::from(self.geometry.origin[0]),
                f64::from(self.geometry.origin[1]),
            ],
            cell,
            inv_cell: f64::from(inv),
            dims: self.geometry.dims,
            apex: p,
            padded_r,
            padded_r_sq,
            planes,
        })
    }
    /// Minimum distance from `point` to the inner boundary of any neighboring grid cell around
    /// `(cx, cz)`. Used by [`SpatialReader::nearest_with_hint`] to tighten ring early-outs.
    fn cell_edge_dist(&self, point: &BroadBody, cx: i64, cz: i64) -> f32 {
        let g = &self.geometry;
        let cell = 1.0_f64 / f64::from(g.inv_cell);
        let px = f64::from(point.pos[0]);
        let pz = f64::from(point.pos[2]);
        let ox = f64::from(g.origin[0]);
        let oz = f64::from(g.origin[1]);
        let mut d = f64::INFINITY;
        if cx > 0 {
            let v = px - (ox + cx as f64 * cell);
            if v < d {
                d = v;
            }
        }
        if cx + 1 < g.dims[0] {
            let v = (ox + (cx + 1) as f64 * cell) - px;
            if v < d {
                d = v;
            }
        }
        if cz > 0 {
            let v = pz - (oz + cz as f64 * cell);
            if v < d {
                d = v;
            }
        }
        if cz + 1 < g.dims[1] {
            let v = (oz + (cz + 1) as f64 * cell) - pz;
            if v < d {
                d = v;
            }
        }
        if d.is_finite() && d > 0.0 { d as f32 } else { 0.0 }
    }
    /// Cell-space segment and window half-width, or `None` to scan every cell.
    fn segment_walk(&self, from: &BroadBody, to: [f32; 2], r: f32) -> Option<SegmentWalk> {
        if !tame(from) || !to.iter().all(|v| v.is_finite()) {
            return None;
        }
        let a = [from.pos[0], from.pos[2]];
        let reach = abs(r) + self.max_radius;
        // |dx| + |dz| bounds the length without a square root.
        let span = abs(to[0] - a[0]) + abs(to[1] - a[1]);
        let big = det_max(det_max(abs(a[0]), abs(a[1])), det_max(abs(to[0]), abs(to[1])));
        let padded = reach + query_pad(reach + span, big);
        if !padded.is_finite() || !(padded * padded).is_finite() {
            return None;
        }
        let g = &self.geometry;
        let inv = f64::from(g.inv_cell);
        let cell = |v: f32, axis: usize| (f64::from(v) - f64::from(g.origin[axis])) * inv;
        let ua = [cell(a[0], 0), cell(a[1], 1)];
        let ub = [cell(to[0], 0), cell(to[1], 1)];
        let near = |u: f64| (-WALK_LIMIT..=WALK_LIMIT).contains(&u);
        let max_dim = g.dims[0].max(g.dims[1]);
        // Window reach in cells: the padded capsule, plus 1/1024 cell for the walk's
        // rounding and the f32 rounding of `coord` (relative 2^-23 within the grid).
        let reach_cells = f64::from(padded) * inv + 1.0 / 1024.0 + max_dim as f64 / 2_097_152.0;
        if !(ua.iter().chain(&ub).all(|&u| near(u)) && reach_cells < max_dim as f64) {
            return None;
        }
        Some(SegmentWalk {
            a: ua,
            b: ub,
            // A point within d cells (per axis) of a cell's closed box lies at most
            // floor(d) + 1 cells from it.
            k: reach_cells as i64 + 1,
        })
    }
    /// Copy the cell lists into `members`, cell by cell (a counting sort), keeping each list's
    /// order: `file` prepends, so a list right after a build runs from its highest slot down, and
    /// placing slots from the highest down reproduces that. `used` grid cells, then the wild list,
    /// then the large list (ADR-8837). Leaves `packed` false when a count would not fit `u32` (the lists still answer).
    fn pack(&mut self, used: usize) {
        self.packed = false;
        let n = self.links.len();
        if u32::try_from(n).is_err() {
            return;
        }
        let max_cells = self.config.max_cells;
        // Sized once to the largest geometry, like `heads`, so a growing grid never allocates.
        if self.pack_first.len() < max_cells + 4 {
            self.pack_first.resize(max_cells + 4, 0);
        }
        // Wild (`max_cells`) and large (`max_cells + 1`) pack right after the used cells.
        let packed_cell = |cell: usize| {
            if cell >= max_cells {
                used + (cell - max_cells)
            } else {
                cell
            }
        };
        let first = &mut self.pack_first[..used + 4];
        first.fill(0);
        for link in &self.links {
            first[packed_cell(link.cell) + 2] += 1;
        }
        for i in 2..first.len() {
            first[i] += first[i - 1];
        }
        self.members.clear();
        self.members.resize(n, Member { slot: 0, mask: 0 });
        for slot in (0..n).rev() {
            let link = &self.links[slot];
            let cursor = &mut first[packed_cell(link.cell) + 1];
            self.members[*cursor as usize] = Member {
                slot,
                mask: link.mask,
            };
            *cursor += 1;
        }
        self.pack_wild = used;
        self.packed = true;
    }
    /// The packed member range of `cell` (`max_cells` is the wild list, `max_cells + 1` the large
    /// list). Only while `packed`.
    fn packed_range(&self, cell: usize) -> std::ops::Range<usize> {
        let max_cells = self.config.max_cells;
        let i = if cell >= max_cells {
            self.pack_wild + (cell - max_cells)
        } else {
            cell
        };
        self.pack_first[i] as usize..self.pack_first[i + 1] as usize
    }
}

/// Half-plane normals and padding for convex (`cos_half >= 0`) sector culling.
#[derive(Debug, Clone, Copy)]
struct SectorPlanes {
    normals: [[f64; 2]; 3],
    inv_nx: [f64; 3],
    pad: f64,
}

/// Conservative per-cell test for [`SpatialReader::within_sector`] (ADR-17294).
#[derive(Debug, Clone, Copy)]
struct SectorCull {
    bounds: [i64; 4],
    origin: [f64; 2],
    cell: f64,
    inv_cell: f64,
    dims: [i64; 2],
    apex: [f64; 2],
    padded_r: f64,
    padded_r_sq: f64,
    planes: Option<SectorPlanes>,
}

impl SectorCull {
    /// O(1) conservative X cell bracket `[cx0, cx1]` for grid row `cz`, intersecting the row's Z
    /// slab against the padded circle extent and convex cone half-planes without per-row `sqrt`
    /// or division. Returns `None` when no point in the row lies inside the padded sector.
    #[inline]
    fn row_x_bounds(&self, cz: i64) -> Option<(i64, i64)> {
        let [x0, x1, _, _] = self.bounds;
        let dz0 = if cz == 0 {
            f64::NEG_INFINITY
        } else {
            self.origin[1] + cz as f64 * self.cell - self.apex[1]
        };
        let dz1 = if cz + 1 >= self.dims[1] {
            f64::INFINITY
        } else {
            self.origin[1] + (cz + 1) as f64 * self.cell - self.apex[1]
        };
        let qz = if dz1 < 0.0 {
            dz1
        } else if dz0 > 0.0 {
            dz0
        } else {
            0.0
        };
        if self.padded_r_sq - qz * qz < 0.0 {
            return None;
        }
        let Some(planes) = self.planes else {
            return Some((x0, x1));
        };
        let mut lo_x = -self.padded_r;
        let mut hi_x = self.padded_r;
        let neg_pad = -planes.pad;
        for (n, inv_nx) in planes.normals.into_iter().zip(planes.inv_nx) {
            let tz = if n[1] > 0.0 {
                dz1 * n[1]
            } else if n[1] < 0.0 {
                dz0 * n[1]
            } else {
                0.0
            };
            if tz == f64::INFINITY {
                continue;
            }
            let rhs = neg_pad - tz;
            if inv_nx > 0.0 {
                let v = rhs * inv_nx;
                if v > lo_x {
                    lo_x = v;
                }
            } else if inv_nx < 0.0 {
                let v = rhs * inv_nx;
                if v < hi_x {
                    hi_x = v;
                }
            } else if n[0] == 0.0 && tz < neg_pad {
                return None;
            }
        }
        if lo_x > hi_x + self.cell * 1.0e-6 {
            return None;
        }
        if !lo_x.is_finite() || !hi_x.is_finite() {
            return Some((x0, x1));
        }
        let cx0 = floor_i64_clamped((self.apex[0] + lo_x - self.origin[0]) * self.inv_cell, x0, x1)
            .saturating_sub(1)
            .max(x0);
        let cx1 = floor_i64_clamped((self.apex[0] + hi_x - self.origin[0]) * self.inv_cell, x0, x1)
            .saturating_add(1)
            .min(x1);
        Some((cx0, cx1))
    }

    #[inline]
    fn cell_overlaps(&self, cx: i64, cz: i64) -> bool {
        // Edge cells hold rows clamped from outside the grid bounds, so their outer faces stay
        // unbounded to remain conservative on both packed and updated grids.
        let dx0 = if cx == 0 {
            f64::NEG_INFINITY
        } else {
            self.origin[0] + cx as f64 * self.cell - self.apex[0]
        };
        let dx1 = if cx + 1 >= self.dims[0] {
            f64::INFINITY
        } else {
            self.origin[0] + (cx + 1) as f64 * self.cell - self.apex[0]
        };
        let dz0 = if cz == 0 {
            f64::NEG_INFINITY
        } else {
            self.origin[1] + cz as f64 * self.cell - self.apex[1]
        };
        let dz1 = if cz + 1 >= self.dims[1] {
            f64::INFINITY
        } else {
            self.origin[1] + (cz + 1) as f64 * self.cell - self.apex[1]
        };
        let qx = if dx1 < 0.0 {
            dx1
        } else if dx0 > 0.0 {
            dx0
        } else {
            0.0
        };
        let qz = if dz1 < 0.0 {
            dz1
        } else if dz0 > 0.0 {
            dz0
        } else {
            0.0
        };
        if qx * qx + qz * qz > self.padded_r_sq {
            return false;
        }
        if let Some(planes) = self.planes {
            let neg_pad = -planes.pad;
            if max_dot_box(dx0, dx1, dz0, dz1, planes.normals[0]) < neg_pad
                || max_dot_box(dx0, dx1, dz0, dz1, planes.normals[1]) < neg_pad
                || max_dot_box(dx0, dx1, dz0, dz1, planes.normals[2]) < neg_pad
            {
                return false;
            }
        }
        true
    }
}

#[inline]
fn floor_i64_clamped(v: f64, lo: i64, hi: i64) -> i64 {
    if v <= lo as f64 {
        return lo;
    }
    if v >= hi as f64 {
        return hi;
    }
    let k = v as i64;
    if (k as f64) > v { k - 1 } else { k }
}

#[inline]
fn max_dot_box(dx0: f64, dx1: f64, dz0: f64, dz1: f64, n: [f64; 2]) -> f64 {
    let tx = if n[0] > 0.0 {
        dx1 * n[0]
    } else if n[0] < 0.0 {
        dx0 * n[0]
    } else {
        0.0
    };
    let tz = if n[1] > 0.0 {
        dz1 * n[1]
    } else if n[1] < 0.0 {
        dz0 * n[1]
    } else {
        0.0
    };
    tx + tz
}

/// Cell-space segment for [`DetSpatial::along_segment`]'s walk.
#[derive(Debug, Clone, Copy)]
struct SegmentWalk {
    a: [f64; 2],
    b: [f64; 2],
    k: i64,
}
/// Inputs of [`DetSpatial::nearest`]'s ring early-out (ADR-8875).
///
/// A row filed in a cell `k` rings from the point's cell lies more than `k - 1` cells away on
/// one axis: cell indices are floors, and the clamp into the grid's edge cells is 1-Lipschitz,
/// so a clamped row or point only looks closer than it is. The f32 rounding of the cell index
/// (`(v - origin) * inv_cell`, about 3 ulp relative) and of `1 / inv_cell` stay far inside the
/// ADR-8048 pad (`gap / 256 + big / 262144 + 0.001`), as does the caller's own rounding of the
/// squared distance. Rows in cells have `|radius| <= max_radius`, so a callback that measures to
/// the row's disc instead of its center is covered too.
#[derive(Debug, Clone, Copy)]
struct RingCut {
    /// World length of one cell (`1 / inv_cell`).
    cell: f32,
    /// Largest `|radius|` of a row that can sit in a cell.
    max_radius: f32,
    /// Largest coordinate magnitude of the point and the grid origin.
    big: f32,
}

impl RingCut {
    /// True when no row in ring `ring` or beyond can score at or below `best_d`.
    fn excludes(self, ring: i64, best_d: f32) -> bool {
        if ring < 2 {
            return false;
        }
        let gap = (ring - 1) as f32 * self.cell;
        let floor = gap - self.max_radius - query_pad(gap, self.big);
        // NaN or infinite inputs make one of these comparisons false: no early-out.
        floor > 0.0 && floor * floor > best_d
    }

    /// Like [`Self::excludes`], adding `edge_dist` (distance from the query point to its own
    /// cell boundary) so ring 1 can also stop early when the incumbent lies well inside that cell.
    fn excludes_with_edge(self, ring: i64, best_d: f32, edge_dist: f32) -> bool {
        if ring < 1 {
            return false;
        }
        let gap = (ring - 1) as f32 * self.cell + edge_dist;
        let floor = gap - self.max_radius - query_pad(gap, self.big) - self.cell * 1.0e-4;
        floor > 0.0 && floor * floor > best_d
    }
}

/// Cell index of a clamped cell-space coordinate in `[0, dim]`.
fn cell_of(u: f64, dim: i64) -> i64 {
    (u as i64).clamp(0, dim - 1)
}
impl DebugSource for DetSpatial {
    fn set_debug_capture(&mut self, capture: Option<DebugCapture>) {
        DetSpatial::set_debug_capture(self, capture);
    }
    fn debug_emit(&self, sink: &mut dyn DebugSink, what: DebugWhat) {
        DetSpatial::debug_emit(self, sink, what);
    }
}

fn tame(b: &BroadBody) -> bool {
    b.pos.iter().all(|v| v.is_finite()) && b.radius.is_finite() && b.band.iter().all(|v| v.is_finite())
}
fn abs(v: f32) -> f32 {
    if v < 0.0 { -v } else { v }
}

// Row-major ring perimeter, clipped before walking. When both side columns are
// outside the bounds, skip the interior rows outright: a 1 × N grid is O(N),
// not O(N²) empty row checks. This preserves the original cell visit sequence.
// `visit(z, x0, x1)` gets one span of cells `x0..=x1` in row `z`: the top and bottom
// rows whole, each side cell alone, in the cell-by-cell order (ADR-10902).
fn ring_spans(bounds: [i64; 4], [cx, cz]: [i64; 2], ring: i64, mut visit: impl FnMut(i64, i64, i64)) {
    let [min_x, max_x, min_z, max_z] = bounds;
    let left = cx - ring;
    let right = cx + ring;
    let top = cz - ring;
    let bottom = cz + ring;
    let x0 = left.max(min_x);
    let x1 = right.min(max_x);
    if top >= min_z && x0 <= x1 {
        visit(top, x0, x1);
    }
    if ring == 0 {
        return;
    }
    if left >= min_x || right <= max_x {
        for z in (top + 1).max(min_z)..=(bottom - 1).min(max_z) {
            if left >= min_x {
                visit(z, left, left);
            }
            if right <= max_x {
                visit(z, right, right);
            }
        }
    }
    if bottom <= max_z && x0 <= x1 {
        visit(bottom, x0, x1);
    }
}

#[cfg(test)]
mod tests {
    use super::ring_spans;

    #[test]
    fn clipped_rings_visit_each_cell_once_in_the_original_order() {
        for dims in [[1_i64, 1_i64], [1, 200], [200, 1], [3, 17], [15, 11]] {
            for center in [[0, 0], [dims[0] / 2, dims[1] / 2], [dims[0] - 1, dims[1] - 1]] {
                let bounds = [0, dims[0] - 1, 0, dims[1] - 1];
                let mut actual = Vec::new();
                let mut expected = Vec::new();
                let rings = dims[0].max(dims[1]);
                for ring in 0..rings {
                    ring_spans(bounds, center, ring, |z, x0, x1| {
                        assert!(x0 <= x1, "empty span {x0}..={x1}");
                        actual.extend((x0..=x1).map(|x| [x, z]));
                    });
                    for z in 0..dims[1] {
                        for x in 0..dims[0] {
                            if (x - center[0]).abs().max((z - center[1]).abs()) == ring {
                                expected.push([x, z]);
                            }
                        }
                    }
                }
                assert_eq!(actual, expected);
                assert_eq!(actual.len(), (dims[0] * dims[1]) as usize);
            }
        }
    }

    /// `nearest` clips its rings to the query's cell rectangle (which always holds the point's
    /// cell): the spans still expand to the row-major ring cells inside it, each once (ADR-10902).
    #[test]
    fn spans_clipped_to_a_query_rectangle_expand_to_the_ring_cells_in_order() {
        for bounds in [
            [0_i64, 0, 0, 0],
            [2, 6, 3, 5],
            [0, 9, 4, 4],
            [5, 5, 0, 9],
            [1, 8, 1, 8],
        ] {
            let [min_x, max_x, min_z, max_z] = bounds;
            for cz in min_z..=max_z {
                for cx in min_x..=max_x {
                    let rings = (cx - min_x).max(max_x - cx).max(cz - min_z).max(max_z - cz);
                    let mut actual = Vec::new();
                    let mut expected = Vec::new();
                    for ring in 0..=rings + 1 {
                        ring_spans(bounds, [cx, cz], ring, |z, x0, x1| {
                            assert!(x0 <= x1, "empty span {x0}..={x1}");
                            actual.extend((x0..=x1).map(|x| [x, z]));
                        });
                        for z in min_z..=max_z {
                            for x in min_x..=max_x {
                                if (x - cx).abs().max((z - cz).abs()) == ring {
                                    expected.push([x, z]);
                                }
                            }
                        }
                    }
                    assert_eq!(actual, expected, "bounds {bounds:?} center {cx},{cz}");
                    assert_eq!(actual.len(), ((max_x - min_x + 1) * (max_z - min_z + 1)) as usize);
                }
            }
        }
    }
}
