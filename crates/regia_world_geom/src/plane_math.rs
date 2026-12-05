// SPDX-License-Identifier: MPL-2.0
//! Plane arithmetic shared by the native query and the support-pages cook (ADR-8246, ADR-10407).
//!
//! The cook's builder calls [`plane_valid`] and [`cross_n`] so the triangle set matches the
//! prototype. It does not call `unit_up`: the reported unit normal is rebuilt when a packed
//! member is expanded.

use crate::units::m_to_mm;

pub(crate) fn cross_n(v: [[f32; 3]; 3]) -> [f32; 3] {
    let [a, b, c] = v;
    let [ux, uy, uz] = sub(b, a);
    let [vx, vy, vz] = sub(c, a);
    [uy * vz - uz * vy, uz * vx - ux * vz, ux * vy - uy * vx]
}

pub(crate) fn len2_of(n: [f32; 3]) -> f32 {
    n[0] * n[0] + n[1] * n[1] + n[2] * n[2]
}

/// The reported unit normal of a plane whose unnormalized normal is `n` (`cross_n` of its
/// triangle). Spec 121 § 15.3. The native query calls it; the pages cook does not.
#[cfg(feature = "stage_b")]
#[expect(
    clippy::disallowed_methods,
    reason = "ADR-8246: spec 121 §15.3 requires IEEE sqrt for normals, never libm on the native query path"
)]
pub(crate) fn unit_up(n: [f32; 3]) -> [f32; 3] {
    // det-scan: allow(std_float_fn): spec 121 §15.3 requires IEEE sqrt for the reported normal only.
    let len = len2_of(n).sqrt();
    let inv = if len >= 1e-8 { 1.0 / len } else { 0.0 };
    let normal = [n[0] * inv, n[1] * inv, n[2] * inv];
    if normal[1] < 0.0 {
        normal.map(|c| -c)
    } else {
        normal
    }
}

/// `true` when `sqrt(n·n) >= 1e-8` and `|ny| >= 1e-6`.
///
/// A squared length of at least 1 has an IEEE square root of at least 1, so that arm does not
/// take the square root. Shorter vectors keep it, and the 1e-8 cut does not move (ADR-8246 R7).
#[expect(
    clippy::disallowed_methods,
    reason = "ADR-8246: spec 121 §15.3 requires IEEE sqrt for normals, never libm on the native query path"
)]
pub(crate) fn plane_valid(n: [f32; 3]) -> bool {
    let len2 = len2_of(n);
    // det-scan: allow(std_float_fn): spec 121 §15.3 pins IEEE sqrt for the plane length cut (ADR-8246 R7).
    let long_enough = if len2 >= 1.0 { true } else { len2.sqrt() >= 1e-8 };
    long_enough && n[1].abs() >= 1e-6
}

/// Lexicographic key of a triangle's vertices in canonical integer millimetres (ADR-8246 R4).
#[must_use]
pub(crate) fn canonical_mm_key(v: [[f32; 3]; 3]) -> [[i32; 3]; 3] {
    let mut key = v.map(|p| [m_to_mm(p[0]), m_to_mm(p[1]), m_to_mm(p[2])]);
    key.sort_unstable();
    key
}

pub(crate) fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
