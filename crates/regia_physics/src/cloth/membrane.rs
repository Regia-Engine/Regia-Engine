// SPDX-License-Identifier: MPL-2.0
//! Triangle membrane constraints: in-plane elasticity of an isotropic sheet, measured by the three
//! edge lengths of each triangle.
//!
//! A triangle of a linear triangle mesh has one constant strain, and its three edge elongations
//! determine that strain. With rest edges `L_i d_i` (length and unit direction in the pattern plane)
//! the elongation of an edge is `g_i = L_i d_iᵀ ε d_i`, so the elastic energy per triangle
//! `A/2 εᵀ K ε` is a quadratic form of the three elongations. Its inverse, the compliance matrix
//! XPBD needs, follows from the plane-stress compliance `S = K⁻¹` without inverting anything:
//!
//! `α_ij = L_i L_j / A · (d_i⊗d_i) : S : (d_j⊗d_j)`
//!
//! For an isotropic sheet with membrane stiffness `Eh` (N/m) and Poisson ratio `ν` that is
//! `L_i L_j / (A Eh) · ((1 + ν)(d_i·d_j)² − ν)`. Unlike a spring per edge, the off-diagonal terms make
//! the constraint exact for every triangle shape and for every `ν`. Woven cloth takes the same formula
//! with the orthotropic `S`: `1/E_warp` and `1/E_weft` along the threads, `−ν/√(E_warp E_weft)` between
//! them and `1/G` for shear.
//!
//! Sources: Macklin, Müller, Chentanez 2016 ("XPBD", block compliance for an energy
//! `½ Cᵀ α⁻¹ C`); Delingette 2008 ("Triangular Springs for Modeling Nonlinear Membranes": the energy
//! of a linear triangle written in its edge lengths). `docs/provenance.md` has the entry.

use regia_core::math::Vec3;

use super::{ClothError, ClothParticle, EPSILON};

/// Lower limit of the shear modulus relative to the area modulus. A sheet without shear stiffness
/// has an infinite compliance; this keeps it a very soft one.
const MIN_SHEAR_RATIO: f64 = 1e-6;

/// The in-plane material of one triangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct MembraneMaterial {
    /// Shear modulus times thickness, in N/m (the `tri_ke` map).
    pub ke: f32,
    /// First Lamé parameter for plane stress times thickness, in N/m (the `tri_ka` map).
    pub ka: f32,
    /// Multiplies the compliance to normal strains along the pattern axes.
    pub stretch_scale: f32,
    /// Multiplies the compliance to shear between the pattern axes.
    pub shear_scale: f32,
}

/// The in-plane material of one triangle of woven cloth, stiffnesses in N/m.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct WovenMaterial {
    /// Force per width and strain along the warp.
    pub warp: f32,
    /// Force per width and strain along the weft.
    pub weft: f32,
    /// Shear force per width and shear angle.
    pub shear: f32,
    /// Geometric mean of the two Poisson's ratios.
    pub poisson: f32,
    /// Multiplies the compliance to strains along the threads.
    pub stretch_scale: f32,
    /// Multiplies the compliance to shear.
    pub shear_scale: f32,
}

/// One triangle's membrane constraint.
#[derive(Debug, Clone, Copy)]
pub(super) struct Membrane {
    /// Particles of the triangle.
    pub ids: [usize; 3],
    /// Index into the solver's triangles; a torn triangle no longer holds.
    pub triangle: usize,
    /// Rest lengths of the edges `(0, 1)`, `(1, 2)` and `(2, 0)`.
    rest: [f32; 3],
    /// Upper triangle of the symmetric compliance matrix: 00, 11, 22, 01, 12, 02.
    compliance: [f32; 6],
    /// Accumulated multipliers of the running substep.
    lambda: [f32; 3],
}

impl Membrane {
    /// The constraint of a triangle whose rest corners are `pattern` in meters.
    ///
    /// `None` when the material has no stiffness, so there is nothing to hold.
    ///
    /// # Errors
    /// [`ClothError::BadParam`] when the pattern triangle has no area.
    pub fn new(
        ids: [usize; 3],
        triangle: usize,
        pattern: [[f32; 2]; 3],
        material: MembraneMaterial,
    ) -> Result<Option<Self>, ClothError> {
        let (ke, ka) = (f64::from(material.ke), f64::from(material.ka));
        let law = (ke > 0.0 || ka > 0.0).then(|| {
            let ke = ke.max(MIN_SHEAR_RATIO * ka);
            // Plane-stress sheet: ν = λ / (λ + 2μ), Eh = 2μ(1 + ν).
            let nu = ka / (ka + 2.0 * ke);
            let eh = 2.0 * ke * (1.0 + nu);
            let normal = f64::from(material.stretch_scale);
            let shear = f64::from(material.shear_scale) * 2.0 * (1.0 + nu);
            move |area: f64, a: [f64; 3], b: [f64; 3]| {
                let direct = a[0] * b[0] + a[1] * b[1] - nu * (a[0] * b[1] + a[1] * b[0]);
                (normal / (eh * area)) * direct + (shear / (eh * area)) * a[2] * b[2]
            }
        });
        Self::with_law(ids, triangle, pattern, law)
    }

    /// The constraint of a woven sheet: `pattern` has the weft along its first axis and the warp along
    /// its second.
    ///
    /// # Errors
    /// [`ClothError::BadParam`] when the pattern triangle has no area.
    pub fn woven(
        ids: [usize; 3],
        triangle: usize,
        pattern: [[f32; 2]; 3],
        material: WovenMaterial,
    ) -> Result<Option<Self>, ClothError> {
        let m = material;
        let (weft, warp) = (f64::from(m.weft), f64::from(m.warp));
        let normal = f64::from(m.stretch_scale);
        let shear = f64::from(m.shear_scale) / f64::from(m.shear);
        let coupling = f64::from(m.poisson) / (weft * warp).sqrt();
        let law = move |area: f64, a: [f64; 3], b: [f64; 3]| {
            let direct = a[0] * b[0] / weft + a[1] * b[1] / warp - coupling * (a[0] * b[1] + a[1] * b[0]);
            (normal * direct + shear * a[2] * b[2]) / area
        };
        Self::with_law(ids, triangle, pattern, Some(law))
    }

    /// `law` is the compliance of the material times area: `(A, a, b) → a : S : b / A` for the tensors
    /// `a` and `b` as (uu, vv, uv).
    fn with_law(
        ids: [usize; 3],
        triangle: usize,
        pattern: [[f32; 2]; 3],
        law: Option<impl Fn(f64, [f64; 3], [f64; 3]) -> f64>,
    ) -> Result<Option<Self>, ClothError> {
        // f64 with `+ - * / sqrt` only, so every host cooks the same bits.
        let p = pattern.map(|[u, v]| [f64::from(u), f64::from(v)]);
        let edges = [(0, 1), (1, 2), (2, 0)].map(|(i, j)| [p[j][0] - p[i][0], p[j][1] - p[i][1]]);
        let area = 0.5 * (edges[0][0] * -edges[2][1] - edges[0][1] * -edges[2][0]).abs();
        let length = edges.map(|[u, v]| (u * u + v * v).sqrt());
        let longest = length[0].max(length[1]).max(length[2]);
        // Written so that a NaN fails: the smallest height is over a millionth of the longest edge.
        let usable = 2.0 * area > 1e-6 * longest * longest;
        if !usable {
            return Err(ClothError::BadParam {
                what: "pattern triangle",
            });
        }
        let Some(law) = law else {
            return Ok(None);
        };
        let entry = |i: usize, j: usize| {
            // `L_i d_i⊗d_i` has the components (u², v², uv) / L_i.
            let part = |k: usize| {
                let [u, v] = edges[k];
                [u * u / length[k], v * v / length[k], u * v / length[k]]
            };
            law(area, part(i), part(j)) as f32
        };
        let compliance = [
            entry(0, 0),
            entry(1, 1),
            entry(2, 2),
            entry(0, 1),
            entry(1, 2),
            entry(0, 2),
        ];
        if compliance.iter().any(|c| !c.is_finite()) {
            return Ok(None);
        }
        Ok(Some(Self {
            ids,
            triangle,
            rest: length.map(|l| l as f32),
            compliance,
            lambda: [0.0; 3],
        }))
    }

    /// Clears the multipliers for a new substep.
    pub fn reset(&mut self) {
        self.lambda = [0.0; 3];
    }

    /// Writes what the constraint is made of into a state digest.
    pub fn encode(&self, write: &mut impl FnMut(&[u8])) {
        for id in self.ids {
            write(&(id as u64).to_le_bytes());
        }
        for value in self.rest.iter().chain(&self.compliance) {
            write(&value.to_bits().to_le_bytes());
        }
    }
}

/// One Gauss-Seidel sweep over the membrane constraints: per triangle the three edge constraints
/// `C_i = |x_a − x_b| − L_i` are solved together,
/// `(J W Jᵀ + α̃) Δλ = −C − α̃ λ`, `Δx = W Jᵀ Δλ`.
pub(super) fn solve_membranes(
    particles: &mut [ClothParticle],
    membranes: &mut [Membrane],
    hidden: &[bool],
    inv_h2: f32,
) {
    for m in membranes {
        if hidden.get(m.triangle).copied().unwrap_or(false) {
            continue;
        }
        let w = m.ids.map(|i| particles[i].inv_mass);
        if w == [0.0; 3] {
            continue;
        }
        let x = m.ids.map(|i| particles[i].position);
        let delta = [x[0] - x[1], x[1] - x[2], x[2] - x[0]];
        let len = delta.map(Vec3::length);
        if len.iter().any(|&l| l <= EPSILON) {
            continue;
        }
        let n = [delta[0] / len[0], delta[1] / len[1], delta[2] / len[2]];
        let alpha = m.compliance.map(|c| c * inv_h2);
        if alpha.iter().any(|a| !a.is_finite()) {
            continue;
        }
        // Edge i runs from corner i to corner i + 1, so neighbors share one corner with opposite
        // gradient signs.
        let a = [
            w[0] + w[1] + alpha[0],
            w[1] + w[2] + alpha[1],
            w[2] + w[0] + alpha[2],
            alpha[3] - w[1] * n[0].dot(n[1]),
            alpha[4] - w[2] * n[1].dot(n[2]),
            alpha[5] - w[0] * n[0].dot(n[2]),
        ];
        let l = m.lambda;
        let rhs = [
            m.rest[0] - len[0] - (alpha[0] * l[0] + alpha[3] * l[1] + alpha[5] * l[2]),
            m.rest[1] - len[1] - (alpha[3] * l[0] + alpha[1] * l[1] + alpha[4] * l[2]),
            m.rest[2] - len[2] - (alpha[5] * l[0] + alpha[4] * l[1] + alpha[2] * l[2]),
        ];
        let d = solve_symmetric(a, rhs);
        for (lambda, step) in m.lambda.iter_mut().zip(d) {
            *lambda += step;
        }
        particles[m.ids[0]].position += (n[0] * d[0] - n[2] * d[2]) * w[0];
        particles[m.ids[1]].position += (n[1] * d[1] - n[0] * d[0]) * w[1];
        particles[m.ids[2]].position += (n[2] * d[2] - n[1] * d[1]) * w[2];
    }
}

/// Solves a symmetric positive semidefinite 3×3 system (entries 00, 11, 22, 01, 12, 02) by LDLᵀ. A
/// row whose pivot vanishes (an edge between two pinned corners, or a rigid collapsed triangle)
/// gets 0.
pub(super) fn solve_symmetric(a: [f32; 6], b: [f32; 3]) -> [f32; 3] {
    let [a00, a11, a22, a01, a12, a02] = a;
    let inverse = |pivot: f32, diagonal: f32| {
        if pivot > 1e-6 * diagonal { 1.0 / pivot } else { 0.0 }
    };
    let i0 = inverse(a00, a00);
    let l10 = a01 * i0;
    let l20 = a02 * i0;
    let i1 = inverse(a11 - l10 * a01, a11);
    let s12 = a12 - l20 * a01;
    let l21 = s12 * i1;
    let i2 = inverse(a22 - l20 * a02 - l21 * s12, a22);
    let y0 = b[0];
    let y1 = b[1] - l10 * y0;
    let y2 = b[2] - l20 * y0 - l21 * y1;
    let x2 = y2 * i2;
    let x1 = y1 * i1 - l21 * x2;
    let x0 = y0 * i0 - l10 * x1 - l20 * x2;
    [x0, x1, x2]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const SHEET: MembraneMaterial = MembraneMaterial {
        ke: 30.0,
        ka: 20.0,
        stretch_scale: 1.0,
        shear_scale: 1.0,
    };

    fn energy_matrix_times(m: &Membrane, f: [f32; 3]) -> [f32; 3] {
        let c = m.compliance;
        [
            c[0] * f[0] + c[3] * f[1] + c[5] * f[2],
            c[3] * f[0] + c[1] * f[1] + c[4] * f[2],
            c[5] * f[0] + c[4] * f[1] + c[2] * f[2],
        ]
    }

    /// The closed form of the module documentation, with its own edge directions.
    #[test]
    fn compliance_matches_the_isotropic_closed_form() {
        let pattern = [[0.0, 0.0], [0.03, 0.004], [0.011, 0.02]];
        let m = Membrane::new([0, 1, 2], 0, pattern, SHEET).unwrap().unwrap();
        let nu = 20.0f32 / 80.0;
        let eh = 60.0 * (1.0 + nu);
        let edges = [(0, 1), (1, 2), (2, 0)]
            .map(|(i, j): (usize, usize)| [pattern[j][0] - pattern[i][0], pattern[j][1] - pattern[i][1]]);
        let len = edges.map(|e| (e[0] * e[0] + e[1] * e[1]).sqrt());
        let area = 0.5 * (edges[0][0] * edges[1][1] - edges[0][1] * edges[1][0]).abs();
        for (slot, (i, j)) in [(0, 0), (1, 1), (2, 2), (0, 1), (1, 2), (0, 2)]
            .into_iter()
            .enumerate()
        {
            let dot = (edges[i][0] * edges[j][0] + edges[i][1] * edges[j][1]) / (len[i] * len[j]);
            let expected = len[i] * len[j] / (area * eh) * ((1.0 + nu) * dot * dot - nu);
            let got = m.compliance[slot];
            assert!(
                (got - expected).abs() <= 1e-4 * m.compliance[0].abs(),
                "{slot}: {got} vs {expected}"
            );
        }
    }

    /// Equal threads with the shear modulus of an isotropic sheet are that sheet.
    #[test]
    fn a_woven_sheet_with_equal_threads_is_isotropic() {
        let pattern = [[0.0, 0.0], [0.03, 0.004], [0.011, 0.02]];
        let plain = Membrane::new([0, 1, 2], 0, pattern, SHEET).unwrap().unwrap();
        let woven = WovenMaterial {
            warp: 75.0,
            weft: 75.0,
            shear: 30.0,
            poisson: 0.25,
            stretch_scale: 1.0,
            shear_scale: 1.0,
        };
        let equal = Membrane::woven([0, 1, 2], 0, pattern, woven).unwrap().unwrap();
        for (a, b) in plain.compliance.iter().zip(equal.compliance) {
            assert!((a - b).abs() <= 1e-5 * plain.compliance[0].abs(), "{a} vs {b}");
        }
        let stiff = WovenMaterial { warp: 750.0, ..woven };
        let along = Membrane::woven([0, 1, 2], 0, [[0.0, 0.0], [0.0, 1.0], [1.0, 0.0]], stiff)
            .unwrap()
            .unwrap();
        // Edge 0 runs along the warp, edge 2 along the weft.
        assert!((along.compliance[2] / along.compliance[0] - 10.0).abs() < 1e-3);
    }

    #[test]
    fn symmetric_solver_inverts_and_skips_empty_rows() {
        let m = Membrane::new([0, 1, 2], 0, [[0.0, 0.0], [1.0, 0.0], [0.2, 0.9]], SHEET)
            .unwrap()
            .unwrap();
        let x = [0.4, -0.2, 0.7];
        let solved = solve_symmetric(m.compliance, energy_matrix_times(&m, x));
        for (a, b) in solved.iter().zip(x) {
            assert!((a - b).abs() < 1e-3, "{solved:?}");
        }
        assert_eq!(solve_symmetric([0.0; 6], [1.0; 3]), [0.0; 3]);
        assert_eq!(
            solve_symmetric([0.0, 2.0, 4.0, 0.0, 0.0, 0.0], [1.0, 2.0, 8.0]),
            [0.0, 1.0, 2.0]
        );
    }

    #[test]
    fn a_triangle_without_area_is_refused_and_one_without_stiffness_is_dropped() {
        let line = [[0.0, 0.0], [1.0, 0.0], [2.0, 0.0]];
        assert!(Membrane::new([0, 1, 2], 0, line, SHEET).is_err());
        let limp = MembraneMaterial {
            ke: 0.0,
            ka: 0.0,
            ..SHEET
        };
        let corner = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        assert!(Membrane::new([0, 1, 2], 0, corner, limp).unwrap().is_none());
    }

    #[test]
    fn a_rigid_triangle_returns_to_its_rest_lengths_in_one_solve() {
        let rigid = MembraneMaterial {
            stretch_scale: 0.0,
            shear_scale: 0.0,
            ..SHEET
        };
        let corner = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        let mut m = [Membrane::new([0, 1, 2], 0, corner, rigid).unwrap().unwrap()];
        let at = |x, y, inv_mass| ClothParticle {
            position: Vec3::new(x, y, 0.0),
            velocity: Vec3::ZERO,
            inv_mass,
        };
        let mut p = [at(0.0, 0.0, 0.0), at(1.02, 0.0, 1.0), at(0.0, 1.01, 2.0)];
        solve_membranes(&mut p, &mut m, &[false], 1.0);
        assert!((p[0].position.distance(p[1].position) - 1.0).abs() < 1e-3);
        assert!((p[0].position.distance(p[2].position) - 1.0).abs() < 1e-3);
        assert_eq!(p[0].position, Vec3::ZERO);
        let torn = p;
        solve_membranes(&mut p, &mut m, &[true], 1.0);
        assert_eq!(p[1].position, torn[1].position);
    }
}
