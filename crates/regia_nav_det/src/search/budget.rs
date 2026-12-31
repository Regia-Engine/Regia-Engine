// SPDX-License-Identifier: MPL-2.0
//! A cell search that stops after a budget of expansions and resumes later.
//!
//! [`plan`](super::plan) still finishes inside one call. This search is the surface grid only:
//! eight neighbors in [`NEIGHBOURS_8`](crate::grid::NEIGHBOURS_8) order, no corner cutting, then
//! any directed links. It does not enter a tunnel layer. The open set is ordered by `(f, h, cell)`
//! with integer costs. Ties break on the cell index.
//!
//! A single step fits in 32 bits, but a route total does not have to: 64 full cost overlays push a
//! corridor of about 1,000 cells past `u32::MAX`. Totals are therefore 64-bit while a search runs.
//! A [`SearchSnapshot`] keeps its 32-bit fields and stores the low 32 bits of each total.
//! [`SearchJob::from_snapshot`] rebuilds the full totals from the parent chain.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use serde::{Deserialize, Serialize};

use crate::grid::{COST_FLAT, NEIGHBOURS_8, NavGrid, Profile};

use super::octile;

/// Why a stored search could not be restored onto a grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotError {
    /// The width, height, or a buffer length does not match the grid.
    Shape,
    /// A cell index or the phase byte is out of range, a flag is not 0 or 1, or the parents of a
    /// reached cell do not lead back to the start cell.
    Index,
}

/// One cell search, paused between expansions.
///
/// Create it with [`SearchJob::start`]. [`SearchJob::resume`] continues it. The same start, goal,
/// profile, links, and mask, fed the same budgets, produce the same cell path as one call whose
/// budget never runs out. A dynamic-mask flip on a cell the search has already reached makes the
/// next resume [`SearchStatus::Invalid`]. A flip on a cell it has not reached does not: the search
/// reads the new bit when it gets there. Changing the directed links also invalidates it.
///
/// The goal cell is the one passed to [`SearchJob::start`]. A later mask change does not pick a
/// different goal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchJob {
    start: u32,
    goal: u32,
    profile: u8,
    width: u32,
    height: u32,
    g: Vec<u64>,
    parent: Vec<u32>,
    seen: Vec<u8>,
    closed: Vec<u8>,
    open: Vec<OpenEntry>,
    phase: Phase,
    expand_cell: u32,
    expand_g: u64,
    spent: u32,
    mask_clock: u32,
    link_stamp: u64,
    area_diag: Option<u32>,
}

/// An open-set entry `(f, h, cell)`. The tuple order is the pop order.
type OpenEntry = (u64, u32, u32);

/// The open set, smallest entry first.
type OpenHeap = BinaryHeap<Reverse<OpenEntry>>;

/// Where a paused search continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Pop the next open cell.
    Pop,
    /// The last expansion has not generated its neighbors yet.
    Expand,
}

/// The outcome of one budgeted slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchStatus {
    /// The goal was popped. `cells` begins at the start cell. `expansions` counts every expansion
    /// of this search, including earlier resumes.
    Finished {
        /// Cell path, start first.
        cells: Vec<u32>,
        /// Expansions so far.
        expansions: u32,
    },
    /// The budget ran out. Resume the job on the same grid.
    Paused(SearchJob),
    /// The open set is empty and the goal was not reached.
    Exhausted {
        /// Expansions so far.
        expansions: u32,
    },
    /// The link set changed, the grid size changed, or a reached cell's dynamic mask flipped.
    Invalid,
}

/// A paused search stored as plain integers, so a host can keep it across a rebuilt grid.
///
/// [`SearchJob::from_snapshot`] checks the lengths against the grid it is restored onto. The mask
/// clock in the snapshot is the clock of the grid that paused, which a rebuilt grid does not share.
/// After the host has checked that no reached cell's block bit changed, it calls
/// [`SearchJob::adopt_mask_clock`] with the new grid's clock before resuming.
///
/// Cost totals (`g`, the `f` of an open entry, `expand_g`) hold the low 32 bits of the search's
/// 64-bit totals. A total that fits in 32 bits is stored as itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchSnapshot {
    /// Start cell.
    pub start: u32,
    /// Goal cell. Fixed for the life of the search.
    pub goal: u32,
    /// [`Profile`] index.
    pub profile: u8,
    /// Cells per row.
    pub width: u32,
    /// Rows.
    pub height: u32,
    /// Low 32 bits of the best cost at each cell. Meaningful where `seen` is 1.
    pub g: Vec<u32>,
    /// Parent cell of each reached cell. The start cell's parent is itself.
    pub parent: Vec<u32>,
    /// 1 when the cell has been pushed on the open set.
    pub seen: Vec<u8>,
    /// 1 when the cell has been expanded.
    pub closed: Vec<u8>,
    /// Open-set entries `(f, h, cell)`, including stale ones, with the low 32 bits of `f`. Order
    /// does not change the pop order.
    pub open: Vec<[u32; 3]>,
    /// 0 = pop the next cell, 1 = generate the neighbors of `expand_cell` first.
    pub phase: u8,
    /// The cell whose neighbors have not been generated. Used when `phase` is 1.
    pub expand_cell: u32,
    /// Low 32 bits of the cost of `expand_cell` when it was expanded.
    pub expand_g: u32,
    /// Expansions so far, across every resume.
    pub spent: u32,
    /// [`NavGrid::mask_clock`] the search last accepted.
    pub mask_clock: u32,
    /// [`NavGrid::link_stamp`] at the start, and checked on every resume.
    pub link_stamp: u64,
    /// Cheapest diagonal step used to scale the heuristic, or absent when every area costs at least flat.
    pub area_diag: Option<u32>,
}

impl SearchJob {
    /// Start a surface search from `start` to `goal`.
    ///
    /// `budget` is how many new expansions this call may make. `0` returns a paused job before the
    /// first pop. The goal cell still finishes when the expansion that pops it is the one that
    /// hits the budget. A cell index off the grid returns [`SearchStatus::Invalid`].
    pub fn start(grid: &NavGrid, profile: Profile, start: u32, goal: u32, budget: u32) -> SearchStatus {
        let width = grid.width();
        let height = grid.height();
        let cells = width.saturating_mul(height);
        if start as usize >= cells
            || goal as usize >= cells
            || width > u32::MAX as usize
            || height > u32::MAX as usize
        {
            return SearchStatus::Invalid;
        }
        let area_diag = super::area_diag(grid);
        let h0 = heuristic(grid, start, goal, area_diag);
        let mut seen = vec![0u8; cells];
        let mut parent = vec![0u32; cells];
        seen[start as usize] = 1;
        parent[start as usize] = start;
        let job = SearchJob {
            start,
            goal,
            profile: profile.0,
            width: width as u32,
            height: height as u32,
            g: vec![0; cells],
            parent,
            seen,
            closed: vec![0; cells],
            open: vec![(u64::from(h0), h0, start)],
            phase: Phase::Pop,
            expand_cell: start,
            expand_g: 0,
            spent: 0,
            mask_clock: grid.mask_clock(),
            link_stamp: grid.link_stamp(),
            area_diag,
        };
        job.run(grid, budget)
    }

    /// Continue a paused search for up to `budget` more expansions.
    ///
    /// [`SearchStatus::Invalid`] when the grid is a different size, the directed links changed, or
    /// any cell already on this search (open or expanded) has a dynamic-mask generation above the
    /// clock stored on the job.
    pub fn resume(mut self, grid: &NavGrid, budget: u32) -> SearchStatus {
        if !self.same_grid(grid) || self.link_stamp != grid.link_stamp() || !self.mask_accepts(grid) {
            return SearchStatus::Invalid;
        }
        self.mask_clock = grid.mask_clock();
        self.run(grid, budget)
    }

    /// True when this search has pushed `cell` onto the open set or expanded it.
    pub fn saw(&self, cell: u32) -> bool {
        self.seen.get(cell as usize).is_some_and(|bit| *bit != 0)
    }

    /// Expansions so far.
    #[inline]
    pub fn spent(&self) -> u32 {
        self.spent
    }

    /// Treat `clock` as the mask clock this search has already accepted.
    ///
    /// A host that rebuilt the grid, and has already checked that no reached cell's block bit
    /// changed, sets this to the new grid's [`NavGrid::mask_clock`] before [`Self::resume`].
    /// The in-process search does not need it: [`Self::resume`] compares the stored clock itself.
    pub fn adopt_mask_clock(&mut self, clock: u32) {
        self.mask_clock = clock;
    }

    /// Copy the paused state into a snapshot, with the low 32 bits of every cost total.
    pub fn snapshot(&self) -> SearchSnapshot {
        SearchSnapshot {
            start: self.start,
            goal: self.goal,
            profile: self.profile,
            width: self.width,
            height: self.height,
            g: self.g.iter().map(|total| low_bits(*total)).collect(),
            parent: self.parent.clone(),
            seen: self.seen.clone(),
            closed: self.closed.clone(),
            open: self
                .open
                .iter()
                .map(|(f, h, cell)| [low_bits(*f), *h, *cell])
                .collect(),
            phase: match self.phase {
                Phase::Pop => 0,
                Phase::Expand => 1,
            },
            expand_cell: self.expand_cell,
            expand_g: low_bits(self.expand_g),
            spent: self.spent,
            mask_clock: self.mask_clock,
            link_stamp: self.link_stamp,
            area_diag: self.area_diag,
        }
    }

    /// Restore a snapshot onto `grid`.
    ///
    /// The grid's width and height must match. Buffer lengths must be the cell count. Flags must
    /// be 0 or 1. Cell indexes must lie on the grid, and the parents of every reached cell must
    /// lead back to the start cell, because the 64-bit totals are rebuilt along them. This does not
    /// compare the dynamic mask; call [`Self::adopt_mask_clock`] first when the grid was rebuilt.
    pub fn from_snapshot(grid: &NavGrid, snap: &SearchSnapshot) -> Result<SearchJob, SnapshotError> {
        let width = grid.width();
        let height = grid.height();
        let cells = width.saturating_mul(height);
        if snap.width as usize != width || snap.height as usize != height {
            return Err(SnapshotError::Shape);
        }
        if snap.g.len() != cells
            || snap.parent.len() != cells
            || snap.seen.len() != cells
            || snap.closed.len() != cells
        {
            return Err(SnapshotError::Shape);
        }
        if snap.phase > 1 || snap.start as usize >= cells || snap.goal as usize >= cells {
            return Err(SnapshotError::Index);
        }
        if snap.phase == 1 && snap.expand_cell as usize >= cells {
            return Err(SnapshotError::Index);
        }
        for flag in snap.seen.iter().chain(snap.closed.iter()) {
            if *flag > 1 {
                return Err(SnapshotError::Index);
            }
        }
        for entry in &snap.open {
            if entry[2] as usize >= cells {
                return Err(SnapshotError::Index);
            }
        }
        let g = full_totals(snap)?;
        // A stale entry was pushed with a higher cost than the cell has now, so the nearest total
        // at or above the current one that has the stored low bits keeps it behind the live entry.
        let open = snap
            .open
            .iter()
            .map(|&[f, h, cell]| {
                let live = g[cell as usize] + u64::from(h);
                (at_or_above(live, f), h, cell)
            })
            .collect();
        let expand_g = match g.get(snap.expand_cell as usize) {
            Some(total) => at_or_above(*total, snap.expand_g),
            None => u64::from(snap.expand_g),
        };
        let phase = if snap.phase == 0 {
            Phase::Pop
        } else {
            Phase::Expand
        };
        Ok(SearchJob {
            start: snap.start,
            goal: snap.goal,
            profile: snap.profile,
            width: snap.width,
            height: snap.height,
            g,
            parent: snap.parent.clone(),
            seen: snap.seen.clone(),
            closed: snap.closed.clone(),
            open,
            phase,
            expand_cell: snap.expand_cell,
            expand_g,
            spent: snap.spent,
            mask_clock: snap.mask_clock,
            link_stamp: snap.link_stamp,
            area_diag: snap.area_diag,
        })
    }

    fn same_grid(&self, grid: &NavGrid) -> bool {
        grid.width() == self.width as usize && grid.height() == self.height as usize
    }

    fn mask_accepts(&self, grid: &NavGrid) -> bool {
        if grid.mask_clock() == self.mask_clock {
            return true;
        }
        for (index, bit) in self.seen.iter().enumerate() {
            if *bit != 0 && grid.cell_mask_generation(index as u32) > self.mask_clock {
                return false;
            }
        }
        true
    }

    fn run(mut self, grid: &NavGrid, budget: u32) -> SearchStatus {
        let mut heap = OpenHeap::new();
        for entry in &self.open {
            heap.push(Reverse(*entry));
        }
        if self.phase == Phase::Expand {
            let cell = self.expand_cell;
            let cost = self.expand_g;
            self.generate(grid, &mut heap, cell, cost);
            self.phase = Phase::Pop;
        }
        let mut slice = 0u32;
        loop {
            if slice >= budget {
                return SearchStatus::Paused(self);
            }
            let Some(Reverse((_, _, cell))) = heap.pop() else {
                return SearchStatus::Exhausted {
                    expansions: self.spent,
                };
            };
            let index = cell as usize;
            if self.closed[index] != 0 {
                continue;
            }
            self.closed[index] = 1;
            slice += 1;
            self.spent += 1;
            if cell == self.goal {
                return SearchStatus::Finished {
                    cells: self.path(),
                    expansions: self.spent,
                };
            };
            if slice >= budget {
                self.expand_cell = cell;
                self.expand_g = self.g[index];
                self.phase = Phase::Expand;
                return SearchStatus::Paused(self);
            }
            let cost = self.g[index];
            self.generate(grid, &mut heap, cell, cost);
        }
    }

    fn path(&self) -> Vec<u32> {
        let mut path = vec![self.goal];
        let mut at = self.goal;
        let limit = self.g.len();
        while at != self.start {
            let parent = self.parent.get(at as usize).copied().unwrap_or(at);
            if parent == at {
                break;
            }
            at = parent;
            path.push(at);
            if path.len() > limit {
                break;
            }
        }
        path.reverse();
        path
    }

    fn generate(&mut self, grid: &NavGrid, heap: &mut OpenHeap, cell: u32, gc: u64) {
        let profile = Profile(self.profile);
        let (x, z) = grid.xz(cell);
        let (x, z) = (x as i32, z as i32);
        let (w, h) = (grid.width() as i32, grid.height() as i32);
        for (dx, dz) in NEIGHBOURS_8 {
            let (nx, nz) = (x + dx, z + dz);
            if nx < 0 || nz < 0 || nx >= w || nz >= h {
                continue;
            }
            let next = grid.index(nx as usize, nz as usize);
            if !grid.passable(profile, next) || !grid.can_step(profile, cell, dx, dz) {
                continue;
            }
            let diagonal = dx != 0 && dz != 0;
            if diagonal {
                let side_a = grid.index(nx as usize, z as usize);
                let side_b = grid.index(x as usize, nz as usize);
                if !grid.passable(profile, side_a)
                    || !grid.passable(profile, side_b)
                    || !grid.can_step(profile, cell, dx, 0)
                    || !grid.can_step(profile, cell, 0, dz)
                {
                    continue;
                }
            }
            let base = if diagonal { 14 } else { 10 };
            let step = base * grid.cost(profile, next) / COST_FLAT;
            self.relax(grid, heap, cell, next, gc, step);
        }
        if !grid.directed_links().is_empty() {
            for link in grid.links_from(cell) {
                if grid.passable(profile, link.to) {
                    self.relax(grid, heap, cell, link.to, gc, link.cost);
                }
            }
        }
    }

    fn relax(&mut self, grid: &NavGrid, heap: &mut OpenHeap, from: u32, next: u32, gc: u64, step: u32) {
        let index = next as usize;
        if self.closed[index] != 0 {
            return;
        }
        let ng = gc + u64::from(step);
        if self.seen[index] != 0 && self.g[index] <= ng {
            return;
        }
        self.seen[index] = 1;
        self.g[index] = ng;
        self.parent[index] = from;
        let h = heuristic(grid, next, self.goal, self.area_diag);
        let f = ng + u64::from(h);
        heap.push(Reverse((f, h, next)));
        self.open.push((f, h, next));
    }
}

/// The low 32 bits of a cost total, as a snapshot stores them.
fn low_bits(total: u64) -> u32 {
    (total & u64::from(u32::MAX)) as u32
}

/// The smallest total at or above `base` whose low 32 bits are `low`.
fn at_or_above(base: u64, low: u32) -> u64 {
    base + u64::from(low.wrapping_sub(low_bits(base)))
}

/// The 64-bit cost of every cell in `snap`.
///
/// An expanded cell never changes its cost again and only expanded cells are parents, so a reached
/// cell costs its parent's total plus one step. One step fits in 32 bits, which makes the parent's
/// total and the cell's own low bits enough. The caller has checked the buffer lengths and that the
/// start cell is on the grid. A parent off the grid, a parent the search never reached, or a loop
/// is [`SnapshotError::Index`].
fn full_totals(snap: &SearchSnapshot) -> Result<Vec<u64>, SnapshotError> {
    let mut totals: Vec<u64> = snap.g.iter().map(|low| u64::from(*low)).collect();
    let mut done: Vec<bool> = snap.seen.iter().map(|flag| *flag == 0).collect();
    done[snap.start as usize] = true;
    let mut chain = Vec::new();
    for cell in 0..totals.len() {
        let mut at = cell;
        while !done[at] {
            if chain.len() >= totals.len() {
                return Err(SnapshotError::Index);
            }
            chain.push(at);
            at = snap.parent[at] as usize;
            if snap.seen.get(at) != Some(&1) {
                return Err(SnapshotError::Index);
            }
        }
        let mut total = totals[at];
        while let Some(child) = chain.pop() {
            total = at_or_above(total, snap.g[child]);
            totals[child] = total;
            done[child] = true;
        }
    }
    Ok(totals)
}

fn heuristic(grid: &NavGrid, cell: u32, goal: u32, area_diag: Option<u32>) -> u32 {
    let raw = octile(grid, cell, goal);
    match area_diag {
        Some(diag) => raw * diag / 14,
        None => raw,
    }
}

/// Drive a search to a finish, one expansion at a time, or `None` when it cannot.
#[cfg(test)]
fn chunked(grid: &NavGrid, profile: Profile, start: u32, goal: u32, budget: u32) -> Option<Vec<u32>> {
    let mut status = SearchJob::start(grid, profile, start, goal, budget);
    let cap = grid.width().saturating_mul(grid.height()).saturating_add(2);
    for _ in 0..cap {
        match status {
            SearchStatus::Finished { cells, .. } => return Some(cells),
            SearchStatus::Paused(job) => status = job.resume(grid, budget),
            SearchStatus::Exhausted { .. } | SearchStatus::Invalid => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::grid::{
        CostOverlay, DirectedLink, GridSettings, MAX_OVERLAYS, NavStatic, Profile, ProfileMask,
    };
    use crate::search::{self, PlanKind, Scratch};

    fn open_grid(cols: usize, rows: usize) -> NavGrid {
        let mut settings = GridSettings::three_class();
        settings.canvas_cells = [cols, rows];
        settings.cell_m = 5.0;
        let stat = NavStatic::build(None, Arc::new(settings)).expect("canvas");
        NavGrid::new(Arc::new(stat)).expect("grid")
    }

    fn finish(grid: &NavGrid, start: u32, goal: u32) -> Vec<u32> {
        chunked(grid, Profile::HOVER, start, goal, 1).expect("a path")
    }

    #[test]
    fn chunked_resume_matches_one_unbudgeted_search() {
        let grid = open_grid(16, 8);
        let goal = grid.index(15, 7);
        let once = match SearchJob::start(&grid, Profile::HOVER, 0, goal, u32::MAX) {
            SearchStatus::Finished { cells, .. } => cells,
            other => panic!("unbudgeted search did not finish: {other:?}"),
        };
        let chunked = finish(&grid, 0, goal);
        assert_eq!(chunked, once);
        let again = finish(&grid, 0, goal);
        assert_eq!(again, once);
    }

    #[test]
    fn zero_budget_pauses_before_the_first_expansion() {
        let grid = open_grid(8, 4);
        let goal = grid.index(7, 0);
        let SearchStatus::Paused(job) = SearchJob::start(&grid, Profile::HOVER, 0, goal, 0) else {
            panic!("budget 0 expands");
        };
        assert_eq!(job.spent(), 0);
        let full = match SearchJob::start(&grid, Profile::HOVER, 0, goal, u32::MAX) {
            SearchStatus::Finished { cells, .. } => cells,
            other => panic!("{other:?}"),
        };
        match job.resume(&grid, u32::MAX) {
            SearchStatus::Finished { cells, .. } => assert_eq!(cells, full),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn small_open_path_matches_plan_cells() {
        let grid = open_grid(8, 4);
        let goal = grid.index(7, 0);
        let cells = finish(&grid, 0, goal);
        let mut scratch = Scratch::default();
        let plan = search::plan(
            &grid,
            &mut scratch,
            Profile::HOVER,
            grid.center(0),
            grid.center(goal),
        )
        .expect("plan");
        assert_eq!(plan.kind, PlanKind::Full);
        assert_eq!(plan.cells, cells);
    }

    #[test]
    fn one_way_link_is_honored_in_one_direction() {
        let mut grid = open_grid(8, 4);
        for z in 0..4 {
            grid.set_dynamic_blocked(grid.index(3, z), true).expect("wall");
        }
        let start = grid.index(0, 1);
        let goal = grid.index(7, 1);
        assert!(chunked(&grid, Profile::HOVER, start, goal, 3).is_none());
        let forward = DirectedLink {
            from: grid.index(2, 1),
            to: grid.index(4, 1),
            cost: 10,
        };
        grid.set_directed_links(&[forward]).expect("link");
        let over = finish(&grid, start, goal);
        assert!(over.contains(&forward.from) && over.contains(&forward.to));
        assert!(
            chunked(&grid, Profile::HOVER, goal, start, 3).is_none(),
            "no way back"
        );
        let back = DirectedLink {
            from: forward.to,
            to: forward.from,
            cost: 10,
        };
        grid.set_directed_links(&[forward, back]).expect("both");
        let returned = finish(&grid, goal, start);
        assert!(returned.contains(&back.from) && returned.contains(&back.to));
        let mut scratch = Scratch::default();
        let plan = search::plan(
            &grid,
            &mut scratch,
            Profile::HOVER,
            grid.center(start),
            grid.center(goal),
        )
        .expect("plan uses the link");
        assert_eq!(plan.kind, PlanKind::Full);
        assert!(plan.cells.contains(&forward.to));
    }

    #[test]
    fn flipping_a_reached_cell_invalidates_and_a_far_cell_does_not() {
        let mut grid = open_grid(16, 4);
        let start = grid.index(0, 0);
        let goal = grid.index(15, 0);
        let SearchStatus::Paused(job) = SearchJob::start(&grid, Profile::HOVER, start, goal, 1) else {
            panic!("the first expansion should pause");
        };
        assert!(job.saw(start));
        let far = grid.index(12, 0);
        assert!(!job.saw(far));
        grid.set_dynamic_blocked(far, true).expect("door");
        let static_hash = grid.stat.bits_hash();
        let continued = match job.resume(&grid, u32::MAX) {
            SearchStatus::Finished { cells, .. } => cells,
            other => panic!("a far flip should not invalidate: {other:?}"),
        };
        assert!(!continued.contains(&far));
        assert_eq!(
            grid.stat.bits_hash(),
            static_hash,
            "the mask does not rebuild the terrain"
        );

        let mut fresh = open_grid(16, 4);
        fresh.set_dynamic_blocked(far, true).expect("door");
        let from_scratch = match SearchJob::start(&fresh, Profile::HOVER, start, goal, u32::MAX) {
            SearchStatus::Finished { cells, .. } => cells,
            other => panic!("{other:?}"),
        };
        assert_eq!(continued, from_scratch);

        let SearchStatus::Paused(job) = SearchJob::start(&grid, Profile::HOVER, start, goal, 1) else {
            panic!("pause");
        };
        grid.set_dynamic_blocked(start, true).expect("close the start");
        assert!(matches!(job.resume(&grid, 4), SearchStatus::Invalid));
    }

    #[test]
    fn a_link_change_invalidates_the_paused_search() {
        let mut grid = open_grid(8, 4);
        let goal = grid.index(7, 0);
        let SearchStatus::Paused(job) = SearchJob::start(&grid, Profile::HOVER, 0, goal, 1) else {
            panic!("pause");
        };
        grid.set_directed_links(&[DirectedLink {
            from: 0,
            to: goal,
            cost: 10,
        }])
        .expect("link");
        assert!(matches!(job.resume(&grid, 4), SearchStatus::Invalid));
    }

    #[test]
    fn snapshot_round_trip_resumes_the_same_path() {
        let grid = open_grid(12, 6);
        let goal = grid.index(11, 5);
        let SearchStatus::Paused(job) = SearchJob::start(&grid, Profile::HOVER, 0, goal, 4) else {
            panic!("pause");
        };
        let snap = job.snapshot();
        let restored = SearchJob::from_snapshot(&grid, &snap).expect("snapshot");
        let from_job = match job.resume(&grid, u32::MAX) {
            SearchStatus::Finished { cells, .. } => cells,
            other => panic!("{other:?}"),
        };
        let from_snap = match restored.resume(&grid, u32::MAX) {
            SearchStatus::Finished { cells, .. } => cells,
            other => panic!("{other:?}"),
        };
        assert_eq!(from_job, from_snap);
    }

    /// The first `open_rows` rows of a 1,100-cell-wide grid, one closed row below them, and every
    /// overlay slot at its largest cost. The route along the first row costs more than `u32::MAX`.
    fn full_overlay_strip(open_rows: usize) -> (NavGrid, u32) {
        let (width, height) = (1_100, open_rows + 1);
        let settings = GridSettings {
            canvas_cells: [width, height],
            ..GridSettings::default()
        };
        let stat = NavStatic::build(None, Arc::new(settings)).expect("canvas");
        let mut closed = vec![0u8; width * height];
        closed[width * open_rows..].fill(1);
        let mut grid = NavGrid::with_closed_cells(Arc::new(stat), closed).expect("grid");
        let overlay = Arc::new(CostOverlay {
            profiles: ProfileMask::NONE.with(Profile::HOVER),
            cells: vec![u16::MAX; width * height],
        });
        for slot in 0..MAX_OVERLAYS as u32 {
            grid.set_overlay_slot(slot, Some(Arc::clone(&overlay)))
                .expect("slot");
        }
        let total: u64 = (1..width as u32)
            .map(|cell| u64::from(grid.cost(Profile::HOVER, cell)))
            .sum();
        assert!(total > u64::from(u32::MAX), "the corridor costs only {total}");
        (grid, width as u32 - 1)
    }

    #[test]
    fn a_route_costing_more_than_u32_finishes_in_one_call() {
        let (grid, goal) = full_overlay_strip(1);
        match SearchJob::start(&grid, Profile::HOVER, 0, goal, u32::MAX) {
            SearchStatus::Finished { cells, .. } => assert!(cells.into_iter().eq(0..=goal)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_route_costing_more_than_u32_finishes_across_resumes() {
        let (grid, goal) = full_overlay_strip(1);
        let cells = chunked(&grid, Profile::HOVER, 0, goal, 64).expect("a path");
        assert!(cells.into_iter().eq(0..=goal));
    }

    #[test]
    fn a_snapshot_keeps_costs_above_u32() {
        let (grid, goal) = full_overlay_strip(1);
        // One pause below the 32-bit limit, two above it.
        for budget in [512, 1_060, goal] {
            let SearchStatus::Paused(job) = SearchJob::start(&grid, Profile::HOVER, 0, goal, budget) else {
                panic!("budget {budget} should pause");
            };
            let snap = job.snapshot();
            let restored = SearchJob::from_snapshot(&grid, &snap).expect("snapshot");
            assert_eq!(restored, job, "budget {budget}");
            assert_eq!(restored.snapshot(), snap, "budget {budget}");
            match restored.resume(&grid, u32::MAX) {
                SearchStatus::Finished { cells, .. } => assert!(cells.into_iter().eq(0..=goal)),
                other => panic!("budget {budget}: {other:?}"),
            }
        }
    }

    #[test]
    fn restoring_at_every_pause_keeps_the_route_when_costs_pass_u32() {
        let (grid, goal) = full_overlay_strip(3);
        let mut status = SearchJob::start(&grid, Profile::HOVER, 0, goal, 97);
        let mut largest = 0;
        while let SearchStatus::Paused(job) = status {
            largest = largest.max(job.expand_g);
            let snap = job.snapshot();
            let restored = SearchJob::from_snapshot(&grid, &snap).expect("snapshot");
            assert_eq!(restored, job);
            status = restored.resume(&grid, 97);
        }
        assert!(
            largest > u64::from(u32::MAX),
            "no pause was past the limit: {largest}"
        );
        let SearchStatus::Finished { cells, .. } = status else {
            panic!("{status:?}");
        };
        assert!(
            cells.into_iter().eq(0..=goal),
            "the straight row is the cheapest route"
        );
    }

    #[test]
    fn a_snapshot_stores_small_costs_as_themselves() {
        let grid = open_grid(12, 6);
        let goal = grid.index(11, 5);
        let SearchStatus::Paused(job) = SearchJob::start(&grid, Profile::HOVER, 0, goal, 4) else {
            panic!("pause");
        };
        let snap = job.snapshot();
        assert!(snap.g.iter().map(|low| u64::from(*low)).eq(job.g.iter().copied()));
        assert!(
            snap.open
                .iter()
                .map(|&[f, h, cell]| (u64::from(f), h, cell))
                .eq(job.open.iter().copied())
        );
        assert_eq!(u64::from(snap.expand_g), job.expand_g);
    }

    #[test]
    fn a_snapshot_whose_parents_do_not_reach_the_start_is_refused() {
        let grid = open_grid(12, 6);
        let goal = grid.index(11, 5);
        let SearchStatus::Paused(job) = SearchJob::start(&grid, Profile::HOVER, 0, goal, 4) else {
            panic!("pause");
        };
        let good = job.snapshot();
        let reached: Vec<u32> = (1..good.seen.len() as u32)
            .filter(|cell| good.seen[*cell as usize] == 1)
            .collect();
        let unreached = good.seen.iter().position(|flag| *flag == 0).expect("a cell") as u32;
        let (first, second) = (reached[0], reached[1]);
        let refused = |edits: &[(u32, u32)]| {
            let mut snap = good.clone();
            for (cell, parent) in edits {
                snap.parent[*cell as usize] = *parent;
            }
            assert_eq!(
                SearchJob::from_snapshot(&grid, &snap),
                Err(SnapshotError::Index),
                "{edits:?}"
            );
        };
        refused(&[(first, good.seen.len() as u32)]);
        refused(&[(first, unreached)]);
        refused(&[(first, first)]);
        refused(&[(first, second), (second, first)]);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR-16454: one test thread compares two searches; the search itself does not spawn"
    )]
    fn resumed_search_matches_across_threads() {
        let grid = Arc::new(open_grid(16, 8));
        let goal = grid.index(15, 6);
        let run = move |grid: Arc<NavGrid>| finish(&grid, 0, goal);
        let here = run(Arc::clone(&grid));
        let there = std::thread::spawn(move || run(grid))
            .join()
            .expect("search thread");
        assert_eq!(here, there);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR-16454: this test prints a host-clock timing; the search does not read a clock"
    )]
    fn bench_512_grid_path_prints_times() {
        let mut settings = GridSettings::three_class();
        settings.canvas_cells = [512, 512];
        settings.cell_m = 5.0;
        let settings = Arc::new(settings);
        let started = std::time::Instant::now();
        let stat = NavStatic::build(None, Arc::clone(&settings)).expect("flat");
        let grid = NavGrid::new(Arc::new(stat)).expect("grid");
        let build_ms = started.elapsed().as_millis();
        let goal = grid.index(511, 511);
        let mut scratch = Scratch::default();
        let planned = std::time::Instant::now();
        let plan = search::plan(
            &grid,
            &mut scratch,
            Profile::HOVER,
            grid.center(0),
            grid.center(goal),
        )
        .expect("plan");
        let plan_ms = planned.elapsed().as_millis();
        let custom = std::time::Instant::now();
        let stat_b = NavStatic::build_with(
            None,
            None,
            Arc::clone(&settings),
            &crate::grid::StepRule::MaxRise {
                up_cm: 200,
                down_cm: 200,
            },
            &crate::grid::CostRule::PerCell(&|sample| if sample.cell == 0 { 40 } else { 10 }),
        )
        .expect("custom");
        let grid_b = NavGrid::new(Arc::new(stat_b)).expect("grid");
        let mut scratch_b = Scratch::default();
        let plan_b = search::plan(
            &grid_b,
            &mut scratch_b,
            Profile::HOVER,
            grid_b.center(0),
            grid_b.center(goal),
        )
        .expect("custom plan");
        let custom_ms = custom.elapsed().as_millis();
        let chunk_started = std::time::Instant::now();
        let chunked = chunked(&grid, Profile::HOVER, 0, goal, 4096).expect("chunks");
        let chunk_ms = chunk_started.elapsed().as_millis();
        let bytes = grid.shape_class_bytes();
        eprintln!(
            "navdet_bench build_flat_ms={build_ms} plan_ms={plan_ms} plan_cells={} custom_build_and_plan_ms={custom_ms} custom_cells={} chunk_4096_ms={chunk_ms} chunk_cells={} shape_class_bytes={bytes}",
            plan.cells.len(),
            plan_b.cells.len(),
            chunked.len(),
        );
    }
}
