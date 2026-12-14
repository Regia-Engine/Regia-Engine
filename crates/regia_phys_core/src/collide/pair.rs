// SPDX-License-Identifier: MPL-2.0
//! Primitive pair tests: sphere-sphere, closest point on segment, and exact sphere-vs-convex-part,
//! plus the discrete [`PairContact`] result and horizontal [`STACK_DIRS`] tie-break directions.

use crate::collide::pool::WorldPart;
use crate::float::{det_clamp, det_max};
use crate::linalg::{Vec3, sqrt};

/// Result of a discrete pair contact test, ready for position and velocity resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PairContact {
    /// Unit direction from the first body toward the second, along which they are pushed apart.
    pub dir: Vec3,
    /// Overlap distance (meters) the bodies must separate along `dir` (before slop and caps).
    pub push: f32,
    /// Whether the contact is a landing (resolved along the vertical axis).
    pub vertical: bool,
}

/// Eight unit directions in the horizontal plane used to break ties deterministically when two
/// spheres occupy the same position, indexed by a pair salt.
pub const STACK_DIRS: [(f32, f32); 8] = [
    (1.0, 0.0),
    (0.707_106_77, 0.707_106_77),
    (0.0, 1.0),
    (-0.707_106_77, 0.707_106_77),
    (-1.0, 0.0),
    (-0.707_106_77, -0.707_106_77),
    (0.0, -1.0),
    (0.707_106_77, -0.707_106_77),
];

/// Deterministic unit separation direction orthogonal to `up`, selected from [`STACK_DIRS`] by
/// `salt`.
///
/// For the standard `+Y` up axis (`Vec3::Y`), returns `(x, 0.0, z)` directly with no extra
/// rounding. For any other finite non-zero `up` axis, builds a deterministic right-handed tangent
/// basis orthogonal to `up` and combines the two components of `STACK_DIRS[salt % 8]`.
/// Zero or non-finite axes fall back to the standard XZ plane.
#[must_use]
pub fn stack_dir(salt: usize, up: Vec3) -> Vec3 {
    let (x, z) = STACK_DIRS[salt % STACK_DIRS.len()];
    if up == Vec3::Y {
        return Vec3::new(x, 0.0, z);
    }
    let mut u = up.normalize();
    if u == Vec3::ZERO || !u.length_squared().is_finite() {
        let scale = det_max(up.x.abs(), det_max(up.y.abs(), up.z.abs()));
        if scale.is_finite() && scale > 0.0 {
            u = Vec3::new(up.x / scale, up.y / scale, up.z / scale).normalize();
        } else {
            return Vec3::new(x, 0.0, z);
        }
    }
    if u == Vec3::ZERO {
        return Vec3::new(x, 0.0, z);
    }
    // Choose a reference axis bounded away from alignment with `u` for a stable tangent basis.
    let ref_axis = if u.z.abs() < 0.9 { Vec3::Z } else { Vec3::X };
    let right = u.cross(ref_axis).normalize();
    let forward = right.cross(u).normalize();
    right.scale(x) + forward.scale(z)
}

/// Overlap test between two spheres `(ca, ra)` and `(cb, rb)`.
///
/// Returns `(normal, depth)` with unit `normal` pointing from `a` toward `b`, or `None` when
/// separated. When the centers coincide (`|cb - ca|^2 < 1e-8`), breaks the tie deterministically
/// along [`stack_dir`]`(salt, up)`.
#[must_use]
pub fn sphere_sphere(ca: Vec3, ra: f32, cb: Vec3, rb: f32, salt: usize, up: Vec3) -> Option<(Vec3, f32)> {
    let d = cb - ca;
    let reach = ra + rb;
    let d2 = d.dot(d);
    if d2 >= reach * reach {
        return None;
    }
    if d2 < 1e-8 {
        return Some((stack_dir(salt, up), reach));
    }
    let dist = sqrt(d2);
    Some((d.scale(1.0 / dist), reach - dist))
}

/// Closest point on the closed line segment `a`–`b` to `q`.
#[must_use]
pub fn closest_on_segment(q: Vec3, a: Vec3, b: Vec3) -> Vec3 {
    let ab = b - a;
    let len2 = ab.dot(ab);
    if len2 <= 0.0 {
        return a;
    }
    let t = det_clamp((q - a).dot(ab) / len2, 0.0, 1.0);
    a + ab.scale(t)
}

/// Exact overlap test between a sphere (center `q` relative to the part's body, radius `r`) and a
/// convex [`WorldPart`].
///
/// Returns `(normal, depth)` with unit `normal` pointing from the sphere toward the part:
/// - when `q` is inside the part (`s <= 0`), exits through the nearest face;
/// - when `q`'s perpendicular foot onto the farthest face lies on the part,
///   uses that face normal;
/// - otherwise finds the closest point across all hull edges (which covers corners too).
#[must_use]
pub fn sphere_part(q: Vec3, r: f32, part: &WorldPart) -> Option<(Vec3, f32)> {
    sphere_part_with_face_slack(q, r, part, 0.0)
}

/// Sphere-part overlap with an optional caller-supplied relative face-foot tolerance.
///
/// A positive finite `face_slack_scale` computes `slack = face_slack_scale * (1.0 + part.radius)`
/// with one rounded addition followed by one rounded multiplication. After projecting `foot`,
/// each plane accepts `dot(normal, foot) <= offset + slack` with a rounded addition to its offset.
/// This preserves face snapping within that tolerance, including the face's normal and
/// depth; it can conservatively report a near-edge contact that the exact query rejects.
/// Zero, negative, and non-finite scales use [`sphere_part`]'s exact classification.
#[must_use]
pub fn sphere_part_with_face_slack(
    q: Vec3,
    r: f32,
    part: &WorldPart,
    face_slack_scale: f32,
) -> Option<(Vec3, f32)> {
    let mut far = (f32::MIN, Vec3::ZERO);
    let mut far_axis = 0;
    for (axis, &(n, w)) in part.planes.iter().enumerate() {
        let s = n.dot(q) - w;
        if s > far.0 {
            far = (s, n);
            far_axis = axis;
        }
    }
    let (s, n) = far;
    if s > r {
        return None;
    }
    if s <= 0.0 {
        return Some((n.scale(-1.0), r - s));
    }
    let foot = q - n.scale(s);
    let on_face = if face_slack_scale.is_finite() && face_slack_scale > 0.0 {
        let slack = face_slack_scale * (1.0 + part.radius);
        part.planes.iter().all(|&(m, w)| m.dot(foot) <= w + slack)
    } else {
        // The defining face already contains its projection; rechecking it introduces
        // roundoff from projecting with an approximately unit normal.
        part.planes
            .iter()
            .enumerate()
            .all(|(axis, &(m, w))| axis == far_axis || m.dot(foot) <= w)
    };
    if on_face {
        return Some((n.scale(-1.0), r - s));
    }
    let mut best = (f32::MAX, Vec3::ZERO);
    for e in &part.edges {
        let (Some(&a), Some(&b)) = (part.verts.get(e[0] as usize), part.verts.get(e[1] as usize)) else {
            continue;
        };
        let c = closest_on_segment(q, a, b);
        let d = c - q;
        let d2 = d.dot(d);
        if d2 < best.0 {
            best = (d2, d);
        }
    }
    if best.0 >= r * r || best.0 == f32::MAX {
        return None;
    }
    let dist = sqrt(best.0);
    if dist <= 1e-6 {
        return Some((n.scale(-1.0), r - s));
    }
    Some((best.1.scale(1.0 / dist), r - dist))
}
