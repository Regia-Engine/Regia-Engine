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

/// Horizontal unit normal and longest horizontal edge endpoints of a wall triangle.
pub(crate) type WallSegment = ([f32; 2], [f32; 3], [f32; 3]);

/// Extracts the horizontal normal and longest horizontal edge of a wall triangle.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR-8246: spec 121 §15.3 requires IEEE sqrt for the wall normal"
)]
pub(crate) fn wall_segment(v: [[f32; 3]; 3]) -> Option<WallSegment> {
    let [nx, ny, nz] = cross_n(v);
    // det-scan: allow(std_float_fn): spec 121 §15.3 pins IEEE sqrt in the disc push.
    let horiz = (nx * nx + nz * nz).sqrt();
    if horiz < 1e-6 || ny.abs() > horiz {
        return None;
    }
    let inv = 1.0 / horiz;
    let mut best: Option<(f32, [f32; 3], [f32; 3])> = None;
    for i in 0..3 {
        for j in i + 1..3 {
            let dx = v[i][0] - v[j][0];
            let dz = v[i][2] - v[j][2];
            let d2 = dx * dx + dz * dz;
            if best.is_none_or(|(bd, _, _)| d2 > bd) {
                best = Some((d2, v[i], v[j]));
            }
        }
    }
    best.map(|(_, a, b)| ([nx * inv, nz * inv], a, b))
}

/// The two factors `[k1, k2]` of a wall's reach: `push_one` can move a disc of radius `r` only
/// while its center is within `r * k1 + k2` (plus rounding slack) of the wall's XZ bounds
/// (ADR-8815).
pub(crate) fn wall_near_factors(v: [[f32; 3]; 3]) -> [f32; 2] {
    let Some((normal, a, b)) = wall_segment(v) else {
        return [f32::NEG_INFINITY; 2];
    };
    let abx = b[0] - a[0];
    let abz = b[2] - a[2];
    if abx * abx + abz * abz < 1e-8 {
        return [f32::NEG_INFINITY; 2];
    }
    let (ex, ez) = (f64::from(abx), f64::from(abz));
    let (nx, nz) = (f64::from(normal[0]), f64::from(normal[1]));
    let len = regia_detsim::math::sqrt_f64(ex * ex + ez * ez);
    let across = (nx * ez - nz * ex).abs() / len;
    let along = (nx * ex + nz * ez).abs() / len;
    if across.is_nan() || across < 1e-3 {
        return [f32::INFINITY; 2];
    }
    [(1.001 / across) as f32, (1.001 * len * along / across) as f32]
}
