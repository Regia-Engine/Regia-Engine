// SPDX-License-Identifier: MPL-2.0
//! The integer queries inside one volume's box (spec 122 § 10): the solid test, the column, the segment walk and the
//! disc probe. The solid is where the trilinear interpolant of the stored distances is negative.
//!
//! # Number ranges
//!
//! Every bound below is for the largest legal volume: `|q| <= 2^14` (the clamp), a voxel edge `v <= 1000 < 2^10`,
//! at most 1024 lattice points per axis, an `i32` origin and `i32` query points.
//!
//! - A box coordinate lies in `-2^31 ..= 2^31 + 1023 * 1000`, so it fits `i64`, and the distance from any `i32` point
//!   to any lattice plane is below `2^33`.
//! - An interpolant is a sum of `q * weight` whose weights are not negative and add up to the product of the edges, so
//!   its size is at most `2^14` times that product: below `2^34` for a column level (`v^2`), `2^44` for a value in
//!   millimetres (`v^3`), and `2^68` for a value in 1/256 mm (`(256 v)^3`, `i128`).
//! - A segment's per-axis delta is below `2^33`, its parameter is at most `2^32`; their product, below `2^65`, and the
//!   cross products of the cell walk, below `2^66`, are taken in `i128`.

use crate::field::{brick_index, local_index};
use crate::{
    BRICK_EDGE, BrickView, DIST_CLAMP, FieldError, Material, VolumeId, VolumeSpec, Voxel, VoxelField,
};

/// Crossings a [`CrossingBuf`] holds (spec 122 § 10.2).
pub const MAX_CROSSINGS: usize = 32;
/// Horizontal probe directions of [`VoxelField::probe_disc`] (spec 122 § 10.4).
pub const PROBE_DIRS: usize = 16;
/// Probe heights of [`VoxelField::probe_disc`] (spec 122 § 10.4).
pub const PROBE_HEIGHTS: usize = 3;

/// `t_q32` of a segment's end.
const T_ONE: i64 = 1 << 32;
/// Segment positions are evaluated in 1/256 mm.
const SUB_BITS: u32 = 8;
/// Equal steps a mixed cell's parameter range is sampled in: 9 samples.
const SAMPLE_STEPS: i64 = 8;
/// Halvings of the interval that holds the first sign change.
const BISECTIONS: u32 = 10;
/// Fraction bits of [`DIRS`].
const DIR_BITS: u32 = 14;
/// `(cos, sin)` of `k * 22.5` degrees times 2^14, rounded to nearest; `cos` goes to x and `sin` to z.
const DIRS: [[i64; 2]; PROBE_DIRS] = [
    [16_384, 0],
    [15_137, 6_270],
    [11_585, 11_585],
    [6_270, 15_137],
    [0, 16_384],
    [-6_270, 15_137],
    [-11_585, 11_585],
    [-15_137, 6_270],
    [-16_384, 0],
    [-15_137, -6_270],
    [-11_585, -11_585],
    [-6_270, -15_137],
    [0, -16_384],
    [6_270, -15_137],
    [11_585, -11_585],
    [15_137, -6_270],
];

/// Which way a column passes through the surface, going up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossingKind {
    /// Solid below, air above.
    Floor,
    /// Air below, solid above.
    Roof,
}

/// One surface crossing of a vertical line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crossing {
    /// Height, millimetres (floor rounding).
    pub y_mm: i32,
    /// Floor or roof.
    pub kind: CrossingKind,
    /// The trilinear gradient of the crossing's cell at its lower and upper end, summed: direction only, from solid
    /// to air. Its y part is never 0.
    pub gradient: [i64; 3],
    /// Material of the solid lattice point nearest to the line at the solid end of the crossing's cell; a tie takes
    /// the lower z, then the lower x.
    pub material: Material,
}

/// A fixed-capacity crossing list for [`VoxelField::column`]: up to [`MAX_CROSSINGS`] crossings and an overflow flag.
/// The caller owns it and may reuse it; `column` clears it first.
#[derive(Clone, Debug)]
pub struct CrossingBuf {
    items: [Crossing; MAX_CROSSINGS],
    len: usize,
    overflowed: bool,
}

impl CrossingBuf {
    /// An empty list.
    pub const fn new() -> CrossingBuf {
        let unused = Crossing {
            y_mm: 0,
            kind: CrossingKind::Floor,
            gradient: [0; 3],
            material: Material::AIR,
        };
        CrossingBuf {
            items: [unused; MAX_CROSSINGS],
            len: 0,
            overflowed: false,
        }
    }

    /// The crossings, ascending in height.
    pub fn as_slice(&self) -> &[Crossing] {
        &self.items[..self.len]
    }

    /// True when the column had more than [`MAX_CROSSINGS`] crossings; the lowest ones are kept.
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Empties the list and resets the flag.
    pub fn clear(&mut self) {
        self.len = 0;
        self.overflowed = false;
    }

    /// Appends a crossing, or sets the flag and returns false when the list is full.
    fn push(&mut self, crossing: Crossing) -> bool {
        match self.items.get_mut(self.len) {
            Some(slot) => {
                *slot = crossing;
                self.len += 1;
                true
            }
            None => {
                self.overflowed = true;
                false
            }
        }
    }
}

impl Default for CrossingBuf {
    fn default() -> CrossingBuf {
        CrossingBuf::new()
    }
}

/// The first solid point along a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentCrossing {
    /// Fraction along `from -> to` in units of 2^-32 (0..=2^32).
    pub t_q32: u64,
    /// The point, millimetres (floor rounding).
    pub point_mm: [i32; 3],
    /// The trilinear gradient there: direction only, from solid to air. `[0, 0, 0]` where the field is flat, as in
    /// rock more than four voxels from any surface.
    pub gradient: [i64; 3],
}

/// The result of [`VoxelField::probe_disc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscPush {
    /// The pushed centre XZ, millimetres.
    pub xz_mm: [i32; 2],
    /// Probes that moved it (0: `xz_mm` equals the input).
    pub contacts: u16,
}

/// Linear interpolation times the edge: `a` at offset 0, `b` at offset `edge`.
fn lerp(a: i64, b: i64, f: i64, edge: i64) -> i64 {
    a * (edge - f) + b * f
}

/// The interpolant of a cell times `edge^3`, for a point at offsets `f` (`0 <= f <= edge`). `q` is indexed
/// `x + 2 * (y + 2 * z)`. With `edge <= 256000 < 2^18` the x stage stays below 2^32 and the y stage below 2^50.
fn trilinear(q: &[i64; 8], f: [i64; 3], edge: i64) -> i128 {
    let x = [0, 2, 4, 6].map(|i| lerp(q[i], q[i + 1], f[0], edge));
    let near = lerp(x[0], x[1], f[1], edge);
    let far = lerp(x[2], x[3], f[1], edge);
    i128::from(near) * i128::from(edge - f[2]) + i128::from(far) * i128::from(f[2])
}

/// The interpolant's gradient times `edge^3`: per axis, the corner differences (at most 2^15) weighted by the other
/// two axes, below `2^15 * 2^36 = 2^51`.
fn trilinear_gradient(q: &[i64; 8], f: [i64; 3], edge: i64) -> [i64; 3] {
    let bilinear =
        |d: [i64; 4], a: i64, b: i64| lerp(lerp(d[0], d[1], a, edge), lerp(d[2], d[3], a, edge), b, edge);
    [
        bilinear([0, 2, 4, 6].map(|i| q[i + 1] - q[i]), f[1], f[2]),
        bilinear([0, 1, 4, 5].map(|i| q[i + 2] - q[i]), f[0], f[2]),
        bilinear([0, 1, 2, 3].map(|i| q[i + 4] - q[i]), f[0], f[1]),
    ]
}

/// Integer division rounded up, for a positive divisor.
fn div_ceil(n: i128, d: i128) -> i128 {
    -(-n).div_euclid(d)
}

/// One volume of a field, with its box in `i64` millimetres.
struct Grid<'a> {
    field: &'a VoxelField,
    slots: &'a [u32],
    spec: &'a VolumeSpec,
    lo: [i64; 3],
    hi: [i64; 3],
    /// Voxel edge, millimetres.
    v: i64,
    /// The last cell index per axis (`points - 2`).
    last: [i64; 3],
}

/// The four lattice columns round a vertical line, at one level: index `x + 2 * z`.
#[derive(Clone, Copy)]
struct Level {
    q: [i64; 4],
    material: [Material; 4],
    /// The bilinear value times `v^2`.
    value: i64,
}

impl<'a> Grid<'a> {
    fn new(field: &'a VoxelField, id: VolumeId) -> Result<Grid<'a>, FieldError> {
        let vi = field.volume_index(id)?;
        let spec = &field.specs[vi];
        let (lo, hi) = spec.box_mm();
        Ok(Grid {
            field,
            slots: &field.slots[vi],
            spec,
            lo,
            hi,
            v: i64::from(spec.voxel_mm),
            last: spec.points().map(|n| i64::from(n) - 2),
        })
    }

    /// The cell and the offset in it of coordinate `p` on `axis`, or `OutOfVolume`. The top face belongs to the last
    /// cell, at offset `v`.
    fn split(&self, axis: usize, p: i64) -> Result<(i64, i64), FieldError> {
        if p < self.lo[axis] || p > self.hi[axis] {
            return Err(FieldError::OutOfVolume);
        }
        let offset = p - self.lo[axis];
        let cell = offset.div_euclid(self.v).min(self.last[axis]);
        Ok((cell, offset - cell * self.v))
    }

    fn brick(&self, brick: [u32; 3]) -> BrickView<'a> {
        self.field.view(self.slots[brick_index(self.spec.bricks, brick)])
    }

    /// The eight corner distances of a cell inside the lattice, indexed `x + 2 * (y + 2 * z)`.
    fn corners(&self, cell: [i64; 3]) -> [i64; 8] {
        // `0 <= cell <= 1022`.
        let c = cell.map(|c| c as u32);
        let brick = c.map(|c| c / BRICK_EDGE);
        let local = c.map(|c| c % BRICK_EDGE);
        let offset = |i: usize| [i & 1, (i >> 1) & 1, i >> 2].map(|b| b as u32);
        if local.iter().all(|&l| l + 1 < BRICK_EDGE) {
            return match self.brick(brick) {
                BrickView::Air => [i64::from(DIST_CLAMP); 8],
                BrickView::Solid(_) => [-i64::from(DIST_CLAMP); 8],
                BrickView::Dense(b) => std::array::from_fn(|i| {
                    let o = offset(i);
                    i64::from(b.dist[local_index([local[0] + o[0], local[1] + o[1], local[2] + o[2]])])
                }),
            };
        }
        std::array::from_fn(|i| {
            let o = offset(i);
            let p = [c[0] + o[0], c[1] + o[1], c[2] + o[2]];
            let voxel = self
                .brick(p.map(|c| c / BRICK_EDGE))
                .voxel(local_index(p.map(|c| c % BRICK_EDGE)));
            i64::from(voxel.dist)
        })
    }

    /// The first solid point of `from -> to` inside the box and the clip (spec 122 § 10.3). The points may lie past
    /// `i32` by a probe radius: every per-axis delta stays below 2^33.
    fn first_solid(
        &self,
        from: [i64; 3],
        to: [i64; 3],
        xz_clip: Option<[[i32; 2]; 2]>,
    ) -> Option<SegmentCrossing> {
        let d = [0, 1, 2].map(|a| to[a] - from[a]);
        let mut range = Range { lo: 0, hi: T_ONE };
        for a in 0..3 {
            range.at_least(from[a], d[a], self.lo[a], false);
            // `p <= hi` as `-p >= -hi`.
            range.at_least(-from[a], -d[a], -self.hi[a], false);
        }
        if let Some([min, max]) = xz_clip {
            for (a, side) in [(0, 0), (2, 1)] {
                range.at_least(from[a], d[a], i64::from(min[side]), false);
                range.at_least(-from[a], -d[a], -i64::from(max[side]), true);
            }
        }
        let Range { lo: u0, hi: u1 } = range;
        if u0 > u1 {
            return None;
        }

        // The cell of the exact point at `u0`, which lies in the box: `(from - lo) * 2^32 + d * u0` is in
        // `0 ..= 1023 * 1000 * 2^32`.
        let mut cell = [0, 1, 2].map(|a| {
            let n = i128::from(from[a] - self.lo[a]) * i128::from(T_ONE) + i128::from(d[a]) * i128::from(u0);
            n.div_euclid(i128::from(self.v) * i128::from(T_ONE))
                .clamp(0, i128::from(self.last[a])) as i64
        });
        // The parameter where the walk enters the current cell, rounded up and never before `u0`.
        let mut enter = u0;
        loop {
            // The next plane per axis is at the exact parameter `num / den`; the earliest wins and a tie keeps the
            // lower axis. `0 <= num < 2^33` and `0 < den < 2^33`.
            let mut next: Option<(usize, i64, i64)> = None;
            for a in 0..3 {
                if d[a] == 0 {
                    continue;
                }
                let plane = self.lo[a] + (cell[a] + i64::from(d[a] > 0)) * self.v;
                let (num, den) = ((plane - from[a]) * d[a].signum(), d[a].abs());
                let earlier = next.is_none_or(|(_, n, m)| {
                    i128::from(num) * i128::from(m) < i128::from(n) * i128::from(den)
                });
                if earlier {
                    next = Some((a, num, den));
                }
            }
            let exit = next.map(|(a, num, den)| {
                let scaled = i128::from(num) * i128::from(T_ONE);
                (a, scaled, i128::from(den))
            });
            // The last parameter in the cell. A cell that the segment grazes between two integer parameters is
            // evaluated at `enter`, with the position clamped to the cell.
            let leave = match exit {
                Some((_, n, den)) => n.div_euclid(den).clamp(i128::from(enter), i128::from(u1)) as i64,
                None => u1,
            };
            if let Some(hit) = self.first_solid_in_cell(from, d, cell, enter, leave) {
                return Some(hit);
            }
            // Past the end: the cell's exit is at or after `u1`.
            let (axis, n, den) = exit?;
            if n >= i128::from(u1) * den {
                return None;
            }
            cell[axis] += d[axis].signum();
            // The range ends inside the box, so the walk stops before it can leave the lattice.
            if cell[axis] < 0 || cell[axis] > self.last[axis] {
                return None;
            }
            enter = div_ceil(n, den).max(i128::from(u0)) as i64;
        }
    }

    /// The first solid point of one cell over the parameters `enter ..= leave`.
    fn first_solid_in_cell(
        &self,
        from: [i64; 3],
        d: [i64; 3],
        cell: [i64; 3],
        enter: i64,
        leave: i64,
    ) -> Option<SegmentCrossing> {
        let q = self.corners(cell);
        if q.iter().all(|&q| q >= 0) {
            return None;
        }
        let edge = self.v << SUB_BITS;
        // Offsets in the cell, 1/256 mm: floor of the exact position, clamped to the cell. `d * u` is below 2^65.
        let offset = |u: i64| {
            [0, 1, 2].map(|a| {
                let along = (i128::from(d[a]) * i128::from(u)) >> (32 - SUB_BITS);
                let base = (from[a] - self.lo[a] - cell[a] * self.v) << SUB_BITS;
                (i128::from(base) + along).clamp(0, i128::from(edge)) as i64
            })
        };
        let solid = |u: i64| trilinear(&q, offset(u), edge) < 0;

        let hit = if q.iter().all(|&q| q < 0) {
            enter
        } else {
            let sample = |s: i64| enter + (leave - enter) * s / SAMPLE_STEPS;
            let first = (0..=SAMPLE_STEPS).find(|&s| solid(sample(s)))?;
            let mut inside = sample(first);
            if first > 0 {
                let mut outside = sample(first - 1);
                for _ in 0..BISECTIONS {
                    let mid = outside + (inside - outside) / 2;
                    if solid(mid) {
                        inside = mid;
                    } else {
                        outside = mid;
                    }
                }
            }
            inside
        };
        let f = offset(hit);
        Some(SegmentCrossing {
            // `0 <= hit <= 2^32`.
            t_q32: hit as u64,
            // Inside the box and between the segment's ends, so inside `i32` for `i32` ends; a probe ray's point
            // past `i32` saturates and is not read.
            point_mm: [0, 1, 2].map(|a| saturate(self.lo[a] + cell[a] * self.v + (f[a] >> SUB_BITS))),
            gradient: trilinear_gradient(&q, f, edge),
        })
    }
}

/// The nearest `i32`.
fn saturate(x: i64) -> i32 {
    x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// The integer parameters of a segment that satisfy every constraint so far; empty when `lo > hi`.
struct Range {
    lo: i64,
    hi: i64,
}

impl Range {
    /// Keeps the parameters `u` with `a + d * u / 2^32 >= bound` (`> bound` when `strict`).
    fn at_least(&mut self, a: i64, d: i64, bound: i64, strict: bool) {
        if d == 0 {
            if a < bound || (strict && a == bound) {
                self.hi = -1;
            }
            return;
        }
        // `|bound - a| < 2^33`, so the scaled numerator is below 2^65.
        let n = i128::from(bound - a) * i128::from(T_ONE);
        let den = i128::from(d.abs());
        if d > 0 {
            // u >= n / d
            let first = if strict {
                n.div_euclid(den) + 1
            } else {
                div_ceil(n, den)
            };
            self.lo = first.clamp(i128::from(self.lo), i128::from(T_ONE) + 1) as i64;
        } else {
            // u <= -n / |d|
            let last = if strict {
                div_ceil(-n, den) - 1
            } else {
                (-n).div_euclid(den)
            };
            self.hi = last.min(i128::from(self.hi)).max(-1) as i64;
        }
    }
}

impl VoxelField {
    /// Whether the trilinear interpolant is negative (solid) at a point of the volume's box (spec 122 § 10.1). On a
    /// lattice point this is the stored sign; a value of exactly 0 is air. A point outside the box is
    /// [`FieldError::OutOfVolume`].
    pub fn solid_at(&self, volume: VolumeId, p_mm: [i32; 3]) -> Result<bool, FieldError> {
        let grid = Grid::new(self, volume)?;
        let mut cell = [0; 3];
        let mut f = [0; 3];
        for a in 0..3 {
            (cell[a], f[a]) = grid.split(a, i64::from(p_mm[a]))?;
        }
        Ok(trilinear(&grid.corners(cell), f, grid.v) < 0)
    }

    /// Every surface crossing of the vertical line through `(x_mm, z_mm)` inside the box, ascending (spec 122
    /// § 10.2). `out` is cleared first, also when the call fails. Past [`MAX_CROSSINGS`] crossings the lowest are
    /// kept and [`CrossingBuf::overflowed`] is set. Does not allocate. A line outside the box is
    /// [`FieldError::OutOfVolume`].
    pub fn column(
        &self,
        volume: VolumeId,
        x_mm: i32,
        z_mm: i32,
        out: &mut CrossingBuf,
    ) -> Result<(), FieldError> {
        out.clear();
        let grid = Grid::new(self, volume)?;
        let (cx, fx) = grid.split(0, i64::from(x_mm))?;
        let (cz, fz) = grid.split(2, i64::from(z_mm))?;
        let v = grid.v;
        // `0 <= cx, cz <= 1022`.
        let at: [[u32; 2]; 4] =
            std::array::from_fn(|c| [cx as u32 + (c as u32 & 1), cz as u32 + (c as u32 >> 1)]);
        // Squared horizontal distance from the line to each lattice column.
        let distance: [i64; 4] = std::array::from_fn(|c| {
            let dx = if c & 1 == 0 { fx } else { v - fx };
            let dz = if c >> 1 == 0 { fz } else { v - fz };
            dx * dx + dz * dz
        });

        let mut below: Option<Level> = None;
        for by in 0..u32::from(grid.spec.bricks[1]) {
            let bricks = at.map(|[x, z]| grid.brick([x / BRICK_EDGE, by, z / BRICK_EDGE]));
            // Uniform bricks: the first level stands for all eight.
            let uniform = !bricks.iter().any(|b| matches!(b, BrickView::Dense(_)));
            let levels = if uniform { 1 } else { BRICK_EDGE };
            for ly in 0..levels {
                let voxels: [Voxel; 4] = std::array::from_fn(|c| {
                    let [x, z] = at[c];
                    bricks[c].voxel(local_index([x % BRICK_EDGE, ly, z % BRICK_EDGE]))
                });
                let q = voxels.map(|s| i64::from(s.dist));
                let level = Level {
                    q,
                    material: voxels.map(|s| s.material),
                    // At most `2^14 * v^2`, below 2^34.
                    value: lerp(lerp(q[0], q[1], fx, v), lerp(q[2], q[3], fx, v), fz, v),
                };
                let Some(lower) = below.replace(level) else {
                    continue;
                };
                let kind = match (lower.value < 0, level.value < 0) {
                    (true, false) => CrossingKind::Floor,
                    (false, true) => CrossingKind::Roof,
                    _ => continue,
                };
                // The lower level is the one under this level: `by * 8 + ly >= 1` here.
                let y0 = grid.lo[1] + (i64::from(by * BRICK_EDGE + ly) - 1) * v;
                // `|value| * v` is below 2^44; the two values have different signs or the divisor is the non-zero one.
                let rise = (lower.value.abs() * v).div_euclid((level.value - lower.value).abs());
                // A height past `i32` has no `i32` answer, and neither has any crossing above it.
                let Ok(y_mm) = i32::try_from(y0 + rise) else {
                    return Ok(());
                };
                let rock = if kind == CrossingKind::Floor {
                    &lower
                } else {
                    &level
                };
                // The solid level's value is negative, so one of its corners is; `min_by_key` keeps the first of a tie.
                let material = (0..4)
                    .filter(|&c| rock.q[c] < 0)
                    .min_by_key(|&c| distance[c])
                    .map_or(Material::AIR, |c| rock.material[c]);
                // Times `v^2`: at each end of the cell's edge the x and z parts are that level's, below 2^35 each, and
                // the y part is the level difference.
                let across = |l: &Level| {
                    [
                        v * lerp(l.q[1] - l.q[0], l.q[3] - l.q[2], fz, v),
                        v * lerp(l.q[2] - l.q[0], l.q[3] - l.q[1], fx, v),
                    ]
                };
                let ([ax, az], [bx, bz]) = (across(&lower), across(&level));
                let gradient = [ax + bx, 2 * (level.value - lower.value), az + bz];
                let crossing = Crossing {
                    y_mm,
                    kind,
                    gradient,
                    material,
                };
                if !out.push(crossing) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// The first point of `from_mm -> to_mm` where the field is solid (spec 122 § 10.3), searched only inside the box
    /// and, when given, inside the half-open XZ rectangle `xz_clip_mm` (`[[x0, z0], [x1, z1]]`). `t_q32` is measured
    /// along the unclipped segment. A solid start is a hit at `t_q32 = 0`; a segment that misses the box or the
    /// rectangle has no hit. Does not allocate.
    ///
    /// Inside a cell the search takes nine samples and bisects ten times, so a sliver of rock thinner than a ninth
    /// of the segment's path through the cell can be missed. A cell with eight solid corners is never missed.
    pub fn segment(
        &self,
        volume: VolumeId,
        from_mm: [i32; 3],
        to_mm: [i32; 3],
        xz_clip_mm: Option<[[i32; 2]; 2]>,
    ) -> Result<Option<SegmentCrossing>, FieldError> {
        let grid = Grid::new(self, volume)?;
        Ok(grid.first_solid(from_mm.map(i64::from), to_mm.map(i64::from), xz_clip_mm))
    }

    /// Pushes a vertical disc out of solid by [`PROBE_DIRS`] horizontal rays at [`PROBE_HEIGHTS`] heights (spec 122
    /// § 10.4), each searched as [`VoxelField::segment`] with the same optional XZ clip and each cast from where the
    /// probe before it left the centre. A hit nearer than the radius moves the centre back by the missing distance.
    ///
    /// `band_mm` is the disc's lowest and highest world height; `center_mm[1]` does not enter the result. A radius
    /// of 0 or less, or a band upside down, pushes nothing. The centre may lie outside the box. Does not allocate.
    pub fn probe_disc(
        &self,
        volume: VolumeId,
        center_mm: [i32; 3],
        radius_mm: i32,
        band_mm: [i32; 2],
        xz_clip_mm: Option<[[i32; 2]; 2]>,
    ) -> Result<DiscPush, FieldError> {
        let grid = Grid::new(self, volume)?;
        let mut push = DiscPush {
            xz_mm: [center_mm[0], center_mm[2]],
            contacts: 0,
        };
        let r = i64::from(radius_mm);
        let [band_lo, band_hi] = band_mm.map(i64::from);
        if r <= 0 || band_lo > band_hi {
            return Ok(push);
        }
        for step in 1..=PROBE_HEIGHTS as i64 {
            let y = band_lo + ((band_hi - band_lo) * step).div_euclid(PROBE_HEIGHTS as i64 + 1);
            for dir in DIRS {
                let [x, z] = push.xz_mm.map(i64::from);
                // `dir * r` is below 2^45; the ray's end is within 2^31 of an `i32` centre.
                let end = [x + ((dir[0] * r) >> DIR_BITS), y, z + ((dir[1] * r) >> DIR_BITS)];
                let Some(hit) = grid.first_solid([x, y, z], end, xz_clip_mm) else {
                    continue;
                };
                // `t <= 2^32` and `r < 2^31`: the product is below 2^63.
                let missing = r - ((hit.t_q32 as i64 * r) >> 32);
                let moved = [
                    saturate(x - ((dir[0] * missing) >> DIR_BITS)),
                    saturate(z - ((dir[1] * missing) >> DIR_BITS)),
                ];
                if moved != push.xz_mm {
                    push.xz_mm = moved;
                    push.contacts += 1;
                }
            }
        }
        Ok(push)
    }
}
