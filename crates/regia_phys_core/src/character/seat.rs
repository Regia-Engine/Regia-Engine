// SPDX-License-Identifier: MPL-2.0
//! Model hierarchy and upright seat transforms.

use crate::DetMath;
use crate::linalg::Vec3;
use crate::portable::vec::normalize_or;
use crate::types::{Basis3, BasisPose};

/// Carry a point through case-insensitive parent nodes into model coordinates.
///
/// Each node stores its name, parent name and a column-major affine 3-by-4 matrix.
/// The first matching node wins; at most `nodes.len()` transforms are applied so a
/// malformed cycle terminates. Missing parents end the walk with the point reached so far.
/// Each coordinate is `(((m0*x + m3*y) + m6*z) + m9)`, with one f32 rounding per operation.
#[must_use]
pub fn carry_to_model(nodes: &[(String, String, [f32; 12])], parent: &str, p: [f32; 3]) -> [f32; 3] {
    let _span = tracing::trace_span!("character.carry_to_model", nodes = nodes.len()).entered();
    let mut p = p;
    let mut cur = parent;
    for _ in 0..nodes.len() {
        let Some((_, up, m)) = nodes.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(cur)) else {
            break;
        };
        p = [
            m[0] * p[0] + m[3] * p[1] + m[6] * p[2] + m[9],
            m[1] * p[0] + m[4] * p[1] + m[7] * p[2] + m[10],
            m[2] * p[0] + m[5] * p[1] + m[8] * p[2] + m[11],
        ];
        cur = up;
    }
    p
}

/// World-space seat point from a model offset along right, up and front.
///
/// Zero offset returns the position directly, preserving its raw bits. Otherwise the
/// sum is `position + ((right*offset.x + up*offset.y) + front*offset.z)` component by component.
#[must_use]
pub fn seat_point(transform: &BasisPose, offset: Vec3) -> Vec3 {
    if offset == Vec3::ZERO {
        return transform.position;
    }
    let r = &transform.rotation;
    transform.position + ((r.right.scale(offset.x) + r.up.scale(offset.y)) + r.front.scale(offset.z))
}

/// Upright basis facing the horizontal projection of `front`, or +Z for a degenerate projection.
///
/// The projection is normalized through the shared deterministic vector helper. Right is
/// `(front.z, 0, -front.x)` and up is +Y. Only the horizontal direction survives.
#[must_use]
pub fn upright(math: &dyn DetMath, front: Vec3) -> Basis3 {
    let f = normalize_or(math, [front.x, 0.0, front.z], [0.0, 0.0, 1.0]);
    Basis3 {
        right: Vec3::new(f[2], 0.0, -f[0]),
        up: Vec3::Y,
        front: Vec3::new(f[0], f[1], f[2]),
    }
}
