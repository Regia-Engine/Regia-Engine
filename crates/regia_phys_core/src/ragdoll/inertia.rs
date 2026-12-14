// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Math/EigenValueSymmetric.h and Jolt/Physics/Body/MassProperties.cpp, MIT license.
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
//! Principal-moment eigendecomposition for 3x3 symmetric inertia tensors.
//!
//! Used by [`super::RagdollSettings::stabilize`] to decompose each ragdoll body's inertia tensor
//! into principal axes and principal moments of inertia, clamp/raise the moments toward the sum
//! of its children's moments, and recompose the conditioned tensor in body space. All arithmetic
//! follows the Strict rules (f32, no fused multiply-add, [`crate::linalg::sqrt`]).

use crate::linalg::{Mat3, Vec3, sqrt};

/// Maximum number of Jacobi sweeps (Jolt's `cMaxSweeps`).
const MAX_SWEEPS: usize = 50;

/// Compute the eigenvalues and orthonormal eigenvectors of a 3x3 real symmetric matrix by cyclic
/// Jacobi rotations (Jolt's `EigenValueSymmetric`).
///
/// Returns `(eigenvectors, eigenvalues)` where column `i` of `eigenvectors` corresponds to
/// `eigenvalues.get(i)`. Returns `None` if the input contains non-finite values or fails to
/// converge within 50 sweeps.
#[must_use]
pub fn eigen_value_symmetric_3x3(matrix: Mat3) -> Option<(Mat3, Vec3)> {
    if !matrix.cx.is_finite() || !matrix.cy.is_finite() || !matrix.cz.is_finite() {
        return None;
    }

    // Symmetrize into a row-major 3x3 array `a[row][col]` so indexing matches Jolt's `a(ip, iq)`.
    let mut a = [
        [matrix.cx.x, matrix.cy.x, matrix.cz.x],
        [matrix.cy.x, matrix.cy.y, matrix.cz.y],
        [matrix.cz.x, matrix.cz.y, matrix.cz.z],
    ];
    let mut v = [[1.0_f32, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    let mut b = [a[0][0], a[1][1], a[2][2]];
    let mut d = b;
    let mut z = [0.0_f32; 3];

    for sweep in 0..MAX_SWEEPS {
        let sm = a[0][1].abs() + a[0][2].abs() + a[1][2].abs();
        let avg_sm = sm / 9.0;
        if avg_sm < f32::MIN_POSITIVE {
            let eig_vec = Mat3 {
                cx: Vec3::new(v[0][0], v[1][0], v[2][0]),
                cy: Vec3::new(v[0][1], v[1][1], v[2][1]),
                cz: Vec3::new(v[0][2], v[1][2], v[2][2]),
            };
            let eig_val = Vec3::new(d[0], d[1], d[2]);
            return Some((eig_vec, eig_val));
        }

        let thresh = if sweep < 4 {
            0.2 * avg_sm
        } else {
            f32::MIN_POSITIVE
        };

        for ip in 0..2 {
            for iq in (ip + 1)..3 {
                let a_pq = a[ip][iq];
                let abs_a_pq = a_pq.abs();
                let g = 100.0 * abs_a_pq;

                if sweep > 4 && d[ip].abs() + g == d[ip].abs() && d[iq].abs() + g == d[iq].abs() {
                    a[ip][iq] = 0.0;
                } else if abs_a_pq > thresh {
                    let h = d[iq] - d[ip];
                    let abs_h = h.abs();
                    let t = if abs_h + g == abs_h {
                        a_pq / h
                    } else {
                        let theta = 0.5 * h / a_pq;
                        let mut t = 1.0 / (theta.abs() + sqrt(1.0 + theta * theta));
                        if theta < 0.0 {
                            t = -t;
                        }
                        t
                    };

                    let c = 1.0 / sqrt(1.0 + t * t);
                    let s = t * c;
                    let tau = s / (1.0 + c);
                    let delta = t * a_pq;

                    a[ip][iq] = 0.0;
                    z[ip] -= delta;
                    z[iq] += delta;
                    d[ip] -= delta;
                    d[iq] += delta;

                    for row in a.iter_mut().take(ip) {
                        let g0 = row[ip];
                        let h0 = row[iq];
                        row[ip] = g0 - s * (h0 + g0 * tau);
                        row[iq] = h0 + s * (g0 - h0 * tau);
                    }
                    let (a_top, a_rest) = a.split_at_mut(ip + 1);
                    for (offset, row) in a_rest.iter_mut().take(iq - ip - 1).enumerate() {
                        let j = ip + 1 + offset;
                        let g0 = a_top[ip][j];
                        let h0 = row[iq];
                        a_top[ip][j] = g0 - s * (h0 + g0 * tau);
                        row[iq] = h0 + s * (g0 - h0 * tau);
                    }
                    let (a_hi, a_lo) = a.split_at_mut(iq);
                    for (entry_p, entry_q) in a_hi[ip][(iq + 1)..3]
                        .iter_mut()
                        .zip(a_lo[0][(iq + 1)..3].iter_mut())
                    {
                        let g0 = *entry_p;
                        let h0 = *entry_q;
                        *entry_p = g0 - s * (h0 + g0 * tau);
                        *entry_q = h0 + s * (g0 - h0 * tau);
                    }
                    for row in &mut v {
                        let g0 = row[ip];
                        let h0 = row[iq];
                        row[ip] = g0 - s * (h0 + g0 * tau);
                        row[iq] = h0 + s * (g0 - h0 * tau);
                    }
                }
            }
        }

        for ip in 0..3 {
            b[ip] += z[ip];
            d[ip] = b[ip];
            z[ip] = 0.0;
        }
    }

    None
}

/// Decompose a body-space 3x3 inertia tensor into a right-handed rotation matrix `rotation` and
/// principal moments `diagonal` sorted descending (`diagonal.x >= diagonal.y >= diagonal.z`),
/// matching Jolt's `MassProperties::DecomposePrincipalMomentsOfInertia`.
#[must_use]
pub fn decompose_principal_moments(inertia: Mat3) -> Option<(Mat3, Vec3)> {
    let (eig_vec, eig_val) = eigen_value_symmetric_3x3(inertia)?;
    let cols = [eig_vec.cx, eig_vec.cy, eig_vec.cz];
    let vals = [eig_val.x, eig_val.y, eig_val.z];

    // Insertion sort descending so index 0 holds the largest principal moment.
    let mut order = [0usize, 1, 2];
    for i in 1..3 {
        let key = order[i];
        let mut j = i;
        while j > 0 && vals[key] > vals[order[j - 1]] {
            order[j] = order[j - 1];
            j -= 1;
        }
        order[j] = key;
    }

    let mut rot = Mat3 {
        cx: cols[order[0]],
        cy: cols[order[1]],
        cz: cols[order[2]],
    };
    let diag = Vec3::new(vals[order[0]], vals[order[1]], vals[order[2]]);

    // Keep the principal-axis frame right-handed.
    if rot.cx.cross(rot.cy).dot(rot.cz) < 0.0 {
        rot.cz = -rot.cz;
    }

    Some((rot, diag))
}

/// Recompose a body-space inertia tensor `R * diag(d) * R^T` from its principal rotation and moments.
#[must_use]
pub fn recompose_inertia(rotation: Mat3, diagonal: Vec3) -> Mat3 {
    let diag_m = Mat3::diagonal(diagonal.x, diagonal.y, diagonal.z);
    rotation.mul_m(diag_m).mul_m(rotation.transpose())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::det_math::PinnedLibm;
    use crate::linalg::Quaternion;

    #[test]
    fn decompose_and_recompose_rotated_inertia() {
        let diag = Vec3::new(3.5, 1.2, 0.4);
        let q = Quaternion::from_axis_angle(Vec3::new(1.0, 2.0, -0.5).normalize(), 0.7, &PinnedLibm);
        let r = q.to_matrix();
        let inertia = recompose_inertia(r, diag);

        let (rot, out_diag) = decompose_principal_moments(inertia).expect("decompose");
        assert!((out_diag.x - 3.5).abs() < 1e-5, "x={}", out_diag.x);
        assert!((out_diag.y - 1.2).abs() < 1e-5, "y={}", out_diag.y);
        assert!((out_diag.z - 0.4).abs() < 1e-5, "z={}", out_diag.z);
        assert!(rot.cx.cross(rot.cy).dot(rot.cz) > 0.999);

        let rebuilt = recompose_inertia(rot, out_diag);
        assert!((rebuilt.cx - inertia.cx).length() < 1e-5);
        assert!((rebuilt.cy - inertia.cy).length() < 1e-5);
        assert!((rebuilt.cz - inertia.cz).length() < 1e-5);
    }
}
