// SPDX-License-Identifier: MPL-2.0

//! On-foot collision for a walker capsule (spec 121 § 4.1 row `compat::onfoot`).
//!
//! The host's integrator moves the body; this module is what stops it: a wall ring on each building
//! without a mesh grid, axis boxes for loose pieces and steps, and a sparse grid of [`CELL_M`] cells
//! holding set-piece and interior walls (up to [`MAX_WALL_SPANS`] disjoint vertical spans each) and
//! walkable tops. [`mesh`] builds the grid from authored glTF at load; on a map with mesh layers it
//! drops a drawn floor within [`FLOOR_MATCH_M`] of a sim floor (T3).
//!
//! Game data stays the host's: the [`OnFootSolids`] trait hands the query the building grids (by key,
//! with centre and yaw), the loose and fixed boxes and the rock props, and [`OnFootParams`] carries the
//! capsule and door sizes.

pub mod mesh;

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use regia_detsim::float::{det_clamp, det_max, det_min};
use regia_detsim::math;
use regia_phys_core::query::floor::{
    FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample as PhysFloorSample, GroundRule,
};

use crate::compat::ground::CompatFloorQuery;
use crate::compat::mesh::TunnelCollisionMesh;
use crate::compat::sampler::TerrainSampler;
pub use crate::compat::state::PILOT_STEP_M;
use crate::compat::state::{BODY_REACH_M, HullSizeErrorKind, floor_with_skylight_prop};

/// The host's human-scale sizes the on-foot rules read (spec 121 § 4.2 seam for the source's
/// human-scale constants). There is no default: the host passes its values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OnFootParams {
    /// Walker capsule radius, metres.
    pub capsule_radius_m: f32,
    /// Walker height (feet to the top of the head), metres: a wall span wholly above this does not block.
    pub height_m: f32,
    /// Personnel door width, metres (the wall ring's door notch).
    pub door_width_m: f32,
    /// A building's collision rim radius, metres: [`door_local`]'s fallback notch sits on it.
    pub building_radius_m: f32,
}

/// Extra gap so the capsule does not sit inside a face.
pub const PILOT_SKIN_M: f32 = 0.04;
/// Drop the feet still stick to, so a ramp and a curb do not leave the body in the air.
pub const PILOT_STEP_DOWN_M: f32 = 0.55;
/// Thickness of the personnel wall ring when a building has no mesh grid.
pub const BUILDING_WALL_M: f32 = 1.2;
/// Set-piece and interior grid (metres). Coarser than the capsule, fine enough
/// that one tick of a run (about 0.13 m) cannot skip a cell.
pub const CELL_M: f32 = 0.75;
/// A floor this close to the heightfield is the heightfield. Stamping it again
/// fights the ground sample.
pub const FLOOR_MATCH_M: f32 = 0.30;

/// One static box. `force_block` never becomes a step (a large loose plate is
/// short, and it still stops a walker).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Blocker {
    /// Minimum corner (world metres).
    pub min: [f32; 3],
    /// Maximum corner (world metres).
    pub max: [f32; 3],
    /// Blocks from the feet up, never a step.
    pub force_block: bool,
}

/// The most disjoint wall spans one cell keeps. A cell that kept one span, min(lo)..max(hi) of every
/// steep face that touched it, fused a lining shell's hidden floor-slab end face (under the floor) and
/// a roof facet 13 m overhead into one floor-to-roof column: a wall at body height that nothing drew.
/// Past the cap the two closest spans merge (smallest gap first): a ribbed roof's many facet spans
/// fold into each other long before the 10 m gap between a floor-level face and the roof closes. The
/// cap is a watched limit: [`PilotGrid::span_cap_hits`] counts the merges.
pub const MAX_WALL_SPANS: usize = 4;
/// The most sample points one direct stamp, or one whole
/// [`cook_support_grid`](crate::support_grid::cook_support_grid), visits.
///
/// Stamps sample every half cell, so this is a filled square of about 3 km at [`CELL_M`]. A stamp over
/// the limit, or one whose sample coordinate stops moving because half a cell is lost to `f32` rounding,
/// is refused whole.
pub const MAX_STAMP_POINTS: u64 = 1 << 26;
/// A query box over more cells than this, and over more than the grid holds, walks the occupied cells
/// instead of every index in the box.
const WIDE_QUERY_CELLS: i64 = 4096;
/// Two wall spans that overlap or leave a gap this small are one span.
pub const SPAN_JOIN_M: f32 = 0.10;

/// One vertical wall span in a cell, `lo <= hi` (world metres, or building-local for a building grid).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WallSpan {
    /// Bottom, metres.
    pub lo: f32,
    /// Top, metres.
    pub hi: f32,
}

/// One grid cell: an optional walkable top and up to [`MAX_WALL_SPANS`] disjoint wall spans, sorted
/// by height with gaps over [`SPAN_JOIN_M`]. Without overflow the spans are the union of every
/// stamped span (closed under [`SPAN_JOIN_M`]), so the stamp order does not change them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PilotCell {
    /// Walkable top, metres (valid when `has_floor`).
    pub floor_y: f32,
    /// The cell has a walkable top.
    pub has_floor: bool,
    span_count: u8,
    spans: [WallSpan; MAX_WALL_SPANS],
}

impl Default for PilotCell {
    fn default() -> Self {
        Self {
            floor_y: 0.0,
            has_floor: false,
            span_count: 0,
            spans: [WallSpan::default(); MAX_WALL_SPANS],
        }
    }
}

impl PilotCell {
    /// The cell has at least one wall span.
    #[inline]
    pub fn has_wall(&self) -> bool {
        self.span_count > 0
    }

    /// The wall spans, lowest first.
    #[inline]
    pub fn spans(&self) -> &[WallSpan] {
        &self.spans[..self.span_count as usize]
    }

    /// Lowest bottom and highest top over every span (what the single-span cell kept).
    pub fn wall_envelope(&self) -> Option<(f32, f32)> {
        let spans = self.spans();
        Some((spans.first()?.lo, spans.last()?.hi))
    }

    /// Add the wall span `lo..=hi` under the shipped cap [`MAX_WALL_SPANS`].
    ///
    /// Same union as [`Self::add_wall_capped`] with that cap. Returns true when a cap merge ran.
    pub fn add_wall(&mut self, lo: f32, hi: f32) -> bool {
        self.add_wall_capped(lo, hi, MAX_WALL_SPANS)
    }

    /// Add the wall span `lo..=hi`, keeping at most `cap` disjoint spans.
    ///
    /// The span absorbs every span it overlaps or touches within [`SPAN_JOIN_M`]. Only comparisons
    /// and one add per span, no accumulation; the list stays sorted. `cap` is clamped to
    /// `1..=MAX_WALL_SPANS` (an integer bound, not a float clamp). Past the cap, the adjacent pair
    /// with the smallest gap merges (lowest index first on a tie) until the list fits, which can
    /// only add wall, never open one. With `cap == MAX_WALL_SPANS` the list grows by at most one
    /// span, so the merge runs at most once and matches [`Self::add_wall`] before this split.
    /// Returns true when a cap merge ran.
    ///
    /// The shipped stamp path passes [`MAX_WALL_SPANS`]. A test may pass 1 to force one fused span
    /// per cell (plan row W-05). This is not behind `stage_b`.
    pub fn add_wall_capped(&mut self, lo: f32, hi: f32, cap: usize) -> bool {
        if !(lo.is_finite() && hi.is_finite()) || hi < lo {
            return false;
        }
        let cap = span_cap_limit(cap);
        let (mut lo, mut hi) = (lo, hi);
        let mut out = [WallSpan::default(); MAX_WALL_SPANS + 1];
        let mut n = 0usize;
        let mut placed = false;
        for &s in self.spans() {
            if s.hi + SPAN_JOIN_M < lo {
                out[n] = s;
                n += 1;
            } else if hi + SPAN_JOIN_M < s.lo {
                if !placed {
                    out[n] = WallSpan { lo, hi };
                    n += 1;
                    placed = true;
                }
                out[n] = s;
                n += 1;
            } else {
                lo = det_min(lo, s.lo);
                hi = det_max(hi, s.hi);
            }
        }
        if !placed {
            out[n] = WallSpan { lo, hi };
            n += 1;
        }
        let mut capped = false;
        while n > cap {
            let mut at = 0usize;
            let mut best = f32::INFINITY;
            for i in 0..n - 1 {
                let gap = out[i + 1].lo - out[i].hi;
                if gap < best {
                    best = gap;
                    at = i;
                }
            }
            out[at].hi = det_max(out[at].hi, out[at + 1].hi);
            for i in at + 1..n - 1 {
                out[i] = out[i + 1];
            }
            n -= 1;
            capped = true;
        }
        self.spans[..n].copy_from_slice(&out[..n]);
        for slot in &mut self.spans[n..] {
            *slot = WallSpan::default();
        }
        self.span_count = n as u8;
        capped
    }

    /// Reconstruct a cell from already-validated floor and sorted wall spans (for cooked grid loading).
    /// Returns `None` if `spans.len() > MAX_WALL_SPANS` or any span is non-finite or inverted.
    #[must_use]
    pub fn from_validated(has_floor: bool, floor_y: f32, spans: &[WallSpan]) -> Option<Self> {
        if spans.len() > MAX_WALL_SPANS || (has_floor && !floor_y.is_finite()) {
            return None;
        }
        let mut arr = [WallSpan::default(); MAX_WALL_SPANS];
        let mut prev_hi: Option<f32> = None;
        for (i, &s) in spans.iter().enumerate() {
            if !s.lo.is_finite() || !s.hi.is_finite() || s.hi < s.lo {
                return None;
            }
            if let Some(p) = prev_hi
                && s.lo < p
            {
                return None;
            }
            prev_hi = Some(s.hi);
            arr[i] = s;
        }
        Some(Self {
            floor_y: if has_floor { floor_y } else { 0.0 },
            has_floor,
            span_count: spans.len() as u8,
            spans: arr,
        })
    }

    /// Drop every span that overlaps the open band `y0..y1` (a carved door mouth). Spans wholly above
    /// or below it stay: a lintel over the door is over the head, a footing under it is under the feet.
    pub fn clear_walls_overlapping(&mut self, y0: f32, y1: f32) {
        let mut n = 0usize;
        for i in 0..self.span_count as usize {
            let s = self.spans[i];
            if s.lo < y1 && s.hi > y0 {
                continue;
            }
            self.spans[n] = s;
            n += 1;
        }
        for slot in &mut self.spans[n..] {
            *slot = WallSpan::default();
        }
        self.span_count = n as u8;
    }
}

/// One carved door mouth, in the grid's space. `leaf` is the drawn opening
/// span on the wide axis (the union when panels merge), `thin` the
/// through-depth. Nested panels that overlap both ranges merge into one cut.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DoorCut {
    /// True when the leaf runs along x (thin axis is z).
    pub x_wide: bool,
    /// Opening span on the wide axis.
    pub leaf: [f32; 2],
    /// Through-depth span on the thin axis.
    pub thin: [f32; 2],
    /// Height band the cut clears.
    pub y: [f32; 2],
}

/// Sparse XZ grid. `BTreeMap` so two hosts push in the same cell order.
#[derive(Clone, Debug, PartialEq)]
pub struct PilotGrid {
    /// Cells by `(cell_index(x), cell_index(z))`.
    pub cells: BTreeMap<(i32, i32), PilotCell>,
    /// Every carved door mouth; kept so offset panels merge into one cut.
    pub door_cuts: Vec<DoorCut>,
    /// How many wall stamps hit the active span cap in a cell and merged spans (a watched limit:
    /// the walls stay closed, but a high count means a lining is ribbed finer than the cap).
    /// Diagnostic only; no query reads it.
    pub span_cap_hits: u32,
    /// How many disjoint wall spans [`Self::stamp_wall`] keeps in one cell.
    ///
    /// [`Default`] is [`MAX_WALL_SPANS`] (4). A test may set this to 1 before stamping so a floor-slab
    /// end under the floor and a roof facet fuse into one column (plan row W-05). Queries do not read
    /// it. The field is not behind `stage_b`, and shipping code leaves the default.
    pub wall_span_cap: usize,
}

impl Default for PilotGrid {
    fn default() -> Self {
        Self {
            cells: BTreeMap::new(),
            door_cuts: Vec::new(),
            span_cap_hits: 0,
            wall_span_cap: MAX_WALL_SPANS,
        }
    }
}

/// Integer bound for a test span cap: `1..=MAX_WALL_SPANS`. [`usize::clamp`] is not the float clamp.
fn span_cap_limit(cap: usize) -> usize {
    cap.clamp(1, MAX_WALL_SPANS)
}

/// World grid plus one local grid per building art key ([`building_key`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PilotSolids {
    /// The set-piece grid, world space.
    pub world: PilotGrid,
    /// Building grids by art key, building-local space.
    pub buildings: BTreeMap<String, PilotGrid>,
}

impl PilotSolids {
    /// Floor a walker stands on from the static set-piece grid alone: the walkable top within one step
    /// up or [`PILOT_STEP_DOWN_M`] down of `feet_y`, else `base`. [`pilot_floor_y`] starts from this,
    /// and a presentation foot planter can call it too, so both read one floor.
    pub fn world_floor_y(&self, params: &OnFootParams, x: f32, z: f32, feet_y: f32, base: f32) -> f32 {
        let mut support = base;
        if let Some(top) = self.world.support(x, z, feet_y, params.capsule_radius_m) {
            accept_support(&mut support, top, feet_y);
        }
        support
    }
}

/// The host's on-foot solids (spec 121 § 4.2 seam): the static grids plus the live game state the
/// floor query reads. The host keeps its building table, loose pieces, stage props and rock scatter;
/// the crate never names them.
pub trait OnFootSolids {
    /// The static grids (world and building art).
    fn pilot_solids(&self) -> &PilotSolids;
    /// Every standing building, in the host's fixed entity order: its art key (a key of
    /// [`PilotSolids::buildings`], from [`building_key`]), centre (world metres) and yaw (radians).
    fn for_each_building(&self, f: &mut dyn FnMut(&str, [f32; 3], f32));
    /// Every loose piece box, in the host's fixed order. A `force_block` box is never a floor.
    fn for_each_loose_blocker(&self, f: &mut dyn FnMut(Blocker));
    /// Every fixed stage box, in the host's fixed order. Each one is a floor candidate.
    fn for_each_fixed_blocker(&self, f: &mut dyn FnMut(Blocker));
    /// Push `(x, z)` out of the host's rock props for a capsule of `radius` at `feet_y` (the host's
    /// settle pass after [`slide_move`]; identity on a map without rocks).
    fn rock_push_out(&self, x: f32, z: f32, feet_y: f32, radius: f32) -> [f32; 2];
}

/// Raise `support` to `top` when `top` is reachable from `feet_y` (a step up, or a short drop).
pub fn accept_support(support: &mut f32, top: f32, feet_y: f32) {
    accept_support_with(support, top, feet_y, PILOT_STEP_M, PILOT_STEP_DOWN_M);
}

/// Parameterized [`accept_support`]: raise `support` to `top` when `top` lies within
/// `[feet_y - step_down_m, feet_y + step_up_m + 0.02]` and exceeds `*support`.
pub fn accept_support_with(support: &mut f32, top: f32, feet_y: f32, step_up_m: f32, step_down_m: f32) {
    if top <= feet_y + step_up_m + 0.02 && top >= feet_y - step_down_m && top > *support {
        *support = top;
    }
}

/// Art key for a building mesh: the host's stem, with `@alt` when `variant` is set (a host with two
/// art sets per building stem keys the second one this way).
pub fn building_key(stem: &str, variant: bool) -> String {
    if variant {
        format!("{stem}@alt")
    } else {
        stem.to_string()
    }
}

/// The grid cell index of a world coordinate at [`CELL_M`].
#[inline]
pub fn cell_index(v: f32) -> i32 {
    cell_index_with(v, CELL_M)
}

/// The grid cell index of a world coordinate at `cell_m`.
#[inline]
pub fn cell_index_with(v: f32, cell_m: f32) -> i32 {
    (v / cell_m).floor() as i32
}

/// Most samples of one [`PilotGrid::wall_hit_along`] segment or one [`slide_move`]: 200 km of a move. A
/// longer segment hits nothing and a longer move stays.
pub const MAX_SEGMENT_SAMPLES: f32 = 1_048_576.0;

/// How many samples the loop `v = min; while v <= max { v += step }` takes, or `None` when it takes more
/// than `limit` or never ends. It walks the same additions, so the answer is exact.
fn axis_points(min: f32, max: f32, step: f32, limit: u64) -> Option<u64> {
    let mut points = 0u64;
    let mut v = min;
    while v <= max {
        points += 1;
        let next = v + step;
        if points > limit || next <= v {
            return None;
        }
        v = next;
    }
    Some(points)
}

/// Take the samples of an XZ box from `budget`. False, with the budget untouched, when they do not fit.
fn take_box_points(x: [f32; 2], z: [f32; 2], step: f32, budget: &mut u64) -> bool {
    let Some(nx) = axis_points(x[0], x[1], step, *budget) else {
        return false;
    };
    if nx == 0 {
        return true;
    }
    let Some(nz) = axis_points(z[0], z[1], step, *budget) else {
        return false;
    };
    take_points(nx.saturating_mul(nz.max(1)), budget)
}

fn take_points(points: u64, budget: &mut u64) -> bool {
    if points > *budget {
        return false;
    }
    *budget -= points;
    true
}

fn warn_refused_stamp(what: &'static str, cell_m: f32) {
    tracing::warn!(
        what,
        cell_m,
        limit = MAX_STAMP_POINTS,
        "stamp over the sample limit was refused"
    );
}

impl PilotGrid {
    /// Raise the cell at `(x, z)` to the walkable top `y` at [`CELL_M`].
    pub fn stamp_floor(&mut self, x: f32, z: f32, y: f32) {
        self.stamp_floor_with(x, z, y, CELL_M);
    }

    /// Raise the cell at `(x, z)` to the walkable top `y` at cell size `cell_m`.
    pub fn stamp_floor_with(&mut self, x: f32, z: f32, y: f32, cell_m: f32) {
        let cell = self
            .cells
            .entry((cell_index_with(x, cell_m), cell_index_with(z, cell_m)))
            .or_default();
        if !cell.has_floor || y > cell.floor_y {
            cell.floor_y = y;
            cell.has_floor = true;
        }
    }

    /// Add the wall span `lo..=hi` to the cell at `(x, z)`, under [`Self::wall_span_cap`], at [`CELL_M`].
    pub fn stamp_wall(&mut self, x: f32, z: f32, lo: f32, hi: f32) {
        self.stamp_wall_capped_with(x, z, lo, hi, self.wall_span_cap, CELL_M);
    }

    /// Add the wall span `lo..=hi` to the cell at `(x, z)`, under [`Self::wall_span_cap`], at cell size `cell_m`.
    pub fn stamp_wall_with(&mut self, x: f32, z: f32, lo: f32, hi: f32, cell_m: f32) {
        self.stamp_wall_capped_with(x, z, lo, hi, self.wall_span_cap, cell_m);
    }

    /// [`Self::stamp_wall`] with an explicit span cap (clamped to `1..=MAX_WALL_SPANS`).
    ///
    /// The grid's [`Self::wall_span_cap`] is unchanged. [`Self::span_cap_hits`] counts a merge.
    /// Shipping stamps use [`Self::stamp_wall`] and the default cap.
    pub fn stamp_wall_capped(&mut self, x: f32, z: f32, lo: f32, hi: f32, cap: usize) {
        self.stamp_wall_capped_with(x, z, lo, hi, cap, CELL_M);
    }

    /// Parameterized [`Self::stamp_wall_capped`] at cell size `cell_m`.
    pub fn stamp_wall_capped_with(&mut self, x: f32, z: f32, lo: f32, hi: f32, cap: usize, cell_m: f32) {
        if !(lo.is_finite() && hi.is_finite()) || hi < lo {
            return;
        }
        if self
            .cells
            .entry((cell_index_with(x, cell_m), cell_index_with(z, cell_m)))
            .or_default()
            .add_wall_capped(lo, hi, cap)
        {
            self.span_cap_hits += 1;
        }
    }

    /// Flat rectangle at `y` at [`CELL_M`]. Tests and raised decks.
    pub fn stamp_floor_rect(&mut self, min_x: f32, max_x: f32, min_z: f32, max_z: f32, y: f32) {
        self.stamp_floor_rect_with(min_x, max_x, min_z, max_z, y, CELL_M);
    }

    /// Flat rectangle at `y` at cell size `cell_m`. Over [`MAX_STAMP_POINTS`] nothing is stamped.
    pub fn stamp_floor_rect_with(
        &mut self,
        min_x: f32,
        max_x: f32,
        min_z: f32,
        max_z: f32,
        y: f32,
        cell_m: f32,
    ) {
        if !self.stamp_floor_rect_within([min_x, max_x, min_z, max_z, y], cell_m, &mut { MAX_STAMP_POINTS }) {
            warn_refused_stamp("floor rectangle", cell_m);
        }
    }

    /// [`Self::stamp_floor_rect_with`] on a shared sample budget. False when it did not fit.
    pub(crate) fn stamp_floor_rect_within(
        &mut self,
        [min_x, max_x, min_z, max_z, y]: [f32; 5],
        cell_m: f32,
        budget: &mut u64,
    ) -> bool {
        let (min_x, max_x) = (det_min(min_x, max_x), det_max(min_x, max_x));
        let (min_z, max_z) = (det_min(min_z, max_z), det_max(min_z, max_z));
        if !take_box_points([min_x, max_x], [min_z, max_z], cell_m * 0.5, budget) {
            return false;
        }
        let mut x = min_x;
        while x <= max_x {
            let mut z = min_z;
            while z <= max_z {
                self.stamp_floor_with(x, z, y, cell_m);
                z += cell_m * 0.5;
            }
            x += cell_m * 0.5;
        }
        true
    }

    /// Vertical box at [`CELL_M`]. Cells in the XZ footprint become walls from `min[1]` to `max[1]`.
    pub fn stamp_wall_box(&mut self, min: [f32; 3], max: [f32; 3]) {
        self.stamp_wall_box_with(min, max, CELL_M);
    }

    /// Vertical box at cell size `cell_m`. Over [`MAX_STAMP_POINTS`] nothing is stamped.
    pub fn stamp_wall_box_with(&mut self, min: [f32; 3], max: [f32; 3], cell_m: f32) {
        if !self.stamp_wall_box_within(min, max, cell_m, &mut { MAX_STAMP_POINTS }) {
            warn_refused_stamp("wall box", cell_m);
        }
    }

    /// [`Self::stamp_wall_box_with`] on a shared sample budget. False when it did not fit.
    pub(crate) fn stamp_wall_box_within(
        &mut self,
        min: [f32; 3],
        max: [f32; 3],
        cell_m: f32,
        budget: &mut u64,
    ) -> bool {
        if !take_box_points([min[0], max[0]], [min[2], max[2]], cell_m * 0.5, budget) {
            return false;
        }
        let mut x = min[0];
        while x <= max[0] {
            let mut z = min[2];
            while z <= max[2] {
                self.stamp_wall_with(x, z, min[1], max[1], cell_m);
                z += cell_m * 0.5;
            }
            x += cell_m * 0.5;
        }
        true
    }

    /// One triangle. Upward faces are floors. Steep faces are walls. `sim_floor` answers the sim
    /// floor nearest a height at an XZ (T3: the heightfield or a mesh-layer floor); a drawn floor
    /// that already matches it within [`FLOOR_MATCH_M`] is dropped, so a walker stands on the one
    /// surface there.
    pub fn stamp_triangle(
        &mut self,
        a: [f32; 3],
        b: [f32; 3],
        c: [f32; 3],
        sim_floor: Option<&dyn Fn(f32, f32, f32) -> f32>,
    ) {
        self.stamp_triangle_with(a, b, c, sim_floor, CELL_M, FLOOR_MATCH_M);
    }

    /// Parameterized [`Self::stamp_triangle`] at cell size `cell_m` and floor-match tolerance `floor_match_m`.
    /// Over [`MAX_STAMP_POINTS`] nothing is stamped.
    pub fn stamp_triangle_with(
        &mut self,
        a: [f32; 3],
        b: [f32; 3],
        c: [f32; 3],
        sim_floor: Option<&dyn Fn(f32, f32, f32) -> f32>,
        cell_m: f32,
        floor_match_m: f32,
    ) {
        if !self.stamp_triangle_within([a, b, c], sim_floor, cell_m, floor_match_m, &mut {
            MAX_STAMP_POINTS
        }) {
            warn_refused_stamp("triangle", cell_m);
        }
    }

    /// [`Self::stamp_triangle_with`] on a shared sample budget. False when it did not fit.
    pub(crate) fn stamp_triangle_within(
        &mut self,
        [a, b, c]: [[f32; 3]; 3],
        sim_floor: Option<&dyn Fn(f32, f32, f32) -> f32>,
        cell_m: f32,
        floor_match_m: f32,
        budget: &mut u64,
    ) -> bool {
        let ux = b[0] - a[0];
        let uy = b[1] - a[1];
        let uz = b[2] - a[2];
        let vx = c[0] - a[0];
        let vy = c[1] - a[1];
        let vz = c[2] - a[2];
        let nx = uy * vz - uz * vy;
        let ny = uz * vx - ux * vz;
        let nz = ux * vy - uy * vx;
        let len = math::sqrt(nx * nx + ny * ny + nz * nz);
        if len < 1e-8 {
            return true;
        }
        let ny = ny / len;
        let lo = det_min(det_min(a[1], b[1]), c[1]);
        let hi = det_max(det_max(a[1], b[1]), c[1]);
        if ny >= 0.55 {
            let cx = (a[0] + b[0] + c[0]) / 3.0;
            let cz = (a[2] + b[2] + c[2]) / 3.0;
            let cy = (a[1] + b[1] + c[1]) / 3.0;
            if let Some(sample) = sim_floor
                && (cy - sample(cx, cz, cy)).abs() <= floor_match_m
            {
                return true;
            }
            return self.stamp_floor_triangle_within(a, b, c, cell_m, budget);
        }
        if ny.abs() < 0.45 && hi - lo >= 0.05 {
            return self.stamp_wall_triangle_within([a, b, c], lo, hi, cell_m, budget);
        }
        true
    }

    fn stamp_floor_triangle_within(
        &mut self,
        a: [f32; 3],
        b: [f32; 3],
        c: [f32; 3],
        cell_m: f32,
        budget: &mut u64,
    ) -> bool {
        let min_x = det_min(det_min(a[0], b[0]), c[0]);
        let max_x = det_max(det_max(a[0], b[0]), c[0]);
        let min_z = det_min(det_min(a[2], b[2]), c[2]);
        let max_z = det_max(det_max(a[2], b[2]), c[2]);
        // A canyon-sized triangle is the heightfield. Decks and ramps the
        // walker stands on are smaller than this. Stamping the whole map
        // into the grid would fight the ground sample.
        if max_x - min_x > 96.0 || max_z - min_z > 96.0 {
            return true;
        }
        if !take_box_points(
            [min_x, max_x + cell_m * 0.25],
            [min_z, max_z + cell_m * 0.25],
            cell_m * 0.5,
            budget,
        ) {
            return false;
        }
        let mut x = min_x;
        while x <= max_x + cell_m * 0.25 {
            let mut z = min_z;
            while z <= max_z + cell_m * 0.25 {
                if let Some(y) = bary_y(x, z, a, b, c) {
                    self.stamp_floor_with(x, z, y, cell_m);
                }
                z += cell_m * 0.5;
            }
            x += cell_m * 0.5;
        }
        true
    }

    fn stamp_wall_triangle_within(
        &mut self,
        pts: [[f32; 3]; 3],
        lo: f32,
        hi: f32,
        cell_m: f32,
        budget: &mut u64,
    ) -> bool {
        let edges = [0, 1, 2].map(|i| {
            let p = pts[i];
            let q = pts[(i + 1) % 3];
            let dx = q[0] - p[0];
            let dz = q[2] - p[2];
            let len = det_max(math::sqrt(dx * dx + dz * dz), cell_m * 0.5);
            let steps = det_max((len / (cell_m * 0.5)).ceil(), 1.0);
            (p, dx, dz, steps as i32)
        });
        let points = edges.iter().map(|e| u64::from(e.3.unsigned_abs()) + 1).sum();
        if !take_points(points, budget) {
            return false;
        }
        for (p, dx, dz, n) in edges {
            for s in 0..=n {
                let t = s as f32 / n as f32;
                self.stamp_wall_with(p[0] + dx * t, p[2] + dz * t, lo, hi, cell_m);
            }
        }
        true
    }

    /// The first drawn wall on the segment `from -> to`, as a parameter in `0..=1`, sampling every
    /// `step` metres. A cell blocks a point when the point's height is inside one of the cell's wall
    /// spans (plus `pad`). A presentation camera walks its boom through this so the eye stops at the
    /// drawn tunnel lining and portal rock, which the sim's collision tube does not follow at the
    /// junctions. `None` when the segment is clear or the grid is empty.
    pub fn wall_hit_along(&self, from: [f32; 3], to: [f32; 3], step: f32, pad: f32) -> Option<f32> {
        self.wall_hit_along_with(from, to, step, pad, CELL_M)
    }

    /// Parameterized [`Self::wall_hit_along`] at cell size `cell_m`.
    pub fn wall_hit_along_with(
        &self,
        from: [f32; 3],
        to: [f32; 3],
        step: f32,
        pad: f32,
        cell_m: f32,
    ) -> Option<f32> {
        if self.cells.is_empty() {
            return None;
        }
        let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
        let len = math::sqrt(d[0] * d[0] + d[1] * d[1] + d[2] * d[2]);
        if len < 1e-4 {
            return None;
        }
        let n = det_max((len / det_max(step, 0.05)).ceil(), 1.0);
        if n > MAX_SEGMENT_SAMPLES {
            return None;
        }
        let n = n as u32;
        for i in 1..=n {
            let t = i as f32 / n as f32;
            let p = [from[0] + d[0] * t, from[1] + d[1] * t, from[2] + d[2] * t];
            // The cell and its eight neighbours: a big lining shell is stamped with a triangle stride
            // (`mesh::STAMP_CAP`), which leaves one-cell gaps a thin ray would slip through.
            let (cx, cz) = (cell_index_with(p[0], cell_m), cell_index_with(p[2], cell_m));
            for iz in cz.saturating_sub(1)..=cz.saturating_add(1) {
                for ix in cx.saturating_sub(1)..=cx.saturating_add(1) {
                    if let Some(cell) = self.cells.get(&(ix, iz))
                        && cell
                            .spans()
                            .iter()
                            .any(|w| p[1] >= w.lo - pad && p[1] <= w.hi + pad)
                    {
                        return Some(t);
                    }
                }
            }
        }
        None
    }

    /// Horizontal slide at [`CELL_M`], [`PILOT_SKIN_M`], [`PILOT_STEP_M`]. Returns the corrected XZ.
    pub fn slide(&self, params: &OnFootParams, x: f32, z: f32, feet_y: f32, radius: f32) -> [f32; 2] {
        self.slide_with(
            params.height_m,
            CELL_M,
            PILOT_SKIN_M,
            PILOT_STEP_M,
            x,
            z,
            feet_y,
            radius,
        )
    }

    /// Parameterized horizontal slide returning the corrected XZ.
    #[expect(
        clippy::too_many_arguments,
        reason = "explicit geometric parameters avoid hidden defaults"
    )]
    pub fn slide_with(
        &self,
        height_m: f32,
        cell_m: f32,
        skin_m: f32,
        step_up_m: f32,
        x: f32,
        z: f32,
        feet_y: f32,
        radius: f32,
    ) -> [f32; 2] {
        let mut scratch = Vec::new();
        self.slide_with_scratch(
            height_m,
            cell_m,
            skin_m,
            step_up_m,
            x,
            z,
            feet_y,
            radius,
            &mut scratch,
        )
    }

    /// Allocation-free horizontal slide using caller-provided `scratch`.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper sharing the exact parameters of slide_with"
    )]
    pub(crate) fn slide_with_scratch(
        &self,
        height_m: f32,
        cell_m: f32,
        skin_m: f32,
        step_up_m: f32,
        x: f32,
        z: f32,
        feet_y: f32,
        radius: f32,
        scratch: &mut Vec<(i32, i32)>,
    ) -> [f32; 2] {
        let mut x = x;
        let mut z = z;
        let reach = radius + skin_m;
        for _ in 0..4 {
            self.blocking_with_into(height_m, cell_m, step_up_m, x, z, reach, feet_y, scratch);
            if scratch.is_empty() {
                break;
            }
            let mut moved = false;
            for &(ix, iz) in scratch.iter() {
                let min_x = ix as f32 * cell_m;
                let max_x = min_x + cell_m;
                let min_z = iz as f32 * cell_m;
                let max_z = min_z + cell_m;
                let (nx, nz, hit) = push_circle_out(x, z, min_x, max_x, min_z, max_z, reach);
                if hit {
                    x = nx;
                    z = nz;
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
        [x, z]
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "explicit geometric parameters avoid hidden defaults"
    )]
    fn blocking_with_into(
        &self,
        height_m: f32,
        cell_m: f32,
        step_up_m: f32,
        x: f32,
        z: f32,
        radius: f32,
        feet_y: f32,
        out: &mut Vec<(i32, i32)>,
    ) {
        out.clear();
        let _ = self.visit_cells_near(cell_m, x, z, radius, |key, cell| {
            if wall_blocks_with(height_m, step_up_m, cell, feet_y) {
                out.push(key);
            }
            ControlFlow::Continue(())
        });
    }

    /// Visit every occupied cell a circle's bounding box touches, by `iz` and then `ix`, until `visit`
    /// breaks. A box over [`WIDE_QUERY_CELLS`] walks the occupied cells, in the same order, so a tiny
    /// `cell_m` or a huge `radius` costs no more than the grid's own size.
    #[inline]
    fn visit_cells_near(
        &self,
        cell_m: f32,
        x: f32,
        z: f32,
        radius: f32,
        mut visit: impl FnMut((i32, i32), &PilotCell) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let min_i = cell_index_with(x - radius, cell_m);
        let max_i = cell_index_with(x + radius, cell_m);
        let min_k = cell_index_with(z - radius, cell_m);
        let max_k = cell_index_with(z + radius, cell_m);
        if min_i > max_i || min_k > max_k {
            return ControlFlow::Continue(());
        }
        let box_cells =
            (i64::from(max_i) - i64::from(min_i) + 1).saturating_mul(i64::from(max_k) - i64::from(min_k) + 1);
        if box_cells > WIDE_QUERY_CELLS && box_cells > self.cells.len() as i64 {
            let mut near: Vec<_> = self
                .cells
                .range((min_i, min_k)..=(max_i, max_k))
                .filter(|((_, iz), _)| (min_k..=max_k).contains(iz))
                .collect();
            near.sort_unstable_by_key(|((ix, iz), _)| (*iz, *ix));
            return near.into_iter().try_for_each(|(&key, cell)| visit(key, cell));
        }
        for iz in min_k..=max_k {
            for ix in min_i..=max_i {
                if let Some(cell) = self.cells.get(&(ix, iz)) {
                    visit((ix, iz), cell)?;
                }
            }
        }
        ControlFlow::Continue(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "explicit geometric parameters avoid hidden defaults"
    )]
    fn has_blocking_with(
        &self,
        height_m: f32,
        cell_m: f32,
        step_up_m: f32,
        x: f32,
        z: f32,
        radius: f32,
        feet_y: f32,
    ) -> bool {
        self.visit_cells_near(cell_m, x, z, radius, |_, cell| {
            if wall_blocks_with(height_m, step_up_m, cell, feet_y) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
    }

    /// Open a door leaf. `min`/`max` is the slab. The thin axis is deepened
    /// by the capsule so a 0.75 m cell does not stay shut across a 1 m door;
    /// the wide axis is the leaf span exactly, so no sliver of a jamb cell
    /// stays inside the opening (an inset once left a wall cell sealed
    /// across the mouth). A nested panel that overlaps this mouth merges
    /// into it, so two offset leaves cannot slit the corridor narrower than
    /// the capsule.
    pub fn clear_door_mouth(&mut self, params: &OnFootParams, min: [f32; 3], max: [f32; 3]) {
        self.clear_door_mouth_with(params.capsule_radius_m, PILOT_SKIN_M, CELL_M, min, max);
    }

    /// Parameterized [`Self::clear_door_mouth`] using explicit `capsule_radius_m`, `skin_m` and `cell_m`.
    pub fn clear_door_mouth_with(
        &mut self,
        capsule_radius_m: f32,
        skin_m: f32,
        cell_m: f32,
        min: [f32; 3],
        max: [f32; 3],
    ) {
        let dx = max[0] - min[0];
        let dz = max[2] - min[2];
        // A leaf narrower than the capsule cannot be walked through; leave it
        // solid rather than cut a mouth the body only clips into.
        let wide_margin = capsule_radius_m + skin_m;
        if det_max(dx, dz) < 2.0 * wide_margin + 0.10 {
            return;
        }
        // The moving leaf is one panel. The static shell keeps a second
        // panel about a meter further in. Cut through that thickness, and
        // stop short of the next interior wall.
        let depth = capsule_radius_m + skin_m + 0.76;
        let mut cut = DoorCut {
            x_wide: dx > dz,
            leaf: if dx > dz {
                [min[0], max[0]]
            } else {
                [min[2], max[2]]
            },
            thin: if dx > dz {
                [min[2] - depth, max[2] + depth]
            } else {
                [min[0] - depth, max[0] + depth]
            },
            y: [min[1] - 0.25, max[1] + 0.25],
        };
        // Merge with any mouth this one overlaps (a leaf plus its static
        // inner panel). Two mouths on the same wall but apart stay separate.
        let mut kept = Vec::with_capacity(self.door_cuts.len());
        for other in std::mem::take(&mut self.door_cuts) {
            let leaf_overlap = cut.leaf[0] < other.leaf[1] + 0.10 && other.leaf[0] < cut.leaf[1] + 0.10;
            let thin_overlap = cut.thin[0] < other.thin[1] && other.thin[0] < cut.thin[1];
            if other.x_wide == cut.x_wide && leaf_overlap && thin_overlap {
                cut.leaf[0] = det_min(cut.leaf[0], other.leaf[0]);
                cut.leaf[1] = det_max(cut.leaf[1], other.leaf[1]);
                cut.thin[0] = det_min(cut.thin[0], other.thin[0]);
                cut.thin[1] = det_max(cut.thin[1], other.thin[1]);
                cut.y[0] = det_min(cut.y[0], other.y[0]);
                cut.y[1] = det_max(cut.y[1], other.y[1]);
            } else {
                kept.push(other);
            }
        }
        kept.push(cut);
        self.door_cuts = kept;
        let (min_x, max_x, min_z, max_z) = if cut.x_wide {
            (cut.leaf[0], cut.leaf[1], cut.thin[0], cut.thin[1])
        } else {
            (cut.thin[0], cut.thin[1], cut.leaf[0], cut.leaf[1])
        };
        let ix0 = cell_index_with(min_x, cell_m);
        let ix1 = cell_index_with(max_x, cell_m);
        let iz0 = cell_index_with(min_z, cell_m);
        let iz1 = cell_index_with(max_z, cell_m);
        if ix0 > ix1 || iz0 > iz1 {
            return;
        }
        // Each cell is cut on its own, so only the occupied cells need a visit, in any order.
        for (&(ix, iz), cell) in self.cells.range_mut((ix0, iz0)..=(ix1, iz1)) {
            if !(iz0..=iz1).contains(&iz) {
                continue;
            }
            let cmin_x = ix as f32 * cell_m;
            let cmin_z = iz as f32 * cell_m;
            let overlap_x = det_min(cmin_x + cell_m, max_x) - det_max(cmin_x, min_x);
            let overlap_z = det_min(cmin_z + cell_m, max_z) - det_max(cmin_z, min_z);
            if overlap_x < 0.05 || overlap_z < 0.05 {
                continue;
            }
            cell.clear_walls_overlapping(cut.y[0], cut.y[1]);
        }
    }

    /// Walkable top under a capsule at `prev_y`, if one is in reach (at [`CELL_M`], [`PILOT_STEP_M`]).
    pub fn support(&self, x: f32, z: f32, prev_y: f32, radius: f32) -> Option<f32> {
        self.support_with(CELL_M, PILOT_STEP_M, x, z, prev_y, radius)
    }

    /// Parameterized [`Self::support`] using `cell_m` and `step_up_m`.
    pub fn support_with(
        &self,
        cell_m: f32,
        step_up_m: f32,
        x: f32,
        z: f32,
        prev_y: f32,
        radius: f32,
    ) -> Option<f32> {
        let mut best: Option<f32> = None;
        let _ = self.visit_cells_near(cell_m, x, z, radius, |_, cell| {
            if cell.has_floor {
                consider_support_with(&mut best, cell.floor_y, prev_y, step_up_m);
            }
            for span in cell.spans() {
                if span.hi - span.lo <= step_up_m + 0.05 {
                    consider_support_with(&mut best, span.hi, prev_y, step_up_m);
                }
            }
            ControlFlow::Continue(())
        });
        best
    }
}

/// A wall cell this thin from lo to hi is a lip (a sill, a curb edge, a plate rim), not a wall.
pub const LIP_THICK_M: f32 = 0.3;
/// A lip no higher than one step plus this above the feet is stepped over.
pub const LIP_REACH_M: f32 = 0.35;

/// A cell blocks when any one of its spans stands in the body band. Spans above the head or under
/// the step never join into a wall between them.
fn wall_blocks_with(height_m: f32, step_up_m: f32, cell: &PilotCell, feet_y: f32) -> bool {
    cell.spans()
        .iter()
        .any(|span| span_blocks_with(height_m, step_up_m, *span, feet_y))
}

fn span_blocks_with(height_m: f32, step_up_m: f32, span: WallSpan, feet_y: f32) -> bool {
    if span.hi <= feet_y + step_up_m {
        return false;
    }
    // A 0.17 m sliver of a set-piece mesh 0.57 m over a tunnel ramp held a walker 2 cm over the step
    // for good. A lip that low is walked over.
    if span.hi - span.lo < LIP_THICK_M && span.hi <= feet_y + step_up_m + LIP_REACH_M {
        return false;
    }
    if span.lo >= feet_y + height_m {
        return false;
    }
    if span.hi <= feet_y {
        return false;
    }
    true
}

fn consider_support_with(best: &mut Option<f32>, top: f32, prev_y: f32, step_up_m: f32) {
    if top <= prev_y + step_up_m + 0.02 {
        *best = Some(best.map(|had| det_max(had, top)).unwrap_or(top));
    }
}

/// Push `(x, z)` out of an AABB when the circle of `radius` overlaps it.
pub fn push_circle_out(
    x: f32,
    z: f32,
    min_x: f32,
    max_x: f32,
    min_z: f32,
    max_z: f32,
    radius: f32,
) -> (f32, f32, bool) {
    let cx = det_clamp(x, min_x, max_x);
    let cz = det_clamp(z, min_z, max_z);
    let dx = x - cx;
    let dz = z - cz;
    let d2 = dx * dx + dz * dz;
    if d2 >= radius * radius {
        return (x, z, false);
    }
    if d2 > 1e-8 {
        let d = math::sqrt(d2);
        let push = radius - d;
        return (x + dx / d * push, z + dz / d * push, true);
    }
    let left = x - min_x;
    let right = max_x - x;
    let down = z - min_z;
    let up = max_z - z;
    let m = det_min(det_min(det_min(left, right), down), up);
    if m == left {
        (min_x - radius, z, true)
    } else if m == right {
        (max_x + radius, z, true)
    } else if m == down {
        (x, min_z - radius, true)
    } else {
        (x, max_z + radius, true)
    }
}

/// Height of the surface at `(x, z)` inside triangle `abc`, if the point is over it.
fn bary_y(x: f32, z: f32, a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> Option<f32> {
    let v0x = b[0] - a[0];
    let v0z = b[2] - a[2];
    let v1x = c[0] - a[0];
    let v1z = c[2] - a[2];
    let v2x = x - a[0];
    let v2z = z - a[2];
    let den = v0x * v1z - v1x * v0z;
    if den.abs() < 1e-8 {
        return None;
    }
    let v = (v2x * v1z - v1x * v2z) / den;
    let w = (v0x * v2z - v2x * v0z) / den;
    let u = 1.0 - v - w;
    if u >= -0.02 && v >= -0.02 && w >= -0.02 {
        Some(a[1] * u + b[1] * v + c[1] * w)
    } else {
        None
    }
}

/// Sim yaw: local XZ of a world point. `+Z` local is forward.
pub fn world_to_local(x: f32, z: f32, center: [f32; 3], yaw: f32) -> [f32; 2] {
    let dx = x - center[0];
    let dz = z - center[2];
    let s = math::sin(yaw);
    let c = math::cos(yaw);
    [dx * c - dz * s, dx * s + dz * c]
}

/// Inverse of [`world_to_local`].
pub fn local_to_world(local_x: f32, local_z: f32, center: [f32; 3], yaw: f32) -> [f32; 2] {
    let s = math::sin(yaw);
    let c = math::cos(yaw);
    [
        center[0] + local_x * c + local_z * s,
        center[2] - local_x * s + local_z * c,
    ]
}

/// The box and capsule [`push_out_of_hull_box`] reads, checked when a hull's shape is loaded instead
/// of per tick: every argument finite, `half` non-negative, `radius` finite and positive (the
/// contract of [`push_out_of_hull_box`]). `Err` names the first kind the box breaks, in the order
/// of [`HullSizeErrorKind::ALL`].
pub fn validate_hull_box(
    center: [f32; 3],
    yaw: f32,
    half: [f32; 2],
    radius: f32,
) -> Result<(), HullSizeErrorKind> {
    if !center.iter().all(|v| v.is_finite())
        || !yaw.is_finite()
        || !half.iter().all(|h| h.is_finite())
        || !radius.is_finite()
    {
        return Err(HullSizeErrorKind::NotFinite);
    }
    if radius <= 0.0 {
        return Err(HullSizeErrorKind::RadiusNotPositive);
    }
    if half[0] < 0.0 || half[1] < 0.0 {
        return Err(HullSizeErrorKind::NegativeSize);
    }
    Ok(())
}

/// Push a walker's feet out of an upright box in a hull's own frame: `half[0]` is the half width
/// across, `half[1]` the half length nose to tail, `+Z` local forward ([`world_to_local`]). A capsule
/// of `radius` that overlaps the box stops [`PILOT_SKIN_M`] past `radius` off the nearest face or
/// corner; feet inside the box leave through the nearest face (`+X` or `+Z` on a centre line). Feet
/// already clear come back unchanged. For a hull much longer than wide, a disc around it would hold
/// the walker far out past its flanks; the box keeps the stand-off at the hull's real sides.
///
/// The stand-off is the whole of the radius plus [`PILOT_SKIN_M`], however close the feet are to
/// the box: the offset from the box's closest point is the push direction at its full length,
/// never scaled down by a small distance. An offset too small to measure (its squared length
/// underflows to 0) leaves through the nearest face, as feet inside the box do.
///
/// If the squared offset is nonzero and subnormal, it is measured after scaling by its largest
/// absolute component (ADR-14466). In `f32`, compute `s = (dx * dx) + (dz * dz)`, rounding each
/// product before the sum. For `0 < s < f32::MIN_POSITIVE`, first refuse if
/// `(radius + PILOT_SKIN_M) / sqrt(s)` is non-finite; otherwise compute `m = max(abs(dx), abs(dz))`,
/// followed by
/// `ux = dx / m`, `uz = dz / m`, and `q = sqrt((ux * ux) + (uz * uz))`. Compare `m * q`
/// with `radius`; a capsule already clear returns unchanged. Otherwise compute
/// `scale = (radius + PILOT_SKIN_M) / q`, then add `ux * scale` and `uz * scale` separately to
/// the closest point's components. Each arithmetic operation rounds to `f32`; the deterministic
/// square root is [`regia_detsim::math::sqrt`]. Normal squared offsets keep the direct division.
///
/// Contract (ADR-14351): every argument finite, `half` non-negative, `radius` finite and positive
/// ([`validate_hull_box`]). Anything else refuses the push, and so does a push whose arithmetic
/// leaves the `f32` range: the feet come back as they are, a non-finite component of the feet
/// replaced by the hull centre's, and by `0.0` when that is not finite either. The result is always
/// finite.
pub fn push_out_of_hull_box(
    feet_xz: [f32; 2],
    center: [f32; 3],
    yaw: f32,
    half: [f32; 2],
    radius: f32,
) -> [f32; 2] {
    push_out_of_hull_box_with_skin(feet_xz, center, yaw, half, radius, PILOT_SKIN_M)
}

/// Parameterized [`push_out_of_hull_box`] with caller-supplied `skin_m` (must be finite and
/// non-negative; otherwise refuses the push under the same contract as [`push_out_of_hull_box`]).
pub fn push_out_of_hull_box_with_skin(
    feet_xz: [f32; 2],
    center: [f32; 3],
    yaw: f32,
    half: [f32; 2],
    radius: f32,
    skin_m: f32,
) -> [f32; 2] {
    let refused = || {
        let or = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        [
            or(feet_xz[0], or(center[0], 0.0)),
            or(feet_xz[1], or(center[2], 0.0)),
        ]
    };
    if !feet_xz[0].is_finite()
        || !feet_xz[1].is_finite()
        || !skin_m.is_finite()
        || skin_m < 0.0
        || validate_hull_box(center, yaw, half, radius).is_err()
    {
        return refused();
    }
    let local = world_to_local(feet_xz[0], feet_xz[1], center, yaw);
    let clamped = [
        det_clamp(local[0], -half[0], half[0]),
        det_clamp(local[1], -half[1], half[1]),
    ];
    let (dx, dz) = (local[0] - clamped[0], local[1] - clamped[1]);
    let reach = radius + skin_m;
    let dist_squared = dx * dx + dz * dz;
    let dist = math::sqrt(dist_squared);
    let out = if dist > 0.0 {
        if dist_squared < f32::MIN_POSITIVE {
            // Preserve the refusal when direct normalization leaves the f32 range.
            if !(reach / dist).is_finite() {
                return feet_xz;
            }
            // Scaling the largest component to one avoids a rounded subnormal squared length.
            let max_offset = det_max(dx.abs(), dz.abs());
            let unit_dx = dx / max_offset;
            let unit_dz = dz / max_offset;
            let unit_dist = math::sqrt(unit_dx * unit_dx + unit_dz * unit_dz);
            if max_offset * unit_dist >= radius {
                return feet_xz;
            }
            let scale = reach / unit_dist;
            [clamped[0] + unit_dx * scale, clamped[1] + unit_dz * scale]
        } else {
            if dist >= radius {
                return feet_xz;
            }
            // The offset is the push direction, taken to the whole stand-off.
            let scale = reach / dist;
            [clamped[0] + dx * scale, clamped[1] + dz * scale]
        }
    } else {
        // Feet inside the box, or an offset whose squared length underflowed to 0: out through
        // the nearest face.
        let to_x = half[0] - local[0].abs();
        let to_z = half[1] - local[1].abs();
        if to_x <= to_z {
            [
                (half[0] + reach).copysign(if local[0] == 0.0 { 1.0 } else { local[0] }),
                local[1],
            ]
        } else {
            [
                local[0],
                (half[1] + reach).copysign(if local[1] == 0.0 { 1.0 } else { local[1] }),
            ]
        }
    };
    let world = local_to_world(out[0], out[1], center, yaw);
    if world[0].is_finite() && world[1].is_finite() {
        world
    } else {
        feet_xz
    }
}

/// Personnel door in building-local metres: the host's door socket for the art (`socket`), or the
/// fallback notch on `-Z` at the building's rim ([`OnFootParams::building_radius_m`]) when the art
/// has none. The host keeps its socket table (spec 121 § 4.2 seam).
pub fn door_local(socket: Option<[f32; 2]>, params: &OnFootParams) -> [f32; 2] {
    let (x, z) = match socket {
        Some([x, z]) => (x, z),
        None => (0.0, -params.building_radius_m),
    };
    [x, z]
}

/// Push a walker out of a building's wall ring. The opening is the door.
/// A walker already in the interior is left there. Deep outside is left there.
pub fn push_out_of_wall_ring(
    params: &OnFootParams,
    feet_xz: [f32; 2],
    center_xz: [f32; 2],
    yaw: f32,
    door: [f32; 2],
    wall: f32,
    radius: f32,
) -> [f32; 2] {
    push_out_of_wall_ring_with(
        params.door_width_m,
        PILOT_SKIN_M,
        feet_xz,
        center_xz,
        yaw,
        door,
        wall,
        radius,
    )
}

/// Parameterized [`push_out_of_wall_ring`] with caller-supplied `door_width_m` and `skin_m`.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit geometric parameters keep the wall-ring push stateless"
)]
pub fn push_out_of_wall_ring_with(
    door_width_m: f32,
    skin_m: f32,
    feet_xz: [f32; 2],
    center_xz: [f32; 2],
    yaw: f32,
    door: [f32; 2],
    wall: f32,
    radius: f32,
) -> [f32; 2] {
    let dx = feet_xz[0] - center_xz[0];
    let dz = feet_xz[1] - center_xz[1];
    let s = math::sin(yaw);
    let c = math::cos(yaw);
    let mut local_x = dx * c - dz * s;
    let mut local_z = dx * s + dz * c;
    let dist = math::sqrt(local_x * local_x + local_z * local_z);
    let door_r = det_max(math::sqrt(door[0] * door[0] + door[1] * door[1]), 0.5);
    let outer = door_r + wall * 0.5;
    let inner = det_max(door_r - wall * 0.5, 0.0);
    let blocked_inner = det_max(inner - radius, 0.0);
    let blocked_outer = outer + radius + skin_m;
    if dist >= blocked_outer || dist <= blocked_inner {
        return feet_xz;
    }
    let door_len = det_max(math::sqrt(door[0] * door[0] + door[1] * door[1]), 0.001);
    let dir_x = door[0] / door_len;
    let dir_z = door[1] / door_len;
    let along = local_x * dir_x + local_z * dir_z;
    let across = (local_x * dir_z - local_z * dir_x).abs();
    let half = door_width_m * 0.5 + radius;
    if across <= half && along >= inner - 1.5 && along <= outer + 2.0 {
        return feet_xz;
    }
    let target = if dist - blocked_inner <= blocked_outer - dist {
        blocked_inner
    } else {
        blocked_outer
    };
    if dist < 1e-4 {
        local_x = target;
        local_z = 0.0;
    } else {
        let scale = target / dist;
        local_x *= scale;
        local_z *= scale;
    }
    [
        center_xz[0] + local_x * c + local_z * s,
        center_xz[1] - local_x * s + local_z * c,
    ]
}

fn box_blocks_with(height_m: f32, step_up_m: f32, box_: &Blocker, feet_y: f32) -> bool {
    if box_.force_block {
        return box_.max[1] > feet_y - 0.05 && box_.min[1] < feet_y + height_m;
    }
    box_.max[1] > feet_y + step_up_m && box_.min[1] < feet_y + height_m
}

#[expect(
    clippy::too_many_arguments,
    reason = "explicit geometric parameters avoid hidden defaults"
)]
fn box_hits_with(
    height_m: f32,
    skin_m: f32,
    step_up_m: f32,
    x: f32,
    z: f32,
    feet_y: f32,
    boxes: &[Blocker],
    radius: f32,
) -> bool {
    let grow = radius + skin_m;
    boxes.iter().any(|box_| {
        box_blocks_with(height_m, step_up_m, box_, feet_y)
            && x >= box_.min[0] - grow
            && x <= box_.max[0] + grow
            && z >= box_.min[2] - grow
            && z <= box_.max[2] + grow
    })
}

/// Move from `from` toward `to`, stopping at the first wall or box.
/// A step that would land past a thin piece stays on the near side.
#[expect(
    clippy::too_many_arguments,
    reason = "the source's signature plus the OnFootParams seam (Stage A, ADR-8012 A-1)"
)]
pub fn slide_move(
    params: &OnFootParams,
    grid: &PilotGrid,
    boxes: &[Blocker],
    from_x: f32,
    from_z: f32,
    to_x: f32,
    to_z: f32,
    feet_y: f32,
    radius: f32,
) -> [f32; 2] {
    slide_move_with(
        params.height_m,
        CELL_M,
        PILOT_SKIN_M,
        PILOT_STEP_M,
        grid,
        boxes,
        from_x,
        from_z,
        to_x,
        to_z,
        feet_y,
        radius,
    )
}

/// Parameterized [`slide_move`] using explicit `height_m`, `cell_m`, `skin_m` and `step_up_m`.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit geometric parameters avoid hidden defaults"
)]
pub fn slide_move_with(
    height_m: f32,
    cell_m: f32,
    skin_m: f32,
    step_up_m: f32,
    grid: &PilotGrid,
    boxes: &[Blocker],
    from_x: f32,
    from_z: f32,
    to_x: f32,
    to_z: f32,
    feet_y: f32,
    radius: f32,
) -> [f32; 2] {
    let mut scratch = Vec::new();
    slide_move_with_scratch(
        height_m,
        cell_m,
        skin_m,
        step_up_m,
        grid,
        boxes,
        from_x,
        from_z,
        to_x,
        to_z,
        feet_y,
        radius,
        &mut scratch,
    )
}

/// Allocation-free [`slide_move_with`] using caller-provided `scratch`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper sharing the exact parameters of slide_move_with"
)]
pub(crate) fn slide_move_with_scratch(
    height_m: f32,
    cell_m: f32,
    skin_m: f32,
    step_up_m: f32,
    grid: &PilotGrid,
    boxes: &[Blocker],
    from_x: f32,
    from_z: f32,
    to_x: f32,
    to_z: f32,
    feet_y: f32,
    radius: f32,
    scratch: &mut Vec<(i32, i32)>,
) -> [f32; 2] {
    let blocked = |x: f32, z: f32| {
        grid.has_blocking_with(height_m, cell_m, step_up_m, x, z, radius + skin_m, feet_y)
            || box_hits_with(height_m, skin_m, step_up_m, x, z, feet_y, boxes, radius)
    };
    let dx = to_x - from_x;
    let dz = to_z - from_z;
    let len = math::sqrt(dx * dx + dz * dz);
    // The end of a long step can sit past a short piece. Sample the segment.
    // (Two lines: the integer `max` on its own line so the det-scan float hint does not read it as `f32::max`.)
    let steps = (len / 0.2).ceil();
    if steps > MAX_SEGMENT_SAMPLES {
        return [from_x, from_z];
    }
    let steps = steps as i32;
    let steps = steps.max(1);
    let (mut x, mut z) = if len < 1e-5 {
        (to_x, to_z)
    } else {
        let mut blocked_from = None;
        for step in 1..=steps {
            let t = step as f32 / steps as f32;
            if blocked(from_x + dx * t, from_z + dz * t) {
                blocked_from = Some((step - 1) as f32 / steps as f32);
                break;
            }
        }
        if let Some(prev) = blocked_from {
            let mut lo = prev;
            let mut hi = det_min(prev + 1.0 / steps as f32, 1.0);
            for _ in 0..8 {
                let mid = (lo + hi) * 0.5;
                if blocked(from_x + dx * mid, from_z + dz * mid) {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            (from_x + dx * lo, from_z + dz * lo)
        } else {
            (to_x, to_z)
        }
    };
    // Still overlapping at the start of the move (spawned inside a piece):
    // push out. The sweep above cannot, because every sample is blocked.
    if blocked(x, z) {
        let slid =
            grid.slide_with_scratch(height_m, cell_m, skin_m, step_up_m, x, z, feet_y, radius, scratch);
        x = slid[0];
        z = slid[1];
        let grow = radius + skin_m;
        for _ in 0..4 {
            let mut moved = false;
            for box_ in boxes {
                if !box_blocks_with(height_m, step_up_m, box_, feet_y) {
                    continue;
                }
                let (nx, nz, hit) = push_circle_out(
                    x,
                    z,
                    box_.min[0] - grow,
                    box_.max[0] + grow,
                    box_.min[2] - grow,
                    box_.max[2] + grow,
                    1e-3,
                );
                if hit {
                    x = nx;
                    z = nz;
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
    }
    [x, z]
}

pub(crate) fn box_support_with(
    boxes: &[Blocker],
    step_up_m: f32,
    x: f32,
    z: f32,
    prev_y: f32,
    radius: f32,
) -> Option<f32> {
    let mut best: Option<f32> = None;
    let grow = radius;
    for box_ in boxes {
        if box_.force_block {
            continue;
        }
        if x < box_.min[0] - grow
            || x > box_.max[0] + grow
            || z < box_.min[2] - grow
            || z > box_.max[2] + grow
        {
            continue;
        }
        consider_support_with(&mut best, box_.max[1], prev_y, step_up_m);
    }
    best
}

/// Feet after one move. `floor(x, z)` is the heightfield or tunnel floor.
/// `stick` is false while the body is airborne, so a jump is not glued down.
pub fn resolve_feet(
    params: &OnFootParams,
    feet: [f32; 3],
    delta_xz: [f32; 2],
    floor: impl Fn(f32, f32) -> f32,
    grid: &PilotGrid,
    boxes: &[Blocker],
    stick: bool,
) -> [f32; 3] {
    resolve_feet_with(
        params.height_m,
        CELL_M,
        PILOT_SKIN_M,
        PILOT_STEP_M,
        PILOT_STEP_DOWN_M,
        params.capsule_radius_m,
        feet,
        delta_xz,
        floor,
        grid,
        boxes,
        stick,
    )
}

/// Parameterized [`resolve_feet`] using explicit `height_m`, `cell_m`, `skin_m`, `step_up_m`,
/// `step_down_m` and `radius`.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit geometric parameters avoid hidden defaults"
)]
pub fn resolve_feet_with(
    height_m: f32,
    cell_m: f32,
    skin_m: f32,
    step_up_m: f32,
    step_down_m: f32,
    radius: f32,
    feet: [f32; 3],
    delta_xz: [f32; 2],
    floor: impl Fn(f32, f32) -> f32,
    grid: &PilotGrid,
    boxes: &[Blocker],
    stick: bool,
) -> [f32; 3] {
    let prev_y = feet[1];
    let slid = slide_move_with(
        height_m,
        cell_m,
        skin_m,
        step_up_m,
        grid,
        boxes,
        feet[0],
        feet[2],
        feet[0] + delta_xz[0],
        feet[2] + delta_xz[1],
        prev_y,
        radius,
    );
    let x = slid[0];
    let z = slid[1];
    let ground = floor(x, z);
    if !stick {
        return [x, prev_y, z];
    }
    let y = resolve_feet_vertical_with(
        cell_m,
        step_up_m,
        step_down_m,
        radius,
        x,
        z,
        prev_y,
        ground,
        grid,
        boxes,
    );
    [x, y, z]
}

/// Vertical floor-stick portion of [`resolve_feet_with`] after horizontal sliding to `(x, z)`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper sharing the exact parameters of resolve_feet_with"
)]
pub(crate) fn resolve_feet_vertical_with(
    cell_m: f32,
    step_up_m: f32,
    step_down_m: f32,
    radius: f32,
    x: f32,
    z: f32,
    prev_y: f32,
    ground: f32,
    grid: &PilotGrid,
    boxes: &[Blocker],
) -> f32 {
    let mut support = ground;
    if let Some(top) = grid.support_with(cell_m, step_up_m, x, z, prev_y, radius)
        && top >= support - step_down_m
    {
        support = det_max(support, top);
    }
    if let Some(top) = box_support_with(boxes, step_up_m, x, z, prev_y, radius) {
        support = det_max(support, top);
    }
    // Do not drop the body through a surface it was standing on or above.
    if support < prev_y - step_down_m {
        // Still accept the heightfield when it is the thing under them and they have not crossed a
        // higher deck. `support` was already maxed with decks in reach; a big drop means there is no
        // deck, so fall only as far as the step. The host's hover spring owns the rest of a fall.
        support = prev_y;
    }
    if support > prev_y + step_up_m {
        support = prev_y;
    }
    // A floor the capsule has entered from above: stand on it.
    if ground > prev_y && ground <= prev_y + step_up_m {
        support = det_max(support, ground);
    }
    if (prev_y - support).abs() <= det_max(step_up_m, step_down_m) || support >= prev_y {
        support
    } else {
        prev_y
    }
}

/// [`FloorQuery`] combining a base ground floor (`base_override` or [`CompatFloorQuery`]) with
/// on-foot set-piece grids, skylight rubble prop, building grids, and loose/fixed support boxes
/// ([`OnFootSolids`]).
///
/// Evaluates the exact same support order as [`pilot_floor_y`] so Stage A on-foot goldens stay
/// bit-identical while answering through the unified `regia_phys_core` [`FloorQuery`] contract.
pub struct OnFootFloorQuery<'a> {
    /// On-foot solids (set-piece grid, buildings, loose and fixed boxes).
    pub solids: &'a dyn OnFootSolids,
    /// Optional terrain heightfield sampler (used for skylight rubble prop and raw ground).
    pub terrain: Option<&'a TerrainSampler>,
    /// Optional armed tunnel collision mesh (used when `base_override` is `None`).
    pub mesh: Option<&'a TunnelCollisionMesh>,
    /// Caller-supplied on-foot capsule parameters.
    pub params: &'a OnFootParams,
    /// Optional precomputed base floor elevation (when the caller already sampled base ground).
    pub base_override: Option<f32>,
}

impl<'a> OnFootFloorQuery<'a> {
    /// Construct an on-foot [`FloorQuery`] backed by `terrain`, optional `mesh`, `solids`, and
    /// `params`.
    #[inline]
    #[must_use]
    pub fn new(
        solids: &'a dyn OnFootSolids,
        terrain: Option<&'a TerrainSampler>,
        mesh: Option<&'a TunnelCollisionMesh>,
        params: &'a OnFootParams,
    ) -> Self {
        Self {
            solids,
            terrain,
            mesh,
            params,
            base_override: None,
        }
    }

    /// Construct an on-foot [`FloorQuery`] over an explicit precomputed `base` floor height.
    #[inline]
    #[must_use]
    pub fn with_base(
        solids: &'a dyn OnFootSolids,
        terrain: Option<&'a TerrainSampler>,
        params: &'a OnFootParams,
        base: f32,
    ) -> Self {
        Self {
            solids,
            terrain,
            mesh: None,
            params,
            base_override: Some(base),
        }
    }

    #[inline]
    fn compat(&self) -> CompatFloorQuery<'a> {
        CompatFloorQuery::new(self.terrain, self.mesh)
    }

    fn eval_with_base(&self, x: f32, z: f32, feet_y: f32, base: PhysFloorSample) -> PhysFloorSample {
        let radius = self.params.capsule_radius_m;
        let grids = self.solids.pilot_solids();
        let mut support = grids.world_floor_y(self.params, x, z, feet_y, base.y);
        let accept = |support: &mut f32, top: f32| accept_support(support, top, feet_y);
        // The drawn rubble under a skylight is a prop for a walker (not part of hull support).
        support = floor_with_skylight_prop(self.terrain, x, z, feet_y, support);
        self.solids.for_each_building(&mut |key, center, yaw| {
            let Some(grid) = grids.buildings.get(key) else {
                return;
            };
            let local = world_to_local(x, z, center, yaw);
            if let Some(top) = grid.support(local[0], local[1], feet_y - center[1], radius) {
                accept(&mut support, top + center[1]);
            }
        });
        self.solids.for_each_loose_blocker(&mut |box_| {
            if box_.force_block {
                return;
            }
            if x < box_.min[0] - radius
                || x > box_.max[0] + radius
                || z < box_.min[2] - radius
                || z > box_.max[2] + radius
            {
                return;
            }
            accept(&mut support, box_.max[1]);
        });
        self.solids.for_each_fixed_blocker(&mut |box_| {
            if x < box_.min[0] - radius
                || x > box_.max[0] + radius
                || z < box_.min[2] - radius
                || z > box_.max[2] + radius
            {
                return;
            }
            accept(&mut support, box_.max[1]);
        });
        if support.to_bits() != base.y.to_bits() {
            PhysFloorSample {
                y: support,
                normal: [0.0, 1.0, 0.0],
                kind: FloorKind::Support,
                layer: base.layer,
                hit_id: FloorHitId::Support(0),
                rule: FloorRule::SupportShape,
            }
        } else {
            base
        }
    }
}

impl FloorQuery for OnFootFloorQuery<'_> {
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<PhysFloorSample> {
        let base = match self.base_override {
            Some(base_y) => PhysFloorSample {
                y: base_y,
                normal: [0.0, 1.0, 0.0],
                kind: FloorKind::Terrain,
                layer: 0,
                hit_id: FloorHitId::Terrain,
                rule: FloorRule::TerrainInReach,
            },
            None => self.compat().floor_under(xz, y + BODY_REACH_M)?,
        };
        Some(self.eval_with_base(xz[0], xz[1], y, base))
    }

    fn raw_ground(&self, xz: [f32; 2]) -> Option<PhysFloorSample> {
        match self.base_override {
            Some(base_y) if self.terrain.is_none() => Some(PhysFloorSample {
                y: base_y,
                normal: [0.0, 1.0, 0.0],
                kind: FloorKind::Terrain,
                layer: 0,
                hit_id: FloorHitId::Terrain,
                rule: FloorRule::RawGrid,
            }),
            _ => self.compat().raw_ground(xz),
        }
    }

    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<PhysFloorSample> {
        let base = self.compat().nearest_floor(xz, y)?;
        let onfoot = self.floor_under(xz, y)?;
        if (onfoot.y - y).abs() < (base.y - y).abs() {
            Some(PhysFloorSample {
                rule: FloorRule::NearestBand,
                ..onfoot
            })
        } else {
            Some(base)
        }
    }

    fn rest_floor(&self, xz: [f32; 2], y: f32, hull_clearance: f32) -> Option<PhysFloorSample> {
        self.compat().rest_floor(xz, y, hull_clearance)
    }

    fn ceiling_over(&self, xz: [f32; 2], y: f32) -> Option<f32> {
        self.compat().ceiling_over(xz, y)
    }

    fn layer_of_point(&self, pos: [f32; 3]) -> u32 {
        self.compat().layer_of_point(pos)
    }
}

/// [`FloorQuery`] adapter for queries that expect the walker's waist height rather than its feet.
///
/// [`FloorQuery::floor_under`] (and so [`FloorQuery::floor_with_rule`] under
/// [`GroundRule::Layered`]) asks `inner` at `y + BODY_REACH_M`; every other method forwards its
/// arguments unchanged. Wrap a waist-convention query such as [`CompatFloorQuery`] in this before
/// handing it to [`resolve_feet_on_floor`], which always passes the feet height. Feet-convention
/// queries such as [`OnFootFloorQuery`] apply their own reach offset and must not be wrapped.
#[derive(Clone, Copy)]
pub struct WaistReachFloorQuery<'a>(pub &'a dyn FloorQuery);

impl FloorQuery for WaistReachFloorQuery<'_> {
    #[inline]
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<PhysFloorSample> {
        self.0.floor_under(xz, y + BODY_REACH_M)
    }

    #[inline]
    fn raw_ground(&self, xz: [f32; 2]) -> Option<PhysFloorSample> {
        self.0.raw_ground(xz)
    }

    #[inline]
    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<PhysFloorSample> {
        self.0.nearest_floor(xz, y)
    }

    #[inline]
    fn rest_floor(&self, xz: [f32; 2], y: f32, hull_clearance: f32) -> Option<PhysFloorSample> {
        self.0.rest_floor(xz, y, hull_clearance)
    }

    #[inline]
    fn ceiling_over(&self, xz: [f32; 2], y: f32) -> Option<f32> {
        self.0.ceiling_over(xz, y)
    }

    #[inline]
    fn layer_of_point(&self, pos: [f32; 3]) -> u32 {
        self.0.layer_of_point(pos)
    }
}

/// [`resolve_feet`] driven directly by any unified [`FloorQuery`] and [`GroundRule`].
///
/// The query is asked at the feet height `feet[1]` from before the move, the same height
/// [`resolve_feet`] uses for its own step and drop limits, so a support's eligibility band is
/// identical on both paths. A query whose convention is the waist height goes through
/// [`WaistReachFloorQuery`]. A `None` answer holds the feet at their previous height.
pub fn resolve_feet_on_floor(
    params: &OnFootParams,
    feet: [f32; 3],
    delta_xz: [f32; 2],
    floor: (&dyn FloorQuery, GroundRule),
    grid: &PilotGrid,
    boxes: &[Blocker],
    stick: bool,
) -> [f32; 3] {
    let prev_y = feet[1];
    let (query, rule) = floor;
    resolve_feet(
        params,
        feet,
        delta_xz,
        |x, z| {
            query
                .floor_with_rule([x, z], prev_y, rule)
                .map_or(prev_y, |s| s.y)
        },
        grid,
        boxes,
        stick,
    )
}

/// Floor a walker should stand on: the heightfield (`base`), or a set-piece deck, the skylight
/// rubble prop ([`floor_with_skylight_prop`]), a building floor, or a loose or fixed box top within
/// one step of `feet_y`. Routed through [`OnFootFloorQuery`] ([`FloorQuery::floor_under`]) with
/// every bit unchanged.
pub fn pilot_floor_y(
    solids: &dyn OnFootSolids,
    terrain: Option<&TerrainSampler>,
    params: &OnFootParams,
    x: f32,
    z: f32,
    feet_y: f32,
    base: f32,
) -> f32 {
    OnFootFloorQuery::with_base(solids, terrain, params, base)
        .floor_under([x, z], feet_y)
        .map_or(base, |s| s.y)
}
