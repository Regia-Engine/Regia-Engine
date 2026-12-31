// SPDX-License-Identifier: MPL-2.0
//! Packed support pages of a version 3 canonical section (spec 121 § 9.2 item 2b, ADR-10407).
//!
//! The cook writes these bytes. A version 3 load copies them. A version 2 load builds them with
//! [`build`] and the migrated section hashes as the version 3 value, so a peer that kept a v0.7
//! file and a peer that recooked agree. The builder uses IEEE add, subtract, multiply and compare,
//! integer arithmetic, and the plane-length square root in [`crate::plane_math`] (ADR-8246). It
//! does not call a libm function and it does not fuse multiply-adds.

use crate::cooked::{CookedTriangle, GeomLoadError, TRI_FLAG_NO_SUPPORT, TriKind, WorldGeomCooked};
use crate::ground::{compact_border_counts, vertex_m};
use crate::plane_math::{canonical_mm_key, cross_n, plane_valid};
use crate::units::mm_to_m;
use regia_detsim::float::{det_max, det_min};
use std::collections::{BTreeMap, BTreeSet};

/// Directory cells stay 2 m until a mesh would pass [`MAX_CELLS`], then the side doubles.
const CELL_M: f32 = 2.0;
/// The most cells a directory may name.
const MAX_CELLS: u64 = 1 << 20;
/// A cell coordinate past this is outside any cooked map.
const MAX_CELL: f32 = 8_388_608.0;
/// A footprint index no record can name. The mirror is left out rather than widened.
const MAX_FOOTS: usize = 32768;
/// Members one footprint can name in the 10-bit count field.
const MAX_STACK: usize = 1023;
/// Directory entries the builder will file (the same stop as the prototype's pair list).
const MAX_PAIRS: usize = 1 << 26;
const FLOOR_KIND: u8 = 1;
const LID_KIND: u8 = 2;
const RIVAL_NONE: u16 = 0xFFFF;
const RIVAL_MANY: u16 = 0xFFFE;
const NONE: u32 = u32::MAX;
const MANY: u32 = u32::MAX - 1;
const SECTION_NONE: u16 = 0xFFFF;
const COVERS_BIT: u16 = 1 << 15;
/// Bit 0: the mirror was built. Bit 1: `same_height_m >= 0` (near floors merge in one pass).
const FLAG_ENABLED: u32 = 1;
const FLAG_RUNS: u32 = 2;
const GROUND_ABOVE_M: f32 = 0.25;
const UNKNOWN_BAND: [f32; 2] = [f32::NEG_INFINITY, f32::INFINITY];
const NO_GROUND_BAND: [f32; 2] = [f32::INFINITY, f32::NEG_INFINITY];
const NEXT: [usize; 3] = [1, 2, 0];
const THIRD: [usize; 3] = [2, 0, 1];
const BLOCK: u32 = 8;

/// One footprint, 64 bytes, little-endian on the wire (spec 121 § 9.2 item 2b).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct FootRec {
    /// Canonical lower endpoint of each edge, metres. Lane 3 is unused on the wire (three lanes).
    pub(crate) lo_x: [f32; 3],
    pub(crate) lo_z: [f32; 3],
    /// The other endpoint. `hi - lo` is the edge vector before an owned edge is negated.
    pub(crate) hi_x: [f32; 3],
    pub(crate) hi_z: [f32; 3],
    /// `0xFFFF` none, `0xFFFE` many, otherwise the footprint that owns the edge.
    pub(crate) rival: [u16; 3],
    /// The edge's number among the mirror's distinct edges.
    pub(crate) edge: [u16; 3],
    /// First member of this footprint.
    pub(crate) first: u16,
    /// Count in bits 0..10, owner bits at 10, kind bits at 13. Bit 15 is clear.
    pub(crate) pack: u16,
}

/// One floor or roof member, 48 bytes, little-endian on the wire.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct MemberRec {
    /// Unnormalized plane normal. The reported unit normal is rebuilt when the record is expanded.
    pub(crate) n: [f32; 3],
    /// Anchor vertex, metres.
    pub(crate) anchor: [f32; 3],
    pub(crate) rank: u32,
    pub(crate) pos: u32,
    pub(crate) triangle: u32,
    pub(crate) layer: u16,
    pub(crate) material: u16,
    /// `0xFFFF` when the triangle names no section.
    pub(crate) section: u16,
    pub(crate) kind: u8,
    pub(crate) pad: [u8; 5],
}

/// One ground tile as the pages body stores it. The wire record is 16 bytes: these fields, then
/// three zero pad bytes. The load checks the record and drops it. `PackedPages` keeps no
/// ground-tile cache (ADR-10448). `size_of` 13 is this packed prefix, not a resident record.
#[derive(Clone, Copy, Debug)]
#[repr(C, packed)]
pub(crate) struct GroundTileRec {
    pub(crate) cols: u32,
    /// Index into `cut_bitmaps`, or `u32::MAX`.
    pub(crate) cut: u32,
    /// First pinned-cell bit, or `u32::MAX`.
    pub(crate) pinned: u32,
    pub(crate) level: u8,
}

const _: () = assert!(std::mem::size_of::<FootRec>() == 64);
const _: () = assert!(std::mem::size_of::<MemberRec>() == 48);
const _: () = assert!(std::mem::size_of::<GroundTileRec>() == 13);

/// One footprint as the load keeps it (ADR-10448): 20 bytes. The wire record is still [`FootRec`].
/// Edge endpoints are `xz_geom` of `id`. `rival`, `edge`, `first` and `pack` are the wire fields.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct ResFoot {
    /// `tile << 16 | local` of a triangle with this footprint's XZ.
    pub(crate) id: u32,
    /// `0xFFFF` none, `0xFFFE` many, otherwise the footprint that owns the edge.
    pub(crate) rival: [u16; 3],
    /// The edge's number among the mirror's distinct edges.
    pub(crate) edge: [u16; 3],
    /// First member of this footprint.
    pub(crate) first: u16,
    /// Count in bits 0..10, owner bits at 10, kind bits at 13. Bit 15 is clear.
    pub(crate) pack: u16,
}

/// One floor or roof member as the load keeps it (ADR-10448): 12 bytes. The wire record is still
/// [`MemberRec`]. The plane, the anchor and the hit fields are the cooked triangle `id` names.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct ResMember {
    /// Rank of the triangle's millimetre key in the sorted key set.
    pub(crate) rank: u32,
    /// Position in `TriRef` order.
    pub(crate) pos: u32,
    /// `tile << 16 | local`.
    pub(crate) id: u32,
}

const _: () = assert!(std::mem::size_of::<ResFoot>() == 20);
const _: () = assert!(std::mem::size_of::<ResMember>() == 12);

/// The packed pages a version 3 section stores and a load keeps.
///
/// The mirror here is the resident form ([`ResFoot`], [`ResMember`]). The pages body still holds
/// the 64-byte and 48-byte wire records. Ground-tile records and pinned-cell bits are checked at
/// load and are not kept: `ground_records` rebuilds them from the cooked lattice (ADR-10448).
#[derive(Clone, Debug)]
pub(crate) struct PackedPages {
    pub(crate) footprints: Vec<ResFoot>,
    pub(crate) members: Vec<ResMember>,
    pub(crate) origin: [i32; 2],
    pub(crate) cells: [u32; 2],
    pub(crate) blocks: [u32; 2],
    pub(crate) masks: Vec<u64>,
    pub(crate) bases: Vec<u32>,
    pub(crate) cell_starts: Vec<u32>,
    pub(crate) cell_bands: Vec<u16>,
    pub(crate) entries: Vec<u16>,
    pub(crate) bands: Vec<[f32; 2]>,
    pub(crate) inv_side: f32,
    pub(crate) side: f32,
    pub(crate) same_height_m: f32,
    pub(crate) lid_gap_m: f32,
    pub(crate) flags: u32,
}

impl PackedPages {
    /// Heap bytes of the packed arrays (`len`, so a built value and a loaded value agree).
    #[must_use]
    pub(crate) fn heap_bytes(&self) -> u64 {
        fn n<T>(v: &[T]) -> u64 {
            v.len() as u64 * std::mem::size_of::<T>() as u64
        }
        n(&self.footprints)
            + n(&self.members)
            + n(&self.masks)
            + n(&self.bases)
            + n(&self.cell_starts)
            + n(&self.cell_bands)
            + n(&self.entries)
            + n(&self.bands)
    }

    /// Allocated heap bytes of the packed arrays (`capacity`, matching runtime allocator ownership).
    #[must_use]
    pub(crate) fn resident_bytes(&self) -> u64 {
        fn n<T>(v: &Vec<T>) -> u64 {
            v.capacity() as u64 * std::mem::size_of::<T>() as u64
        }
        n(&self.footprints)
            + n(&self.members)
            + n(&self.masks)
            + n(&self.bases)
            + n(&self.cell_starts)
            + n(&self.cell_bands)
            + n(&self.entries)
            + n(&self.bands)
    }
}

/// Heap bytes of the pages [`build`] would write for `cooked`.
#[must_use]
pub(crate) fn heap_bytes_of(cooked: &WorldGeomCooked) -> u64 {
    build(cooked).heap_bytes()
}

fn corrupt(msg: impl Into<String>) -> GeomLoadError {
    GeomLoadError::Corrupt(msg.into())
}

fn pack_bits(count: u16, owner: u8, kinds: u8) -> u16 {
    count | (u16::from(owner) << 10) | (u16::from(kinds) << 13)
}

/// `(count, owner, kinds)` from a footprint pack word.
#[must_use]
pub(crate) fn unpack_pack(pack: u16) -> (u16, u8, u8) {
    let count = pack & 1023;
    let owner = ((pack >> 10) & 7) as u8;
    let kinds = ((pack >> 13) & 3) as u8;
    (count, owner, kinds)
}

struct GroundBuilt {
    axis: Vec<f32>,
    tiles: Vec<GroundTileRec>,
    pinned: Vec<u64>,
    cells: u32,
    tile_shift: u32,
    per_side: u32,
    inv_pitch: f32,
}

fn fitted<T>(mut v: Vec<T>) -> Vec<T> {
    v.shrink_to_fit();
    v
}

/// The ground tables, from the owned (border-stripped) count blocks.
fn ground_tables(c: &WorldGeomCooked) -> GroundBuilt {
    let l = &c.lattice;
    let cells = l.lattice_n.saturating_sub(1);
    let tile_shift = u32::from(l.ground_tile_cells).trailing_zeros();
    let per_side = l.tiles_per_side();
    let axis: Vec<f32> = (0..l.lattice_n).map(|i| vertex_m(l, i)).collect();
    let cell_count = l.cells().max(1);
    let pitch = mm_to_m(0, l.width_mm) / cell_count as f32;
    let inv_pitch = if pitch.is_finite() && pitch > 0.0 {
        1.0 / pitch
    } else {
        0.0
    };
    let span = |a: u32| {
        let start = a << tile_shift;
        (start, (start + (1 << tile_shift)).min(cells))
    };
    let mut tiles = Vec::with_capacity((per_side as usize) * (per_side as usize));
    for b in 0..per_side {
        for a in 0..per_side {
            let tile = (b * per_side + a) as usize;
            let level = c.tile_levels.get(tile).copied().unwrap_or(0);
            let ((x0, x1), (z0, z1)) = (span(a), span(b));
            let mut cols = 0;
            if level < 16
                && let Some(block) = c.ground_counts.get(tile)
            {
                let full_cols = ((x1 - x0) >> level) + 1;
                let full_rows = ((z1 - z0) >> level) + 1;
                let owned_cols = full_cols - u32::from(a + 1 != per_side);
                let owned_rows = full_rows - u32::from(b + 1 != per_side);
                if block.len() == (owned_cols * owned_rows) as usize {
                    cols = owned_cols;
                } else if block.len() == (full_cols * full_rows) as usize {
                    cols = full_cols;
                }
            }
            let cut = c
                .cut_bitmaps
                .binary_search_by_key(&(tile as u32), |cut| cut.tile)
                .map_or(NONE, |k| k as u32);
            tiles.push(GroundTileRec {
                cols,
                cut,
                pinned: NONE,
                level,
            });
        }
    }
    let holders = |v: u32| {
        let hi = v >> tile_shift;
        let lo = if hi > 0 && v == hi << tile_shift {
            hi - 1
        } else {
            hi
        };
        lo..=hi.min(per_side.saturating_sub(1))
    };
    let mut marks: BTreeMap<u32, Vec<(u32, u32)>> = BTreeMap::new();
    let mut mark = |list: &[crate::cooked::VertexHeightMm]| {
        for entry in list {
            let (vi, vj) = (entry.vertex % l.lattice_n, entry.vertex / l.lattice_n);
            if vi > cells || vj > cells {
                continue;
            }
            for b in holders(vj) {
                for a in holders(vi) {
                    let tile = b * per_side + a;
                    let Some(record) = tiles.get(tile as usize) else {
                        continue;
                    };
                    let level = u32::from(record.level);
                    let (di, dj) = (vi - (a << tile_shift), vj - (b << tile_shift));
                    let mask = (1u32 << level.min(31)) - 1;
                    if di & mask != 0 || dj & mask != 0 {
                        continue;
                    }
                    marks.entry(tile).or_default().push((di >> level, dj >> level));
                }
            }
        }
    };
    mark(&c.ring_pins);
    mark(&c.hanging_overrides);
    let mut pinned: Vec<u64> = Vec::new();
    for (&tile, corners) in &marks {
        let (a, b) = (tile % per_side, tile / per_side);
        let level = u32::from(tiles[tile as usize].level);
        let ((x0, x1), (z0, z1)) = (span(a), span(b));
        let (nc, nr) = ((x1 - x0) >> level, (z1 - z0) >> level);
        let Ok(first) = u32::try_from(pinned.len() * 64) else {
            continue;
        };
        if nc == 0 || nr == 0 || first == NONE {
            continue;
        }
        pinned.resize(pinned.len() + ((nc * nr) as usize).div_ceil(64), 0);
        for &(di, dj) in corners {
            for cj in dj.saturating_sub(1)..=dj.min(nr - 1) {
                for ci in di.saturating_sub(1)..=di.min(nc - 1) {
                    let bit = first as usize + (cj * nc + ci) as usize;
                    pinned[bit / 64] |= 1u64 << (bit % 64);
                }
            }
        }
        tiles[tile as usize].pinned = first;
    }
    GroundBuilt {
        axis: fitted(axis),
        tiles: fitted(tiles),
        pinned: fitted(pinned),
        cells,
        tile_shift,
        per_side,
        inv_pitch,
    }
}

fn runs_flag(same_height_m: f32) -> u32 {
    u32::from(same_height_m >= 0.0) * FLAG_RUNS
}

fn pages_from_ground(cooked: &WorldGeomCooked, _ground: GroundBuilt, enabled: bool) -> PackedPages {
    let flags = u32::from(enabled) * FLAG_ENABLED + runs_flag(cooked.settings.same_height_m);
    PackedPages {
        footprints: Vec::new(),
        members: Vec::new(),
        origin: [0; 2],
        cells: [0; 2],
        blocks: [0; 2],
        masks: Vec::new(),
        bases: Vec::new(),
        cell_starts: vec![0],
        cell_bands: Vec::new(),
        entries: Vec::new(),
        bands: Vec::new(),
        inv_side: 0.0,
        side: 0.0,
        same_height_m: cooked.settings.same_height_m,
        lid_gap_m: cooked.settings.lid_gap_m,
        flags,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct EdgeRec {
    pub(crate) lo_x: f32,
    pub(crate) lo_z: f32,
    pub(crate) hi_x: f32,
    pub(crate) hi_z: f32,
    pub(crate) dx: f32,
    pub(crate) dz: f32,
    pub(crate) owned: bool,
}

struct FootBuild {
    edges: [EdgeRec; 3],
    bounds: [f32; 4],
    rival: [u32; 3],
    edge_no: [u32; 3],
    owner: u8,
    kinds: u8,
    members: Vec<MemBuild>,
    /// Packed id of a triangle with this XZ (`tile << 16 | local`).
    rep: u32,
}

struct MemBuild {
    pos: u32,
    id: u32,
}

type EdgeKey = ([u32; 4], bool);
type FootKey = ([EdgeKey; 3], [u32; 4]);

fn edge_key(e: &EdgeRec) -> EdgeKey {
    (
        [e.lo_x.to_bits(), e.lo_z.to_bits(), e.dx.to_bits(), e.dz.to_bits()],
        e.owned,
    )
}

/// Why [`xz_geom`] refused a triangle.
pub(crate) enum XzFail {
    /// A vertex is not finite. The mirror is left out.
    NonFinite,
    /// A zero-area XZ triangle, or a plane the query would refuse.
    Degenerate,
}

/// The XZ edges, bounds, plane and owner bits [`build`] stores on the wire, from one cooked
/// triangle. Owned edges are not negated here; the expander negates them from the owner bits.
pub(crate) struct XzGeom {
    pub(crate) edges: [EdgeRec; 3],
    pub(crate) bounds: [f32; 4],
    pub(crate) n: [f32; 3],
    pub(crate) anchor: [f32; 3],
    pub(crate) owner: u8,
    key: FootKey,
    pub(crate) full: [[f32; 3]; 3],
}

/// The cooked triangle a packed id names (`tile << 16 | local`).
pub(crate) fn tri_at(cooked: &WorldGeomCooked, id: u32) -> Option<([i32; 2], &CookedTriangle)> {
    let tile = cooked.tiles.get((id >> 16) as usize)?;
    let tri = tile.triangles.get((id & 0xffff) as usize)?;
    Some((tile.origin_mm, tri))
}

/// Canonical edges, bounds and plane of one cooked triangle. The same function fills the wire
/// records and expands a resident record, so the two agree bit for bit.
pub(crate) fn xz_geom(origin: [i32; 2], tri: &CookedTriangle) -> Result<XzGeom, XzFail> {
    let xz = |p: &[i32; 3]| [mm_to_m(origin[0], p[0]), mm_to_m(origin[1], p[2])];
    let v = [xz(&tri.v[0]), xz(&tri.v[1]), xz(&tri.v[2])];
    if v.iter().flatten().any(|c| !c.is_finite()) {
        return Err(XzFail::NonFinite);
    }
    let mut raw = [EdgeRec {
        lo_x: 0.0,
        lo_z: 0.0,
        hi_x: 0.0,
        hi_z: 0.0,
        dx: 0.0,
        dz: 0.0,
        owned: false,
    }; 3];
    let mut degenerate = false;
    for i in 0..3 {
        let (a, b, c) = (v[i], v[NEXT[i]], v[THIRD[i]]);
        let a_first = (a[0] < b[0]) | ((a[0] == b[0]) & (a[1] < b[1]));
        let (l, h) = if a_first { (a, b) } else { (b, a) };
        let (ex, ez) = (h[0] - l[0], h[1] - l[1]);
        let side = ex * (c[1] - l[1]) - ez * (c[0] - l[0]);
        degenerate |= side == 0.0;
        raw[i] = EdgeRec {
            lo_x: l[0],
            lo_z: l[1],
            hi_x: h[0],
            hi_z: h[1],
            dx: ex,
            dz: ez,
            owned: side < 0.0,
        };
    }
    let y = |p: &[i32; 3]| mm_to_m(0, p[1]);
    let full = [
        [v[0][0], y(&tri.v[0]), v[0][1]],
        [v[1][0], y(&tri.v[1]), v[1][1]],
        [v[2][0], y(&tri.v[2]), v[2][1]],
    ];
    let n = cross_n(full);
    if degenerate || !plane_valid(n) {
        return Err(XzFail::Degenerate);
    }
    let bounds = [
        det_min(v[0][0], det_min(v[1][0], v[2][0])),
        det_max(v[0][0], det_max(v[1][0], v[2][0])),
        det_min(v[0][1], det_min(v[1][1], v[2][1])),
        det_max(v[0][1], det_max(v[1][1], v[2][1])),
    ];
    raw.sort_by_key(edge_key);
    let owner = u8::from(raw[0].owned) | (u8::from(raw[1].owned) << 1) | (u8::from(raw[2].owned) << 2);
    let key: FootKey = (
        [edge_key(&raw[0]), edge_key(&raw[1]), edge_key(&raw[2])],
        bounds.map(f32::to_bits),
    );
    Ok(XzGeom {
        edges: raw,
        bounds,
        n,
        anchor: full[0],
        owner,
        key,
        full,
    })
}

fn find_rivals(feet: &mut [FootBuild]) {
    let key = |t: &FootBuild, i: usize| edge_key(&t.edges[i]).0;
    let mut owners: BTreeMap<[u32; 4], u32> = BTreeMap::new();
    for (at, t) in feet.iter().enumerate() {
        for i in 0..3 {
            if (t.owner >> i) & 1 == 1 {
                owners
                    .entry(key(t, i))
                    .and_modify(|first| {
                        if *first != at as u32 {
                            *first = MANY;
                        }
                    })
                    .or_insert(at as u32);
            }
        }
    }
    let mut numbers: BTreeMap<[u32; 4], u32> = BTreeMap::new();
    for t in feet.iter() {
        for i in 0..3 {
            numbers.insert(key(t, i), 0);
        }
    }
    for (number, slot) in numbers.values_mut().enumerate() {
        *slot = number as u32;
    }
    for t in feet.iter_mut() {
        for i in 0..3 {
            t.edge_no[i] = numbers.get(&key(t, i)).copied().unwrap_or(0);
            if (t.owner >> i) & 1 == 0 {
                t.rival[i] = owners.get(&key(t, i)).copied().unwrap_or(NONE);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Meet {
    Never,
    Partial,
    Covers,
}

fn cell_of(inv_side: f32, v: f32) -> i32 {
    let scaled = v * inv_side;
    let truncated = scaled as i32;
    truncated.saturating_sub(i32::from(scaled < truncated as f32))
}

fn meet(edges: &[EdgeRec; 3], bounds: &[f32; 4], x0: f64, z0: f64, side: f64) -> Meet {
    let corners = [[x0, z0], [x0 + side, z0], [x0, z0 + side], [x0 + side, z0 + side]];
    let mut covers = true;
    for e in edges {
        let (lx, lz) = (f64::from(e.lo_x), f64::from(e.lo_z));
        let (dx, dz) = (f64::from(e.dx), f64::from(e.dz));
        let (mut least, mut most, mut reach) = (f64::INFINITY, f64::NEG_INFINITY, 0.0f64);
        for c in corners {
            let (rx, rz) = (c[0] - lx, c[1] - lz);
            let f = dx * rz - dz * rx;
            let bound = dx.abs() * rz.abs() + dz.abs() * rx.abs();
            if f < least {
                least = f;
            }
            if f > most {
                most = f;
            }
            if bound > reach {
                reach = bound;
            }
        }
        let slack = reach * (16.0 / 16_777_216.0) + 1.0e-30;
        if most < -slack {
            return Meet::Never;
        }
        covers &= least > slack;
    }
    let inside_box = x0 >= f64::from(bounds[0])
        && x0 + side <= f64::from(bounds[1])
        && z0 >= f64::from(bounds[2])
        && z0 + side <= f64::from(bounds[3]);
    if covers && inside_box {
        Meet::Covers
    } else {
        Meet::Partial
    }
}

fn locate(axis: &[f32], cells: u32, inv_pitch: f32, v: f32) -> Option<usize> {
    let n = cells as usize;
    let axis = axis.get(..=n)?;
    if n == 0 || !(v >= axis[0] && v <= axis[n]) {
        return None;
    }
    let guess = ((v - axis[0]) * inv_pitch) as i32;
    let mut i = (guess.max(0) as usize).min(n - 1);
    while i > 0 && v < axis[i] {
        i -= 1;
    }
    while i + 1 < n && v >= axis[i + 1] {
        i += 1;
    }
    Some(i)
}

fn band_over(g: &GroundBuilt, ranges: &[[f32; 2]], x: [f32; 2], z: [f32; 2]) -> [f32; 2] {
    let n = g.cells as usize;
    let (Some(&first), Some(&last)) = (g.axis.first(), g.axis.get(n)) else {
        return UNKNOWN_BAND;
    };
    if x[1] < first || x[0] > last || z[1] < first || z[0] > last {
        return NO_GROUND_BAND;
    }
    let tiles = |lo: f32, hi: f32| -> Option<(u32, u32)> {
        let a = locate(&g.axis, g.cells, g.inv_pitch, det_max(lo, first))?;
        let b = locate(&g.axis, g.cells, g.inv_pitch, det_min(hi, last))?;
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

struct Directory {
    origin: [i32; 2],
    dims: [u32; 2],
    inv_side: f32,
    side: f32,
    masks: Vec<u64>,
    bases: Vec<u32>,
    cell_starts: Vec<u32>,
    cell_bands: Vec<u16>,
    entries: Vec<u16>,
    bands: Vec<[f32; 2]>,
}

/// Files footprints the way the prototype does, then packs the directory.
fn file_directory(feet: &[FootBuild], ground: &GroundBuilt, ranges: &[[f32; 2]]) -> Option<Directory> {
    if feet.is_empty() {
        return None;
    }
    let mut side = CELL_M;
    let (inv_side, origin, dims) = loop {
        let inv = 1.0 / side;
        let mut lo = [i32::MAX; 2];
        let mut hi = [i32::MIN; 2];
        for foot in feet {
            let b = &foot.bounds;
            if b.iter().any(|v| (v * inv).abs() > MAX_CELL) {
                return None;
            }
            lo = [lo[0].min(cell_of(inv, b[0])), lo[1].min(cell_of(inv, b[2]))];
            hi = [hi[0].max(cell_of(inv, b[1])), hi[1].max(cell_of(inv, b[3]))];
        }
        let span = |axis: usize| (i64::from(hi[axis]) - i64::from(lo[axis])) as u64 + 1;
        let (w, d) = (span(0), span(1));
        if w * d <= MAX_CELLS {
            break (inv, lo, [w as u32, d as u32]);
        }
        side *= 2.0;
        if side > 65_536.0 {
            return None;
        }
    };
    let width = dims[0] as usize;
    let side_f = f64::from(side);
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    for (at, foot) in feet.iter().enumerate() {
        let b = &foot.bounds;
        let x0 = (cell_of(inv_side, b[0]) - origin[0]) as usize;
        let x1 = (cell_of(inv_side, b[1]) - origin[0]) as usize;
        let z0 = (cell_of(inv_side, b[2]) - origin[1]) as usize;
        let z1 = (cell_of(inv_side, b[3]) - origin[1]) as usize;
        for cz in z0..=z1 {
            for cx in x0..=x1 {
                let x = (f64::from(origin[0]) + cx as f64) * side_f;
                let z = (f64::from(origin[1]) + cz as f64) * side_f;
                let entry = match meet(&foot.edges, b, x, z, side_f) {
                    Meet::Never => continue,
                    Meet::Partial => at as u32,
                    Meet::Covers => at as u32 | (1u32 << 31),
                };
                pairs.push(((cz * width + cx) as u32, entry));
            }
        }
        if pairs.len() > MAX_PAIRS {
            return None;
        }
    }
    let cell_count = width * dims[1] as usize;
    let mut starts = vec![0u32; cell_count + 1];
    for &(cell, _) in &pairs {
        starts[cell as usize] += 1;
    }
    let mut at = 0u32;
    for slot in &mut starts {
        let n = *slot;
        *slot = at;
        at += n;
    }
    let mut cursor = starts.clone();
    let mut list = vec![0u32; pairs.len()];
    for &(cell, entry) in &pairs {
        let slot = &mut cursor[cell as usize];
        list[*slot as usize] = entry;
        *slot += 1;
    }
    let mut cell_band = vec![0u16; cell_count];
    let mut bands = vec![UNKNOWN_BAND];
    let mut numbers: BTreeMap<[u32; 2], u16> = BTreeMap::new();
    for cz in 0..dims[1] as usize {
        for cx in 0..width {
            let cell = cz * width + cx;
            if starts[cell] == starts[cell + 1] {
                continue;
            }
            let x0 = (origin[0] as f32 + cx as f32) * side;
            let z0 = (origin[1] as f32 + cz as f32) * side;
            let band = band_over(ground, ranges, [x0, x0 + side], [z0, z0 + side]);
            let key = band.map(f32::to_bits);
            if key == UNKNOWN_BAND.map(f32::to_bits) {
                continue;
            }
            let number = match numbers.get(&key) {
                Some(&number) => number,
                None => {
                    let Ok(number) = u16::try_from(bands.len()) else {
                        continue;
                    };
                    numbers.insert(key, number);
                    bands.push(band);
                    number
                }
            };
            cell_band[cell] = number;
        }
    }
    let blocks = [dims[0].div_ceil(BLOCK), dims[1].div_ceil(BLOCK)];
    let mut masks = Vec::new();
    let mut bases = Vec::new();
    let mut cell_starts = Vec::new();
    let mut cell_bands = Vec::new();
    let mut entries = Vec::new();
    for bz in 0..blocks[1] {
        for bx in 0..blocks[0] {
            let mut mask = 0u64;
            bases.push(cell_starts.len() as u32);
            for cz in 0..BLOCK {
                for cx in 0..BLOCK {
                    let gx = bx * BLOCK + cx;
                    let gz = bz * BLOCK + cz;
                    if gx >= dims[0] || gz >= dims[1] {
                        continue;
                    }
                    let cell = (gz * dims[0] + gx) as usize;
                    let from = starts[cell] as usize;
                    let to = starts[cell + 1] as usize;
                    if to > from {
                        mask |= 1u64 << (cz * BLOCK + cx);
                        cell_starts.push(entries.len() as u32);
                        cell_bands.push(cell_band[cell]);
                        for &entry in &list[from..to] {
                            let covers = entry & (1u32 << 31) != 0;
                            let idx = (entry & !(1u32 << 31)) as u16;
                            entries.push(idx | if covers { COVERS_BIT } else { 0 });
                        }
                    }
                }
            }
            masks.push(mask);
        }
    }
    cell_starts.push(entries.len() as u32);
    Some(Directory {
        origin,
        dims,
        inv_side,
        side,
        masks: fitted(masks),
        bases: fitted(bases),
        cell_starts: fitted(cell_starts),
        cell_bands: fitted(cell_bands),
        entries: fitted(entries),
        bands: fitted(bands),
    })
}

/// Builds the packed pages of a canonical section. Counts may still include tile borders; the
/// builder strips a copy. The mirror is left out, and the ground tables are still written, when
/// a record would not fit the packed widths.
#[must_use]
pub(crate) fn build(cooked: &WorldGeomCooked) -> PackedPages {
    let mut stripped = cooked.clone();
    compact_border_counts(&mut stripped);
    let ground = ground_tables(&stripped);
    let mut feet: Vec<FootBuild> = Vec::new();
    let mut index: BTreeMap<FootKey, u32> = BTreeMap::new();
    let mut keys: Vec<[[i32; 3]; 3]> = Vec::new();
    let mut order: Vec<(u16, u32, usize, usize)> = Vec::new();
    for (tile_i, tile) in stripped.tiles.iter().enumerate() {
        for (local, tri) in tile.triangles.iter().enumerate() {
            if tri.kind == TriKind::Floor || tri.kind == TriKind::Roof {
                order.push((tri.layer, tri.index, tile_i, local));
            }
        }
    }
    order.sort_by_key(|row| (row.0, row.1));
    for &(_, _, tile_i, local) in &order {
        if tile_i > usize::from(u16::MAX) || local > usize::from(u16::MAX) {
            return pages_from_ground(cooked, ground, false);
        }
        let id = ((tile_i as u32) << 16) | (local as u32);
        let tile = &stripped.tiles[tile_i];
        let t = &tile.triangles[local];
        let geom = match xz_geom(tile.origin_mm, t) {
            Ok(geom) => geom,
            Err(XzFail::NonFinite) => return pages_from_ground(cooked, ground, false),
            Err(XzFail::Degenerate) => continue,
        };
        let foot = match index.get(&geom.key) {
            Some(&foot) => foot as usize,
            None => {
                let Some(foot) = u32::try_from(feet.len()).ok() else {
                    return pages_from_ground(cooked, ground, false);
                };
                index.insert(geom.key, foot);
                feet.push(FootBuild {
                    edges: geom.edges,
                    bounds: geom.bounds,
                    rival: [NONE; 3],
                    edge_no: [0; 3],
                    owner: geom.owner,
                    kinds: 0,
                    members: Vec::new(),
                    rep: id,
                });
                foot as usize
            }
        };
        let kind = if t.kind == TriKind::Roof {
            LID_KIND
        } else {
            FLOOR_KIND
        };
        feet[foot].kinds |= kind;
        let Some(pos) = u32::try_from(keys.len()).ok() else {
            return pages_from_ground(cooked, ground, false);
        };
        keys.push(canonical_mm_key(geom.full));
        if kind == LID_KIND || t.flags & TRI_FLAG_NO_SUPPORT == 0 {
            if t.section == Some(SECTION_NONE) {
                return pages_from_ground(cooked, ground, false);
            }
            feet[foot].members.push(MemBuild { pos, id });
        }
    }
    if feet.len() > MAX_FOOTS || keys.len() >= NONE as usize {
        return pages_from_ground(cooked, ground, false);
    }
    find_rivals(&mut feet);
    let mut members_n = 0usize;
    for foot in &feet {
        if foot.members.len() > MAX_STACK {
            return pages_from_ground(cooked, ground, false);
        }
        members_n += foot.members.len();
        if foot.edge_no.iter().any(|n| *n > u32::from(u16::MAX))
            || foot
                .rival
                .iter()
                .any(|r| *r > u32::from(u16::MAX) && *r != NONE && *r != MANY)
        {
            return pages_from_ground(cooked, ground, false);
        }
    }
    if members_n > usize::from(u16::MAX) {
        return pages_from_ground(cooked, ground, false);
    }
    for foot in &mut feet {
        for edge in &mut foot.edges {
            if edge.owned {
                edge.dx = -edge.dx;
                edge.dz = -edge.dz;
            }
        }
    }
    let ranges = crate::query_pyramid::HeightPyramid::build(&stripped, None)
        .levels
        .into_iter()
        .next()
        .map(|level| level.ranges)
        .unwrap_or_default();
    let Some(dir) = file_directory(&feet, &ground, &ranges) else {
        // An empty mirror is enabled (there is nothing to miss). A mesh that does not fit is not.
        return pages_from_ground(cooked, ground, feet.is_empty());
    };
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    sorted.dedup();
    let mut footprints = Vec::with_capacity(feet.len());
    let mut members = Vec::with_capacity(members_n);
    for foot in &feet {
        let first = members.len() as u16;
        for member in &foot.members {
            let rank = sorted
                .binary_search(&keys[member.pos as usize])
                .map_or(0, |rank| rank as u32);
            members.push(ResMember {
                rank,
                pos: member.pos,
                id: member.id,
            });
        }
        let rival = [
            rival_u16(foot.rival[0]),
            rival_u16(foot.rival[1]),
            rival_u16(foot.rival[2]),
        ];
        footprints.push(ResFoot {
            id: foot.rep,
            rival,
            edge: [
                foot.edge_no[0] as u16,
                foot.edge_no[1] as u16,
                foot.edge_no[2] as u16,
            ],
            first,
            pack: pack_bits(foot.members.len() as u16, foot.owner, foot.kinds),
        });
    }
    PackedPages {
        footprints: fitted(footprints),
        members: fitted(members),
        origin: dir.origin,
        cells: dir.dims,
        blocks: [dir.dims[0].div_ceil(BLOCK), dir.dims[1].div_ceil(BLOCK)],
        masks: dir.masks,
        bases: dir.bases,
        cell_starts: dir.cell_starts,
        cell_bands: dir.cell_bands,
        entries: dir.entries,
        bands: dir.bands,
        inv_side: dir.inv_side,
        side: dir.side,
        same_height_m: cooked.settings.same_height_m,
        lid_gap_m: cooked.settings.lid_gap_m,
        flags: FLAG_ENABLED | runs_flag(cooked.settings.same_height_m),
    }
}

fn rival_u16(rival: u32) -> u16 {
    match rival {
        NONE => RIVAL_NONE,
        MANY => RIVAL_MANY,
        other => other as u16,
    }
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_f32(out: &mut Vec<u8>, v: f32) {
    out.extend_from_slice(&v.to_bits().to_le_bytes());
}
fn align4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// Ground-tile records and pinned-cell words the pages body stores. The load checks them and
/// does not keep them (ADR-10448). The same strip and the same tables [`build`] uses.
pub(crate) fn ground_records(cooked: &WorldGeomCooked) -> (Vec<GroundTileRec>, Vec<u64>) {
    let mut stripped = cooked.clone();
    compact_border_counts(&mut stripped);
    let ground = ground_tables(&stripped);
    (ground.tiles, ground.pinned)
}

/// The pages body. The caller hashes it in 64 KiB blocks. Edge endpoints and member planes are
/// rebuilt from the cooked triangles, so the body matches the records [`build`] used to derive.
pub(crate) fn encode_body(cooked: &WorldGeomCooked, pages: &PackedPages) -> Result<Vec<u8>, GeomLoadError> {
    let (tiles, pinned) = ground_records(cooked);
    let mut out = Vec::new();
    push_u32(&mut out, pages.footprints.len() as u32);
    push_u32(&mut out, pages.members.len() as u32);
    push_i32(&mut out, pages.origin[0]);
    push_i32(&mut out, pages.origin[1]);
    push_u32(&mut out, pages.cells[0]);
    push_u32(&mut out, pages.cells[1]);
    push_u32(&mut out, pages.blocks[0]);
    push_u32(&mut out, pages.blocks[1]);
    let occupied = pages.cell_bands.len() as u32;
    push_u32(&mut out, occupied);
    push_u32(&mut out, pages.entries.len() as u32);
    push_u32(&mut out, pages.bands.len() as u32);
    push_u32(&mut out, 0);
    push_u32(&mut out, tiles.len() as u32);
    push_u32(&mut out, pinned.len() as u32);
    push_u32(&mut out, pages.inv_side.to_bits());
    push_u32(&mut out, pages.same_height_m.to_bits());
    push_u32(&mut out, pages.lid_gap_m.to_bits());
    push_u32(&mut out, pages.flags);
    push_u32(&mut out, pages.side.to_bits());
    push_u32(&mut out, 0);
    for foot in &pages.footprints {
        let (origin, tri) =
            tri_at(cooked, foot.id).ok_or_else(|| corrupt("a footprint names no cooked triangle"))?;
        let geom = xz_geom(origin, tri).map_err(|_| corrupt("a footprint triangle has no plane"))?;
        for i in 0..3 {
            push_f32(&mut out, geom.edges[i].lo_x);
        }
        for i in 0..3 {
            push_f32(&mut out, geom.edges[i].lo_z);
        }
        for i in 0..3 {
            push_f32(&mut out, geom.edges[i].hi_x);
        }
        for i in 0..3 {
            push_f32(&mut out, geom.edges[i].hi_z);
        }
        for v in foot.rival {
            push_u16(&mut out, v);
        }
        for v in foot.edge {
            push_u16(&mut out, v);
        }
        push_u16(&mut out, foot.first);
        push_u16(&mut out, foot.pack);
    }
    for member in &pages.members {
        let (origin, tri) =
            tri_at(cooked, member.id).ok_or_else(|| corrupt("a member names no cooked triangle"))?;
        let geom = xz_geom(origin, tri).map_err(|_| corrupt("a member triangle has no plane"))?;
        for v in geom.n {
            push_f32(&mut out, v);
        }
        for v in geom.anchor {
            push_f32(&mut out, v);
        }
        push_u32(&mut out, member.rank);
        push_u32(&mut out, member.pos);
        push_u32(&mut out, tri.index);
        push_u16(&mut out, tri.layer);
        push_u16(&mut out, tri.material);
        push_u16(&mut out, tri.section.unwrap_or(SECTION_NONE));
        let kind = if tri.kind == TriKind::Roof {
            LID_KIND
        } else {
            FLOOR_KIND
        };
        out.push(kind);
        out.extend_from_slice(&[0u8; 5]);
    }
    for mask in &pages.masks {
        push_u64(&mut out, *mask);
    }
    for base in &pages.bases {
        push_u32(&mut out, *base);
    }
    for start in &pages.cell_starts {
        push_u32(&mut out, *start);
    }
    for band in &pages.cell_bands {
        push_u16(&mut out, *band);
    }
    align4(&mut out);
    for entry in &pages.entries {
        push_u16(&mut out, *entry);
    }
    align4(&mut out);
    for band in &pages.bands {
        push_f32(&mut out, band[0]);
        push_f32(&mut out, band[1]);
    }
    for tile in &tiles {
        push_u32(&mut out, tile.cols);
        push_u32(&mut out, tile.cut);
        push_u32(&mut out, tile.pinned);
        out.push(tile.level);
        out.extend_from_slice(&[0, 0, 0]);
    }
    for word in &pinned {
        push_u64(&mut out, *word);
    }
    u32::try_from(out.len()).map_err(|_| corrupt("the pages body is 4 GiB or more"))?;
    Ok(out)
}

struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, at: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], GeomLoadError> {
        let end = self
            .at
            .checked_add(n)
            .ok_or_else(|| corrupt("pages body length overflow"))?;
        let bytes = self
            .buf
            .get(self.at..end)
            .ok_or_else(|| corrupt("pages body ended early"))?;
        self.at = end;
        Ok(bytes)
    }
    fn u8(&mut self) -> Result<u8, GeomLoadError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, GeomLoadError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, GeomLoadError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i32(&mut self) -> Result<i32, GeomLoadError> {
        Ok(self.u32()? as i32)
    }
    fn u64(&mut self) -> Result<u64, GeomLoadError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }
    fn f32(&mut self) -> Result<f32, GeomLoadError> {
        Ok(f32::from_bits(self.u32()?))
    }
    fn align4(&mut self) -> Result<(), GeomLoadError> {
        while !self.at.is_multiple_of(4) {
            if self.u8()? != 0 {
                return Err(corrupt("pages body pad is not zero"));
            }
        }
        Ok(())
    }
}

fn owned_cols(cooked: &WorldGeomCooked, tile: usize) -> Option<u32> {
    let level = *cooked.tile_levels.get(tile)?;
    if level >= 16 {
        return None;
    }
    let per_side = cooked.lattice.tiles_per_side();
    let tile_shift = u32::from(cooked.lattice.ground_tile_cells).trailing_zeros();
    let cells = cooked.lattice.lattice_n.saturating_sub(1);
    let (a, b) = ((tile as u32) % per_side, (tile as u32) / per_side);
    let _ = b;
    let start = a << tile_shift;
    let end = (start + (1 << tile_shift)).min(cells);
    let full_cols = ((end - start) >> level) + 1;
    Some(full_cols - u32::from(a + 1 != per_side))
}

fn tile_cell_span(cooked: &WorldGeomCooked, a: u32, level: u8) -> (u32, u32) {
    let tile_shift = u32::from(cooked.lattice.ground_tile_cells).trailing_zeros();
    let cells = cooked.lattice.lattice_n.saturating_sub(1);
    let start = a << tile_shift;
    let end = (start + (1 << tile_shift)).min(cells);
    let level = u32::from(level);
    ((end - start) >> level, end - start)
}

/// Checks every index a query reads and returns the packed pages. The caller has already checked
/// the body's block hashes.
pub(crate) fn decode_body(cooked: &WorldGeomCooked, body: &[u8]) -> Result<PackedPages, GeomLoadError> {
    let mut r = Reader::new(body);
    let footprint_count = r.u32()? as usize;
    let member_count = r.u32()? as usize;
    let origin = [r.i32()?, r.i32()?];
    let cells = [r.u32()?, r.u32()?];
    let blocks = [r.u32()?, r.u32()?];
    let occupied = r.u32()? as usize;
    let entry_count = r.u32()? as usize;
    let band_count = r.u32()? as usize;
    let axis_len = r.u32()? as usize;
    let tile_count = r.u32()? as usize;
    let pinned_words = r.u32()? as usize;
    let inv_side = r.f32()?;
    let same_height_m = r.f32()?;
    let lid_gap_m = r.f32()?;
    let flags = r.u32()?;
    let side = r.f32()?;
    let reserved = r.u32()?;
    if reserved != 0 {
        return Err(corrupt("pages header reserved word is not zero"));
    }
    if flags & !(FLAG_ENABLED | FLAG_RUNS) != 0 {
        return Err(corrupt("pages header has an unknown flag"));
    }
    let enabled = flags & FLAG_ENABLED != 0;
    let runs = flags & FLAG_RUNS != 0;
    if runs != (same_height_m >= 0.0) {
        return Err(corrupt("pages runs flag does not match same_height_m"));
    }
    if footprint_count > MAX_FOOTS {
        return Err(corrupt("pages footprint count does not fit a 16-bit directory"));
    }
    if member_count > usize::from(u16::MAX) {
        return Err(corrupt("pages member count does not fit a footprint"));
    }
    if entry_count > MAX_PAIRS {
        return Err(corrupt("pages directory has too many entries"));
    }
    let cell_product = u64::from(cells[0]) * u64::from(cells[1]);
    if cell_product > MAX_CELLS {
        return Err(corrupt("pages directory has too many cells"));
    }
    if blocks[0] != cells[0].div_ceil(BLOCK) || blocks[1] != cells[1].div_ceil(BLOCK) {
        return Err(corrupt("pages block counts do not match the cells"));
    }
    let block_count = blocks[0] as usize * blocks[1] as usize;
    let both_zero = inv_side == 0.0 && side == 0.0;
    let product_one = inv_side * side == 1.0;
    if !both_zero && !product_one {
        return Err(corrupt("pages cell side is not the reciprocal of inv_side"));
    }
    if both_zero && (cells[0] != 0 || cells[1] != 0 || occupied != 0) {
        return Err(corrupt("pages directory is not empty when the cell side is zero"));
    }
    if !enabled && (footprint_count != 0 || member_count != 0 || occupied != 0) {
        return Err(corrupt("disabled pages still name a mirror"));
    }
    if enabled && footprint_count > 0 && cell_product == 0 {
        return Err(corrupt("pages with footprints have no directory"));
    }
    if enabled && footprint_count == 0 && (cell_product != 0 || occupied != 0) {
        return Err(corrupt("an empty mirror still has a directory"));
    }
    if occupied > 0 && band_count == 0 {
        return Err(corrupt("an occupied directory cell has no band table"));
    }
    let per_side = cooked.lattice.tiles_per_side();
    let tiles_n = per_side as usize * per_side as usize;
    if axis_len != 0 {
        return Err(corrupt("pages axis is stored; positions are the lattice"));
    }
    if tile_count != tiles_n {
        return Err(corrupt("pages ground tile count is not the lattice"));
    }
    if occupied as u64 > cell_product {
        return Err(corrupt("pages directory has more occupied cells than cells"));
    }
    // The tables' sizes on the wire, checked together before any of them is allocated: a header is
    // a few bytes and can name 2^32 rows.
    let tables = [
        (footprint_count, 64),
        (member_count, 48),
        (block_count, 12),
        (occupied + 1, 4),
        (occupied, 2),
        (entry_count, 2),
        (band_count, 8),
        (tile_count, 16),
        (pinned_words, 8),
    ];
    let need: u64 = tables.iter().map(|(rows, size)| *rows as u64 * size).sum();
    if need > (body.len() - r.at) as u64 {
        return Err(corrupt("pages body ended early"));
    }
    let mut footprints = Vec::with_capacity(footprint_count);
    for _ in 0..footprint_count {
        let mut lo_x = [0.0; 3];
        let mut lo_z = [0.0; 3];
        let mut hi_x = [0.0; 3];
        let mut hi_z = [0.0; 3];
        for v in &mut lo_x {
            *v = r.f32()?;
        }
        for v in &mut lo_z {
            *v = r.f32()?;
        }
        for v in &mut hi_x {
            *v = r.f32()?;
        }
        for v in &mut hi_z {
            *v = r.f32()?;
        }
        let mut rival = [0u16; 3];
        let mut edge = [0u16; 3];
        for v in &mut rival {
            *v = r.u16()?;
        }
        for v in &mut edge {
            *v = r.u16()?;
        }
        let first = r.u16()?;
        let pack = r.u16()?;
        if pack & COVERS_BIT != 0 {
            return Err(corrupt("a footprint pack word has bit 15 set"));
        }
        let (count, _, _) = unpack_pack(pack);
        if count > MAX_STACK as u16 {
            return Err(corrupt("a footprint names more than 1023 members"));
        }
        let end = u32::from(first) + u32::from(count);
        if end > member_count as u32 {
            return Err(corrupt("a footprint's members run past the member table"));
        }
        for rival in rival {
            if rival != RIVAL_NONE && rival != RIVAL_MANY && usize::from(rival) >= footprint_count {
                return Err(corrupt("a footprint rival is out of range"));
            }
        }
        footprints.push(FootRec {
            lo_x,
            lo_z,
            hi_x,
            hi_z,
            rival,
            edge,
            first,
            pack,
        });
    }
    let mut known = BTreeSet::new();
    for tile in &cooked.tiles {
        for tri in &tile.triangles {
            known.insert((tri.layer, tri.index));
        }
    }
    let mut members = Vec::with_capacity(member_count);
    for _ in 0..member_count {
        let mut n = [0.0; 3];
        let mut anchor = [0.0; 3];
        for v in &mut n {
            *v = r.f32()?;
        }
        for v in &mut anchor {
            *v = r.f32()?;
        }
        let rank = r.u32()?;
        let pos = r.u32()?;
        let triangle = r.u32()?;
        let layer = r.u16()?;
        let material = r.u16()?;
        let section = r.u16()?;
        let kind = r.u8()?;
        let mut pad = [0u8; 5];
        for b in &mut pad {
            *b = r.u8()?;
        }
        if pad != [0; 5] {
            return Err(corrupt("a member pad byte is not zero"));
        }
        if kind != FLOOR_KIND && kind != LID_KIND {
            return Err(corrupt("a member kind is not a floor or a roof"));
        }
        if !known.contains(&(layer, triangle)) {
            return Err(corrupt("a member names a triangle the section does not have"));
        }
        if section != SECTION_NONE && usize::from(section) >= cooked.sections.len() {
            return Err(corrupt("a member section is out of range"));
        }
        members.push(MemberRec {
            n,
            anchor,
            rank,
            pos,
            triangle,
            layer,
            material,
            section,
            kind,
            pad,
        });
    }
    let mut masks = Vec::with_capacity(block_count);
    for _ in 0..block_count {
        masks.push(r.u64()?);
    }
    let mut bases = Vec::with_capacity(block_count);
    for _ in 0..block_count {
        bases.push(r.u32()?);
    }
    let mut cell_starts = Vec::with_capacity(occupied + 1);
    for _ in 0..occupied + 1 {
        cell_starts.push(r.u32()?);
    }
    let mut cell_bands = Vec::with_capacity(occupied);
    for _ in 0..occupied {
        cell_bands.push(r.u16()?);
    }
    r.align4()?;
    let mut entries = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        entries.push(r.u16()?);
    }
    r.align4()?;
    let mut bands = Vec::with_capacity(band_count);
    for _ in 0..band_count {
        bands.push([r.f32()?, r.f32()?]);
    }
    let mut tiles = Vec::with_capacity(tile_count);
    for _ in 0..tile_count {
        let cols = r.u32()?;
        let cut = r.u32()?;
        let pinned = r.u32()?;
        let level = r.u8()?;
        let mut pad = [0u8; 3];
        for b in &mut pad {
            *b = r.u8()?;
        }
        if pad != [0; 3] {
            return Err(corrupt("a ground tile pad byte is not zero"));
        }
        tiles.push(GroundTileRec {
            cols,
            cut,
            pinned,
            level,
        });
    }
    // Pinned words are checked for length by `check_ground` and then dropped. The lattice
    // rebuilds them; the body still has to be consumed so a short body is `geom_corrupt`.
    for _ in 0..pinned_words {
        let _ = r.u64()?;
    }
    if r.at != body.len() {
        return Err(corrupt("pages body has trailing bytes"));
    }
    check_directory(&DirectoryCheck {
        masks: &masks,
        bases: &bases,
        cell_starts: &cell_starts,
        cell_bands: &cell_bands,
        entries: &entries,
        cells,
        blocks,
        band_count,
        footprint_count,
    })?;
    check_ground(cooked, &tiles, pinned_words)?;
    let (footprints, members) = resident_mirror(cooked, &footprints, &members)?;
    Ok(PackedPages {
        footprints,
        members,
        origin,
        cells,
        blocks,
        masks: fitted(masks),
        bases: fitted(bases),
        cell_starts: fitted(cell_starts),
        cell_bands: fitted(cell_bands),
        entries: fitted(entries),
        bands: fitted(bands),
        inv_side,
        side,
        same_height_m,
        lid_gap_m,
        flags,
    })
}

fn edge_bits(edges: &[EdgeRec; 3]) -> [u32; 12] {
    let mut out = [0u32; 12];
    for i in 0..3 {
        out[i] = edges[i].lo_x.to_bits();
        out[3 + i] = edges[i].lo_z.to_bits();
        out[6 + i] = edges[i].hi_x.to_bits();
        out[9 + i] = edges[i].hi_z.to_bits();
    }
    out
}

fn wire_edge_bits(foot: &FootRec) -> [u32; 12] {
    let mut out = [0u32; 12];
    for i in 0..3 {
        out[i] = foot.lo_x[i].to_bits();
        out[3 + i] = foot.lo_z[i].to_bits();
        out[6 + i] = foot.hi_x[i].to_bits();
        out[9 + i] = foot.hi_z[i].to_bits();
    }
    out
}

type MemberKey = (u16, u32, [u32; 3], [u32; 3], u16, u16, u8);

/// Resolves each wire record to the cooked triangle it was built from. The lowest packed id wins
/// when two triangles carry the same plane and the same `TriRef`, which keeps the choice stable.
fn resident_mirror(
    cooked: &WorldGeomCooked,
    feet: &[FootRec],
    members: &[MemberRec],
) -> Result<(Vec<ResFoot>, Vec<ResMember>), GeomLoadError> {
    let mut by_member: BTreeMap<MemberKey, u32> = BTreeMap::new();
    let mut by_foot: BTreeMap<([u32; 12], u8), u32> = BTreeMap::new();
    for (tile_i, tile) in cooked.tiles.iter().enumerate() {
        for (local, tri) in tile.triangles.iter().enumerate() {
            if tri.kind != TriKind::Floor && tri.kind != TriKind::Roof {
                continue;
            }
            if tile_i > usize::from(u16::MAX) || local > usize::from(u16::MAX) {
                return Err(corrupt("a cooked tile has more triangles than a packed id holds"));
            }
            let Ok(geom) = xz_geom(tile.origin_mm, tri) else {
                continue;
            };
            let id = ((tile_i as u32) << 16) | (local as u32);
            let kind = if tri.kind == TriKind::Roof {
                LID_KIND
            } else {
                FLOOR_KIND
            };
            let key = (
                tri.layer,
                tri.index,
                geom.n.map(f32::to_bits),
                geom.anchor.map(f32::to_bits),
                tri.material,
                tri.section.unwrap_or(SECTION_NONE),
                kind,
            );
            by_member.entry(key).or_insert(id);
            by_foot.entry((edge_bits(&geom.edges), geom.owner)).or_insert(id);
        }
    }
    let mut out_members = Vec::with_capacity(members.len());
    for member in members {
        let key = (
            member.layer,
            member.triangle,
            member.n.map(f32::to_bits),
            member.anchor.map(f32::to_bits),
            member.material,
            member.section,
            member.kind,
        );
        let Some(&id) = by_member.get(&key) else {
            return Err(corrupt("a member's plane does not match its cooked triangle"));
        };
        out_members.push(ResMember {
            rank: member.rank,
            pos: member.pos,
            id,
        });
    }
    let mut out_feet = Vec::with_capacity(feet.len());
    for foot in feet {
        let (count, owner, _) = unpack_pack(foot.pack);
        let bits = wire_edge_bits(foot);
        let from_member = if count > 0 {
            out_members.get(usize::from(foot.first)).and_then(|member| {
                let (origin, tri) = tri_at(cooked, member.id)?;
                let geom = xz_geom(origin, tri).ok()?;
                (geom.owner == owner && edge_bits(&geom.edges) == bits).then_some(member.id)
            })
        } else {
            None
        };
        let id = match from_member {
            Some(id) => id,
            None => by_foot
                .get(&(bits, owner))
                .copied()
                .ok_or_else(|| corrupt("a footprint's edges do not match a cooked triangle"))?,
        };
        out_feet.push(ResFoot {
            id,
            rival: foot.rival,
            edge: foot.edge,
            first: foot.first,
            pack: foot.pack,
        });
    }
    Ok((fitted(out_feet), fitted(out_members)))
}

#[derive(Clone, Copy)]
struct DirectoryCheck<'a> {
    masks: &'a [u64],
    bases: &'a [u32],
    cell_starts: &'a [u32],
    cell_bands: &'a [u16],
    entries: &'a [u16],
    cells: [u32; 2],
    blocks: [u32; 2],
    band_count: usize,
    footprint_count: usize,
}

fn check_directory(dir: &DirectoryCheck<'_>) -> Result<(), GeomLoadError> {
    let DirectoryCheck {
        masks,
        bases,
        cell_starts,
        cell_bands,
        entries,
        cells,
        blocks,
        band_count,
        footprint_count,
    } = *dir;
    let occupied = cell_bands.len();
    if cell_starts.len() != occupied + 1 {
        return Err(corrupt("pages cell starts do not match the occupied count"));
    }
    if masks.len() != bases.len() {
        return Err(corrupt("pages block masks and bases differ in length"));
    }
    let mut seen = 0u32;
    if !bases.is_empty() && bases[0] != 0 {
        return Err(corrupt("pages directory base does not start at zero"));
    }
    for bz in 0..blocks[1] {
        for bx in 0..blocks[0] {
            let block = (bz * blocks[0] + bx) as usize;
            let mask = masks[block];
            let base = bases[block];
            if base != seen {
                return Err(corrupt("pages directory bases are not the popcount prefix"));
            }
            let mut pop = 0u32;
            for bit in 0..64 {
                let cz = bit / 8;
                let cx = bit % 8;
                let gx = bx * BLOCK + cx;
                let gz = bz * BLOCK + cz;
                let inside = gx < cells[0] && gz < cells[1];
                let set = (mask >> bit) & 1 == 1;
                if set && !inside {
                    return Err(corrupt("a pages directory bit points outside the grid"));
                }
                if set {
                    pop += 1;
                }
            }
            seen += pop;
        }
    }
    if seen != occupied as u32 {
        return Err(corrupt("pages directory masks do not sum to the occupied count"));
    }
    if cell_starts.first().copied() != Some(0) {
        return Err(corrupt("pages cell starts do not begin at zero"));
    }
    for w in cell_starts.windows(2) {
        if w[1] <= w[0] {
            return Err(corrupt("pages cell starts are not strictly increasing"));
        }
    }
    if cell_starts.last().copied() != Some(entries.len() as u32) {
        return Err(corrupt("pages cell starts do not end at the entry count"));
    }
    for &band in cell_bands {
        if usize::from(band) >= band_count {
            return Err(corrupt("a pages cell band is out of range"));
        }
    }
    for &entry in entries {
        let idx = usize::from(entry & !COVERS_BIT);
        if idx >= footprint_count {
            return Err(corrupt("a pages directory entry is out of range"));
        }
    }
    let mut at = 0usize;
    for bz in 0..blocks[1] {
        for bx in 0..blocks[0] {
            let block = (bz * blocks[0] + bx) as usize;
            let mask = masks[block];
            for bit in 0..64 {
                if (mask >> bit) & 1 == 0 {
                    continue;
                }
                let from = cell_starts[at] as usize;
                let to = cell_starts[at + 1] as usize;
                if entries.get(from..to).is_none() {
                    return Err(corrupt("a pages cell's entries run past the entry table"));
                }
                at += 1;
            }
        }
    }
    Ok(())
}

fn check_ground(
    cooked: &WorldGeomCooked,
    tiles: &[GroundTileRec],
    pinned_words: usize,
) -> Result<(), GeomLoadError> {
    let per_side = cooked.lattice.tiles_per_side();
    let bits = pinned_words as u64 * 64;
    for (tile, rec) in tiles.iter().enumerate() {
        let stored_level = cooked.tile_levels.get(tile).copied().unwrap_or(255);
        if rec.level != stored_level {
            return Err(corrupt(format!("pages ground tile {tile} level does not match")));
        }
        match owned_cols(cooked, tile) {
            Some(cols) if rec.cols == cols || rec.cols == 0 => {}
            None if rec.cols == 0 => {}
            _ => {
                return Err(corrupt(format!(
                    "pages ground tile {tile} row length is not the owned length"
                )));
            }
        }
        if rec.cut != NONE {
            let Some(bitmap) = cooked.cut_bitmaps.get(rec.cut as usize) else {
                return Err(corrupt(format!(
                    "pages ground tile {tile} cut bitmap is out of range"
                )));
            };
            if bitmap.tile != tile as u32 {
                return Err(corrupt(format!(
                    "pages ground tile {tile} cut bitmap names another tile"
                )));
            }
        }
        let (a, b) = ((tile as u32) % per_side, (tile as u32) / per_side);
        let (nc, _) = tile_cell_span(cooked, a, rec.level);
        let (nr, _) = tile_cell_span(cooked, b, rec.level);
        if rec.pinned == NONE {
            continue;
        }
        if nc == 0 || nr == 0 {
            return Err(corrupt(format!(
                "pages ground tile {tile} pins an empty cell grid"
            )));
        }
        let need = u64::from(rec.pinned) + u64::from(nc) * u64::from(nr);
        if need > bits {
            return Err(corrupt(format!(
                "pages ground tile {tile} pinned bits run past the table"
            )));
        }
    }
    Ok(())
}

/// The dense directory the prototype query reads: cell starts (one sentinel), a band per cell, and
/// the row-major entry list with the cover flag in bit 31.
#[cfg(feature = "support_pages")]
#[must_use]
pub(crate) fn dense_directory(pages: &PackedPages) -> (Vec<u32>, Vec<u16>, Vec<u32>) {
    let (w, d) = (pages.cells[0] as usize, pages.cells[1] as usize);
    let n = w.saturating_mul(d);
    if n == 0 {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let mut ranges = vec![(0u32, 0u32); n];
    let mut band_of = vec![0u16; n];
    let mut occ = 0usize;
    for bz in 0..pages.blocks[1] as usize {
        for bx in 0..pages.blocks[0] as usize {
            let block = bz * pages.blocks[0] as usize + bx;
            let Some(&mask) = pages.masks.get(block) else {
                continue;
            };
            for bit in 0..64u32 {
                if (mask >> bit) & 1 == 0 {
                    continue;
                }
                let cx = (bit % BLOCK) as usize;
                let cz = (bit / BLOCK) as usize;
                let gx = bx * BLOCK as usize + cx;
                let gz = bz * BLOCK as usize + cz;
                if gx >= w || gz >= d {
                    occ += 1;
                    continue;
                }
                let cell = gz * w + gx;
                let from = pages.cell_starts.get(occ).copied().unwrap_or(0);
                let to = pages.cell_starts.get(occ + 1).copied().unwrap_or(from);
                ranges[cell] = (from, to);
                band_of[cell] = pages.cell_bands.get(occ).copied().unwrap_or(0);
                occ += 1;
            }
        }
    }
    let mut list = Vec::with_capacity(pages.entries.len());
    let mut starts = vec![0u32; n + 1];
    for cell in 0..n {
        starts[cell] = list.len() as u32;
        let (from, to) = ranges[cell];
        let Some(slice) = pages.entries.get(from as usize..to as usize) else {
            continue;
        };
        for &entry in slice {
            let idx = u32::from(entry & !COVERS_BIT);
            list.push(if entry & COVERS_BIT != 0 {
                idx | (1u32 << 31)
            } else {
                idx
            });
        }
    }
    starts[n] = list.len() as u32;
    (starts, band_of, list)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::compat::mesh::synthetic_gallery;
    use crate::cook::{CookInputs, GroundInput, cook, quantize_mesh};
    use crate::cooked::{CookedTile, CookedTriangle};

    /// A cooked section with a floor and a lid, and its pages body.
    fn gallery() -> (WorldGeomCooked, Vec<u8>) {
        let ground = GroundInput {
            lattice_n: 65,
            width_m: 1280.0,
            offset_m: 0.0,
            step_m: 0.03125,
            counts: vec![0; 65 * 65],
        };
        let mut cooked = cook(&CookInputs {
            document: b"(version:1, layers:[])",
            ground: &ground,
            terrain: None,
            read_file: &|_| Err("no source".into()),
        })
        .unwrap()
        .file
        .canonical;
        // On the positive side of both axes, so one tile holds every triangle.
        let triangles = quantize_mesh(&synthetic_gallery(6.0, 20.0, 1.0, 4.0, false).triangles)
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, t)| CookedTriangle {
                v: t.v.map(|p| [p[0] + 100_000, p[1], p[2] + 100_000]),
                kind: t.kind,
                flags: t.flags,
                layer: 0,
                index: i as u32,
                section: None,
                material: 0,
            })
            .collect();
        cooked.tiles = vec![CookedTile {
            origin_mm: [0, 0],
            triangles,
        }];
        let body = encode_body(&cooked, &build(&cooked)).unwrap();
        (cooked, body)
    }

    /// The header's table lengths are checked against the bytes that follow before a table is
    /// allocated, so a header that names 2^32 rows is refused and does not ask for the memory.
    #[test]
    fn a_table_longer_than_the_body_is_refused_before_it_is_allocated() {
        let (cooked, body) = gallery();
        assert!(decode_body(&cooked, &body).is_ok());
        // Byte offsets of the header words: occupied cells, entries, bands, pinned words.
        for (at, name, value) in [
            (32, "occupied", u32::MAX),
            (36, "entries", MAX_PAIRS as u32),
            (40, "bands", u32::MAX),
            (52, "pinned words", u32::MAX),
        ] {
            let mut bad = body.clone();
            bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
            let error = decode_body(&cooked, &bad).err();
            assert!(error.is_some(), "{name}");
        }
        // The body cut anywhere is refused too.
        for len in 0..body.len() {
            assert!(decode_body(&cooked, &body[..len]).is_err(), "{len} bytes");
        }
    }
}
