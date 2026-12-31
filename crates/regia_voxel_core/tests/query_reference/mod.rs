// SPDX-License-Identifier: MPL-2.0
//! A slow second implementation of the spec 122 § 10 queries, written from the spec text and not from the crate's
//! code. It reads one voxel at a time through `VoxelField::voxel`, sums the eight weighted corners as § 10.1 states
//! them, finds a crossing height by trying every millimetre, finds a segment's parameter range by binary search over
//! exact predicates, and lists and sorts every lattice plane instead of stepping from one to the next. All of it is
//! in `i128`.
//!
//! Queries and answers are plain integer lists, so a row of a committed table is one query and its answer:
//!
//! - column: `[volume, x, z]` gives `[overflowed, (y, kind, gx, gy, gz, material) ...]`, kind 0 a floor, 1 a roof;
//! - segment: `[volume, from x y z, to x y z, clipped, x0, z0, x1, z1]` gives `[]` or `[t, x, y, z, gx, gy, gz]`;
//! - probe: `[volume, centre x y z, radius, band lo, band hi, clipped, x0, z0, x1, z1]` gives `[x, z, contacts]`.

use std::cmp::Ordering;

use regia_voxel_core::{VolumeId, VolumeSpec, Voxel, VoxelCoord, VoxelField};

const T: i128 = 1 << 32;

/// One volume of a field.
pub struct Slow<'a> {
    field: &'a VoxelField,
    spec: VolumeSpec,
    lo: [i128; 3],
    n: [i128; 3],
    v: i128,
}

/// The first and last `u` in `0..=2^32` where a predicate that changes at most once holds.
fn holds(pred: impl Fn(i128) -> bool) -> Option<(i128, i128)> {
    // The first `u` in `a..=b` whose answer equals `pred(b)`.
    let change = |mut a: i128, mut b: i128| {
        let end = pred(b);
        while a < b {
            let mid = (a + b) / 2;
            if pred(mid) == end {
                b = mid;
            } else {
                a = mid + 1;
            }
        }
        b
    };
    match (pred(0), pred(T)) {
        (true, true) => Some((0, T)),
        (true, false) => Some((0, change(0, T) - 1)),
        (false, true) => Some((change(0, T), T)),
        (false, false) => None,
    }
}

/// `sqrt(x)` rounded to nearest.
fn sqrt_nearest(x: u64) -> i128 {
    i128::from((4 * x).isqrt().div_ceil(2))
}

/// `(cos, sin)` of `k * 22.5` degrees times 2^14, from the half-angle formula `cos(a / 2)^2 = (1 + cos a) / 2`.
pub fn directions() -> [[i128; 2]; 16] {
    let half: u64 = 1 << 27;
    let c45 = sqrt_nearest(half);
    let c22 = sqrt_nearest(half + (1_u64 << 53).isqrt());
    let s22 = sqrt_nearest(half - (1_u64 << 53).isqrt());
    let quarter = [[1 << 14, 0], [c22, s22], [c45, c45], [s22, c22]];
    std::array::from_fn(|k| {
        let [mut c, mut s] = quarter[k % 4];
        for _ in 0..k / 4 {
            (c, s) = (-s, c);
        }
        [c, s]
    })
}

impl<'a> Slow<'a> {
    /// The volume with this id.
    pub fn new(field: &'a VoxelField, id: i64) -> Slow<'a> {
        let spec = *field
            .volumes()
            .iter()
            .find(|s| i64::from(s.id.0) == id)
            .expect("a volume of the field");
        Slow {
            field,
            spec,
            lo: spec.origin_mm.map(i128::from),
            n: spec.points().map(i128::from),
            v: i128::from(spec.voxel_mm),
        }
    }

    fn voxel(&self, p: [i128; 3]) -> Voxel {
        let [x, y, z] = p.map(|c| u16::try_from(c).expect("a lattice index"));
        let volume: VolumeId = self.spec.id;
        self.field
            .voxel(VoxelCoord { volume, x, y, z })
            .expect("inside the volume")
    }

    /// The corners of a cell with their distances: `(corner bits x, y, z, distance)`.
    fn corners(&self, cell: [i128; 3]) -> Vec<([i128; 3], i128)> {
        let mut out = Vec::new();
        for x in 0..2 {
            for y in 0..2 {
                for z in 0..2 {
                    let bits = [x, y, z];
                    let p = [0, 1, 2].map(|a| cell[a] + bits[a]);
                    out.push((bits, i128::from(self.voxel(p).dist)));
                }
            }
        }
        out
    }

    /// True when every corner of the cell is solid.
    pub fn is_solid_cell(&self, cell: [i128; 3]) -> bool {
        self.corners(cell).iter().all(|&(_, q)| q < 0)
    }

    /// § 10.1 at offsets `f` of a cell whose edge measures `edge` in the units of `f`.
    fn value(corners: &[([i128; 3], i128)], f: [i128; 3], edge: i128) -> i128 {
        let weight = |bits: &[i128; 3], a: usize| if bits[a] == 1 { f[a] } else { edge - f[a] };
        corners
            .iter()
            .map(|(bits, q)| q * weight(bits, 0) * weight(bits, 1) * weight(bits, 2))
            .sum()
    }

    /// The gradient of `value`: per axis, the derivative of that axis' weight is 1 or -1.
    fn gradient(corners: &[([i128; 3], i128)], f: [i128; 3], edge: i128) -> [i128; 3] {
        [0, 1, 2].map(|a| {
            corners
                .iter()
                .map(|(bits, q)| {
                    let mut term = if bits[a] == 1 { *q } else { -*q };
                    for b in 0..3 {
                        if b != a {
                            term *= if bits[b] == 1 { f[b] } else { edge - f[b] };
                        }
                    }
                    term
                })
                .sum()
        })
    }

    /// `solid_at`; `None` outside the box.
    pub fn solid_at(&self, p: [i64; 3]) -> Option<bool> {
        let mut cell = [0; 3];
        let mut f = [0; 3];
        for a in 0..3 {
            let offset = i128::from(p[a]) - self.lo[a];
            if offset < 0 || offset > (self.n[a] - 1) * self.v {
                return None;
            }
            cell[a] = (offset / self.v).min(self.n[a] - 2);
            f[a] = offset - cell[a] * self.v;
        }
        Some(Self::value(&self.corners(cell), f, self.v) < 0)
    }

    /// The column through `(x, z)`, which must lie in the box.
    pub fn column(&self, x: i64, z: i64) -> Vec<i64> {
        let split = |a: usize, p: i64| {
            let offset = i128::from(p) - self.lo[a];
            let cell = (offset / self.v).min(self.n[a] - 2);
            (cell, offset - cell * self.v)
        };
        let ((cx, fx), (cz, fz)) = (split(0, x), split(2, z));
        let mut found = Vec::new();
        for k in 0..self.n[1] - 1 {
            let corners = self.corners([cx, k, cz]);
            let at = |fy: i128| Self::value(&corners, [fx, fy, fz], self.v);
            let (bottom, top) = (at(0), at(self.v));
            if (bottom < 0) == (top < 0) {
                continue;
            }
            let floor = bottom < 0;
            // The last millimetre at or before the zero.
            let rise = (0..=self.v)
                .rev()
                .find(|&fy| if floor { at(fy) <= 0 } else { at(fy) >= 0 })
                .expect("the lower end is on this side of the zero");
            let Ok(y) = i32::try_from(self.lo[1] + k * self.v + rise) else {
                break;
            };
            let (g0, g1) = (
                Self::gradient(&corners, [fx, 0, fz], self.v),
                Self::gradient(&corners, [fx, self.v, fz], self.v),
            );
            let level = if floor { k } else { k + 1 };
            let mut nearest: Option<(i128, u8)> = None;
            for dz in 0..2 {
                for dx in 0..2 {
                    let voxel = self.voxel([cx + dx, level, cz + dz]);
                    let distance = (fx - dx * self.v).pow(2) + (fz - dz * self.v).pow(2);
                    if voxel.dist < 0 && nearest.is_none_or(|(d, _)| distance < d) {
                        nearest = Some((distance, voxel.material.0));
                    }
                }
            }
            let mut row = vec![i64::from(y), i64::from(!floor)];
            row.extend((0..3).map(|a| i64::try_from(g0[a] + g1[a]).expect("a gradient fits")));
            row.push(i64::from(nearest.expect("a solid corner").1));
            found.push(row);
        }
        let mut out = vec![i64::from(found.len() > 32)];
        out.extend(found.into_iter().take(32).flatten());
        out
    }

    /// The parameters of a segment inside the box and the clip.
    fn range(&self, from: [i128; 3], d: [i128; 3], clip: Option<[i128; 4]>) -> Option<(i128, i128)> {
        // The exact position times 2^32.
        let at = |a: usize, u: i128| from[a] * T + d[a] * u;
        let mut range = (0, T);
        let mut keep = |found: Option<(i128, i128)>| {
            let (a, b) = found.unwrap_or((1, 0));
            range = (range.0.max(a), range.1.min(b));
        };
        for a in 0..3 {
            let (lo, hi) = (self.lo[a], self.lo[a] + (self.n[a] - 1) * self.v);
            keep(holds(|u| at(a, u) >= lo * T));
            keep(holds(|u| at(a, u) <= hi * T));
        }
        if let Some([x0, z0, x1, z1]) = clip {
            for (a, lo, hi) in [(0, x0, x1), (2, z0, z1)] {
                keep(holds(|u| at(a, u) >= lo * T));
                keep(holds(|u| at(a, u) < hi * T));
            }
        }
        (range.0 <= range.1).then_some(range)
    }

    /// The first solid point: `[t, x, y, z, gx, gy, gz]`, or nothing.
    pub fn segment(&self, from: [i128; 3], to: [i128; 3], clip: Option<[i128; 4]>) -> Vec<i64> {
        let d = [0, 1, 2].map(|a| to[a] - from[a]);
        let Some((u0, u1)) = self.range(from, d, clip) else {
            return Vec::new();
        };
        let mut cell = [0, 1, 2].map(|a| {
            let offset = (from[a] - self.lo[a]) * T + d[a] * u0;
            (offset / (self.v * T)).min(self.n[a] - 2)
        });
        // Every plane still ahead at `u0`, as (numerator, denominator, axis), in the order the segment meets them.
        // Going up, a start on a plane is already in the upper cell; going down it still has that plane to cross,
        // except the top face, which has no cell above it.
        let mut planes = Vec::new();
        for a in 0..3 {
            for i in 0..self.n[a] {
                let ahead = self.lo[a] + i * self.v - from[a];
                match d[a].cmp(&0) {
                    Ordering::Greater if ahead * T > d[a] * u0 => planes.push((ahead, d[a], a)),
                    Ordering::Less if i < self.n[a] - 1 && -ahead * T >= -d[a] * u0 => {
                        planes.push((-ahead, -d[a], a));
                    }
                    _ => {}
                }
            }
        }
        planes.sort_by(|l, r| (l.0 * r.1).cmp(&(r.0 * l.1)).then(l.2.cmp(&r.2)));

        let mut enter = u0;
        for (num, den, axis) in planes {
            let leave = (num * T / den).min(u1).max(enter);
            let hit = self.cell_hit(from, d, cell, enter, leave);
            if !hit.is_empty() || num * T >= u1 * den {
                return hit;
            }
            cell[axis] += d[axis].signum();
            enter = ((num * T + den - 1) / den).max(u0);
        }
        // No plane ahead: a segment of length zero, or one that only touches a face from inside.
        self.cell_hit(from, d, cell, u0, u1)
    }

    fn cell_hit(&self, from: [i128; 3], d: [i128; 3], cell: [i128; 3], enter: i128, leave: i128) -> Vec<i64> {
        let corners = self.corners(cell);
        let edge = 256 * self.v;
        let base = [0, 1, 2].map(|a| self.lo[a] + cell[a] * self.v);
        let offset = |u: i128| {
            [0, 1, 2].map(|a| {
                (((from[a] - base[a]) * T + d[a] * u) * 256)
                    .div_euclid(T)
                    .max(0)
                    .min(edge)
            })
        };
        let solid = |u: i128| Self::value(&corners, offset(u), edge) < 0;
        let hit = if corners.iter().all(|&(_, q)| q < 0) {
            enter
        } else if corners.iter().all(|&(_, q)| q >= 0) {
            return Vec::new();
        } else {
            let samples: Vec<i128> = (0..9).map(|s| enter + (leave - enter) * s / 8).collect();
            let Some(first) = samples.iter().position(|&u| solid(u)) else {
                return Vec::new();
            };
            if first == 0 {
                enter
            } else {
                let (mut air, mut rock) = (samples[first - 1], samples[first]);
                for _ in 0..10 {
                    let mid = (air + rock) / 2;
                    if solid(mid) { rock = mid } else { air = mid }
                }
                rock
            }
        };
        let f = offset(hit);
        let mut out = vec![i64::try_from(hit).expect("t fits")];
        out.extend((0..3).map(|a| i64::try_from(base[a] + f[a] / 256).expect("a point fits")));
        out.extend(Self::gradient(&corners, f, edge).map(|g| i64::try_from(g).expect("a gradient fits")));
        out
    }

    /// The disc probe: `[x, z, contacts]`.
    pub fn probe(&self, centre: [i64; 3], radius: i64, band: [i64; 2], clip: Option<[i128; 4]>) -> Vec<i64> {
        let r = i128::from(radius);
        let [lo, hi] = band.map(i128::from);
        let narrow = |x: i128| x.clamp(i128::from(i32::MIN), i128::from(i32::MAX));
        let (mut x, mut z) = (i128::from(centre[0]), i128::from(centre[2]));
        let mut contacts = 0;
        if r > 0 && lo <= hi {
            for part in 1..=3 {
                let y = lo + (hi - lo) * part / 4;
                for [c, s] in directions() {
                    let end = [
                        x + (c * r).div_euclid(1 << 14),
                        y,
                        z + (s * r).div_euclid(1 << 14),
                    ];
                    let hit = self.segment([x, y, z], end, clip);
                    if let Some(&t) = hit.first() {
                        let missing = r - i128::from(t) * r / T;
                        let moved = (
                            narrow(x - (c * missing).div_euclid(1 << 14)),
                            narrow(z - (s * missing).div_euclid(1 << 14)),
                        );
                        contacts += i64::from(moved != (x, z));
                        (x, z) = moved;
                    }
                }
            }
        }
        vec![
            i64::try_from(x).expect("clamped"),
            i64::try_from(z).expect("clamped"),
            contacts,
        ]
    }
}

/// The clip of a table row: `[clipped, x0, z0, x1, z1]`.
fn clip_of(row: &[i64]) -> Option<[i128; 4]> {
    (row[0] != 0).then(|| [row[1], row[2], row[3], row[4]].map(i128::from))
}

/// The reference's answer to a column row.
pub fn column_row(field: &VoxelField, q: &[i64]) -> Vec<i64> {
    Slow::new(field, q[0]).column(q[1], q[2])
}

/// The reference's answer to a segment row.
pub fn segment_row(field: &VoxelField, q: &[i64]) -> Vec<i64> {
    let wide = |i: usize| [q[i], q[i + 1], q[i + 2]].map(i128::from);
    Slow::new(field, q[0]).segment(wide(1), wide(4), clip_of(&q[7..]))
}

/// The reference's answer to a probe row.
pub fn probe_row(field: &VoxelField, q: &[i64]) -> Vec<i64> {
    Slow::new(field, q[0]).probe([q[1], q[2], q[3]], q[4], [q[5], q[6]], clip_of(&q[7..]))
}
