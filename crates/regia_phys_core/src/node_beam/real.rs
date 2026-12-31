// SPDX-License-Identifier: MPL-2.0
//! Double-precision helpers of the node-beam solve: three-vectors as plain arrays, a 3x3 solve and
//! a square root built from IEEE operations only.

use crate::Vec3;
use crate::linalg::sqrt;

/// A three-vector in `f64`.
pub(super) type V3 = [f64; 3];
/// A 3x3 matrix in `f64`, as rows.
pub(super) type M3 = [V3; 3];

/// The identity matrix.
pub(super) const IDENTITY: M3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

pub(super) fn wide(v: Vec3) -> V3 {
    [f64::from(v.x), f64::from(v.y), f64::from(v.z)]
}

pub(super) fn narrow(v: V3) -> Vec3 {
    Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32)
}

pub(super) fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(super) fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(super) fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(super) fn scale(a: V3, s: f64) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

/// `a + s * b`.
pub(super) fn add_scaled(a: V3, s: f64, b: V3) -> V3 {
    [a[0] + s * b[0], a[1] + s * b[1], a[2] + s * b[2]]
}

pub(super) fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(super) fn mul(m: &M3, v: V3) -> V3 {
    [dot(m[0], v), dot(m[1], v), dot(m[2], v)]
}

const TWO_50: f64 = (1_u64 << 50) as f64;
const TWO_100: f64 = TWO_50 * TWO_50;
const INV_TWO_50: f64 = 1.0 / TWO_50;
const INV_TWO_100: f64 = INV_TWO_50 * INV_TWO_50;

/// Square root in `f64` from additions, multiplications and divisions only, so every platform
/// returns the same bits: the correctly rounded `f32` root seeds two Newton steps, which leave an
/// error near one unit in the last place. Zero for a negative, zero or NaN input.
pub(super) fn sqrt64(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 {
        return 0.0;
    }
    if x == f64::INFINITY {
        return x;
    }
    // Exact power-of-two scaling keeps the seed inside the `f32` range.
    let mut scaled = x;
    let mut back = 1.0;
    while scaled < 1.0e-30 {
        scaled *= TWO_100;
        back *= INV_TWO_50;
    }
    while scaled > 1.0e30 {
        scaled *= INV_TWO_100;
        back *= TWO_50;
    }
    let mut root = f64::from(sqrt(scaled as f32));
    root = 0.5 * (root + scaled / root);
    root = 0.5 * (root + scaled / root);
    root * back
}

/// Length of `v`.
pub(super) fn length(v: V3) -> f64 {
    sqrt64(dot(v, v))
}

/// Determinant of `m`.
pub(super) fn determinant(m: &M3) -> f64 {
    dot(m[0], cross(m[1], m[2]))
}

/// Solves `m x = b` by Cramer's rule; `None` when the determinant is not above `floor`.
pub(super) fn solve3(m: &M3, b: V3, floor: f64) -> Option<V3> {
    let det = determinant(m);
    if det.is_nan() || det <= floor {
        return None;
    }
    // Columns of `m`.
    let c0 = [m[0][0], m[1][0], m[2][0]];
    let c1 = [m[0][1], m[1][1], m[2][1]];
    let c2 = [m[0][2], m[1][2], m[2][2]];
    let inv = 1.0 / det;
    Some([
        dot(b, cross(c1, c2)) * inv,
        dot(c0, cross(b, c2)) * inv,
        dot(c0, cross(c1, b)) * inv,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqrt64_is_within_one_ulp_over_the_range() {
        for &x in &[
            1.0e-300, 3.0e-40, 1.0e-12, 0.25, 2.0, 3.0, 144.0, 1.0e9, 7.7e30, 1.0e200,
        ] {
            let root = sqrt64(x);
            let error = (root * root - x).abs();
            assert!(error <= 4.0 * f64::EPSILON * x, "sqrt64({x}) = {root}");
        }
        assert_eq!(sqrt64(4.0), 2.0);
        assert_eq!(sqrt64(0.0), 0.0);
        assert_eq!(sqrt64(-1.0), 0.0);
        assert_eq!(sqrt64(f64::NAN), 0.0);
    }

    #[test]
    fn solve3_inverts_a_matrix() {
        let m = [[4.0, 1.0, 0.5], [1.0, 3.0, 0.25], [0.5, 0.25, 2.0]];
        let x = [0.3, -1.2, 2.5];
        let solved = solve3(&m, mul(&m, x), 0.0).expect("a regular matrix");
        for axis in 0..3 {
            assert!((solved[axis] - x[axis]).abs() < 1.0e-12);
        }
        assert!(solve3(&[[1.0, 2.0, 3.0]; 3], x, 1.0e-12).is_none());
    }
}
