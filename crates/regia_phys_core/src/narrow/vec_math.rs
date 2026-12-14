// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3), include/box3d/math_functions.h and
// src/math_internal.h and src/math_functions.c. SPDX-FileCopyrightText: 2026 Erin Catto. SPDX-License-Identifier: MIT
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// ADR-14217. Mark: adapt. Ported: the plane and segment helpers the narrowphase uses
// (`b3LineDistance`, `b3SegmentDistance`, `b3PointToSegmentDistance`) and the free vector,
// quaternion and transform functions, with the same operation order. The vector, quaternion,
// transform, matrix and box types are the crate's `linalg` types, re-exported here. Named issues,
// none of which moves a bit: `b3MinFloat`/`b3MaxFloat` are `min_f`/`max_f` (the same
// `a < b ? a : b` comparison, kept instead of std `min`/`max`, whose zero and NaN sign differ per
// target); `sqrtf` is `linalg::sqrt` (correctly rounded, canonical NaN, the same for every
// provider); the axis-angle quaternion takes its sine and cosine from a `DetMath` provider instead
// of `b3ComputeCosSin`.

//! Scalar f32 vector, quaternion and transform math for the narrowphase.
//!
//! Every helper evaluates in the order its Box3D original does, with no fused multiply-add, so a
//! value has the same bits on every target.

pub use crate::constants::{
    CONTACT_RECYCLE_ANGULAR_DISTANCE, CONTACT_RECYCLE_DISTANCE, FLT_EPSILON, FLT_MAX, FLT_MIN, HUGE,
    LINEAR_SLOP, MAX_MANIFOLD_POINTS, MAX_MANIFOLDS, MAX_ROTATION, MAX_SHAPE_CAST_POINTS, MESH_REST_OFFSET,
    MIN_CAPSULE_LENGTH, OVERLAP_SLOP, PARALLEL_EDGE_TOL, PI, SPECULATIVE_DISTANCE,
};
pub use crate::linalg::{Aabb, Quaternion, Transform, Vec3};

/// The narrowphase name for [`crate::linalg::Mat3`].
pub type Matrix3 = crate::linalg::Mat3;

/// `a < b ? a : b` (Box3D's `b3MinFloat`).
#[inline]
pub fn min_f(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

/// `a > b ? a : b` (Box3D's `b3MaxFloat`).
#[inline]
pub fn max_f(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

/// `a < 0 ? -a : a` (Box3D's `b3AbsFloat`).
#[inline]
pub fn abs_f(a: f32) -> f32 {
    if a < 0.0 { -a } else { a }
}

/// `a < lower ? lower : (upper < a ? upper : a)` (Box3D's `b3ClampFloat`).
#[inline]
pub fn clamp_f(a: f32, lower: f32, upper: f32) -> f32 {
    if a < lower {
        lower
    } else if upper < a {
        upper
    } else {
        a
    }
}

/// The correctly rounded square root with a canonical NaN ([`crate::linalg::sqrt`], the same IEEE
/// square root every [`crate::DetMath`] provider gives).
#[inline]
pub fn sqrt_f(a: f32) -> f32 {
    crate::linalg::sqrt(a)
}

/// Dot product.
#[inline]
pub fn dot(a: Vec3, b: Vec3) -> f32 {
    a.x * b.x + a.y * b.y + a.z * b.z
}

/// Cross product.
#[inline]
pub fn cross(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(
        a.y * b.z - a.z * b.y,
        a.z * b.x - a.x * b.z,
        a.x * b.y - a.y * b.x,
    )
}

/// `a + s * b`.
#[inline]
pub fn mul_add(a: Vec3, s: f32, b: Vec3) -> Vec3 {
    Vec3::new(a.x + s * b.x, a.y + s * b.y, a.z + s * b.z)
}

/// `a - s * b`.
#[inline]
pub fn mul_sub(a: Vec3, s: f32, b: Vec3) -> Vec3 {
    Vec3::new(a.x - s * b.x, a.y - s * b.y, a.z - s * b.z)
}

/// Component-wise product.
#[inline]
pub fn mul_vv(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(a.x * b.x, a.y * b.y, a.z * b.z)
}

/// `(1 - t) * a + t * b`.
#[inline]
pub fn lerp(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    Vec3::new(
        (1.0 - t) * a.x + t * b.x,
        (1.0 - t) * a.y + t * b.y,
        (1.0 - t) * a.z + t * b.z,
    )
}

/// `s * a + t * b`.
#[inline]
pub fn blend2(s: f32, a: Vec3, t: f32, b: Vec3) -> Vec3 {
    Vec3::new(s * a.x + t * b.x, s * a.y + t * b.y, s * a.z + t * b.z)
}

/// `s * a + t * b + u * c`.
#[inline]
pub fn blend3(s: f32, a: Vec3, t: f32, b: Vec3, u: f32, c: Vec3) -> Vec3 {
    Vec3::new(
        s * a.x + t * b.x + u * c.x,
        s * a.y + t * b.y + u * c.y,
        s * a.z + t * b.z + u * c.z,
    )
}

/// `dot(a, cross(b, c))`, written out.
#[inline]
pub fn scalar_triple_product(a: Vec3, b: Vec3, c: Vec3) -> f32 {
    a.x * (b.y * c.z - b.z * c.y) + a.y * (b.z * c.x - b.x * c.z) + a.z * (b.x * c.y - b.y * c.x)
}

/// Squared length.
#[inline]
pub fn length_squared(a: Vec3) -> f32 {
    a.x * a.x + a.y * a.y + a.z * a.z
}

/// Length.
#[inline]
pub fn length(a: Vec3) -> f32 {
    sqrt_f(a.x * a.x + a.y * a.y + a.z * a.z)
}

/// Distance between two points.
#[inline]
pub fn distance(a: Vec3, b: Vec3) -> f32 {
    let d = b - a;
    sqrt_f(d.x * d.x + d.y * d.y + d.z * d.z)
}

/// Squared distance between two points.
#[inline]
pub fn distance_squared(a: Vec3, b: Vec3) -> f32 {
    let d = b - a;
    d.x * d.x + d.y * d.y + d.z * d.z
}

/// Unit vector along `a`, or zero when `a` is shorter than `sqrt(1000 * FLT_MIN)`.
#[inline]
pub fn normalize(a: Vec3) -> Vec3 {
    let length_squared = a.x * a.x + a.y * a.y + a.z * a.z;
    if length_squared > 1000.0 * FLT_MIN {
        let s = 1.0 / sqrt_f(length_squared);
        return Vec3::new(s * a.x, s * a.y, s * a.z);
    }
    Vec3::ZERO
}

/// Length and unit vector of `a`; `(0, zero)` when `a` is tiny.
#[inline]
pub fn get_length_and_normalize(a: Vec3) -> (f32, Vec3) {
    let length_squared = a.x * a.x + a.y * a.y + a.z * a.z;
    if length_squared > 1000.0 * FLT_MIN {
        let length = sqrt_f(length_squared);
        let s = 1.0 / length;
        return (length, Vec3::new(s * a.x, s * a.y, s * a.z));
    }
    (0.0, Vec3::ZERO)
}

/// True when `a` has unit length to within `100 * FLT_EPSILON`.
#[inline]
pub fn is_normalized(a: Vec3) -> bool {
    let aa = dot(a, a);
    abs_f(1.0 - aa) < 100.0 * FLT_EPSILON
}

/// Component-wise absolute value.
#[inline]
pub fn abs_v(a: Vec3) -> Vec3 {
    Vec3::new(abs_f(a.x), abs_f(a.y), abs_f(a.z))
}

/// Component-wise minimum.
#[inline]
pub fn min_v(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(min_f(a.x, b.x), min_f(a.y, b.y), min_f(a.z, b.z))
}

/// Component-wise maximum.
#[inline]
pub fn max_v(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(max_f(a.x, b.x), max_f(a.y, b.y), max_f(a.z, b.z))
}

/// True when every component is finite.
#[inline]
pub fn is_valid_vec3(a: Vec3) -> bool {
    a.x.is_finite() && a.y.is_finite() && a.z.is_finite()
}

/// A unit vector perpendicular to a unit vector `v` (Box3D's `b3ArbitraryPerp`).
#[inline]
pub fn arbitrary_perp(v: Vec3) -> Vec3 {
    // Choose the axis least aligned with `v`, so the cross product is well conditioned.
    let a = if abs_f(v.x) > 0.5 {
        Vec3::new(-0.42, 0.67, 0.0)
    } else if abs_f(v.y) > 0.5 {
        Vec3::new(0.0, -0.42, 0.67)
    } else {
        Vec3::new(0.67, 0.0, -0.42)
    };
    normalize(cross(v, a))
}

/// Rotate `v` by `q`.
#[inline]
pub fn rotate_vector(q: Quaternion, v: Vec3) -> Vec3 {
    let t1 = cross(q.v, v);
    let t2 = mul_add(t1, q.s, v);
    let t3 = cross(q.v, t2);
    mul_add(v, 2.0, t3)
}

/// Rotate `v` by the inverse of `q`.
#[inline]
pub fn inv_rotate_vector(q: Quaternion, v: Vec3) -> Vec3 {
    let t1 = cross(q.v, v);
    let t2 = mul_sub(t1, q.s, v);
    let t3 = cross(q.v, t2);
    mul_add(v, 2.0, t3)
}

/// `q1 * q2`.
#[inline]
pub fn mul_quat(q1: Quaternion, q2: Quaternion) -> Quaternion {
    let t1 = cross(q1.v, q2.v);
    let t2 = mul_add(t1, q1.s, q2.v);
    let t3 = mul_add(t2, q2.s, q1.v);
    Quaternion {
        v: t3,
        s: q1.s * q2.s - dot(q1.v, q2.v),
    }
}

/// The conjugate (inverse of a unit quaternion).
#[inline]
pub fn conjugate(q: Quaternion) -> Quaternion {
    Quaternion { v: -q.v, s: q.s }
}

/// `conj(q1) * q2` in Box3D's `b3InvMulQuat` operation order (see [`Quaternion::inv_mul`]).
#[inline]
pub fn inv_mul_quat(q1: Quaternion, q2: Quaternion) -> Quaternion {
    q1.inv_mul(q2)
}

/// Unit quaternion along `q`, or identity when `q` is tiny.
#[inline]
pub fn normalize_quat(q: Quaternion) -> Quaternion {
    let length_squared = q.v.x * q.v.x + q.v.y * q.v.y + q.v.z * q.v.z + q.s * q.s;
    if length_squared > 1000.0 * FLT_MIN {
        let s = 1.0 / sqrt_f(length_squared);
        return Quaternion {
            v: s * q.v,
            s: s * q.s,
        };
    }
    Quaternion::IDENTITY
}

/// Quaternion dot product.
#[inline]
pub fn dot_quat(a: Quaternion, b: Quaternion) -> f32 {
    a.v.x * b.v.x + a.v.y * b.v.y + a.v.z * b.v.z + a.s * b.s
}

/// Normalized linear interpolation on the shorter arc.
#[inline]
pub fn nlerp(q1: Quaternion, q2: Quaternion, alpha: f32) -> Quaternion {
    let q1 = if dot_quat(q1, q2) < 0.0 {
        Quaternion { v: -q1.v, s: -q1.s }
    } else {
        q1
    };
    let beta = 1.0 - alpha;
    let q = Quaternion {
        v: Vec3::new(
            beta * q1.v.x + alpha * q2.v.x,
            beta * q1.v.y + alpha * q2.v.y,
            beta * q1.v.z + alpha * q2.v.z,
        ),
        s: beta * q1.s + alpha * q2.s,
    };
    normalize_quat(q)
}

/// Advance `q1` by the small rotation vector `delta_rotation`.
#[inline]
pub fn integrate_rotation(q1: Quaternion, delta_rotation: Vec3) -> Quaternion {
    let q_delta = mul_quat(
        Quaternion {
            v: 0.5 * delta_rotation,
            s: 0.0,
        },
        q1,
    );
    let q2 = Quaternion {
        v: q1.v + q_delta.v,
        s: q1.s + q_delta.s,
    };
    normalize_quat(q2)
}

/// `t.q * v + t.p`.
#[inline]
pub fn transform_point(t: Transform, v: Vec3) -> Vec3 {
    rotate_vector(t.q, v) + t.p
}

/// `inv(t.q) * (v - t.p)`.
#[inline]
pub fn inv_transform_point(t: Transform, v: Vec3) -> Vec3 {
    inv_rotate_vector(t.q, v - t.p)
}

/// `a * b`.
#[inline]
pub fn mul_transforms(a: Transform, b: Transform) -> Transform {
    Transform {
        p: rotate_vector(a.q, b.p) + a.p,
        q: mul_quat(a.q, b.q),
    }
}

/// `inv(a) * b`.
#[inline]
pub fn inv_mul_transforms(a: Transform, b: Transform) -> Transform {
    Transform {
        p: inv_rotate_vector(a.q, b.p - a.p),
        q: inv_mul_quat(a.q, b.q),
    }
}

/// The inverse transform.
#[inline]
pub fn invert_transform(t: Transform) -> Transform {
    Transform {
        p: inv_rotate_vector(t.q, -t.p),
        q: conjugate(t.q),
    }
}

/// `m * v`.
#[inline]
pub fn mul_mv(m: Matrix3, v: Vec3) -> Vec3 {
    Vec3::new(
        m.cx.x * v.x + m.cy.x * v.y + m.cz.x * v.z,
        m.cx.y * v.x + m.cy.y * v.y + m.cz.y * v.z,
        m.cx.z * v.x + m.cy.z * v.y + m.cz.z * v.z,
    )
}

/// `transpose(m) * v`.
#[inline]
pub fn inv_mul_mv(m: Matrix3, v: Vec3) -> Vec3 {
    Vec3::new(dot(m.cx, v), dot(m.cy, v), dot(m.cz, v))
}

/// Component-wise absolute value of a matrix.
#[inline]
pub fn abs_matrix(m: Matrix3) -> Matrix3 {
    Matrix3 {
        cx: abs_v(m.cx),
        cy: abs_v(m.cy),
        cz: abs_v(m.cz),
    }
}

/// The rotation matrix of a unit quaternion.
#[inline]
pub fn make_matrix_from_quat(q: Quaternion) -> Matrix3 {
    let xx = q.v.x * q.v.x;
    let yy = q.v.y * q.v.y;
    let zz = q.v.z * q.v.z;
    let xy = q.v.x * q.v.y;
    let xz = q.v.x * q.v.z;
    let xw = q.v.x * q.s;
    let yz = q.v.y * q.v.z;
    let yw = q.v.y * q.s;
    let zw = q.v.z * q.s;
    Matrix3 {
        cx: Vec3::new(1.0 - 2.0 * (yy + zz), 2.0 * (xy + zw), 2.0 * (xz - yw)),
        cy: Vec3::new(2.0 * (xy - zw), 1.0 - 2.0 * (xx + zz), 2.0 * (yz + xw)),
        cz: Vec3::new(2.0 * (xz + yw), 2.0 * (yz - xw), 1.0 - 2.0 * (xx + yy)),
    }
}

/// A plane `dot(normal, x) = offset`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Plane {
    /// Unit normal.
    pub normal: Vec3,
    /// Offset along the normal.
    pub offset: f32,
}

/// Signed distance of `p` above `plane`.
#[inline]
pub fn plane_separation(plane: Plane, p: Vec3) -> f32 {
    dot(plane.normal, p) - plane.offset
}

/// The plane through `point` with unit `normal`.
#[inline]
pub fn make_plane_from_normal_and_point(normal: Vec3, point: Vec3) -> Plane {
    Plane {
        normal,
        offset: dot(normal, point),
    }
}

/// `plane` moved by `t`.
#[inline]
pub fn transform_plane(t: Transform, plane: Plane) -> Plane {
    let normal = rotate_vector(t.q, plane.normal);
    Plane {
        normal,
        offset: plane.offset + dot(normal, t.p),
    }
}

/// `plane` moved by the inverse of `t`.
#[inline]
pub fn inv_transform_plane(t: Transform, plane: Plane) -> Plane {
    let normal = inv_rotate_vector(t.q, plane.normal);
    Plane {
        normal,
        offset: plane.offset - dot(plane.normal, t.p),
    }
}

/// The box of `points`, grown by `radius`. `points` must not be empty.
pub fn make_aabb(points: &[Vec3], radius: f32) -> Aabb {
    let mut a = Aabb {
        lower: points[0],
        upper: points[0],
    };
    for &p in &points[1..] {
        a.lower = min_v(a.lower, p);
        a.upper = max_v(a.upper, p);
    }
    let r = Vec3::new(radius, radius, radius);
    a.lower -= r;
    a.upper += r;
    a
}

/// The closest points between two segments or infinite lines.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SegmentDistanceResult {
    /// Closest point on the first segment or line.
    pub point1: Vec3,
    /// Its fraction along the first direction.
    pub fraction1: f32,
    /// Closest point on the second segment or line.
    pub point2: Vec3,
    /// Its fraction along the second direction.
    pub fraction2: f32,
}

/// The closest points on the infinite lines `p1 + s1 * d1` and `p2 + s2 * d2`.
pub fn line_distance(p1: Vec3, d1: Vec3, p2: Vec3, d2: Vec3) -> SegmentDistanceResult {
    // Solve A * x = b.
    let a11 = dot(d1, d1);
    let a12 = -dot(d1, d2);
    let a21 = dot(d2, d1);
    let a22 = -dot(d2, d2);
    let w = p1 - p2;
    let b1 = -dot(d1, w);
    let b2 = -dot(d2, w);
    let det = a11 * a22 - a12 * a21;
    if det * det < 1000.0 * FLT_MIN {
        // Parallel lines: project p2 onto the first line.
        let s1 = dot(p2 - p1, d1) / dot(d1, d1);
        let s2 = 0.0;
        return SegmentDistanceResult {
            point1: mul_add(p1, s1, d1),
            fraction1: s1,
            point2: mul_add(p2, s2, d2),
            fraction2: s2,
        };
    }
    let s1 = (a22 * b1 - a12 * b2) / det;
    let s2 = (a11 * b2 - a21 * b1) / det;
    SegmentDistanceResult {
        point1: mul_add(p1, s1, d1),
        fraction1: s1,
        point2: mul_add(p2, s2, d2),
        fraction2: s2,
    }
}

/// The closest points on the segments `p1-q1` and `p2-q2`.
pub fn segment_distance(p1: Vec3, q1: Vec3, p2: Vec3, q2: Vec3) -> SegmentDistanceResult {
    let d1 = q1 - p1;
    let d2 = q2 - p2;
    let r = p1 - p2;
    let a = dot(d1, d1);
    let b = dot(d1, d2);
    let c = dot(d1, r);
    let e = dot(d2, d2);
    let f = dot(d2, r);

    if a < 100.0 * FLT_EPSILON && e < 100.0 * FLT_EPSILON {
        // Both segments are points.
        return SegmentDistanceResult {
            point1: p1,
            fraction1: 0.0,
            point2: p2,
            fraction2: 0.0,
        };
    }
    if a < 100.0 * FLT_EPSILON {
        // The first segment is a point.
        let s2 = clamp_f(f / e, 0.0, 1.0);
        return SegmentDistanceResult {
            point1: p1,
            fraction1: 0.0,
            point2: mul_add(p2, s2, d2),
            fraction2: s2,
        };
    }
    if e < 100.0 * FLT_EPSILON {
        // The second segment is a point.
        let s1 = clamp_f(-c / a, 0.0, 1.0);
        return SegmentDistanceResult {
            point1: mul_add(p1, s1, d1),
            fraction1: s1,
            point2: p2,
            fraction2: 0.0,
        };
    }

    let denom = a * e - b * b;
    let mut s1 = if denom > 1000.0 * FLT_MIN {
        clamp_f((b * f - c * e) / denom, 0.0, 1.0)
    } else {
        0.0
    };
    let mut s2 = (b * s1 + f) / e;
    // Clamp the second fraction and recompute the first if needed.
    if s2 < 0.0 {
        s1 = clamp_f(-c / a, 0.0, 1.0);
        s2 = 0.0;
    } else if s2 > 1.0 {
        s1 = clamp_f((b - c) / a, 0.0, 1.0);
        s2 = 1.0;
    }
    SegmentDistanceResult {
        point1: mul_add(p1, s1, d1),
        fraction1: s1,
        point2: mul_add(p2, s2, d2),
        fraction2: s2,
    }
}

/// The closest point on the segment `a-b` to `q`.
pub fn point_to_segment_distance(a: Vec3, b: Vec3, q: Vec3) -> Vec3 {
    let ab = b - a;
    let aq = q - a;
    let mut alpha = dot(ab, aq);
    if alpha <= 0.0 {
        return a;
    }
    let denominator = dot(ab, ab);
    if alpha > denominator {
        return b;
    }
    alpha /= denominator;
    mul_add(a, alpha, ab)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PortableTrig;

    #[test]
    fn rotation_round_trips_and_matches_the_matrix() {
        let q = Quaternion::from_axis_angle(normalize(Vec3::new(1.0, 2.0, 3.0)), 0.7, &PortableTrig);
        let v = Vec3::new(0.3, -1.2, 2.5);
        let r = rotate_vector(q, v);
        let back = inv_rotate_vector(q, r);
        assert!(length(back - v) < 1e-5);
        let m = make_matrix_from_quat(q);
        assert!(length(mul_mv(m, v) - r) < 1e-5);
        assert!(length(inv_mul_mv(m, r) - v) < 1e-5);
    }

    #[test]
    fn transforms_compose_and_invert() {
        let a = Transform::new(
            Vec3::new(1.0, 2.0, 3.0),
            Quaternion::from_axis_angle(Vec3::Z, 0.4, &PortableTrig),
        );
        let b = Transform::new(
            Vec3::new(-0.5, 0.25, 4.0),
            Quaternion::from_axis_angle(Vec3::X, -1.1, &PortableTrig),
        );
        let p = Vec3::new(0.1, 0.2, 0.3);
        let ab = mul_transforms(a, b);
        assert!(length(transform_point(ab, p) - transform_point(a, transform_point(b, p))) < 1e-5);
        let rel = inv_mul_transforms(a, b);
        assert!(length(transform_point(mul_transforms(a, rel), p) - transform_point(b, p)) < 1e-5);
        let inv = invert_transform(a);
        assert!(length(transform_point(inv, transform_point(a, p)) - p) < 1e-5);
    }

    #[test]
    fn tiny_vectors_normalize_to_zero_not_nan() {
        let tiny = Vec3::new(1e-30, 0.0, 0.0);
        assert_eq!(normalize(tiny), Vec3::ZERO);
        assert_eq!(get_length_and_normalize(Vec3::ZERO), (0.0, Vec3::ZERO));
        assert_eq!(
            normalize_quat(Quaternion::new(Vec3::new(0.0, 0.0, 0.0), 0.0)),
            Quaternion::IDENTITY
        );
        assert!(is_normalized(arbitrary_perp(Vec3::Y)));
        assert!(abs_f(dot(arbitrary_perp(Vec3::Y), Vec3::Y)) < 1e-6);
    }

    #[test]
    fn segment_distance_matches_analytic_answers() {
        // Crossing perpendicular segments 1 m apart.
        let r = segment_distance(
            Vec3::new(-1.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, -1.0, 1.0),
            Vec3::new(0.0, 1.0, 1.0),
        );
        assert_eq!(r.point1, Vec3::new(0.0, 0.0, 0.0));
        assert_eq!(r.point2, Vec3::new(0.0, 0.0, 1.0));
        // Parallel overlapping segments.
        let r = segment_distance(
            Vec3::ZERO,
            Vec3::X,
            Vec3::new(0.5, 2.0, 0.0),
            Vec3::new(1.5, 2.0, 0.0),
        );
        assert!(abs_f(distance(r.point1, r.point2) - 2.0) < 1e-6);
        // Both degenerate.
        let r = segment_distance(Vec3::ZERO, Vec3::ZERO, Vec3::X, Vec3::X);
        assert_eq!((r.point1, r.point2), (Vec3::ZERO, Vec3::X));
        let r = line_distance(Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X);
        assert!(r.fraction1.is_finite() && r.fraction2.is_finite());
    }
}
