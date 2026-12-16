// SPDX-License-Identifier: MPL-2.0
//! Ops, their bounds and the integer shape distances (spec 122 § 6.2 to § 6.4).
//!
//! CSG by min and max of signed distances: Ricci, "A Constructive Geometry for Computer Graphics", The Computer
//! Journal, 1973. Truncated signed distances: Curless and Levoy, SIGGRAPH 1996. Point to segment and point to box:
//! Ericson, "Real-Time Collision Detection", 2005, ch. 5.

use crate::{DIST_CLAMP, MAX_COORD_MM, MAX_EXTENT_MM, MAX_RADIUS_MM, Material, OpError, VOXEL_MM_ALLOWED};

/// `S` of spec 122 § 6.2: `isqrt(X * S) = floor(sqrt(X) * 4096)`.
const SQRT_SCALE: u128 = 1 << 24;
/// Field units per voxel, as `i64`.
const ONE: i64 = 4096;

/// One CSG edit in world integer millimetres (spec 122 § 6). It applies to every volume its extent reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Op {
    /// What it does.
    pub mode: CsgMode,
    /// Where.
    pub shape: Shape,
}

/// What an op does to the voxels its shape covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CsgMode {
    /// Subtract: rock inside the shape becomes air ("dig", "carve").
    Carve,
    /// Union: air inside the shape becomes rock of this material (1..=255).
    Fill(Material),
    /// Change the material of rock inside the shape (1..=255); no distance changes.
    Paint(Material),
}

/// The op shapes (integer millimetres; spec 122 § 6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// A ball: `radius_mm` in `1..=MAX_RADIUS_MM`.
    Sphere {
        /// Centre, millimetres.
        center_mm: [i32; 3],
        /// Radius, millimetres.
        radius_mm: i32,
    },
    /// A swept ball between `a_mm` and `b_mm` (a bore, a drill path): `|b - a| <= MAX_EXTENT_MM`.
    Capsule {
        /// One end of the axis, millimetres.
        a_mm: [i32; 3],
        /// The other end, millimetres.
        b_mm: [i32; 3],
        /// Radius, millimetres.
        radius_mm: i32,
    },
    /// An axis-aligned box: `min_mm < max_mm` on each axis, each side `<= MAX_EXTENT_MM`.
    Box {
        /// The low corner, millimetres.
        min_mm: [i32; 3],
        /// The high corner, millimetres.
        max_mm: [i32; 3],
    },
}

fn coord_ok(p: [i32; 3]) -> bool {
    p.iter().all(|c| (-MAX_COORD_MM..=MAX_COORD_MM).contains(c))
}

fn sq(x: i64) -> i64 {
    x * x
}

impl Op {
    /// Checks spec 122 § 6.4's shape and material bounds (not the evaluated-point count, which depends on the
    /// field).
    pub fn validate(&self) -> Result<(), OpError> {
        self.shape.validate()?;
        match self.mode {
            CsgMode::Carve => Ok(()),
            CsgMode::Fill(m) | CsgMode::Paint(m) if m.0 == 0 => Err(OpError::BadMaterial),
            CsgMode::Fill(_) | CsgMode::Paint(_) => Ok(()),
        }
    }
}

impl Shape {
    /// Checks spec 122 § 6.4's shape bounds: radius `1..=MAX_RADIUS_MM`, capsule length and box sides at most
    /// `MAX_EXTENT_MM`, box `min < max` per axis, every coordinate within `±MAX_COORD_MM`.
    pub fn validate(&self) -> Result<(), OpError> {
        let radius_ok = |r: i32| (1..=MAX_RADIUS_MM).contains(&r);
        let ok = match *self {
            Shape::Sphere { center_mm, radius_mm } => coord_ok(center_mm) && radius_ok(radius_mm),
            Shape::Capsule {
                a_mm,
                b_mm,
                radius_mm,
            } => {
                // Both ends are range-checked before the squared difference: two `i32` ends differ by up to
                // 2^32 - 1, and the square of that does not fit `i64`. Inside `±MAX_COORD_MM` (2^24) an axis
                // difference is at most 2^25, its square 2^50, and the sum of three is below 2^52.
                coord_ok(a_mm)
                    && coord_ok(b_mm)
                    && radius_ok(radius_mm)
                    && (0..3)
                        .map(|i| sq(i64::from(b_mm[i]) - i64::from(a_mm[i])))
                        .sum::<i64>()
                        <= sq(i64::from(MAX_EXTENT_MM))
            }
            Shape::Box { min_mm, max_mm } => {
                coord_ok(min_mm)
                    && coord_ok(max_mm)
                    && (0..3).all(|i| min_mm[i] < max_mm[i] && max_mm[i] - min_mm[i] <= MAX_EXTENT_MM)
            }
        };
        if ok { Ok(()) } else { Err(OpError::BadShape) }
    }

    /// The shape's axis-aligned bounding box, millimetres (inclusive). The op's extent is this box grown by four
    /// voxels of the volume it reaches (spec 122 § 6.1).
    pub fn bounds_mm(&self) -> ([i64; 3], [i64; 3]) {
        match *self {
            Shape::Sphere { center_mm, radius_mm } => {
                let (c, r) = (center_mm.map(i64::from), i64::from(radius_mm));
                (c.map(|x| x - r), c.map(|x| x + r))
            }
            Shape::Capsule {
                a_mm,
                b_mm,
                radius_mm,
            } => {
                let r = i64::from(radius_mm);
                let lo = [0, 1, 2].map(|i| i64::from(a_mm[i].min(b_mm[i])) - r);
                let hi = [0, 1, 2].map(|i| i64::from(a_mm[i].max(b_mm[i])) + r);
                (lo, hi)
            }
            Shape::Box { min_mm, max_mm } => (min_mm.map(i64::from), max_mm.map(i64::from)),
        }
    }

    /// The shape's signed distance at world point `p_mm` in field units (1/4096 of a `voxel_mm` voxel), rounded
    /// down and clamped to `±DIST_CLAMP` (spec 122 § 6.2). Negative inside. `BadShape` when the shape breaks
    /// [`Shape::validate`] or `voxel_mm` is not one of `VOXEL_MM_ALLOWED`. Any `i32` point is accepted: no
    /// intermediate can overflow.
    pub fn distance(&self, p_mm: [i32; 3], voxel_mm: u32) -> Result<i16, OpError> {
        self.validate()?;
        if !VOXEL_MM_ALLOWED.contains(&voxel_mm) {
            return Err(OpError::BadShape);
        }
        Ok(distance_at(self, p_mm.map(i64::from), i64::from(voxel_mm)))
    }
}

/// The exact floor square root. Values that fit `u64` take the `u64` root, which is the same exact answer.
fn isqrt(x: u128) -> i128 {
    let root = match u64::try_from(x) {
        Ok(small) => u128::from(small.isqrt()),
        Err(_) => x.isqrt(),
    };
    // A floor square root of a u128 is below 2^64, so it fits i128.
    root as i128
}

fn clamp_dist(d: i128) -> i16 {
    let c = i128::from(DIST_CLAMP);
    // Clamped to ±16384 first, so the narrowing keeps the value.
    d.clamp(-c, c) as i16
}

/// `(isqrt(x2 * S) - r * 4096).div_euclid(v)` for a squared distance `x2 >= 0` (spec 122 § 6.2, sphere).
fn ball_distance(x2: u128, r: i64, v: i64) -> i16 {
    let d = (isqrt(x2 * SQRT_SCALE) - i128::from(r * ONE)).div_euclid(i128::from(v));
    clamp_dist(d)
}

/// Squared length of an `i64` vector as `u128` (every component below 2^33 in magnitude).
fn len2(w: [i64; 3]) -> u128 {
    w.iter()
        .map(|&c| (i128::from(c) * i128::from(c)).unsigned_abs())
        .sum()
}

/// The shape distance at a lattice point `p` (world millimetres) for voxel edge `v`; the shape is valid and `p`
/// within `i32` range, so every intermediate fits (spec 122 § 6.4).
pub(crate) fn distance_at(shape: &Shape, p: [i64; 3], v: i64) -> i16 {
    match *shape {
        Shape::Sphere { center_mm, radius_mm } => {
            let c = center_mm.map(i64::from);
            ball_distance(len2([0, 1, 2].map(|i| p[i] - c[i])), i64::from(radius_mm), v)
        }
        Shape::Capsule {
            a_mm,
            b_mm,
            radius_mm,
        } => {
            let (a, b, r) = (a_mm.map(i64::from), b_mm.map(i64::from), i64::from(radius_mm));
            let e = [0, 1, 2].map(|i| b[i] - a[i]);
            let w = [0, 1, 2].map(|i| p[i] - a[i]);
            let num: i128 = (0..3).map(|i| i128::from(w[i]) * i128::from(e[i])).sum();
            let den: i128 = (0..3).map(|i| i128::from(e[i]) * i128::from(e[i])).sum();
            if den == 0 || num <= 0 {
                ball_distance(len2(w), r, v)
            } else if num >= den {
                ball_distance(len2([0, 1, 2].map(|i| p[i] - b[i])), r, v)
            } else {
                // |w|² den − num² >= 0 by Cauchy-Schwarz; below 2^96, times S below 2^120.
                let w2 = len2(w).cast_signed();
                let inner = ((w2 * den - num * num) * SQRT_SCALE.cast_signed()).div_euclid(den);
                let d = (isqrt(inner.unsigned_abs()) - i128::from(r * ONE)).div_euclid(i128::from(v));
                clamp_dist(d)
            }
        }
        Shape::Box { min_mm, max_mm } => {
            let (lo, hi) = (min_mm.map(i64::from), max_mm.map(i64::from));
            let q = [0, 1, 2].map(|i| (2 * p[i] - (lo[i] + hi[i])).abs() - (hi[i] - lo[i]));
            let two_v = i128::from(2 * v);
            if q.iter().any(|&qi| qi > 0) {
                let outside = len2(q.map(|qi| qi.max(0)));
                clamp_dist(isqrt(outside * SQRT_SCALE).div_euclid(two_v))
            } else {
                let nearest = q[0].max(q[1]).max(q[2]);
                clamp_dist((i128::from(nearest) * i128::from(ONE)).div_euclid(two_v))
            }
        }
    }
}

/// The CSG rule of spec 122 § 6.3 for one point: stored `(q, m)`, shape distance `d`.
pub(crate) fn csg(mode: CsgMode, q: i16, m: Material, d: i16) -> (i16, Material) {
    match mode {
        CsgMode::Carve => {
            // −d is in ±16384, so the negation cannot overflow.
            let q2 = q.max(-d);
            (q2, if q2 >= 0 { Material::AIR } else { m })
        }
        CsgMode::Fill(f) => {
            let q2 = q.min(d);
            let m2 = if q2 >= 0 {
                Material::AIR
            } else if d < q {
                f
            } else {
                m
            };
            (q2, m2)
        }
        CsgMode::Paint(f) => (q, if d < 0 && q < 0 { f } else { m }),
    }
}
