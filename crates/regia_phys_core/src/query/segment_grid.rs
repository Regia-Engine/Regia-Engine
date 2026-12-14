// SPDX-License-Identifier: MPL-2.0
//! Uniform XZ segment broad-phase grid with caller-owned scratch buffers (spec 142 § 5).
//!
//! [`SegmentGrid`] buckets items by the ground cells their padded reach covers and returns sorted,
//! deduplicated candidate slot indices for any 3-D segment `p0 + t * d` (`t` in `[0, 1]`). Any
//! item with a non-finite position/reach or a footprint wider than `max_span` cells is routed to
//! an always-visited list; any non-finite segment, non-finite `pad` or non-finite query box, or a
//! query box wider than `max_query` cells, returns `None` so the caller falls back to a full scan.
//!
//! The grid indexes the XZ plane only, but the Y components of `p0` and `d` must still be finite:
//! a NaN anywhere means a broken segment, and the NaN-ignoring `det_min` / `det_max` would
//! otherwise turn it into an ordinary finite lookup.
//!
//! Unlike mutex-guarded shared caches, [`SegmentGrid::query`] takes `&self` and a caller-owned
//! `&mut Vec<u32>` scratch buffer, so concurrent queries never mutate shared state and always
//! produce identical sorted slot lists. [`SegmentGrid`] is a derived per-phase index and is never
//! serialized into snapshots or folded into state hashes.

use crate::float::{det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

/// Parameters controlling [`SegmentGrid`] bucketing and fallback thresholds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SegmentGridParams {
    /// Minimum cell edge length, metres (automatically widened when items span more than
    /// `max_axis` cells).
    pub cell: f32,
    /// Padding added to every item reach and query box, metres, covering floating-point rounding.
    pub slack: f32,
    /// Maximum cells along either XZ axis (clamped to at least 1).
    pub max_axis: u32,
    /// Maximum cells one item may occupy before it is routed to the always-visited list.
    pub max_span: u32,
    /// Maximum cells one query box may cover before [`SegmentGrid::query`] returns `None`.
    pub max_query: u32,
}

impl SegmentGridParams {
    /// Neutral engine defaults.
    pub const REGIA: SegmentGridParams = SegmentGridParams {
        cell: 16.0,
        slack: 0.5,
        max_axis: 128,
        max_span: 32,
        max_query: 128,
    };
}

impl Default for SegmentGridParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for SegmentGridParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.cell.hash_into(mix);
        self.slack.hash_into(mix);
        mix.u64(u64::from(self.max_axis));
        mix.u64(u64::from(self.max_span));
        mix.u64(u64::from(self.max_query));
    }
}

impl DetState for SegmentGridParams {
    const STATE_TAG: [u8; 8] = *b"seggridp";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.cell);
        w.f32(self.slack);
        w.u32(self.max_axis);
        w.u32(self.max_span);
        w.u32(self.max_query);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            cell: r.f32()?,
            slack: r.f32()?,
            max_axis: r.u32()?,
            max_span: r.u32()?,
            max_query: r.u32()?,
        })
    }
}

/// One item filed into a [`SegmentGrid`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SegmentGridItem {
    /// Stable slot index returned in ascending order by queries.
    pub slot: u32,
    /// World X coordinate, metres.
    pub x: f32,
    /// World Z coordinate, metres.
    pub z: f32,
    /// Horizontal bounding reach around `(x, z)`, metres (absolute value is taken).
    pub reach: f32,
}

/// Derived uniform XZ grid for segment candidate gathering.
///
/// Rebuilt whenever the caller's revision counter changes; never stored in snapshots or hashes.
#[derive(Clone, Debug)]
pub struct SegmentGrid {
    params: SegmentGridParams,
    built: Option<u64>,
    x0: f32,
    z0: f32,
    cell: f32,
    nx: usize,
    nz: usize,
    /// Slot indices per cell, row-major (`z * nx + x`).
    cells: Vec<Vec<u32>>,
    /// Slots visited by every query (non-finite position/reach or oversized span).
    always: Vec<u32>,
    /// Build scratch holding finite item boxes.
    boxes: Vec<(u32, [f32; 4])>,
}

impl Default for SegmentGrid {
    #[inline]
    fn default() -> Self {
        Self::new(SegmentGridParams::default())
    }
}

impl SegmentGrid {
    /// Create an empty grid with `params`.
    #[must_use]
    pub fn new(params: SegmentGridParams) -> Self {
        Self {
            params,
            built: None,
            x0: 0.0,
            z0: 0.0,
            cell: params.cell,
            nx: 0,
            nz: 0,
            cells: Vec::new(),
            always: Vec::new(),
            boxes: Vec::new(),
        }
    }

    /// Grid configuration parameters.
    #[inline]
    #[must_use]
    pub fn params(&self) -> SegmentGridParams {
        self.params
    }

    /// Revision stamp of the last build, or `None` if invalidated or never built.
    #[inline]
    #[must_use]
    pub fn built_revision(&self) -> Option<u64> {
        self.built
    }

    /// Whether the grid is already built for `revision`.
    #[inline]
    #[must_use]
    pub fn is_current(&self, revision: u64) -> bool {
        self.built == Some(revision)
    }

    /// Mark the grid stale so the next build refreshes from current item positions.
    #[inline]
    pub fn invalidate(&mut self) {
        self.built = None;
    }

    /// Rebuild the grid for `revision` from `items`.
    pub fn build(&mut self, revision: u64, items: impl IntoIterator<Item = SegmentGridItem>) {
        self.built = Some(revision);
        self.always.clear();
        self.boxes.clear();
        let slack = if self.params.slack.is_finite() {
            self.params.slack.abs()
        } else {
            0.0
        };
        let (mut lo_x, mut lo_z, mut hi_x, mut hi_z) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for item in items {
            let r = item.reach.abs() + slack;
            if !(item.x.is_finite() && item.z.is_finite() && r.is_finite()) {
                self.always.push(item.slot);
                continue;
            }
            let b = [item.x - r, item.z - r, item.x + r, item.z + r];
            if !b.iter().all(|v| v.is_finite()) {
                self.always.push(item.slot);
                continue;
            }
            lo_x = det_min(lo_x, b[0]);
            lo_z = det_min(lo_z, b[1]);
            hi_x = det_max(hi_x, b[2]);
            hi_z = det_max(hi_z, b[3]);
            self.boxes.push((item.slot, b));
        }
        for cell in &mut self.cells {
            cell.clear();
        }
        if self.boxes.is_empty() {
            self.nx = 0;
            self.nz = 0;
            return;
        }
        let max_axis = (self.params.max_axis as usize).max(1);
        let max_span = self.params.max_span as usize;
        let base_cell = if self.params.cell.is_finite() && self.params.cell > 0.0 {
            self.params.cell
        } else {
            SegmentGridParams::REGIA.cell
        };
        let (w, h) = (hi_x - lo_x, hi_z - lo_z);
        if !(w.is_finite() && h.is_finite()) {
            for &(slot, _) in &self.boxes {
                self.always.push(slot);
            }
            self.nx = 0;
            self.nz = 0;
            return;
        }
        let axis_f = max_axis as f32;
        self.cell = det_max(det_max(base_cell, w / axis_f), h / axis_f);
        self.x0 = lo_x;
        self.z0 = lo_z;
        let raw_nx = (w / self.cell) as usize + 1;
        let raw_nz = (h / self.cell) as usize + 1;
        self.nx = raw_nx.min(max_axis);
        self.nz = raw_nz.min(max_axis);
        let n = self.nx * self.nz;
        if self.cells.len() < n {
            self.cells.resize_with(n, Vec::new);
        }
        let boxes = core::mem::take(&mut self.boxes);
        for &(slot, b) in &boxes {
            let (x0, z0, x1, z1) = self.span(b);
            if (x1 - x0 + 1) * (z1 - z0 + 1) > max_span {
                self.always.push(slot);
                continue;
            }
            for z in z0..=z1 {
                for x in x0..=x1 {
                    self.cells[z * self.nx + x].push(slot);
                }
            }
        }
        self.boxes = boxes;
    }

    /// Rebuild only if `self.built_revision() != Some(revision)`.
    pub fn ensure_built<I: IntoIterator<Item = SegmentGridItem>>(
        &mut self,
        revision: u64,
        items: impl FnOnce() -> I,
    ) {
        if self.built != Some(revision) {
            self.build(revision, items());
        }
    }

    /// Cell index range `(x0, z0, x1, z1)` covering `[min_x, min_z, max_x, max_z]`, clamped to
    /// the grid bounds.
    #[inline]
    fn span(&self, b: [f32; 4]) -> (usize, usize, usize, usize) {
        let max_x = self.nx - 1;
        let max_z = self.nz - 1;
        let ix = |x: f32| {
            let raw = det_max((x - self.x0) / self.cell, 0.0) as usize;
            raw.min(max_x)
        };
        let iz = |z: f32| {
            let raw = det_max((z - self.z0) / self.cell, 0.0) as usize;
            raw.min(max_z)
        };
        (ix(b[0]), iz(b[1]), ix(b[2]), iz(b[3]))
    }

    /// Candidate slot indices in ascending order (deduplicated) that the segment `p0 + t * d`
    /// (`t` in `[0, 1]`) padded by `pad` metres may touch, written into `scratch`.
    ///
    /// Returns `None` when the caller should fall back to a full scan: when any component of `p0`,
    /// `d` or `pad` is not finite (checked before the NaN-ignoring min/max), when the padded box
    /// is not finite, or when the query box covers more than `max_query` cells. Takes `&self` and
    /// mutates only `scratch`.
    pub fn query<'a>(
        &self,
        p0: [f32; 3],
        d: [f32; 3],
        pad: f32,
        scratch: &'a mut Vec<u32>,
    ) -> Option<&'a [u32]> {
        scratch.clear();
        if !p0.iter().all(|v| v.is_finite()) || !d.iter().all(|v| v.is_finite()) || !pad.is_finite() {
            return None;
        }
        let p1 = add3(p0, d);
        let slack = if self.params.slack.is_finite() {
            self.params.slack.abs()
        } else {
            0.0
        };
        let r = pad.abs() + slack;
        let b = [
            det_min(p0[0], p1[0]) - r,
            det_min(p0[2], p1[2]) - r,
            det_max(p0[0], p1[0]) + r,
            det_max(p0[2], p1[2]) + r,
        ];
        if !b.iter().all(|v| v.is_finite()) {
            return None;
        }
        if self.nx > 0 {
            let (x0, z0, x1, z1) = self.span(b);
            let max_query = self.params.max_query as usize;
            if (x1 - x0 + 1) * (z1 - z0 + 1) > max_query {
                return None;
            }
            for z in z0..=z1 {
                for cell in &self.cells[z * self.nx + x0..=z * self.nx + x1] {
                    scratch.extend_from_slice(cell);
                }
            }
        }
        scratch.extend_from_slice(&self.always);
        scratch.sort_unstable();
        scratch.dedup();
        Some(scratch.as_slice())
    }

    /// Ensure the grid matches `revision`, then run [`SegmentGrid::query`] into `scratch`.
    pub fn query_with_build<'a, I: IntoIterator<Item = SegmentGridItem>>(
        &mut self,
        revision: u64,
        items: impl FnOnce() -> I,
        p0: [f32; 3],
        d: [f32; 3],
        pad: f32,
        scratch: &'a mut Vec<u32>,
    ) -> Option<&'a [u32]> {
        self.ensure_built(revision, items);
        self.query(p0, d, pad, scratch)
    }
}

/// Explicit phase-gated wrapper around [`SegmentGrid`] with no interior locking.
///
/// While closed, every query returns `None` (caller falls back to a full scan). Opening a phase
/// invalidates the cached grid so the first query rebuilds from current items; closing ends the
/// phase. Derived state: cloning produces a closed, empty phase wrapper with the same parameters,
/// and it is never stored in snapshots or hashes.
#[derive(Debug)]
pub struct SegmentGridPhase {
    open: bool,
    grid: SegmentGrid,
}

impl Default for SegmentGridPhase {
    #[inline]
    fn default() -> Self {
        Self::new(SegmentGridParams::default())
    }
}

impl Clone for SegmentGridPhase {
    fn clone(&self) -> Self {
        Self::new(self.grid.params)
    }
}

impl SegmentGridPhase {
    /// Create a closed phase wrapper with `params`.
    #[must_use]
    pub fn new(params: SegmentGridParams) -> Self {
        Self {
            open: false,
            grid: SegmentGrid::new(params),
        }
    }

    /// Whether the phase is currently open.
    #[inline]
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Start a query phase: invalidates the grid so the next query rebuilds.
    #[inline]
    pub fn open(&mut self) {
        self.open = true;
        self.grid.invalidate();
    }

    /// Invalidate the cached grid after any item moves or changes reach.
    #[inline]
    pub fn invalidate(&mut self) {
        self.grid.invalidate();
    }

    /// End the query phase so subsequent queries return `None`.
    #[inline]
    pub fn close(&mut self) {
        self.open = false;
    }

    /// Access the underlying [`SegmentGrid`].
    #[inline]
    #[must_use]
    pub fn grid(&self) -> &SegmentGrid {
        &self.grid
    }

    /// Query candidates for `p0 + t * d` padded by `pad` into `scratch`, rebuilding lazily when
    /// open and stale. Returns `None` while closed or when the grid declines the query box.
    pub fn query<'a, I: IntoIterator<Item = SegmentGridItem>>(
        &mut self,
        revision: u64,
        items: impl FnOnce() -> I,
        p0: [f32; 3],
        d: [f32; 3],
        pad: f32,
        scratch: &'a mut Vec<u32>,
    ) -> Option<&'a [u32]> {
        if !self.open {
            return None;
        }
        self.grid.query_with_build(revision, items, p0, d, pad, scratch)
    }

    /// Read-only query against an already-built open phase (`&self`, thread-safe with caller-owned
    /// `scratch`). Returns `None` if closed, if `revision` does not match the built grid, or if
    /// the grid declines the query box.
    pub fn query_readonly<'a>(
        &self,
        revision: u64,
        p0: [f32; 3],
        d: [f32; 3],
        pad: f32,
        scratch: &'a mut Vec<u32>,
    ) -> Option<&'a [u32]> {
        if !self.open || !self.grid.is_current(revision) {
            return None;
        }
        self.grid.query(p0, d, pad, scratch)
    }
}
