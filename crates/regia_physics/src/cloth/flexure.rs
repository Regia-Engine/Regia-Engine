// SPDX-License-Identifier: MPL-2.0
//! Bending constraints per triangle: the bending rigidity of a sheet in N·m, independent of the mesh.
//!
//! A hinge energy per edge depends on how the edges run through the fold. Here a triangle has one
//! constant curvature tensor, which the folds over its three edges determine. With the half fold
//! angles `φ_i = θ_i / 2`, edge lengths `L_i`, in-plane edge normals `n_i` and area `A`
//!
//! `κ = Σ_i φ_i L_i / A · n_i⊗n_i`
//!
//! and the energy of a sheet with bending rigidity `D` is `A D/2 κ:κ`, a quadratic form of the three
//! folds: `½ φᵀ K φ` with `K_ij = D L_i L_j / A · (n_i·n_j)²`. XPBD takes the compliance `K⁻¹`, so a
//! substep solves the three folds together. An edge without a neighbor carries no moment, which
//! removes its row from `K⁻¹`.
//!
//! **Bending friction.** Threads rub, so cloth needs a moment `M_f` per width before it bends or
//! unbends. That is a second spring of stiffness `D_f = M_f / κ_s` in parallel, hung on an anchor
//! that slips along once the curvature since the anchor passes `κ_s`. Its energy has the form of `K`,
//! so both springs are one constraint with rigidity `D + D_f` around the mean of the rest fold and the
//! anchor.
//!
//! Sources: Grinspun, Gingold, Reisman, Zorin 2006 ("Computing discrete shape operators on general
//! meshes": the edge-based shape operator); Macklin, Müller, Chentanez 2016 (block compliance);
//! Bridson, Marino, Fedkiw 2003 and Tamstorf, Grinspun 2013 (gradient of the fold angle); Jenkin's
//! element, a spring in series with a slider, for the friction. `docs/provenance.md` has the entry.

use regia_core::math::{Vec3, det_atan2};

use super::membrane::solve_symmetric;
use super::{ClothParticle, EPSILON};

/// Curvature in 1/m over which bending friction builds up: a fold with a radius of 10 cm.
const SLIP_CURVATURE: f64 = 10.0;

/// Upper triangle of a symmetric 3×3 matrix, in the order [`solve_symmetric`] takes.
const UPPER: [(usize, usize); 6] = [(0, 0), (1, 1), (2, 2), (0, 1), (1, 2), (0, 2)];

/// The bending material of one triangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct FlexureMaterial {
    /// Bending rigidity in N·m.
    pub bending: f32,
    /// Friction moment per width in N.
    pub friction: f32,
    /// Multiplies the compliance.
    pub scale: f32,
}

/// Where a triangle is in the mesh and what it folds against.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct FlexureRest {
    /// Particles of the triangle.
    pub ids: [usize; 3],
    /// Index into the solver's triangles.
    pub triangle: usize,
    /// Corners at rest in the plane, in meters.
    pub pattern: [[f32; 2]; 3],
    /// Per edge `(0, 1)`, `(1, 2)`, `(2, 0)` the triangle across it, the particle of that triangle
    /// away from the edge, and the signed fold angle at rest.
    pub across: [Option<(usize, usize, f32)>; 3],
}

/// Bending friction of one triangle.
#[derive(Debug, Clone, Copy)]
struct Friction {
    /// Half fold angles the friction pulls to.
    anchor: [f32; 3],
    /// Share of the friction in the total rigidity.
    share: f32,
    /// `K / D`, reduced to the edges that carry a moment.
    form: [f32; 6],
    /// Largest `φᵀ (K / D) φ` before the anchor slips: `A κ_s²`.
    limit: f32,
}

/// One triangle's bending constraint.
#[derive(Debug, Clone, Copy)]
pub(super) struct Flexure {
    /// Corners, then the particle across each edge.
    ids: [usize; 6],
    /// The triangle, then the one across each edge.
    triangles: [usize; 4],
    /// Whether an edge carries a moment.
    hinged: [bool; 3],
    /// Half fold angles at rest.
    rest: [f32; 3],
    compliance: [f32; 6],
    lambda: [f32; 3],
    friction: Option<Friction>,
}

/// A fold over an edge and its derivatives.
struct Fold {
    /// Signed angle in radians, 0 when flat.
    angle: f32,
    /// By edge start, edge end, own wing and other wing.
    gradient: [Vec3; 4],
}

/// The fold over the edge `a`–`b` between the triangles `(a, b, c)` and `(b, a, d)`.
///
/// With the normals `u1 = e × (c − a)` and `u2 = (d − a) × e` the angle rises when a wing moves along
/// its normal by `|e| / |u|` per meter; each end of the edge takes the opposite share that keeps
/// translations and rotations free. `None` when a triangle is degenerate.
fn fold([a, b, c, d]: [Vec3; 4]) -> Option<Fold> {
    let e = b - a;
    let (rc, rd) = (c - a, d - a);
    let (u1, u2) = (e.cross(rc), rd.cross(e));
    let (l1, l2) = (u1.length(), u2.length());
    let length = e.length();
    if !(l1 > EPSILON && l2 > EPSILON && length > EPSILON) {
        return None;
    }
    let (n1, n2) = (u1 / l1, u2 / l2);
    let sine = (e / length).dot(n1.cross(n2));
    let gc = n1 * (-length / l1);
    let gd = n2 * (-length / l2);
    let square = length * length;
    let (tc, td) = (rc.dot(e) / square, rd.dot(e) / square);
    Some(Fold {
        angle: det_atan2(sine, n1.dot(n2)),
        gradient: [-(gc * (1.0 - tc) + gd * (1.0 - td)), -(gc * tc + gd * td), gc, gd],
    })
}

/// The signed fold angle over `a`–`b`, positive like [`Flexure`]'s; 0 for a degenerate triangle.
pub(super) fn fold_angle(points: [Vec3; 4]) -> f32 {
    fold(points).map_or(0.0, |f| f.angle)
}

/// The difference of two half fold angles, across the point where a fold has turned all the way.
fn half_turn(difference: f32) -> f32 {
    use std::f32::consts::{FRAC_PI_2, PI};
    if difference > FRAC_PI_2 {
        difference - PI
    } else if difference < -FRAC_PI_2 {
        difference + PI
    } else {
        difference
    }
}

fn quadratic(form: &[f32; 6], c: [f32; 3]) -> f32 {
    form[0] * c[0] * c[0]
        + form[1] * c[1] * c[1]
        + form[2] * c[2] * c[2]
        + 2.0 * (form[3] * c[0] * c[1] + form[4] * c[1] * c[2] + form[5] * c[0] * c[2])
}

impl Flexure {
    /// The constraint of a triangle at rest, or `None` when nothing resists its folds.
    pub fn new(rest: &FlexureRest, material: FlexureMaterial) -> Option<Self> {
        let hinged = rest.across.map(|edge| edge.is_some());
        let friction = f64::from(material.friction) / SLIP_CURVATURE;
        let rigidity = f64::from(material.bending) + friction;
        if hinged == [false; 3] || rigidity <= 0.0 {
            return None;
        }
        // f64 with `+ - * / sqrt` only, so every host cooks the same bits.
        let p = rest.pattern.map(|corner| corner.map(f64::from));
        let edges = [(0, 1), (1, 2), (2, 0)].map(|(i, j)| [p[j][0] - p[i][0], p[j][1] - p[i][1]]);
        let area = 0.5 * (edges[0][0] * edges[1][1] - edges[0][1] * edges[1][0]).abs();
        let length = edges.map(|[u, v]| (u * u + v * v).sqrt());
        // `K / D`; the edge normals have the same products as the edge directions.
        let mut k = [[0.0f64; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                let dot = (edges[i][0] * edges[j][0] + edges[i][1] * edges[j][1]) / (length[i] * length[j]);
                k[i][j] = length[i] * length[j] / area * dot * dot;
            }
        }
        let inverse = inverse(&k)?;
        let compliance = UPPER.map(|(i, j)| {
            if hinged[i] && hinged[j] {
                (inverse[i][j] * f64::from(material.scale) / rigidity) as f32
            } else {
                0.0
            }
        });
        if compliance.iter().any(|c| !c.is_finite()) {
            return None;
        }
        // A free edge takes the angle without a moment: eliminate it.
        for free in (0..3).filter(|&i| !hinged[i]) {
            let row = k[free];
            for i in 0..3 {
                for j in 0..3 {
                    k[i][j] = if i == free || j == free {
                        0.0
                    } else {
                        k[i][j] - row[i] * row[j] / row[free]
                    };
                }
            }
        }
        let across = |i: usize| rest.across[i].unwrap_or((usize::MAX, rest.ids[i], 0.0));
        let [a, b, c] = [across(0), across(1), across(2)];
        let half = [a.2, b.2, c.2].map(|angle| 0.5 * angle);
        Some(Self {
            ids: [rest.ids[0], rest.ids[1], rest.ids[2], a.1, b.1, c.1],
            triangles: [rest.triangle, a.0, b.0, c.0],
            hinged,
            rest: half,
            compliance,
            lambda: [0.0; 3],
            friction: (friction > 0.0).then(|| Friction {
                anchor: half,
                share: (friction / rigidity) as f32,
                form: UPPER.map(|(i, j)| k[i][j] as f32),
                limit: (area * SLIP_CURVATURE * SLIP_CURVATURE) as f32,
            }),
        })
    }

    /// Index of its triangle in the solver.
    pub fn triangle(&self) -> usize {
        self.triangles[0]
    }

    /// The particles the constraint moves.
    pub fn ids(&self) -> &[usize; 6] {
        &self.ids
    }

    /// Clears the multipliers for a new substep.
    pub fn reset(&mut self) {
        self.lambda = [0.0; 3];
    }

    /// The folds over the three edges now; `None` for an edge without a moment.
    fn folds(&self, particles: &[ClothParticle], hidden: &[bool]) -> [Option<Fold>; 3] {
        let gone = |t: usize| hidden.get(t).copied().unwrap_or(false);
        std::array::from_fn(|i| {
            if !self.hinged[i] || gone(self.triangles[i + 1]) {
                return None;
            }
            fold([i, (i + 1) % 3, (i + 2) % 3, i + 3].map(|slot| particles[self.ids[slot]].position))
        })
    }

    /// Hangs the bending friction on the present shape, where it pulls nowhere.
    pub fn rest_friction(&mut self, particles: &[ClothParticle]) {
        let folds = self.folds(particles, &[]);
        if let Some(friction) = &mut self.friction {
            for (anchor, fold) in friction.anchor.iter_mut().zip(folds) {
                *anchor = fold.map_or(0.0, |f| 0.5 * f.angle);
            }
        }
    }

    /// Lets the anchor of the bending friction follow a curvature it cannot hold.
    pub fn slip(&mut self, particles: &[ClothParticle], hidden: &[bool]) {
        if self.friction.is_none() || hidden.get(self.triangles[0]).copied().unwrap_or(false) {
            return;
        }
        let folds = self.folds(particles, hidden);
        let Some(friction) = &mut self.friction else {
            return;
        };
        let mut held = [0.0; 3];
        for i in 0..3 {
            if let Some(fold) = &folds[i] {
                held[i] = half_turn(0.5 * fold.angle - friction.anchor[i]);
            }
        }
        let size = quadratic(&friction.form, held);
        if size > friction.limit {
            let excess = 1.0 - (friction.limit / size).sqrt();
            for (anchor, held) in friction.anchor.iter_mut().zip(held) {
                *anchor = half_turn(*anchor + held * excess);
            }
        }
    }

    /// Writes what the constraint is made of and its friction state into a state digest.
    pub fn encode(&self, write: &mut impl FnMut(&[u8])) {
        for id in self.ids {
            write(&(id as u64).to_le_bytes());
        }
        let anchor = self.friction.map_or([0.0; 3], |f| f.anchor);
        for value in self.rest.iter().chain(&self.compliance).chain(&anchor) {
            write(&value.to_bits().to_le_bytes());
        }
    }
}

/// Inverse of a symmetric 3×3 matrix by cofactors; `None` when it is singular.
fn inverse(m: &[[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let cofactor = |i: usize, j: usize| {
        let (r0, r1) = ((i + 1) % 3, (i + 2) % 3);
        let (c0, c1) = ((j + 1) % 3, (j + 2) % 3);
        m[r0][c0] * m[r1][c1] - m[r0][c1] * m[r1][c0]
    };
    let det = (0..3).map(|j| m[0][j] * cofactor(0, j)).sum::<f64>();
    // The matrix is symmetric, so its cofactors are its adjugate.
    let out: [[f64; 3]; 3] = std::array::from_fn(|i| std::array::from_fn(|j| cofactor(i, j) / det));
    (det > 0.0 && out.iter().flatten().all(|v| v.is_finite())).then_some(out)
}

/// One Gauss-Seidel sweep: per triangle the half folds `C_i = φ_i − φ_i⁰` are solved together,
/// `(J W Jᵀ + α̃) Δλ = −C − α̃ λ`, `Δx = W Jᵀ Δλ`.
pub(super) fn solve_flexures(
    particles: &mut [ClothParticle],
    flexures: &mut [Flexure],
    hidden: &[bool],
    inv_h2: f32,
) {
    for f in flexures {
        if hidden.get(f.triangles[0]).copied().unwrap_or(false) {
            continue;
        }
        let w = f.ids.map(|i| particles[i].inv_mass);
        if w == [0.0; 6] {
            continue;
        }
        let mut alpha = f.compliance.map(|c| c * inv_h2);
        if alpha.iter().any(|a| !a.is_finite()) {
            continue;
        }
        let folds = f.folds(particles, hidden);
        let mut gradient = [[Vec3::ZERO; 6]; 3];
        let mut c = [0.0; 3];
        for (i, fold) in folds.iter().enumerate() {
            let Some(fold) = fold else {
                continue;
            };
            for (slot, g) in [i, (i + 1) % 3, (i + 2) % 3, i + 3]
                .into_iter()
                .zip(fold.gradient)
            {
                // One particle can be across two edges, in a fan of three triangles.
                let slot = f.ids[..slot]
                    .iter()
                    .position(|&id| id == f.ids[slot])
                    .unwrap_or(slot);
                gradient[i][slot] += g * 0.5;
            }
            let mut rest = f.rest[i];
            if let Some(friction) = &f.friction {
                rest += half_turn(friction.anchor[i] - rest) * friction.share;
            }
            c[i] = half_turn(0.5 * fold.angle - rest);
        }
        // A row of zeros stays out of the solve.
        for (alpha, (i, j)) in alpha.iter_mut().zip(UPPER) {
            if folds[i].is_none() || folds[j].is_none() {
                *alpha = 0.0;
            }
        }
        let mut matrix = alpha;
        for (entry, (i, j)) in matrix.iter_mut().zip(UPPER) {
            for (slot, w) in w.iter().enumerate() {
                *entry += gradient[i][slot].dot(gradient[j][slot]) * w;
            }
        }
        let l = f.lambda;
        let rhs = [
            -c[0] - (alpha[0] * l[0] + alpha[3] * l[1] + alpha[5] * l[2]),
            -c[1] - (alpha[3] * l[0] + alpha[1] * l[1] + alpha[4] * l[2]),
            -c[2] - (alpha[5] * l[0] + alpha[4] * l[1] + alpha[2] * l[2]),
        ];
        let step = solve_symmetric(matrix, rhs);
        for (lambda, step) in f.lambda.iter_mut().zip(step) {
            *lambda += step;
        }
        for (slot, (&id, w)) in f.ids.iter().zip(w).enumerate() {
            let push =
                gradient[0][slot] * step[0] + gradient[1][slot] * step[1] + gradient[2][slot] * step[2];
            particles[id].position += push * w;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn rest(across: [Option<(usize, usize, f32)>; 3]) -> FlexureRest {
        FlexureRest {
            ids: [0, 1, 2],
            triangle: 0,
            pattern: [[0.0, 0.0], [0.03, 0.0], [0.01, 0.025]],
            across,
        }
    }

    const CLOTH: FlexureMaterial = FlexureMaterial {
        bending: 2e-5,
        friction: 0.0,
        scale: 1.0,
    };

    /// The gradient of the fold against central differences, on a folded and lopsided hinge.
    #[test]
    fn fold_gradient_matches_finite_differences() {
        let points = [
            Vec3::new(0.0, 0.1, 0.0),
            Vec3::new(1.0, 0.0, 0.2),
            Vec3::new(0.7, 0.3, 0.9),
            Vec3::new(0.1, 0.5, -0.8),
        ];
        let at = fold(points).unwrap();
        assert!(at.angle.abs() > 0.3);
        for (k, gradient) in at.gradient.iter().enumerate() {
            for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
                let moved = |step: f32| {
                    let mut p = points;
                    p[k] += axis * step;
                    fold(p).unwrap().angle
                };
                let slope = (moved(1e-2) - moved(-1e-2)) / 2e-2;
                assert!((slope - gradient.dot(axis)).abs() < 2e-3, "{k} {axis}: {slope}");
            }
        }
    }

    #[test]
    fn a_fold_has_a_sign_and_both_triangles_agree_on_it() {
        let flat = [
            Vec3::ZERO,
            Vec3::X,
            Vec3::new(0.5, 0.0, 1.0),
            Vec3::new(0.5, 0.0, -1.0),
        ];
        assert_eq!(fold_angle(flat), 0.0);
        let mut up = flat;
        up[3].y = 0.4;
        let mut down = flat;
        down[3].y = -0.4;
        assert!((fold_angle(up) + fold_angle(down)).abs() < 1e-6);
        assert!(fold_angle(up).abs() > 0.3);
        let [a, b, c, d] = up;
        assert!((fold_angle([b, a, d, c]) - fold_angle(up)).abs() < 1e-6);
    }

    /// The compliance is the inverse of `K`, and a free edge leaves the matrix of the other two.
    #[test]
    fn a_free_edge_carries_no_moment() {
        let edge = |i: usize| Some((i + 1, i + 3, 0.0));
        let full = Flexure::new(&rest([edge(0), edge(1), edge(2)]), CLOTH).unwrap();
        let open = Flexure::new(&rest([edge(0), None, edge(2)]), CLOTH).unwrap();
        assert_eq!(open.compliance[0], full.compliance[0]);
        assert_eq!(open.compliance[5], full.compliance[5]);
        assert_eq!(
            [open.compliance[1], open.compliance[3], open.compliance[4]],
            [0.0; 3]
        );
        assert!(Flexure::new(&rest([None; 3]), CLOTH).is_none());
        let limp = FlexureMaterial {
            bending: 0.0,
            ..CLOTH
        };
        assert!(Flexure::new(&rest([edge(0); 3]), limp).is_none());
    }

    /// A triangle bent to a cylinder of curvature `k` has the energy `A D k² / 2`: the anchor form
    /// measures `A k²` for the folds `φ_i = k (n_i·x)² h_i / 2` of that cylinder.
    #[test]
    fn friction_measures_curvature() {
        let edge = |i: usize| Some((i + 1, i + 3, 0.0));
        let rubbing = FlexureMaterial {
            friction: 1e-3,
            ..CLOTH
        };
        let shape = rest([edge(0), edge(1), edge(2)]);
        let f = Flexure::new(&shape, rubbing).unwrap();
        let friction = f.friction.unwrap();
        // Solve `Σ φ_i L_i / A n_i⊗n_i = k x⊗x` for the folds by its three components.
        let p = shape.pattern;
        let area = 0.5 * 0.03 * 0.025;
        let k = 4.0;
        let normal = [(0, 1), (1, 2), (2, 0)].map(|(i, j): (usize, usize)| {
            let (u, v) = (p[j][0] - p[i][0], p[j][1] - p[i][1]);
            let length = (u * u + v * v).sqrt();
            [
                v * v / (length * area),
                u * u / (length * area),
                -u * v / (length * area),
            ]
        });
        let det3 = |m: [[f32; 3]; 3]| {
            m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
                - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
                + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
        };
        let det = det3(normal);
        let folds = std::array::from_fn(|i| {
            let mut m = normal;
            m[i] = [k, 0.0, 0.0];
            det3(m) / det
        });
        let size = quadratic(&friction.form, folds);
        assert!((size / (area * k * k) - 1.0).abs() < 1e-3, "{size}");
    }
}
