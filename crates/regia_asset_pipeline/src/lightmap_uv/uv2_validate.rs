// SPDX-License-Identifier: MPL-2.0
//! Authored second-UV (`TEXCOORD_1`) validation for `--unwrap uv2` (ADR-16579).
//!
//! Checks that every coordinate is finite and within `0..=1`, and that no two non-degenerate
//! triangles have overlapping interiors in UV space. Uses a U-axis sweep-and-prune broad phase
//! paired with exact `f64` 2D Separating Axis Theorem (SAT) interior tests (Ericson 2004,
//! *Real-Time Collision Detection*, ch. 5 & 7; O'Rourke 1998, *Computational Geometry in C*, ch. 1).

use super::LightmapUvError;

/// Error code emitted when two triangles overlap in authored `TEXCOORD_1` space.
pub const LIGHTMAP_UV_OVERLAP_CODE: &str = "lightmap_uv_overlap";

/// Minimum doubled UV-space triangle area considered non-degenerate.
const AREA_EPS: f64 = 1e-12;

/// Normalized perpendicular tolerance for edge separation (above `f32` rounding noise, far below
/// one texel on an 8192 atlas).
const SEP_EPS: f64 = 1e-6;

/// One pair of triangles whose interiors overlap in authored `TEXCOORD_1` space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uv2Overlap {
    /// Lower triangle index (`indices / 3`).
    pub tri_a: usize,
    /// Higher triangle index (`indices / 3`).
    pub tri_b: usize,
}

#[derive(Clone, Copy)]
struct Tri2D {
    tri: usize,
    verts: [[f64; 2]; 3],
    min_u: f64,
    max_u: f64,
    min_v: f64,
    max_v: f64,
}

#[inline]
fn cross2(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

/// Returns `true` when some edge of CCW triangle `poly` separates `poly`'s interior from `other`.
fn has_separating_edge(poly: &[[f64; 2]; 3], other: &[[f64; 2]; 3]) -> bool {
    for k in 0..3 {
        let p0 = poly[k];
        let p1 = poly[(k + 1) % 3];
        let ex = p1[0] - p0[0];
        let ey = p1[1] - p0[1];
        let len = ex.hypot(ey);
        if len <= 0.0 {
            continue;
        }
        let tol = SEP_EPS * len;
        let all_outside = other
            .iter()
            .all(|q| ex * (q[1] - p0[1]) - ey * (q[0] - p0[0]) <= tol);
        if all_outside {
            return true;
        }
    }
    false
}

/// Returns `true` when two CCW triangles have intersecting interiors (strict positive-area overlap).
fn triangles_overlap_interior(a: &[[f64; 2]; 3], b: &[[f64; 2]; 3]) -> bool {
    !has_separating_edge(a, b) && !has_separating_edge(b, a)
}

/// Finds the first deterministic pair of non-degenerate triangles whose interiors overlap in
/// `uv2`, or `None` when every pair is disjoint (sharing edges or vertices is allowed).
#[must_use]
pub fn find_uv2_overlap(uv2: &[[f32; 2]], indices: &[u32]) -> Option<Uv2Overlap> {
    let tri_count = indices.len() / 3;
    let mut tris = Vec::with_capacity(tri_count);
    for (tri, chunk) in indices.as_chunks::<3>().0.iter().enumerate() {
        let (Some(&p0), Some(&p1), Some(&p2)) = (
            uv2.get(chunk[0] as usize),
            uv2.get(chunk[1] as usize),
            uv2.get(chunk[2] as usize),
        ) else {
            continue;
        };
        let a = [f64::from(p0[0]), f64::from(p0[1])];
        let mut b = [f64::from(p1[0]), f64::from(p1[1])];
        let mut c = [f64::from(p2[0]), f64::from(p2[1])];
        let area2 = cross2(a, b, c);
        if !area2.is_finite() || area2.abs() <= AREA_EPS {
            continue;
        }
        if area2 < 0.0 {
            std::mem::swap(&mut b, &mut c);
        }
        let min_u = a[0].min(b[0]).min(c[0]);
        let max_u = a[0].max(b[0]).max(c[0]);
        let min_v = a[1].min(b[1]).min(c[1]);
        let max_v = a[1].max(b[1]).max(c[1]);
        tris.push(Tri2D {
            tri,
            verts: [a, b, c],
            min_u,
            max_u,
            min_v,
            max_v,
        });
    }
    tris.sort_by(|a, b| a.min_u.total_cmp(&b.min_u).then(a.tri.cmp(&b.tri)));
    for i in 0..tris.len() {
        let ti = tris[i];
        for tj in &tris[i + 1..] {
            if tj.min_u >= ti.max_u - SEP_EPS {
                break;
            }
            if tj.max_v <= ti.min_v + SEP_EPS || tj.min_v >= ti.max_v - SEP_EPS {
                continue;
            }
            if triangles_overlap_interior(&ti.verts, &tj.verts) {
                return Some(Uv2Overlap {
                    tri_a: ti.tri.min(tj.tri),
                    tri_b: ti.tri.max(tj.tri),
                });
            }
        }
    }
    None
}

/// Validates an authored `TEXCOORD_1` layout for lightmap baking (`--unwrap uv2`):
///
/// - non-empty triangle list with valid vertex indices (`lightmap_uv_empty`,
///   `lightmap_uv_invalid_mesh`),
/// - every coordinate finite and inside `0.0..=1.0` (`lightmap_uv_invalid_mesh`),
/// - no two non-degenerate triangles overlap in UV2 (`lightmap_uv_overlap`).
///
/// # Errors
///
/// [`LightmapUvError`] with code `lightmap_uv_empty`, `lightmap_uv_invalid_mesh`, or
/// `lightmap_uv_overlap`.
pub fn validate_authored_uv2(name: &str, uv2: &[[f32; 2]], indices: &[u32]) -> Result<(), LightmapUvError> {
    if indices.is_empty() {
        return Err(LightmapUvError::new(
            "lightmap_uv_empty",
            format!("entry `{name}` has no triangles"),
        ));
    }
    if !indices.len().is_multiple_of(3) {
        return Err(LightmapUvError::new(
            "lightmap_uv_invalid_mesh",
            format!(
                "entry `{name}` has {} indices, not a multiple of 3",
                indices.len()
            ),
        ));
    }
    if let Some(&bad) = indices.iter().find(|&&i| i as usize >= uv2.len()) {
        return Err(LightmapUvError::new(
            "lightmap_uv_invalid_mesh",
            format!("entry `{name}`: index {bad} is past {} UV2 vertices", uv2.len()),
        ));
    }
    if uv2
        .iter()
        .flatten()
        .any(|v| !v.is_finite() || *v < 0.0 || *v > 1.0)
    {
        return Err(LightmapUvError::new(
            "lightmap_uv_invalid_mesh",
            format!("entry `{name}` has a TEXCOORD_1 coordinate outside 0..=1"),
        ));
    }
    if let Some(overlap) = find_uv2_overlap(uv2, indices) {
        return Err(LightmapUvError::new(
            LIGHTMAP_UV_OVERLAP_CODE,
            format!(
                "entry `{name}` has overlapping triangles in TEXCOORD_1 (triangles {} and {})",
                overlap.tri_a, overlap.tri_b
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kib_asset_cooked_lightmap_uv2_overlap_validation_cases() {
        // Adjacent triangles sharing an edge in a packed quad pass.
        let quad_uv = [[0.0f32, 0.0], [0.4, 0.0], [0.4, 0.4], [0.0, 0.4]];
        let quad_idx = [0u32, 1, 2, 0, 2, 3];
        assert!(validate_authored_uv2("quad", &quad_uv, &quad_idx).is_ok());

        // Two packed non-overlapping islands separated by a small gutter pass.
        let islands_uv = [
            [0.05f32, 0.05],
            [0.45, 0.05],
            [0.45, 0.45],
            [0.05, 0.45],
            [0.55, 0.55],
            [0.95, 0.55],
            [0.95, 0.95],
            [0.55, 0.95],
        ];
        let islands_idx = [0u32, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7];
        assert!(validate_authored_uv2("islands", &islands_uv, &islands_idx).is_ok());

        // Stacked identical triangles (mirrored/reused UV island) fail with lightmap_uv_overlap.
        let stacked_uv = [
            [0.1f32, 0.1],
            [0.9, 0.1],
            [0.9, 0.9],
            [0.1, 0.1],
            [0.9, 0.1],
            [0.9, 0.9],
        ];
        let stacked_idx = [0u32, 1, 2, 3, 4, 5];
        let err = validate_authored_uv2("stacked", &stacked_uv, &stacked_idx)
            .expect_err("stacked triangles overlap");
        assert_eq!(err.code, LIGHTMAP_UV_OVERLAP_CODE);
        assert!(err.message.contains("0") && err.message.contains("1"), "{err}");

        // Crossing triangles with no vertex inside the other (Star of David) fail.
        let cross_uv = [
            [0.5f32, 0.9],
            [0.1, 0.2],
            [0.9, 0.2],
            [0.5, 0.1],
            [0.9, 0.8],
            [0.1, 0.8],
        ];
        let cross_idx = [0u32, 1, 2, 3, 4, 5];
        let err =
            validate_authored_uv2("cross", &cross_uv, &cross_idx).expect_err("crossing triangles overlap");
        assert_eq!(err.code, LIGHTMAP_UV_OVERLAP_CODE);

        // Folded triangle sharing an edge on the same side fails.
        let folded_uv = [[0.1f32, 0.1], [0.9, 0.1], [0.5, 0.9], [0.5, 0.5]];
        let folded_idx = [0u32, 1, 2, 0, 1, 3];
        let err =
            validate_authored_uv2("folded", &folded_uv, &folded_idx).expect_err("folded triangle overlaps");
        assert_eq!(err.code, LIGHTMAP_UV_OVERLAP_CODE);

        // Degenerate zero-area triangles do not false-positive.
        let degen_uv = [[0.0f32, 0.5], [1.0, 0.5], [1.0, 0.5], [0.0, 0.5]];
        assert!(validate_authored_uv2("degen", &degen_uv, &quad_idx).is_ok());

        // Out-of-range coordinate fails with lightmap_uv_invalid_mesh.
        let oob_uv = [[0.0f32, 0.0], [1.2, 0.0], [0.5, 0.5]];
        let err = validate_authored_uv2("oob", &oob_uv, &[0, 1, 2]).expect_err("oob");
        assert_eq!(err.code, "lightmap_uv_invalid_mesh");
    }
}
