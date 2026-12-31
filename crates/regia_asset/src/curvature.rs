// SPDX-License-Identifier: MPL-2.0
//! Per-vertex directional curvature (`CURVATURE`) for curved silhouette parallax occlusion
//! mapping (ADR-16822, `docs/formats/mesh-curvature.md`).
//!
//! Each vertex carries two signed `f32` values `[k_t, k_b]` in inverse metres (`1/m`, object
//! space): `k_t` along the surface tangent `T` and `k_b` along the bitangent `B = (N × T) * w`.
//! Positive values represent a convex surface that bends away from the outward normal (`+N`),
//! defining the local quadric `z(u, v) = -0.5 * (k_t * u^2 + k_b * v^2)` in local tangent-space
//! metres.
//!
//! Reference: Manuel M. Oliveira and Fábio Policarpo, "An Efficient Representation for Surface
//! Details", UFRGS Technical Report RP-351 (2005); Szymon Rusinkiewicz, "Estimating Curvatures
//! and Their Derivatives on Triangle Meshes", 3DPVT 2004 (per-vertex Weingarten / normal-change
//! least-squares fit).

/// Logical attribute name of the optional per-vertex curvature stream (`[k_t, k_b]`, `1/m`).
pub const CURVATURE_ATTRIBUTE_NAME: &str = "CURVATURE";

/// glTF 2.0 application-specific vertex attribute name (`_CURVATURE`, `VEC2` `FLOAT`).
///
/// External exporters write `"_CURVATURE"` in glTF JSON (the leading underscore is required by
/// the glTF 2.0 specification for application-specific semantics). The `gltf` crate strips that
/// underscore into `gltf::Semantic::Extras("CURVATURE")`.
pub const GLTF_CURVATURE_ATTRIBUTE_NAME: &str = "_CURVATURE";

/// Bytes per vertex in [`crate::CookedMesh::stream_curvature`]: two little-endian `f32` values.
pub const CURVATURE_BYTES_PER_VERTEX: usize = 8;

/// Packs `[k_t, k_b]` curvature pairs into tightly packed little-endian `f32x2` bytes.
///
/// Non-finite values are replaced with `0.0` so a malformed source never poisons the shader.
#[must_use]
pub fn pack_curvatures_f32(curvatures: &[[f32; 2]]) -> Vec<u8> {
    if curvatures.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(curvatures.len() * CURVATURE_BYTES_PER_VERTEX);
    for &[kt, kb] in curvatures {
        let kt = if kt.is_finite() { kt } else { 0.0 };
        let kb = if kb.is_finite() { kb } else { 0.0 };
        out.extend_from_slice(&kt.to_le_bytes());
        out.extend_from_slice(&kb.to_le_bytes());
    }
    out
}

/// Unpacks tightly packed little-endian `f32x2` bytes produced by [`pack_curvatures_f32`].
///
/// Trailing bytes that do not form a complete 8-byte pair are ignored; non-finite values are
/// sanitized to `0.0`.
#[must_use]
pub fn unpack_curvatures_f32(bytes: &[u8]) -> Vec<[f32; 2]> {
    let (chunks, _) = bytes.as_chunks::<CURVATURE_BYTES_PER_VERTEX>();
    chunks
        .iter()
        .map(|chunk| {
            let kt = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let kb = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            [
                if kt.is_finite() { kt } else { 0.0 },
                if kb.is_finite() { kb } else { 0.0 },
            ]
        })
        .collect()
}

/// Scales object-space curvatures by `1 / uniform_scale` when a mesh is scaled uniformly.
///
/// Curvature has units `1/m`, so scaling positions by `s > 0` divides `k_t` and `k_b` by `s`.
/// Non-finite or non-positive scales leave the slice unchanged.
pub fn scale_curvatures(curvatures: &mut [[f32; 2]], uniform_scale: f32) {
    if !uniform_scale.is_finite() || uniform_scale <= 0.0 || (uniform_scale - 1.0).abs() <= 1.0e-7 {
        return;
    }
    let inv = 1.0 / uniform_scale;
    for pair in curvatures.iter_mut() {
        pair[0] = if (pair[0] * inv).is_finite() {
            pair[0] * inv
        } else {
            0.0
        };
        pair[1] = if (pair[1] * inv).is_finite() {
            pair[1] * inv
        } else {
            0.0
        };
    }
}

/// Fits per-vertex directional curvatures `[k_t, k_b]` (in `1/m`, object space) from mesh
/// positions, normals, optional tangents, and triangle indices over each vertex's one-ring.
///
/// For each vertex `i` with orthonormal tangent frame `(T_i, B_i, N_i)` and each one-ring
/// neighbour `j`, projecting `Δp = p_j - p_i` into `(u, v) = (Δp · T_i, Δp · B_i)` and
/// `Δn = n_j - n_i` into `(d_t, d_b) = (Δn · T_i, Δn · B_i)` gives the linear Weingarten
/// relation `d_t ≈ k_t * u + k_tb * v`, `d_b ≈ k_tb * u + k_b * v`. Solving the 3×3 symmetric
/// normal equations in `f64` yields `(k_t, k_tb, k_b)` and stores `[k_t, k_b]`.
///
/// Sign convention: positive curvature is convex (surface bends away from `N_i`, so a sphere of
/// radius `r` with outward normals yields `[1/r, 1/r]`, a cylinder of radius `r` yields `[1/r, 0]`
/// or `[0, 1/r]` depending on tangent alignment, and a plane yields `[0, 0]`).
///
/// When `tangents` is empty or does not match `positions.len()`, a deterministic orthonormal
/// tangent frame is constructed from each vertex normal.
#[must_use]
pub fn compute_vertex_curvatures(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    tangents: &[[f32; 4]],
    indices: &[u32],
) -> Vec<[f32; 2]> {
    let vertex_count = positions.len();
    if vertex_count == 0 || normals.len() != vertex_count {
        return vec![[0.0, 0.0]; vertex_count];
    }

    // Build deduplicated one-ring adjacency lists per vertex.
    let mut neighbors: Vec<Vec<u32>> = vec![Vec::new(); vertex_count];
    let (tris, _) = indices.as_chunks::<3>();
    for &[a, b, c] in tris {
        let (ia, ib, ic) = (a as usize, b as usize, c as usize);
        if ia >= vertex_count || ib >= vertex_count || ic >= vertex_count {
            continue;
        }
        push_unique(&mut neighbors[ia], b);
        push_unique(&mut neighbors[ia], c);
        push_unique(&mut neighbors[ib], a);
        push_unique(&mut neighbors[ib], c);
        push_unique(&mut neighbors[ic], a);
        push_unique(&mut neighbors[ic], b);
    }

    let has_tangents = tangents.len() == vertex_count;
    let mut out = vec![[0.0, 0.0]; vertex_count];

    for (i, slot) in out.iter_mut().enumerate() {
        let Some(ni) = normalize_d(normals[i]) else {
            continue;
        };
        let (ti, bi) = if has_tangents {
            frame_from_tangent(ni, tangents[i]).unwrap_or_else(|| fallback_frame(ni))
        } else {
            fallback_frame(ni)
        };
        let pi = to_d(positions[i]);

        // Normal equations for the symmetric 2×2 shape operator [k_t, k_tb; k_tb, k_b]:
        //   min Σ [ (k_t u + k_tb v - d_t)^2 + (k_tb u + k_b v - d_b)^2 ]
        let mut eq = ShapeNormalEquations::default();

        for &j_u32 in &neighbors[i] {
            let j = j_u32 as usize;
            if j == i {
                continue;
            }
            let Some(nj) = normalize_d(normals[j]) else {
                continue;
            };
            let pj = to_d(positions[j]);
            let dp = sub_d(pj, pi);
            let u = dot_d(dp, ti);
            let v = dot_d(dp, bi);
            let r2 = u * u + v * v;
            if r2 < 1.0e-12 {
                continue;
            }
            let dn = sub_d(nj, ni);
            let dt = dot_d(dn, ti);
            let db = dot_d(dn, bi);

            eq.a00 += u * u;
            eq.a01 += u * v;
            eq.a11 += r2;
            eq.a12 += u * v;
            eq.a22 += v * v;
            eq.c0 += u * dt;
            eq.c1 += v * dt + u * db;
            eq.c2 += v * db;
        }

        let (kt, kb) = eq.solve();
        let kt_f = kt as f32;
        let kb_f = kb as f32;
        *slot = [
            if kt_f.is_finite() { kt_f } else { 0.0 },
            if kb_f.is_finite() { kb_f } else { 0.0 },
        ];
    }

    out
}

fn push_unique(list: &mut Vec<u32>, value: u32) {
    if !list.contains(&value) {
        list.push(value);
    }
}

#[derive(Default)]
struct ShapeNormalEquations {
    a00: f64,
    a01: f64,
    a11: f64,
    a12: f64,
    a22: f64,
    c0: f64,
    c1: f64,
    c2: f64,
}

impl ShapeNormalEquations {
    fn solve(&self) -> (f64, f64) {
        let minor_00 = self.a11 * self.a22 - self.a12 * self.a12;
        let det = self.a00 * minor_00 - self.a01 * self.a01 * self.a22;
        let scale = (self.a00 + self.a22).max(0.0);
        let eps = 1.0e-18 * scale * scale * scale;
        if det.abs() > eps && det.is_finite() {
            let kt = (self.c0 * minor_00 - self.a01 * (self.c1 * self.a22 - self.a12 * self.c2)) / det;
            let kb = (self.a00 * (self.a11 * self.c2 - self.a12 * self.c1) - self.a01 * self.a01 * self.c2
                + self.a01 * self.a12 * self.c0)
                / det;
            (kt, kb)
        } else {
            // Degenerate or 1D one-ring (e.g. boundary strip): solve each axis independently.
            let kt = if self.a00 > 1.0e-12 {
                self.c0 / self.a00
            } else {
                0.0
            };
            let kb = if self.a22 > 1.0e-12 {
                self.c2 / self.a22
            } else {
                0.0
            };
            (kt, kb)
        }
    }
}

fn to_d(v: [f32; 3]) -> [f64; 3] {
    [f64::from(v[0]), f64::from(v[1]), f64::from(v[2])]
}

fn sub_d(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot_d(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross_d(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize_d(v: [f32; 3]) -> Option<[f64; 3]> {
    let d = to_d(v);
    let len2 = dot_d(d, d);
    if !len2.is_finite() || len2 < 1.0e-12 {
        return None;
    }
    let inv = 1.0 / len2.sqrt();
    Some([d[0] * inv, d[1] * inv, d[2] * inv])
}

fn frame_from_tangent(n: [f64; 3], tangent: [f32; 4]) -> Option<([f64; 3], [f64; 3])> {
    let raw = [
        f64::from(tangent[0]),
        f64::from(tangent[1]),
        f64::from(tangent[2]),
    ];
    let proj = dot_d(raw, n);
    let ortho = [raw[0] - n[0] * proj, raw[1] - n[1] * proj, raw[2] - n[2] * proj];
    let len2 = dot_d(ortho, ortho);
    if !len2.is_finite() || len2 < 1.0e-12 {
        return None;
    }
    let inv = 1.0 / len2.sqrt();
    let t = [ortho[0] * inv, ortho[1] * inv, ortho[2] * inv];
    let sign = if tangent[3] < 0.0 { -1.0 } else { 1.0 };
    let b_raw = cross_d(n, t);
    let b = [b_raw[0] * sign, b_raw[1] * sign, b_raw[2] * sign];
    Some((t, b))
}

fn fallback_frame(n: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    let up = if n[1].abs() < 0.9 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let t_raw = cross_d(up, n);
    let inv = 1.0 / dot_d(t_raw, t_raw).sqrt();
    let t = [t_raw[0] * inv, t_raw[1] * inv, t_raw[2] * inv];
    let b = cross_d(n, t);
    (t, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    /// Positions, normals, tangents and triangle indices of a generated test mesh.
    type MeshStreams = (Vec<[f32; 3]>, Vec<[f32; 3]>, Vec<[f32; 4]>, Vec<u32>);

    fn uv_sphere(radius: f32, rings: usize, sectors: usize, inward: bool) -> MeshStreams {
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut tangents = Vec::new();
        let mut indices = Vec::new();
        let sign = if inward { -1.0 } else { 1.0 };

        for r in 0..=rings {
            let v = r as f32 / rings as f32;
            let theta = 0.08 + v * (std::f32::consts::PI - 0.16);
            let (st, ct) = theta.sin_cos();
            for s in 0..=sectors {
                let u = s as f32 / sectors as f32;
                let phi = u * TAU;
                let (sp, cp) = phi.sin_cos();
                let dir = [st * cp, ct, st * sp];
                positions.push([dir[0] * radius, dir[1] * radius, dir[2] * radius]);
                normals.push([dir[0] * sign, dir[1] * sign, dir[2] * sign]);
                // Tangent along +phi (circumference).
                tangents.push([-sp, 0.0, cp, 1.0]);
            }
        }
        let stride = sectors + 1;
        for r in 0..rings {
            for s in 0..sectors {
                let a = (r * stride + s) as u32;
                let b = ((r + 1) * stride + s) as u32;
                let c = ((r + 1) * stride + s + 1) as u32;
                let d = (r * stride + s + 1) as u32;
                indices.extend_from_slice(&[a, b, c, a, c, d]);
            }
        }
        (positions, normals, tangents, indices)
    }

    fn cylinder(radius: f32, height: f32, rings: usize, sectors: usize, tangent_rot_rad: f32) -> MeshStreams {
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut tangents = Vec::new();
        let mut indices = Vec::new();
        let (sr, cr) = tangent_rot_rad.sin_cos();

        for r in 0..=rings {
            let y = (r as f32 / rings as f32 - 0.5) * height;
            for s in 0..=sectors {
                let phi = (s as f32 / sectors as f32) * TAU;
                let (sp, cp) = phi.sin_cos();
                positions.push([radius * cp, y, radius * sp]);
                normals.push([cp, 0.0, sp]);
                // Circumferential unit vector is (-sp, 0, cp); axial unit vector is (0, 1, 0).
                let t = [-sp * cr, sr, cp * cr];
                tangents.push([t[0], t[1], t[2], 1.0]);
            }
        }
        let stride = sectors + 1;
        for r in 0..rings {
            for s in 0..sectors {
                let a = (r * stride + s) as u32;
                let b = ((r + 1) * stride + s) as u32;
                let c = ((r + 1) * stride + s + 1) as u32;
                let d = (r * stride + s + 1) as u32;
                indices.extend_from_slice(&[a, b, c, a, c, d]);
            }
        }
        (positions, normals, tangents, indices)
    }

    #[test]
    fn sphere_curvature_is_inverse_radius_both_ways() {
        for radius in [0.5_f32, 1.0, 2.5] {
            let expected = 1.0 / radius;
            let (positions, normals, tangents, indices) = uv_sphere(radius, 16, 24, false);
            let curv = compute_vertex_curvatures(&positions, &normals, &tangents, &indices);
            assert_eq!(curv.len(), positions.len());
            for (idx, &[kt, kb]) in curv.iter().enumerate() {
                assert!(
                    (kt - expected).abs() < 1.0e-3 && (kb - expected).abs() < 1.0e-3,
                    "radius {radius} vertex {idx}: got [{kt}, {kb}], expected [{expected}, {expected}]"
                );
            }
        }
    }

    #[test]
    fn concave_sphere_curvature_is_negative_inverse_radius() {
        let radius = 2.0_f32;
        let expected = -1.0 / radius;
        let (positions, normals, tangents, indices) = uv_sphere(radius, 12, 20, true);
        let curv = compute_vertex_curvatures(&positions, &normals, &tangents, &indices);
        for (idx, &[kt, kb]) in curv.iter().enumerate() {
            assert!(
                (kt - expected).abs() < 1.0e-3 && (kb - expected).abs() < 1.0e-3,
                "concave vertex {idx}: got [{kt}, {kb}], expected [{expected}, {expected}]"
            );
        }
    }

    #[test]
    fn cylinder_curvature_is_inverse_radius_and_zero() {
        for radius in [0.5_f32, 2.0] {
            let expected = 1.0 / radius;
            // Tangent along circumference: k_t = 1/r, k_b = 0.
            let (positions, normals, tangents, indices) = cylinder(radius, 2.0, 8, 24, 0.0);
            let curv = compute_vertex_curvatures(&positions, &normals, &tangents, &indices);
            for (idx, &[kt, kb]) in curv.iter().enumerate() {
                assert!(
                    (kt - expected).abs() < 1.0e-3 && kb.abs() < 1.0e-3,
                    "cylinder r={radius} vertex {idx}: got [{kt}, {kb}], expected [{expected}, 0]"
                );
            }

            // Tangent rotated 90 degrees (along axis): k_t = 0, k_b = 1/r.
            let (positions, normals, tangents, indices) =
                cylinder(radius, 2.0, 8, 24, std::f32::consts::FRAC_PI_2);
            let curv = compute_vertex_curvatures(&positions, &normals, &tangents, &indices);
            for (idx, &[kt, kb]) in curv.iter().enumerate() {
                assert!(
                    kt.abs() < 1.0e-3 && (kb - expected).abs() < 1.0e-3,
                    "transposed cylinder r={radius} vertex {idx}: got [{kt}, {kb}], expected [0, {expected}]"
                );
            }

            // Tangent rotated 45 degrees: Euler's formula gives k_t = k_b = 1/(2r).
            let half = 0.5 * expected;
            let (positions, normals, tangents, indices) =
                cylinder(radius, 2.0, 8, 24, std::f32::consts::FRAC_PI_4);
            let curv = compute_vertex_curvatures(&positions, &normals, &tangents, &indices);
            for (idx, &[kt, kb]) in curv.iter().enumerate() {
                assert!(
                    (kt - half).abs() < 1.0e-3 && (kb - half).abs() < 1.0e-3,
                    "rotated cylinder r={radius} vertex {idx}: got [{kt}, {kb}], expected [{half}, {half}]"
                );
            }
        }
    }

    #[test]
    fn plane_curvature_is_zero() {
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut tangents = Vec::new();
        let mut indices = Vec::new();
        let n = 6usize;
        for z in 0..=n {
            for x in 0..=n {
                positions.push([x as f32 * 0.5, 0.0, z as f32 * 0.5]);
                normals.push([0.0, 1.0, 0.0]);
                tangents.push([1.0, 0.0, 0.0, 1.0]);
            }
        }
        let stride = n + 1;
        for z in 0..n {
            for x in 0..n {
                let a = (z * stride + x) as u32;
                let b = ((z + 1) * stride + x) as u32;
                let c = ((z + 1) * stride + x + 1) as u32;
                let d = (z * stride + x + 1) as u32;
                indices.extend_from_slice(&[a, b, c, a, c, d]);
            }
        }
        let curv = compute_vertex_curvatures(&positions, &normals, &tangents, &indices);
        assert_eq!(curv.len(), positions.len());
        for (idx, &[kt, kb]) in curv.iter().enumerate() {
            assert!(
                kt.abs() < 1.0e-6 && kb.abs() < 1.0e-6,
                "plane vertex {idx}: got [{kt}, {kb}], expected [0, 0]"
            );
        }
    }

    #[test]
    fn pack_and_unpack_round_trips_and_sanitizes_non_finite() {
        let input = [[1.5_f32, -0.25], [f32::NAN, f32::INFINITY], [0.0, 4.0]];
        let packed = pack_curvatures_f32(&input);
        assert_eq!(packed.len(), input.len() * CURVATURE_BYTES_PER_VERTEX);
        let unpacked = unpack_curvatures_f32(&packed);
        assert_eq!(unpacked, vec![[1.5, -0.25], [0.0, 0.0], [0.0, 4.0]]);

        let mut scaled = vec![[2.0, -4.0]];
        scale_curvatures(&mut scaled, 2.0);
        assert_eq!(scaled, vec![[1.0, -2.0]]);
    }

    #[test]
    fn degenerate_and_empty_meshes_return_zero_curvature() {
        assert!(compute_vertex_curvatures(&[], &[], &[], &[]).is_empty());
        let curv = compute_vertex_curvatures(&[[0.0; 3]; 3], &[[0.0; 3]; 3], &[], &[0, 1, 2]);
        assert_eq!(curv, vec![[0.0, 0.0]; 3]);
    }
}
