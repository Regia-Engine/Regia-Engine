// SPDX-License-Identifier: MPL-2.0
//! Prototype of the support-page layout (spec 121 § 5.8, ADR-10127): "support pages".
//!
//! [`WorldGeom::support`](crate::WorldGeom::support) answers from the cooked millimetre triangles:
//! on every call it converts each candidate to metres, rebuilds its canonical edges, its plane and
//! the reported normal, and reads the ground through per-tile tables that send a whole tile to
//! the general lookup when one vertex in it is pinned. The answer is right, and its cost is the
//! instructions of that rebuilding, not memory traffic (the measurements are in ADR-10127).
//!
//! This module holds the same data in the form the query reads:
//!
//! - **A column mirror** in two tables, holding what `query_column`'s per-hit evaluation derives
//!   from the cooked triangle and not from the query point. A *footprint* per distinct XZ
//!   triangle: the XZ box, the three canonical edges in structure-of-arrays form, which edges
//!   the triangle owns, and for each edge it does not own, the footprint that does. A *member*
//!   per floor and roof that can cross a column: the plane and the reported hit (unit normal,
//!   reference, section, material). Stacked decks and a floor with its roof stand over the same
//!   XZ triangle, so one edge evaluation answers for the whole stack (ADR-10159).
//! - **A fine directory** over the footprints: a dense grid of cells of a few metres, each
//!   listing the footprints that can hold a point of it, and the cell's ground band: two heights
//!   the ground of the cell lies between, so a call under the one or standing on a layer floor
//!   over the other does not read the ground.
//! - **Ground pages**: one record per ground tile (the row length of its count block, its level,
//!   its cut bitmap) and, for the tiles that hold a ring pin or a hanging vertex, one bit per cell
//!   that says whether one of the cell's four corners is such a vertex. A cell without one reads
//!   its four counts directly, wherever the tile's pins are.
//!
//! Every stored value is produced by the expression the per-call form evaluates, so
//! [`SupportPages::support`] returns the bits of `WorldGeom::support`; the tests compare the two.
//! Whatever is outside the common case goes to `WorldGeom::support` itself ([`Miss`]): an active
//! blocker plug, a column with more crossings than the fixed buffers hold, a non-finite input,
//! an empty column. A state with D1 edits reads its ground through the general lookup and its
//! layers from the mirror.
//!
//! The pages are built at load here. In cooked format version 3 (ADR-10407) they are part of the
//! cooked sim-ground section, so the load reads them.

use crate::cooked::{TriKind, WorldGeomCooked};
use crate::edit::GeomState;
use crate::ground::{GroundLattice, GroundTri, cut_bit_index, vertex_m};
use crate::pages::{self, PackedPages, ResFoot, ResMember, unpack_pack};
use crate::query::{SectionId, Span, Support, SurfaceHit, SurfaceKind};
use crate::query_column::on_segment;
use crate::query_index::{Plane, cross_n, plane_valid, unit_up};
use crate::units::mm_to_m;
use crate::{TriRef, WorldGeom};
use regia_detsim::float::{det_max, det_min};

/// No index (a tile without a cut bitmap or without pinned cells; an edge nobody else owns).
const NONE: u32 = u32::MAX;
/// More than one other triangle owns the edge (stacked decks sharing an XZ edge): the hits are
/// scanned.
const MANY: u32 = u32::MAX - 1;
/// The ground in a column's floor list.
const GROUND: u32 = u32::MAX;
/// How far outside its tiles' vertex heights a height must be for the ground to be taken as above
/// it (or under it) without being read, metres.
///
/// The ground at a point is the plane height of one lattice triangle of the point's tile: a value
/// between that triangle's three vertex heights, up to the rounding of `Plane::height` (a few
/// units in the last place of heights of at most some kilometres: under a centimetre). The height
/// pyramid's first level holds, per ground tile, a range that covers every vertex height the tile
/// can read (its counts, its borders, its pins and hanging vertices). A height more than this
/// constant under that range's low end is therefore under the ground of every point of the tile,
/// and one more than this constant over its high end is over it. Each directory cell keeps that
/// band for the tiles it reaches (`SupportPages::bands`). `Column::select` then needs the
/// ground's own height only if the ground can be the nearest floor under the query height or
/// the nearest above it, which [`SupportPages::support`] checks before it skips the read.
#[cfg(test)]
const GROUND_ABOVE_M: f32 = 0.25;
/// A directory entry's flag: the triangle covers the whole cell.
const COVERS: u32 = 1 << 31;
/// Footprints one directory cell may list for a call to answer from the pages (one bit each in
/// the call's masks); a column in a fuller cell runs the general query.
const ENTRIES: usize = 64;
/// [`SupportPages::path`]: the call read the ground.
pub const PATH_GROUND: u8 = 1;
/// [`SupportPages::path`]: the point is on an edge of a triangle that holds it and does not own
/// that edge (a seam or a vertex of the mesh).
pub const PATH_SEAM: u8 = 2;
/// [`SupportPages::path`]: two floors of the column are within `same_height_m` (the cluster rule
/// ran).
pub const PATH_CLUSTER: u8 = 4;
/// [`SupportPages::path`]: more than one footprint holds the point.
pub const PATH_SEVERAL: u8 = 8;
/// The kinds of a footprint's triangles: a floor (supporting or not), a roof.
const FLOOR_KIND: u8 = 1;
const LID_KIND: u8 = 2;
/// Floors (the ground among them) and lids one call holds; a column with more runs the general
/// query.
const SPANS: usize = 8;

/// One distinct XZ triangle of the mirror, with everything a column needs that depends only on
/// that triangle: its canonical edges, its box, who else owns each edge, and where its stack of
/// members starts. Every floor and roof standing over the same XZ triangle shares one footprint.
#[derive(Clone, Copy, Debug)]
struct Foot {
    /// Per edge: the canonical lower end and the vector to the other end, negated for an edge the
    /// footprint owns (see [`Foot::eval`]). Structure of arrays, padded to four lanes (the
    /// fourth is zero): the form a four-lane evaluation of the three edge functions reads.
    lo_x: [f32; 4],
    lo_z: [f32; 4],
    dx: [f32; 4],
    dz: [f32; 4],
    /// The closed XZ box, `[min x, max x, min z, max z]`, metres.
    bounds: [f32; 4],
    /// Per edge this footprint does not own: the footprint that owns an edge of the same bits,
    /// [`NONE`] or [`MANY`].
    rival: [u32; 3],
    /// Per edge: a number shared by every edge of the mirror with the same bits (`lo`, `delta`):
    /// two edges `NearTri::claims` would call equal have equal numbers.
    edge: [u32; 3],
    /// The first of this footprint's members in `SupportPages::members`, and how many.
    first: u32,
    count: u16,
    /// Bit `i`: edge `i` walks its segment in the owning direction.
    owner: u8,
    /// [`FLOOR_KIND`] when a floor stands over this footprint (one that supports or one flagged
    /// `TRI_FLAG_NO_SUPPORT`, which can still own an edge); [`LID_KIND`] when a roof does.
    kinds: u8,
}

/// One floor or roof that can cross a column: its plane and the hit it reports. The members of a
/// footprint are stored together, in `TriRef` order.
#[derive(Clone, Copy, Debug)]
struct Member {
    /// The unnormalized plane normal and the anchor vertex.
    n: [f32; 3],
    anchor: [f32; 3],
    /// The hit this triangle reports, with `y` zero.
    hit: SurfaceHit,
    /// The rank of the triangle's canonical millimetre key among the mirror's keys: two keys
    /// compare as their ranks do (equal keys, equal ranks).
    rank: u32,
    /// The triangle's place in `TriRef` order among the mirror's triangles.
    pos: u32,
    /// [`FLOOR_KIND`] or [`LID_KIND`].
    kind: u8,
}

/// `ColumnBox::holds`: the closed box `[min x, max x, min z, max z]` holds the point.
#[inline(always)]
fn holds(bounds: &[f32; 4], x: f32, z: f32) -> bool {
    (x >= bounds[0]) & (x <= bounds[1]) & (z >= bounds[2]) & (z <= bounds[3])
}

impl Foot {
    /// The point-dependent half of `NearTri::at`: whether the triangle holds the point
    /// (`closed`), and the edges the point is on that the triangle does not own.
    ///
    /// `dx` and `dz` hold each edge's vector with the sign that makes the edge function positive
    /// on the triangle's side (an owned edge's vector is negated, which negates its edge function
    /// exactly). So the three functions are tested the same way: a point with all three
    /// positive is inside, and one with a negative (or NaN) function is outside. A zero function
    /// on an owned edge is inside (`e <= 0`); on any other edge `NearTri::at`'s segment test
    /// decides, with that edge's own vector (the stored one: it was not negated).
    ///
    /// Every value read here is the same for all triangles over one XZ triangle (the canonical
    /// edges and the owner bits are functions of the three XZ vertices alone), so one evaluation
    /// stands for the whole stack.
    #[inline(always)]
    fn eval(&self, x: f32, z: f32) -> (bool, u32) {
        let (positive, zero) = self.signs(x, z);
        if positive == 7 {
            return (true, 0);
        }
        // A lane that is neither positive nor zero is negative or NaN: outside.
        if positive | zero != 7 {
            return (false, 0);
        }
        let on = zero & !u32::from(self.owner);
        let mut rest = on;
        while rest != 0 {
            let i = (rest.trailing_zeros() & 3) as usize;
            rest &= rest - 1;
            let (dx, dz) = (self.dx[i], self.dz[i]);
            if !on_segment(
                dx * dx + dz * dz,
                (x - self.lo_x[i]) * dx + (z - self.lo_z[i]) * dz,
            ) {
                return (false, 0);
            }
        }
        (true, on)
    }

    /// The signs of the three edge functions at the point, as two masks: bit `i` of the first
    /// when edge function `i` is positive, bit `i` of the second when it is zero (a lane with
    /// neither bit is negative or NaN).
    ///
    /// The edge function of lane `i` is `dx[i] * (z - lo_z[i]) - dz[i] * (x - lo_x[i])`. One lane at
    /// a time here. The same masks from the four lanes of one SSE2 or NEON expression were built and
    /// measured (ADR-10159 item 4: 37 to 55 fewer instructions a call) and are not in the tree: they
    /// need an `unsafe` call and determinism-scan waivers.
    #[inline(always)]
    fn signs(&self, x: f32, z: f32) -> (u32, u32) {
        let (mut positive, mut zero) = (0u32, 0u32);
        for i in 0..3 {
            let s = self.dx[i] * (z - self.lo_z[i]) - self.dz[i] * (x - self.lo_x[i]);
            positive |= u32::from(s > 0.0) << i;
            zero |= u32::from(s == 0.0) << i;
        }
        (positive, zero)
    }

    /// Whether the footprint holds the point as the column query decides it (its edges and its
    /// box), and the edges the point is on that it does not own.
    #[inline(always)]
    fn holding(&self, x: f32, z: f32) -> (bool, u32) {
        let (closed, on) = self.eval(x, z);
        (closed && holds(&self.bounds, x, z), on)
    }
}

impl Member {
    /// `Plane::height` at the point.
    #[inline(always)]
    fn height(&self, x: f32, z: f32) -> f32 {
        let a = self.anchor;
        a[1] - (self.n[0] * (x - a[0]) + self.n[2] * (z - a[2])) / self.n[1]
    }
}

/// One ground tile as the ground read needs it.
#[derive(Clone, Copy, Debug)]
struct GroundTile {
    /// Counts per row of the tile's block; 0 when the block has neither known layout.
    cols: u32,
    /// The tile's cut bitmap in `WorldGeomCooked::cut_bitmaps`, or [`NONE`].
    cut: u32,
    /// The bit of the tile's first cell in [`GroundPages::pinned`], or [`NONE`] for a tile with
    /// no pinned cell.
    pinned: u32,
    /// log2 of the tile's vertex step.
    level: u8,
}

/// The ground tables (see the module docs).
#[derive(Clone, Debug)]
struct GroundPages {
    cells: u32,
    tile_shift: u32,
    per_side: u32,
    /// About `1 / pitch`: a starting guess for the cell search, never an answer.
    inv_pitch: f32,
    offset_m: f32,
    step_m: f32,
    /// `vertex_m(lattice, i)` for every lattice index.
    axis: Vec<f32>,
    tiles: Vec<GroundTile>,
    /// One bit per cell of every tile with a pin or a hanging vertex: a corner of the cell is one.
    pinned: Vec<u64>,
}

impl GroundPages {
    fn resident_bytes(&self) -> usize {
        use std::mem::size_of;
        self.axis.capacity() * size_of::<f32>()
            + self.tiles.capacity() * size_of::<GroundTile>()
            + self.pinned.capacity() * size_of::<u64>()
    }

    /// The cell holding `v` along one axis: the `i` with `axis[i] <= v < axis[i + 1]` (the last
    /// cell closed), as `GroundCoordinates::locate` finds it. The search ends at that `i` from any
    /// start, so the start is a product, not that function's quotient.
    #[inline(always)]
    fn locate(&self, v: f32) -> Option<usize> {
        let n = self.cells as usize;
        let axis = self.axis.get(..=n)?;
        // (A NaN fails both comparisons; the axis is finite.)
        if n == 0 || !(v >= axis[0] && v <= axis[n]) {
            return None;
        }
        let guess = ((v - axis[0]) * self.inv_pitch) as i32;
        let mut i = (guess.max(0) as usize).min(n - 1);
        while i > 0 && v < axis[i] {
            i -= 1;
        }
        while i + 1 < n && v >= axis[i + 1] {
            i += 1;
        }
        Some(i)
    }

    /// The lattice cell whose triangles own `(x, z)`, as `GroundCoordinates::triangle` picks it: a
    /// point on a cell's south edge belongs to the cell below. `None` off the map.
    #[inline(always)]
    fn cell(&self, x: f32, z: f32) -> Option<[u32; 2]> {
        let i = self.locate(x)?;
        let mut j = self.locate(z)?;
        if j > 0 && z == self.axis[j] {
            j -= 1;
        }
        Some([i as u32, j as u32])
    }

    /// The ground hit of `WorldGeom::support` on an unedited state (`GroundCoordinates::triangle`,
    /// then `Plane::ground_crossing`), for a cell whose four corners are counts of the tile's own
    /// block (`cell` is [`GroundPages::cell`] of the point): `Some(None)` where a mouth cuts the
    /// triangle. `None` for any other cell (a tile border, a pinned or hanging corner): the caller
    /// asks the general lookup.
    #[inline(always)]
    fn hit(&self, c: &WorldGeomCooked, cell: [u32; 2], x: f32, z: f32) -> Option<Option<Ground>> {
        let [i, j] = cell;
        let (a, b) = (i >> self.tile_shift, j >> self.tile_shift);
        let tile_index = (b * self.per_side + a) as usize;
        let tile = self.tiles.get(tile_index)?;
        let block = c.ground_counts.get(tile_index)?;
        let level = u32::from(tile.level);
        let (tx0, tz0) = (a << self.tile_shift, b << self.tile_shift);
        let tx1 = (tx0 + (1 << self.tile_shift)).min(self.cells);
        let tz1 = (tz0 + (1 << self.tile_shift)).min(self.cells);
        let (di, dj) = ((i - tx0) >> level, (j - tz0) >> level);
        let (i0, j0) = (tx0 + (di << level), tz0 + (dj << level));
        let (i1, j1) = (i0 + (1 << level), j0 + (1 << level));
        let cols = tile.cols;
        let at = (dj * cols + di) as usize;
        if i1 > tx1 || j1 > tz1 || di + 1 >= cols {
            return None;
        }
        // The cell's four counts, all read at once (none waits for the diagonal test below).
        let (Some(&[c00, c10]), Some(&[c01, c11])) = (
            block.get(at..at + 2),
            block.get(at + cols as usize..at + cols as usize + 2),
        ) else {
            return None;
        };
        if tile.pinned != NONE {
            let bit = tile.pinned as usize + (dj * ((tx1 - tx0) >> level) + di) as usize;
            if self
                .pinned
                .get(bit / 64)
                .is_none_or(|w| (w >> (bit % 64)) & 1 == 1)
            {
                return None;
            }
        }
        let (x0, x1) = (*self.axis.get(i0 as usize)?, *self.axis.get(i1 as usize)?);
        let (z0, z1) = (*self.axis.get(j0 as usize)?, *self.axis.get(j1 as usize)?);
        let height = |count: u16| self.offset_m + count as f32 * self.step_m;
        // The diagonal's ends `v01 = (x0, z1)` and `v10 = (x1, z0)`, and its edge function.
        let (h01, h10) = (height(c01), height(c10));
        let (h00, h11) = (height(c00), height(c11));
        let e = (x1 - x0) * (z - z1) - (z0 - z1) * (x - x0);
        let upper = e > 0.0;
        if level == 0 && tile.cut != NONE {
            let bit = cut_bit_index(tx1 - tx0, i - tx0, j - tz0, u8::from(upper));
            if c.cut_bitmaps[tile.cut as usize]
                .bits
                .get((bit / 64) as usize)
                .is_some_and(|w| (w >> (bit % 64)) & 1 == 1)
            {
                return Some(None);
            }
        }
        // The owning triangle `[a, v01, c]`: `[v10, v01, v11]` above the diagonal, `[v00, v01, v10]`
        // under it, each coordinate picked on its own (no triangle is built in memory twice).
        let other = if upper { h11 } else { h00 };
        let a = if upper { [x1, h10, z0] } else { [x0, other, z0] };
        let c = if upper { [x1, other, z1] } else { [x1, h10, z0] };
        let tri = [a, [x0, h01, z1], c];
        // `Plane::ground_crossing`, from its own parts.
        let n = cross_n(tri);
        if !plane_valid(n) {
            return Some(None);
        }
        Some(Some(Ground {
            y: a[1] - (n[0] * (x - a[0]) + n[2] * (z - a[2])) / n[1],
            normal: n,
            raw: true,
        }))
    }
}

/// Why a call is answered by the general query and not from the pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Miss {
    /// The pages hold no mirror (a non-finite vertex, or a mesh too wide for the directory).
    Disabled,
    /// `x`, `z` or `y` is not finite, or a crossing's height is not (a plane evaluated past
    /// `f32`).
    NotFinite,
    /// A blocker plug is active: its faces join the column in the general query.
    PlugActive,
    /// The point is in a voxel domain: the field's crossings join the column in the general query.
    Voxels,
    /// The directory cell lists more footprints than one call's masks hold.
    Hits,
    /// More floors or lids than one call holds.
    Spans,
    /// No floor at all (off the map, or a cut cell with no layer under it): the general query
    /// reports its fallback ground.
    Empty,
}

/// `query::find_root`: the root of `i` in a union-find forest whose roots are the smallest index
/// of each set, with path halving.
fn find_root(parent: &mut [u8], mut i: usize) -> usize {
    while parent[i] as usize != i {
        parent[i] = parent[parent[i] as usize];
        i = parent[i] as usize;
    }
    i
}

/// One crossing of a column: its height and its member ([`GROUND`] for the ground).
#[derive(Clone, Copy)]
struct Cross {
    y: f32,
    at: u32,
}

/// The ground under a point: its height, and its normal as the plane's cross product (`raw`,
/// normalized only if the ground is the reported floor) or already as the reported unit normal.
#[derive(Clone, Copy)]
struct Ground {
    y: f32,
    normal: [f32; 3],
    raw: bool,
}

impl Ground {
    /// The hit `WorldGeom::support` reports for the ground.
    #[inline(always)]
    fn hit(&self) -> SurfaceHit {
        SurfaceHit {
            y: self.y,
            normal: if self.raw {
                unit_up(self.normal)
            } else {
                self.normal
            },
            kind: SurfaceKind::Ground,
            tri: None,
            section: None,
            material: 0,
        }
    }
}

/// One directory cell: where its list starts, and its ground band in `SupportPages::bands`.
#[derive(Clone, Copy, Debug)]
struct Cell {
    start: u32,
    band: u16,
}

/// The support-page layout over one loaded [`WorldGeom`] (prototype; see the module docs).
///
/// Built once after the load; read-only afterwards. The same `WorldGeom` must be passed to every
/// query (the pages index its ground counts).
#[derive(Clone, Debug)]
pub struct SupportPages {
    /// `1 / side` of a directory cell, exact (the side is a power of two); zero without a mesh.
    inv_side: f32,
    /// The cell coordinates of the directory's first cell, and its cells along x and z.
    origin: [i32; 2],
    dims: [u32; 2],
    /// The directory's range of cell coordinates along x and z as floats, `[first, past the last]`
    /// (exact: a cell coordinate is under 2^23): a point is in the directory when its scaled
    /// coordinate is in the range.
    range_x: [f32; 2],
    range_z: [f32; 2],
    /// Per cell (`cz * dims[0] + cx`) its record; one sentinel at the end.
    cells: Vec<Cell>,
    /// Every cell's footprints, ascending, each with [`COVERS`] when the footprint covers the
    /// cell.
    list: Vec<u32>,
    feet: Vec<Foot>,
    /// The floors and roofs that cross columns, grouped by footprint, in `TriRef` order within
    /// one.
    members: Vec<Member>,
    /// The distinct ground bands `[low, high]` of the directory's cells: the ground is above
    /// `low` and under `high` at every point of a cell with that band (see `GROUND_ABOVE_M`).
    /// Band 0 is "unknown" (`[-inf, +inf]`); a cell off the map has `[+inf, -inf]`.
    bands: Vec<[f32; 2]>,
    ground: GroundPages,
    same_height_m: f32,
    lid_gap_m: f32,
    /// `same_height_m >= 0`: near floors are merged on the sorted list (`SupportPages::merge_runs`).
    runs: bool,
    /// False when the mirror could not be built (a non-finite vertex, a mesh too wide for the
    /// directory): every call then runs the general query.
    enabled: bool,
}

/// The band of a cell whose ground is not bounded: the ground is always read.
const UNKNOWN_BAND: [f32; 2] = [f32::NEG_INFINITY, f32::INFINITY];
/// The band of a cell off the map: no point of it has a ground.
#[cfg(test)]
const NO_GROUND_BAND: [f32; 2] = [f32::INFINITY, f32::NEG_INFINITY];

fn rival_of(rival: u16) -> u32 {
    match rival {
        0xFFFF => NONE,
        0xFFFE => MANY,
        other => u32::from(other),
    }
}

fn fold6(v: &[f32; 6], min: bool) -> f32 {
    let mut acc = v[0];
    for &x in &v[1..] {
        acc = if min { det_min(acc, x) } else { det_max(acc, x) };
    }
    acc
}

/// One packed footprint, expanded to the four-lane form the query reads.
fn expand_foot(cooked: &WorldGeomCooked, rec: &ResFoot) -> Foot {
    let (count, owner, kinds) = unpack_pack(rec.pack);
    let mut lo_x = [0.0f32; 4];
    let mut lo_z = [0.0f32; 4];
    let mut dx = [0.0f32; 4];
    let mut dz = [0.0f32; 4];
    let mut xs = [0.0f32; 6];
    let mut zs = [0.0f32; 6];
    let geom = pages::tri_at(cooked, rec.id).and_then(|(origin, tri)| pages::xz_geom(origin, tri).ok());
    let Some(geom) = geom else {
        return Foot {
            lo_x,
            lo_z,
            dx,
            dz,
            bounds: [0.0; 4],
            rival: rec.rival.map(rival_of),
            edge: rec.edge.map(u32::from),
            first: u32::from(rec.first),
            count,
            owner,
            kinds,
        };
    };
    for i in 0..3 {
        let edge = &geom.edges[i];
        lo_x[i] = edge.lo_x;
        lo_z[i] = edge.lo_z;
        let mut ex = edge.hi_x - edge.lo_x;
        let mut ez = edge.hi_z - edge.lo_z;
        if (owner >> i) & 1 == 1 {
            ex = -ex;
            ez = -ez;
        }
        dx[i] = ex;
        dz[i] = ez;
        xs[i * 2] = edge.lo_x;
        xs[i * 2 + 1] = edge.hi_x;
        zs[i * 2] = edge.lo_z;
        zs[i * 2 + 1] = edge.hi_z;
    }
    Foot {
        lo_x,
        lo_z,
        dx,
        dz,
        bounds: [
            fold6(&xs, true),
            fold6(&xs, false),
            fold6(&zs, true),
            fold6(&zs, false),
        ],
        rival: rec.rival.map(rival_of),
        edge: rec.edge.map(u32::from),
        first: u32::from(rec.first),
        count,
        owner,
        kinds,
    }
}

/// One packed member. The reported unit normal is rebuilt here, not stored.
fn expand_member(cooked: &WorldGeomCooked, rec: &ResMember) -> Member {
    let located = pages::tri_at(cooked, rec.id)
        .and_then(|(origin, tri)| pages::xz_geom(origin, tri).ok().map(|geom| (tri, geom)));
    let Some((tri, geom)) = located else {
        return Member {
            n: [0.0; 3],
            anchor: [0.0; 3],
            hit: SurfaceHit {
                y: 0.0,
                normal: [0.0, 1.0, 0.0],
                kind: SurfaceKind::Floor,
                tri: None,
                section: None,
                material: 0,
            },
            rank: rec.rank,
            pos: rec.pos,
            kind: FLOOR_KIND,
        };
    };
    let kind_u8 = if tri.kind == TriKind::Roof {
        LID_KIND
    } else {
        FLOOR_KIND
    };
    let kind = if kind_u8 == LID_KIND {
        SurfaceKind::Roof
    } else {
        SurfaceKind::Floor
    };
    Member {
        n: geom.n,
        anchor: geom.anchor,
        hit: SurfaceHit {
            y: 0.0,
            normal: unit_up(geom.n),
            kind,
            tri: Some(TriRef {
                layer: tri.layer,
                triangle: tri.index,
            }),
            section: tri.section.map(SectionId),
            material: tri.material,
        },
        rank: rec.rank,
        pos: rec.pos,
        kind: kind_u8,
    }
}

fn axis_range(origin: i32, dim: u32) -> [f32; 2] {
    if dim == 0 {
        [0.0, 0.0]
    } else {
        [origin as f32, (i64::from(origin) + i64::from(dim)) as f32]
    }
}

/// The ground tables the query reads, from the packed tile records and the lattice constants.
fn ground_from_packed(cooked: &WorldGeomCooked) -> GroundPages {
    let l = &cooked.lattice;
    let cells = l.lattice_n.saturating_sub(1);
    let tile_shift = u32::from(l.ground_tile_cells).trailing_zeros();
    let per_side = l.tiles_per_side();
    let cell_count = l.cells().max(1);
    let pitch = mm_to_m(0, l.width_mm) / cell_count as f32;
    let inv_pitch = if pitch.is_finite() && pitch > 0.0 {
        1.0 / pitch
    } else {
        0.0
    };
    let (tiles, pinned) = pages::ground_records(cooked);
    let tiles = tiles
        .into_iter()
        .map(|tile| GroundTile {
            cols: tile.cols,
            cut: tile.cut,
            pinned: tile.pinned,
            level: tile.level,
        })
        .collect();
    GroundPages {
        cells,
        tile_shift,
        per_side,
        inv_pitch,
        offset_m: l.offset_m(),
        step_m: l.step_m(),
        // The cooked pages do not store the axis (ADR-10407). It is `vertex_m` of each index.
        axis: (0..l.lattice_n).map(|i| vertex_m(l, i)).collect(),
        tiles,
        pinned,
    }
}

/// Expands packed pages into the form [`SupportPages::support`] reads.
fn from_packed(cooked: &WorldGeomCooked, packed: &PackedPages) -> SupportPages {
    let (starts, band_of, mut list) = pages::dense_directory(packed);
    list.shrink_to_fit();
    let mut cells: Vec<Cell> = starts
        .iter()
        .enumerate()
        .map(|(i, &start)| Cell {
            start,
            band: band_of.get(i).copied().unwrap_or(0),
        })
        .collect();
    cells.shrink_to_fit();
    let mut bands = if packed.bands.is_empty() {
        vec![UNKNOWN_BAND]
    } else {
        packed.bands.clone()
    };
    bands.shrink_to_fit();
    let mut feet: Vec<Foot> = packed
        .footprints
        .iter()
        .map(|rec| expand_foot(cooked, rec))
        .collect();
    feet.shrink_to_fit();
    let mut members: Vec<Member> = packed
        .members
        .iter()
        .map(|rec| expand_member(cooked, rec))
        .collect();
    members.shrink_to_fit();
    SupportPages {
        inv_side: packed.inv_side,
        origin: packed.origin,
        dims: packed.cells,
        range_x: axis_range(packed.origin[0], packed.cells[0]),
        range_z: axis_range(packed.origin[1], packed.cells[1]),
        cells,
        list,
        feet,
        members,
        bands,
        ground: ground_from_packed(cooked),
        same_height_m: packed.same_height_m,
        lid_gap_m: packed.lid_gap_m,
        runs: packed.flags & 2 != 0,
        enabled: packed.flags & 1 != 0,
    }
}

impl SupportPages {
    /// Builds the pages of `geom` from the packed records the cook writes (ADR-10407).
    ///
    /// Load time. The same builder fills a version 3 file, so a rebuilt value and a loaded
    /// file answer together.
    #[must_use]
    pub fn build(geom: &WorldGeom) -> Self {
        let _span = tracing::info_span!("support_pages_build").entered();
        from_packed(geom.cooked(), &pages::build(geom.cooked()))
    }

    /// The pages a load kept, expanded for [`SupportPages::support`]. A version 3 file copied
    /// them. A version 1 or 2 file built them while it migrated.
    #[must_use]
    pub fn from_loaded(geom: &WorldGeom) -> Self {
        from_packed(geom.cooked(), &geom.pages)
    }

    /// The entries of the cell holding `(x, z)` (finite), ascending: every footprint that can
    /// hold the point, some that do not, each with [`COVERS`] when it holds every point of the
    /// cell. With them, the cell's ground band.
    #[inline(always)]
    fn cell(&self, x: f32, z: f32) -> (&[u32], [f32; 2]) {
        const NOTHING: (&[u32], [f32; 2]) = (&[], UNKNOWN_BAND);
        let (sx, sz) = (x * self.inv_side, z * self.inv_side);
        let inside = (sx >= self.range_x[0])
            & (sx < self.range_x[1])
            & (sz >= self.range_z[0])
            & (sz < self.range_z[1]);
        if !inside {
            return NOTHING;
        }
        // `cell_of` of each: the range test keeps both floors inside the directory, so nothing
        // saturates and the differences are in `0..dims`.
        let (tx, tz) = (sx as i32, sz as i32);
        let cx = (tx - i32::from(sx < tx as f32)).wrapping_sub(self.origin[0]) as u32 as usize;
        let cz = (tz - i32::from(sz < tz as f32)).wrapping_sub(self.origin[1]) as u32 as usize;
        let cell = cz * self.dims[0] as usize + cx;
        let Some(&[from, to]) = self.cells.get(cell..cell + 2) else {
            return NOTHING;
        };
        let Some(entries) = self.list.get(from.start as usize..to.start as usize) else {
            return NOTHING;
        };
        match self.bands.get(usize::from(from.band)) {
            Some(&band) => (entries, band),
            None => NOTHING,
        }
    }

    /// The ground band of the rectangle `[x0, x1] x [z0, z1]`, metres: `GROUND_ABOVE_M` under the
    /// lowest and over the highest vertex height of every ground tile that can own a point of it
    /// (`ranges`: the first level of the height pyramid, one `[low, high]` per ground tile).
    /// [`NO_GROUND_BAND`] for a rectangle wholly off the map; [`UNKNOWN_BAND`] where a tile has
    /// no finite range. The unit tests call it; the cook stores the bands it would compute.
    #[cfg(test)]
    fn band_over(g: &GroundPages, ranges: &[[f32; 2]], x: [f32; 2], z: [f32; 2]) -> [f32; 2] {
        let n = g.cells as usize;
        let (Some(&first), Some(&last)) = (g.axis.first(), g.axis.get(n)) else {
            return UNKNOWN_BAND;
        };
        if x[1] < first || x[0] > last || z[1] < first || z[0] > last {
            return NO_GROUND_BAND;
        }
        // The ground tiles along one axis that can own a point of `[lo, hi]`: the lattice cells
        // of the two ends (the search is monotone), one more below for a point on a cell's south
        // edge, which belongs to the cell below.
        let tiles = |lo: f32, hi: f32| -> Option<(u32, u32)> {
            let a = g.locate(det_max(lo, first))?;
            let b = g.locate(det_min(hi, last))?;
            Some((
                (a.saturating_sub(1) as u32) >> g.tile_shift,
                (b as u32) >> g.tile_shift,
            ))
        };
        let (Some((a0, a1)), Some((b0, b1))) = (tiles(x[0], x[1]), tiles(z[0], z[1])) else {
            return UNKNOWN_BAND;
        };
        let mut band = NO_GROUND_BAND;
        for b in b0..=b1 {
            for a in a0..=a1 {
                match ranges.get((b * g.per_side + a) as usize) {
                    Some(range) if range[0].is_finite() && range[1].is_finite() => {
                        band = [det_min(band[0], range[0]), det_max(band[1], range[1])];
                    }
                    _ => return UNKNOWN_BAND,
                }
            }
        }
        [band[0] - GROUND_ABOVE_M, band[1] + GROUND_ABOVE_M]
    }

    /// Whether the directory agrees with a walk of the whole mirror at `(x, z)`: the footprints
    /// its cell yields as holding the point (an entry flagged as covering the cell without a
    /// test, any other by its edges and its box) are exactly the footprints of the mirror whose
    /// edges and box hold the point, in the same order. For the tests: it reads every footprint.
    #[must_use]
    pub fn audit(&self, x: f32, z: f32) -> bool {
        if !self.enabled || !x.is_finite() || !z.is_finite() {
            return true;
        }
        let holding = |at: usize| self.feet[at].holding(x, z).0;
        let from_cell = self.cell(x, z).0.iter().filter_map(|&entry| {
            let at = (entry & !COVERS) as usize;
            (entry & COVERS != 0 || holding(at)).then_some(at)
        });
        let from_walk = (0..self.feet.len()).filter(|&at| holding(at));
        // A covering entry must also pass the tests it skips, with the point on no edge.
        let covers_hold = self.cell(x, z).0.iter().all(|&entry| {
            let at = (entry & !COVERS) as usize;
            entry & COVERS == 0 || self.feet[at].holding(x, z) == (true, 0)
        });
        covers_hold && from_cell.eq(from_walk)
    }

    /// What the directory holds for the column at `(x, z)`: the entries of its cell (footprints),
    /// those that cover the cell, the others (each evaluated once), the footprints that hold the
    /// point, and the floors and roofs standing over those. For the tests and the bench.
    #[must_use]
    pub fn probe(&self, x: f32, z: f32) -> [u32; 5] {
        let mut seen = [0u32; 5];
        if !self.enabled || !x.is_finite() || !z.is_finite() {
            return seen;
        }
        for &entry in self.cell(x, z).0 {
            let foot = &self.feet[(entry & !COVERS) as usize];
            seen[0] += 1;
            let held = if entry & COVERS != 0 {
                seen[1] += 1;
                true
            } else {
                seen[2] += 1;
                foot.holding(x, z).0
            };
            if held {
                seen[3] += 1;
                seen[4] += u32::from(foot.count);
            }
        }
        seen
    }

    /// The bytes the pages hold on the heap.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        let parts = self.parts();
        parts[0] + parts[1] + parts[2]
    }

    /// The parts of [`SupportPages::resident_bytes`]: the directory (cells, lists, bands), the
    /// mirror (footprints and members), the ground tables; then the mirror's crossing triangles
    /// and its footprints.
    #[must_use]
    pub fn parts(&self) -> [usize; 5] {
        use std::mem::size_of;
        [
            self.cells.capacity() * size_of::<Cell>()
                + self.list.capacity() * size_of::<u32>()
                + self.bands.capacity() * size_of::<[f32; 2]>(),
            self.feet.capacity() * size_of::<Foot>() + self.members.capacity() * size_of::<Member>(),
            self.ground.resident_bytes(),
            self.members.len(),
            self.feet.len(),
        ]
    }

    /// [`WorldGeom::support`] of `geom` (the geometry these pages were built from), bit for bit.
    #[must_use]
    #[inline(never)]
    pub fn support(&self, geom: &WorldGeom, state: &GeomState, x: f32, z: f32, y: f32) -> Support {
        match self.fast(geom, state, x, z, y) {
            Ok((span, _)) => span,
            Err(_) => Self::general(geom, state, x, z, y),
        }
    }

    /// The general query, out of line: its frame is not part of every paged call.
    #[cold]
    #[inline(never)]
    fn general(geom: &WorldGeom, state: &GeomState, x: f32, z: f32, y: f32) -> Support {
        geom.support(state, x, z, y)
    }

    /// Whether [`SupportPages::support`] answers this call from the pages (`false`: it runs the
    /// general query). For the tests and the bench.
    #[must_use]
    pub fn answers(&self, geom: &WorldGeom, state: &GeomState, x: f32, z: f32, y: f32) -> bool {
        self.fast(geom, state, x, z, y).is_ok()
    }

    /// Why [`SupportPages::support`] runs the general query for this call, or `None` when the
    /// pages answer it. For the tests and the bench.
    #[must_use]
    pub fn miss(&self, geom: &WorldGeom, state: &GeomState, x: f32, z: f32, y: f32) -> Option<Miss> {
        self.fast(geom, state, x, z, y).err()
    }

    /// Which way a call the pages answer took, as bits ([`PATH_GROUND`], [`PATH_SEAM`],
    /// [`PATH_CLUSTER`], [`PATH_SEVERAL`]); `None` when the general query answers it. For the
    /// tests and the bench.
    #[must_use]
    pub fn path(&self, geom: &WorldGeom, state: &GeomState, x: f32, z: f32, y: f32) -> Option<u8> {
        self.fast(geom, state, x, z, y).ok().map(|(_, path)| path)
    }

    /// The ground under the point as `WorldGeom::support` reads it (its `ground_hit`).
    #[inline(always)]
    fn ground_hit(
        &self,
        geom: &WorldGeom,
        state: &GeomState,
        cell: Option<[u32; 2]>,
        x: f32,
        z: f32,
    ) -> Option<Ground> {
        let cooked = geom.cooked();
        // `cell` is the point's lattice cell on an unedited state.
        if let Some(hit) = cell.and_then(|cell| self.ground.hit(cooked, cell, x, z)) {
            return hit;
        }
        self.ground_general(geom, state, x, z)
    }

    /// The ground through the general lookup: an edited state, a tile border, a pinned cell.
    #[inline(never)]
    fn ground_general(&self, geom: &WorldGeom, state: &GeomState, x: f32, z: f32) -> Option<Ground> {
        let lattice = GroundLattice::new(geom.cooked()).with_edits(&state.ground);
        let GroundTri::Tri(tri) = lattice.ground_triangle_at(x, z) else {
            return None;
        };
        let (y, normal) = Plane::ground_crossing(tri, x, z)?;
        Some(Ground {
            y,
            normal,
            raw: false,
        })
    }

    /// `Column::lid`: the lowest lid more than `lid_gap_m` above `floor_y`; of two at one height,
    /// the one with the smaller millimetre key, and of two with one key, the first in `TriRef`
    /// order (`Column::lid` scans its lids in that order and keeps the first; `lids` here is in
    /// the order the footprints were found, so the position is compared).
    #[inline(always)]
    fn lid(&self, lids: &[Cross], floor_y: f32) -> Option<Cross> {
        let mut best: Option<Cross> = None;
        for &lid in lids {
            if lid.y <= floor_y + self.lid_gap_m {
                continue;
            }
            let replace = match best {
                None => true,
                Some(b) if lid.y < b.y => true,
                Some(b) if lid.y == b.y => {
                    let (new, old) = (&self.members[lid.at as usize], &self.members[b.at as usize]);
                    (new.rank, new.pos) < (old.rank, old.pos)
                }
                Some(_) => false,
            };
            if replace {
                best = Some(lid);
            }
        }
        best
    }

    /// The millimetre-key rank of a layer crossing.
    #[inline(always)]
    fn rank(&self, c: Cross) -> u32 {
        self.members[c.at as usize].rank
    }

    /// `NearTri::claims` asked of every footprint that holds the point (`held`: bit `k` for entry
    /// `k` of the cell): the kinds of the triangles holding the point that own an edge with the
    /// bits of edge `i` of `foot`. A floor of `foot` on that edge is claimed when the answer has
    /// [`FLOOR_KIND`], a roof when it has [`LID_KIND`].
    #[inline(always)]
    fn claims(&self, foot: &Foot, i: usize, entries: &[u32], held: u64) -> u8 {
        let rival = foot.rival[i];
        if rival == NONE {
            return 0;
        }
        let mut kinds = 0u8;
        let mut bits = held;
        while bits != 0 {
            let k = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let at = entries[k] & !COVERS;
            if rival == MANY {
                // Several footprints own this edge (stacked decks cut differently that share an
                // XZ edge): each holder's owned edges are compared by number.
                let other = &self.feet[at as usize];
                if (0..3).any(|j| (other.owner >> j) & 1 == 1 && other.edge[j] == foot.edge[i]) {
                    kinds |= other.kinds;
                }
            } else if at == rival {
                return self.feet[at as usize].kinds;
            }
        }
        kinds
    }

    /// `WorldGeom::cluster_floors` on floors already sorted by height (finite heights, a
    /// `same_height_m` that is zero or more): the new count, with `floors[..count]` the column's
    /// layer floors, ascending.
    ///
    /// The cluster rule joins two floors when `|a - b| <= same_height_m` and takes the closure.
    /// In ascending order the rounded difference of two floors is at least the rounded difference
    /// of any two floors between them (rounding is monotone), so no pair is joined across a pair of
    /// neighbours that is not: the clusters are the runs of neighbours within the distance. A
    /// cluster's floor is its member with the smallest millimetre key, the first in `TriRef` order
    /// among equal keys (`cluster_floors` scans in that order and replaces on a smaller key only):
    /// the smallest `(rank, pos)`. Two runs are more than `same_height_m >= 0` apart, so their
    /// floors are at distinct heights and `Column::insert` leaves them in run order, whatever
    /// order the clusters are inserted in.
    ///
    /// Out of line and cold: a column with two floors near each other is the less common one, and
    /// the common call does not carry this loop's registers.
    #[cold]
    #[inline(never)]
    fn merge_runs(&self, floors: &mut [Cross; SPANS], n: usize) -> usize {
        let n = n.min(SPANS);
        let mut count = 0usize;
        let mut i = 0usize;
        while i < n {
            let mut best = floors[i];
            let mut key = self
                .members
                .get(best.at as usize)
                .map_or((0, 0), |m| (m.rank, m.pos));
            let mut j = i + 1;
            while j < n && floors[j].y - floors[j - 1].y <= self.same_height_m {
                let other = self
                    .members
                    .get(floors[j].at as usize)
                    .map_or((0, 0), |m| (m.rank, m.pos));
                if other < key {
                    key = other;
                    best = floors[j];
                }
                j += 1;
            }
            floors[count] = best;
            count += 1;
            i = j;
        }
        count
    }

    /// The column's layer floors from its raw floors `floors[..n]` (in any order), by the letter
    /// of `WorldGeom::crossings_fast`: the raw floors in `TriRef` order; if every two are more
    /// than `same_height_m` apart, each inserted in turn (`Column::insert`: ascending, a new one
    /// after its equals), else the cluster rule. Returns the new count and whether the cluster
    /// rule ran. The path of a column with two floors near each other; the common column never
    /// comes here.
    #[inline(never)]
    fn floors_in_order(&self, floors: &mut [Cross; SPANS], n: usize) -> (usize, bool) {
        let n = n.min(SPANS);
        self.in_order(floors, n);
        let raw = &floors[..n];
        let apart = raw.iter().enumerate().all(|(i, a)| {
            raw[i + 1..]
                .iter()
                .all(|b| (a.y - b.y).abs() > self.same_height_m)
        });
        if !apart {
            return (self.cluster(floors, n), true);
        }
        for i in 1..n {
            let cross = floors[i];
            let mut at = i;
            while at > 0 && floors[at - 1].y > cross.y {
                floors[at] = floors[at - 1];
                at -= 1;
            }
            floors[at] = cross;
        }
        (n, false)
    }

    /// `WorldGeom::cluster_floors` on ranks: floors within `same_height_m` of each other (through
    /// any chain) are one floor, the one with the smallest millimetre key; each cluster is put
    /// into the column (`Column::insert`: ascending, after its equals) in the order of its first
    /// member. `floors[..n]` holds the raw floors in `TriRef` order; returns the new count.
    fn cluster(&self, floors: &mut [Cross; SPANS], n: usize) -> usize {
        let raw = *floors;
        let n = n.min(SPANS);
        let mut parent = [0u8; SPANS];
        for (i, slot) in parent.iter_mut().enumerate() {
            *slot = i as u8;
        }
        for i in 0..n {
            for j in i + 1..n {
                if (raw[i].y - raw[j].y).abs() <= self.same_height_m {
                    let ra = find_root(&mut parent, i);
                    let rb = find_root(&mut parent, j);
                    if ra != rb {
                        parent[ra.max(rb)] = ra.min(rb) as u8;
                    }
                }
            }
        }
        let mut emitted = [false; SPANS];
        let mut count = 0usize;
        for i in 0..n {
            let root = find_root(&mut parent, i);
            if emitted[root] {
                continue;
            }
            emitted[root] = true;
            let mut best = i;
            for j in 0..n {
                if j != best && find_root(&mut parent, j) == root && self.rank(raw[j]) < self.rank(raw[best])
                {
                    best = j;
                }
            }
            let cross = raw[best];
            let mut at = count;
            while at > 0 && floors[at - 1].y > cross.y {
                floors[at] = floors[at - 1];
                at -= 1;
            }
            floors[at] = cross;
            count += 1;
        }
        count
    }

    /// The answer from the pages and the way the call took (see [`SupportPages::path`]), or why
    /// this call is outside what they answer.
    #[inline(always)]
    fn fast(
        &self,
        geom: &WorldGeom,
        state: &GeomState,
        x: f32,
        z: f32,
        y: f32,
    ) -> Result<(Support, u8), Miss> {
        if !self.enabled {
            return Err(Miss::Disabled);
        }
        if !(x.is_finite() & z.is_finite() & y.is_finite()) {
            return Err(Miss::NotFinite);
        }
        if state.any_blocker_active() {
            return Err(Miss::PlugActive);
        }
        if geom.domains.holds(x, z) {
            return Err(Miss::Voxels);
        }
        let mut path = 0u8;
        let empty = Cross { y: 0.0, at: 0 };
        // The layer floors and the lids of the column, each in `TriRef` order until the floors
        // are sorted by height below.
        let mut floors = [empty; SPANS];
        let mut lids = [empty; SPANS];
        let (mut floor_n, mut lid_n) = (0usize, 0usize);
        let (entries, [low, high]) = self.cell(x, z);
        // Every crossing's height is a number (else the call runs the general query).
        let mut finite = true;
        if !entries.is_empty() {
            if entries.len() > ENTRIES {
                return Err(Miss::Hits);
            }
            // Every footprint of the cell is evaluated once. Bit `k` of `held`: entry `k` holds
            // the point; bit `k` of `on[i]`: the point is on its edge `i`, which it does not own.
            // A footprint that holds the point on no edge it does not own cannot be claimed: its
            // crossings are computed at once, so their divisions run beside the next footprint's
            // edge tests. One with such an edge waits for the claims.
            let mut held = 0u64;
            let mut on = [0u64; 3];
            for (k, &entry) in entries.iter().enumerate() {
                let Some(foot) = self.feet.get((entry & !COVERS) as usize) else {
                    return Err(Miss::Disabled);
                };
                // A covering footprint holds every point of the cell, none of them on an edge.
                if entry & COVERS == 0 {
                    let (holding, unowned) = foot.holding(x, z);
                    if !holding {
                        continue;
                    }
                    if unowned != 0 {
                        held |= 1 << k;
                        on[0] |= u64::from(unowned & 1) << k;
                        on[1] |= u64::from((unowned >> 1) & 1) << k;
                        on[2] |= u64::from((unowned >> 2) & 1) << k;
                        continue;
                    }
                }
                held |= 1 << k;
                let lists = ((&mut floors, &mut floor_n), (&mut lids, &mut lid_n));
                if !self.cross(foot, 0, [x, z], lists.0, lists.1, &mut finite) {
                    return Err(Miss::Spans);
                }
            }
            let mut bits = on[0] | on[1] | on[2];
            if bits != 0 {
                path |= PATH_SEAM;
            }
            while bits != 0 {
                let k = (bits.trailing_zeros() & 63) as usize;
                bits &= bits - 1;
                let Some(foot) = self.feet.get((entries[k] & !COVERS) as usize) else {
                    return Err(Miss::Disabled);
                };
                // `NearTri::crossing`: an edge the point is on belongs to the triangle of the
                // same kind that owns it, when that triangle holds the point.
                let mut claimed = 0u8;
                for (i, lane) in on.iter().enumerate() {
                    if (lane >> k) & 1 == 1 {
                        claimed |= self.claims(foot, i, entries, held);
                    }
                }
                let lists = ((&mut floors, &mut floor_n), (&mut lids, &mut lid_n));
                if !self.cross(foot, claimed, [x, z], lists.0, lists.1, &mut finite) {
                    return Err(Miss::Spans);
                }
            }
            if held & held.wrapping_sub(1) != 0 {
                path |= PATH_SEVERAL;
            }
            if floor_n > 1 {
                // As `WorldGeom::crossings_fast` hands its raw floors to the column: floors more
                // than `same_height_m` apart go in ascending (`Column::insert`), others through
                // the cluster rule. Sorted by height first, the floors are pairwise apart exactly
                // when each is apart from the one before it (a rounded difference grows with the
                // exact one), and floors at distinct heights have one ascending order, whatever
                // order they were found in. Two floors within the distance: the cluster rule, on
                // the sorted floors (`SupportPages::merge_runs`), or for settings it does not
                // cover, in `TriRef` order by `SupportPages::floors_in_order`.
                let mut apart = true;
                for i in 1..floor_n {
                    let cross = floors[i];
                    let mut at = i;
                    while at > 0 && floors[at - 1].y > cross.y {
                        floors[at] = floors[at - 1];
                        at -= 1;
                    }
                    floors[at] = cross;
                }
                for i in 1..floor_n {
                    let gap = floors[i].y - floors[i - 1].y;
                    apart &= (gap > self.same_height_m) & (gap > 0.0);
                }
                if !apart {
                    if self.runs && finite {
                        floor_n = self.merge_runs(&mut floors, floor_n);
                        path |= PATH_CLUSTER;
                    } else {
                        let clustered;
                        (floor_n, clustered) = self.floors_in_order(&mut floors, floor_n);
                        if clustered {
                            path |= PATH_CLUSTER;
                        }
                    }
                }
            }
        }
        if !finite {
            // A height that is not a number (a plane evaluated past `f32`): the general query.
            return Err(Miss::NotFinite);
        }
        let layer = &floors[..floor_n];
        let lids = &lids[..lid_n];
        // `Column::select` over the layer floors (ascending): the first of the highest at or
        // under `y`, and the first above `y`.
        let mut best = usize::MAX;
        let mut above = usize::MAX;
        for (i, floor) in layer.iter().enumerate() {
            if floor.y <= y {
                if best == usize::MAX || floor.y > layer[best].y {
                    best = i;
                }
            } else if above == usize::MAX {
                above = i;
            }
        }
        // The ground is not needed when it cannot change the answer: on a state without D1 edits
        // the ground of this cell, where a point has one, is above `low` and under `high`.
        if state.ground.is_empty() {
            let mut pick = usize::MAX;
            let mut lid_of_best = None;
            if best != usize::MAX {
                let b = layer[best];
                if b.y > high {
                    // The nearest layer floor under `y` is over the ground: the ground is
                    // neither the nearest floor under `y` nor a floor above it.
                    lid_of_best = self.lid(lids, b.y);
                    pick = match lid_of_best {
                        Some(lid) if above != usize::MAX && y >= lid.y && y - lid.y > layer[above].y - y => {
                            above
                        }
                        _ => best,
                    };
                } else if y < low {
                    // `y` is under the ground: the ground is a floor above `y`, and above every
                    // layer floor under `low`. The lowest floor above `y` is then a layer floor
                    // under `low`, whatever the ground is; if there is none, the ground is read.
                    lid_of_best = self.lid(lids, b.y);
                    match lid_of_best {
                        Some(lid) if y >= lid.y => {
                            if above != usize::MAX && layer[above].y < low {
                                pick = if y - lid.y > layer[above].y - y {
                                    above
                                } else {
                                    best
                                };
                            }
                        }
                        _ => pick = best,
                    }
                }
            } else if above != usize::MAX && y < low && layer[above].y < low {
                pick = above;
            }
            if pick != usize::MAX {
                // The bound these branches rest on.
                debug_assert!(
                    self.ground_hit(geom, state, self.ground.cell(x, z), x, z)
                        .is_none_or(|ground| ground.y > low && ground.y < high),
                    "ground outside its cell's band at x={x} z={z}"
                );
                let floor = layer[pick];
                let lid = if pick == best {
                    lid_of_best
                } else {
                    self.lid(lids, floor.y)
                };
                return Ok((
                    Span {
                        floor: self.reported(floor),
                        ceiling: lid.map(|lid| self.reported(lid)),
                    },
                    path,
                ));
            }
        }
        path |= PATH_GROUND;
        // The point's lattice cell, on a state without D1 edits (an edited state reads its ground
        // through the general lookup).
        let cell = if state.ground.is_empty() {
            self.ground.cell(x, z)
        } else {
            None
        };
        let ground = self.ground_hit(geom, state, cell, x, z);
        // `Column::select` with the ground in the column (`Column::insert` puts it after the
        // floors at its height, and the scan lets the ground take the place of a floor at its
        // height). So the ground is the floor under `y` when it is at or under `y` and no layer
        // floor at or under `y` is higher; and it is the floor above `y` when it is above `y`
        // and no layer floor above `y` is lower.
        let of_layer = |i: usize| (i != usize::MAX).then(|| layer[i]);
        let (under, over) = match &ground {
            Some(ground) if !ground.y.is_finite() => return Err(Miss::NotFinite),
            Some(ground) => {
                let it = Cross {
                    y: ground.y,
                    at: GROUND,
                };
                if ground.y <= y {
                    let takes = best == usize::MAX || ground.y >= layer[best].y;
                    (if takes { Some(it) } else { of_layer(best) }, of_layer(above))
                } else {
                    let takes = above == usize::MAX || ground.y <= layer[above].y;
                    (of_layer(best), if takes { Some(it) } else { of_layer(above) })
                }
            }
            None => (of_layer(best), of_layer(above)),
        };
        let floor = match (under, over) {
            (Some(b), Some(a)) => match self.lid(lids, b.y) {
                Some(lid) if y >= lid.y && y - lid.y > a.y - y => a,
                _ => b,
            },
            (Some(b), None) => b,
            (None, Some(a)) => a,
            (None, None) => return Err(Miss::Empty),
        };
        // `Column::span`.
        Ok((
            Span {
                floor: match ground {
                    Some(ground) if floor.at == GROUND => ground.hit(),
                    _ => self.reported(floor),
                },
                ceiling: self.lid(lids, floor.y).map(|lid| self.reported(lid)),
            },
            path,
        ))
    }

    /// Adds the crossings of `foot`'s members at `(x, z)` to the column's lists, but for the
    /// kinds in `claimed`. `false` when a list is full.
    #[inline(always)]
    fn cross(
        &self,
        foot: &Foot,
        claimed: u8,
        [x, z]: [f32; 2],
        floors: (&mut [Cross; SPANS], &mut usize),
        lids: (&mut [Cross; SPANS], &mut usize),
        finite: &mut bool,
    ) -> bool {
        let first = foot.first as usize;
        let Some(stack) = self.members.get(first..first + usize::from(foot.count)) else {
            return false;
        };
        for (j, member) in stack.iter().enumerate() {
            if member.kind & claimed != 0 {
                continue;
            }
            let cross = Cross {
                y: member.height(x, z),
                at: (first + j) as u32,
            };
            *finite &= cross.y.is_finite();
            let (list, len) = if member.kind == LID_KIND {
                (&mut *lids.0, &mut *lids.1)
            } else {
                (&mut *floors.0, &mut *floors.1)
            };
            if *len == SPANS {
                return false;
            }
            list[*len] = cross;
            *len += 1;
        }
        true
    }

    /// The hit a layer crossing reports.
    #[inline(always)]
    fn reported(&self, c: Cross) -> SurfaceHit {
        SurfaceHit {
            y: c.y,
            ..self.members[c.at as usize].hit
        }
    }

    /// Puts `list[..n]` into `TriRef` order.
    fn in_order(&self, list: &mut [Cross; SPANS], n: usize) {
        for i in 1..n {
            let cross = list[i];
            let pos = self.members[cross.at as usize].pos;
            let mut at = i;
            while at > 0 && self.members[list[at - 1].at as usize].pos > pos {
                list[at] = list[at - 1];
                at -= 1;
            }
            list[at] = cross;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cook::{CookInputs, GroundInput, cook};

    /// A small deterministic generator (SplitMix64).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
    }

    /// A rough ground with no layer: every level-0 tile, the clipped last tile, the map edge.
    fn rough_ground(n: u32, tile_cells: u16) -> WorldGeom {
        let mut rng = Rng(u64::from(n) * 31 + u64::from(tile_cells));
        let counts: Vec<u16> = (0..n * n).map(|_| 8000 + (rng.next() % 400) as u16).collect();
        let ground = GroundInput {
            lattice_n: n,
            width_m: 320.0,
            offset_m: -512.0,
            step_m: 1.0 / 32.0,
            counts,
        };
        let document = format!("(version: 1, ground_tile_cells: {tile_cells}, layers: [])");
        let read = |p: &str| -> Result<Vec<u8>, String> { Err(format!("{p}: not found")) };
        let out = match cook(&CookInputs {
            document: document.as_bytes(),
            ground: &ground,
            terrain: None,
            read_file: &read,
        }) {
            Ok(out) => out,
            Err(e) => panic!("cook: {e}"),
        };
        let bytes = match out.file.encode() {
            Ok(bytes) => bytes,
            Err(e) => panic!("encode: {e}"),
        };
        match WorldGeom::from_cooked(&bytes) {
            Ok(geom) => geom,
            Err(e) => panic!("load: {e}"),
        }
    }

    fn bits(s: &Span) -> String {
        let hit = |h: &SurfaceHit| {
            format!(
                "{:08x} {:?} {:?} {:?} {:?} {}",
                h.y.to_bits(),
                h.normal.map(f32::to_bits),
                h.kind,
                h.tri,
                h.section,
                h.material
            )
        };
        format!("{} | {:?}", hit(&s.floor), s.ceiling.as_ref().map(hit))
    }

    /// `Foot::signs` gives the masks of the edge functions written out one by one: random edges
    /// and points, points on an edge's line (a zero lane), a NaN and an infinite coordinate, and
    /// every sign pattern of a lane. (The pin a vector form of `signs` must keep: ADR-10159.)
    #[test]
    fn edge_signs_equal_the_scalar_edge_functions() {
        let mut rng = Rng(11);
        let mut unit = move || (rng.next() >> 40) as f32 / (1u64 << 24) as f32;
        let (mut seen_zero, mut seen_positive, mut seen_negative) = (0u32, 0u32, 0u32);
        for round in 0..200_000 {
            let mut foot = Foot {
                lo_x: [0.0; 4],
                lo_z: [0.0; 4],
                dx: [0.0; 4],
                dz: [0.0; 4],
                bounds: [0.0; 4],
                rival: [NONE; 3],
                edge: [0; 3],
                first: 0,
                count: 0,
                owner: 0,
                kinds: 0,
            };
            for i in 0..3 {
                foot.lo_x[i] = unit() * 4096.0 - 2048.0;
                foot.lo_z[i] = unit() * 4096.0 - 2048.0;
                // Whole and half metres often: products and differences that are exact, so a
                // point on the edge's line gives an exact zero.
                let step = |u: f32| {
                    if round % 3 == 0 {
                        (u * 16.0).floor() * 0.5 - 4.0
                    } else {
                        u * 8.0 - 4.0
                    }
                };
                foot.dx[i] = step(unit());
                foot.dz[i] = step(unit());
                if round % 3 == 0 {
                    foot.lo_x[i] = foot.lo_x[i].floor();
                    foot.lo_z[i] = foot.lo_z[i].floor();
                }
            }
            let (mut x, mut z) = (unit() * 4096.0 - 2048.0, unit() * 4096.0 - 2048.0);
            if round % 3 == 0 {
                // On edge `round % 9 / 3`'s line, a whole number of half steps along it.
                let i = (round % 9) / 3;
                let t = (unit() * 4.0).floor() * 0.5;
                x = foot.lo_x[i] + t * foot.dx[i];
                z = foot.lo_z[i] + t * foot.dz[i];
            }
            match round % 1000 {
                1 => x = f32::NAN,
                2 => z = f32::INFINITY,
                3 => x = f32::NEG_INFINITY,
                _ => {}
            }
            let (mut positive, mut zero) = (0u32, 0u32);
            for i in 0..3 {
                let s = foot.dx[i] * (z - foot.lo_z[i]) - foot.dz[i] * (x - foot.lo_x[i]);
                positive |= u32::from(s > 0.0) << i;
                zero |= u32::from(s == 0.0) << i;
                seen_zero += u32::from(s == 0.0);
                seen_positive += u32::from(s > 0.0);
                seen_negative += u32::from(s < 0.0);
            }
            assert_eq!(
                foot.signs(x, z),
                (positive, zero),
                "round {round}: {foot:?} at x={x} z={z}"
            );
        }
        assert!(
            seen_zero > 20_000 && seen_positive > 100_000 && seen_negative > 100_000,
            "zero={seen_zero} positive={seen_positive} negative={seen_negative}"
        );
    }

    /// The one-pass merge of near floors on the height-sorted list returns what the cluster rule
    /// returns from the floors in `TriRef` order: random columns of 2 to 8 floors whose heights
    /// step by zero, half of `same_height_m`, exactly it, one ulp over it and three times it, with
    /// equal and distinct millimetre keys, found in a random order.
    #[test]
    fn merge_runs_equals_the_cluster_rule() {
        let geom = rough_ground(33, 16);
        let mut pages = SupportPages::build(&geom);
        assert!(pages.runs, "same_height_m = {}", pages.same_height_m);
        let d = pages.same_height_m;
        let hit = SurfaceHit {
            y: 0.0,
            normal: [0.0, 1.0, 0.0],
            kind: SurfaceKind::Ground,
            tri: None,
            section: None,
            material: 0,
        };
        let mut rng = Rng(7);
        let (mut merged, mut kept) = (0u32, 0u32);
        for round in 0..40_000 {
            let n = 2 + (rng.next() % 7) as usize;
            pages.members.clear();
            let mut found = [Cross { y: 0.0, at: 0 }; SPANS];
            let mut y = 10.0f32;
            for (i, slot) in found.iter_mut().enumerate().take(n) {
                y += match rng.next() % 5 {
                    0 => 0.0,
                    1 => d * 0.5,
                    2 => d,
                    3 => f32::from_bits(d.to_bits() + 1),
                    _ => d * 3.0,
                };
                pages.members.push(Member {
                    n: [0.0, 1.0, 0.0],
                    anchor: [0.0; 3],
                    hit,
                    rank: (rng.next() % 3) as u32,
                    pos: i as u32,
                    kind: FLOOR_KIND,
                });
                *slot = Cross { y, at: i as u32 };
            }
            // The order the footprints were found in is not the `TriRef` order: shuffled, and the
            // positions dealt out again in every other round (still distinct).
            for i in (1..n).rev() {
                found.swap(i, (rng.next() % (i as u64 + 1)) as usize);
            }
            if round % 2 == 1 {
                for (i, cross) in found.iter().enumerate().take(n) {
                    pages.members[cross.at as usize].pos = (n - 1 - i) as u32;
                }
            }
            let mut by_rule = found;
            let (want, clustered) = pages.floors_in_order(&mut by_rule, n);
            // As `SupportPages::fast` sorts them: by height, equal heights in the order found.
            let mut sorted = found;
            for i in 1..n {
                let cross = sorted[i];
                let mut at = i;
                while at > 0 && sorted[at - 1].y > cross.y {
                    sorted[at] = sorted[at - 1];
                    at -= 1;
                }
                sorted[at] = cross;
            }
            let count = pages.merge_runs(&mut sorted, n);
            assert_eq!(count, want, "round {round}");
            for k in 0..count {
                assert_eq!(
                    (sorted[k].y.to_bits(), sorted[k].at),
                    (by_rule[k].y.to_bits(), by_rule[k].at),
                    "round {round}, floor {k} of {count}"
                );
            }
            assert_eq!(clustered, count < n, "round {round}");
            merged += u32::from(clustered);
            kept += u32::from(!clustered);
        }
        assert!(merged > 10_000 && kept > 500, "merged={merged} kept={kept}");
    }

    /// The paged ground cell is the general lookup's triangle at every lattice vertex, cell centre
    /// and tile border, one ulp either side, and the pages answer nearly all of them.
    #[test]
    fn paged_ground_equals_the_general_lookup() {
        for (n, tile_cells) in [(65u32, 16u16), (130, 32), (97, 64)] {
            let geom = rough_ground(n, tile_cells);
            let pages = SupportPages::build(&geom);
            assert!(pages.enabled);
            let state = geom.new_state();
            let l = geom.cooked().lattice;
            let (mut asked, mut paged) = (0u32, 0u32);
            for vj in 0..n {
                for vi in 0..n {
                    let (x, z) = (vertex_m(&l, vi), vertex_m(&l, vj));
                    let pitch = 320.0 / (n - 1) as f32;
                    for (px, pz) in [
                        (x, z),
                        (x.next_up(), z),
                        (x, z.next_down()),
                        (x + pitch * 0.5, z + pitch * 0.5),
                        (x + pitch * 0.25, z + pitch * 0.9),
                    ] {
                        for y in [0.0f32, -300.0, 900.0] {
                            let want = geom.support(&state, px, pz, y);
                            let got = pages.support(&geom, &state, px, pz, y);
                            assert_eq!(bits(&got), bits(&want), "n={n} x={px} z={pz} y={y}");
                            asked += 1;
                            paged += u32::from(pages.answers(&geom, &state, px, pz, y));
                        }
                    }
                }
            }
            // Only the cells on a tile's east and north borders and the points off the map ask
            // the general lookup.
            assert!(paged * 10 > asked * 8, "n={n}: {paged} of {asked}");
        }
    }

    /// On rough ground (12 m of relief between neighbours) the band of a rectangle bounds the
    /// ground read at every sampled point of it, corners and edges included; a rectangle off the
    /// map has the band of "no ground", and no point of it has one.
    #[test]
    fn ground_band_bounds_the_ground_it_covers() {
        for (n, tile_cells) in [(65u32, 16u16), (130, 32), (97, 64)] {
            let geom = rough_ground(n, tile_cells);
            let pages = SupportPages::build(&geom);
            let state = geom.new_state();
            let Some(level) = geom.height_pyramid.levels.first() else {
                panic!("n={n}: no height pyramid");
            };
            let mut rng = Rng(u64::from(n) + 3);
            let (mut bounded, mut off_map) = (0u32, 0u32);
            for _ in 0..800 {
                let x0 = (rng.next() % 3500) as f32 / 10.0 - 175.0;
                let z0 = (rng.next() % 3500) as f32 / 10.0 - 175.0;
                let side = [0.5f32, 2.0, 7.0][(rng.next() % 3) as usize];
                let band =
                    SupportPages::band_over(&pages.ground, &level.ranges, [x0, x0 + side], [z0, z0 + side]);
                let none = band.map(f32::to_bits) == NO_GROUND_BAND.map(f32::to_bits);
                off_map += u32::from(none);
                assert!(
                    none || (band[0].is_finite() && band[1].is_finite()),
                    "n={n} band={band:?}"
                );
                for i in 0..=4 {
                    for j in 0..=4 {
                        let (px, pz) = (x0 + side * i as f32 / 4.0, z0 + side * j as f32 / 4.0);
                        let (px, pz) = (det_min(px, x0 + side), det_min(pz, z0 + side));
                        let ground = pages.ground_hit(&geom, &state, pages.ground.cell(px, pz), px, pz);
                        let Some(ground) = ground else {
                            continue;
                        };
                        assert!(
                            ground.y > band[0] && ground.y < band[1],
                            "n={n} x={px} z={pz}: ground {} outside {band:?}",
                            ground.y
                        );
                        bounded += 1;
                    }
                }
            }
            assert!(
                bounded > 10_000 && off_map > 0,
                "n={n}: {bounded} bounded, {off_map} off the map"
            );
        }
    }

    /// The search for a cell ends at the general lookup's cell from any start.
    #[test]
    fn locate_does_not_depend_on_its_start() {
        let geom = rough_ground(130, 32);
        let mut pages = SupportPages::build(&geom);
        let mut rng = Rng(7);
        let points: Vec<f32> = (0..4000)
            .map(|_| (rng.next() % 3_300_000) as f32 / 10_000.0 - 165.0)
            .collect();
        let want: Vec<Option<usize>> = points.iter().map(|&v| pages.ground.locate(v)).collect();
        for inv in [0.0f32, 1.0e-3, 0.3, 7.0, 1.0e9] {
            pages.ground.inv_pitch = inv;
            let got: Vec<Option<usize>> = points.iter().map(|&v| pages.ground.locate(v)).collect();
            assert_eq!(got, want, "inv_pitch={inv}");
        }
        assert!(want.iter().filter(|c| c.is_some()).count() > 3000);
        assert!(want.iter().any(Option::is_none));
    }
}
