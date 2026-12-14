// SPDX-License-Identifier: MPL-2.0
//! Per-bone physical properties (spec 141 § 3.2) and the modal analysis (§ 3.3, § 5.7).
//!
//! Coordinates: two bending angles per joint about the two rest axes perpendicular to the bone
//! (`n = 2B`). The linearized system is `M θ̈ + C θ̇ + K θ = f` with `K` diagonal (each joint's
//! spring on both axes) and `M = Jᵀ m J` over the bones' midpoint masses, where `J` is the joint
//! Jacobian of each midpoint (`a_j × (p − c_j)` for every joint `j` on the bone's chain), so a
//! parent's motion drives its children and a child's load reaches its parent. The hinge rule is the
//! series compliance of the two half-segments meeting at a joint; a root or a lateral clamped into
//! its parent keeps only its own half. Original code (ADR-10974; Pentland and Williams 1989, Habel
//! et al. 2009, Diener et al. 2009, Craig and Kurdila 2006, Chopra 2012, spec 141 § 17).

use regia_render::foliage_dynamics::{FoliagePreset, PlantBoneOverride, perpendicular_axes};

use super::eigen::lowest_generalized_eigen_diagonal;
use super::skeleton::PlantRig;
use super::{PlantDynCookError, v3};

/// One bone with its physical properties.
#[derive(Clone, Debug, PartialEq)]
pub struct PhysicalBone {
    /// The parent bone, `None` for a root.
    pub parent: Option<usize>,
    /// The parent is the previous segment of the same branch.
    pub continues_parent: bool,
    /// The joint.
    pub pivot: [f64; 3],
    /// The bone's end.
    pub tip: [f64; 3],
    /// The two bending axes (unit, perpendicular to the bone and to each other).
    pub axes: [[f64; 3]; 2],
    /// Section radius, meters.
    pub radius: f64,
    /// Contact capsule radius (section radius plus the leaf envelope), meters.
    pub capsule_radius: f64,
    /// Lumped mass at the midpoint (wood plus leaves), kg.
    pub mass: f64,
    /// Joint stiffness on both axes, N·m/rad.
    pub stiffness: f64,
    /// Drag area, m².
    pub drag_area: f64,
    /// Center of pressure.
    pub center_of_pressure: [f64; 3],
    /// Section modulus `π r³ / 4`, m³.
    pub section_modulus: f64,
    /// The wind sample point the bone is lumped to.
    pub sample: usize,
    /// Depth in the hierarchy.
    pub depth: usize,
    /// The bone's damping scale (overrides; 1 by default).
    pub damping_scale: f64,
}

impl PhysicalBone {
    /// The bone's midpoint (where its mass is lumped).
    pub fn midpoint(&self) -> [f64; 3] {
        v3::scale(v3::add(self.pivot, self.tip), 0.5)
    }

    /// The bone length.
    pub fn length(&self) -> f64 {
        v3::len(v3::sub(self.tip, self.pivot))
    }
}

/// The physical rig: bones with mass, stiffness and drag, and the wind sample points.
#[derive(Clone, Debug, PartialEq)]
pub struct PhysicalRig {
    /// Bones, parent first.
    pub bones: Vec<PhysicalBone>,
    /// Wind sample points: root, mid trunk, lower crown, upper crown.
    pub sample_points: Vec<[f64; 3]>,
    /// The preset the properties came from.
    pub preset: FoliagePreset,
}

impl PhysicalRig {
    /// Properties from the rig's geometry, the preset and the overrides (spec 141 § 3.2).
    ///
    /// # Errors
    ///
    /// [`PlantDynCookError::Input`] for an empty rig or an override naming a bone past the rig.
    pub fn new(
        rig: &PlantRig,
        preset: &FoliagePreset,
        overrides: &[PlantBoneOverride],
    ) -> Result<Self, PlantDynCookError> {
        let nb = rig.bones.len();
        if nb == 0 {
            return Err(PlantDynCookError::Input("the rig has no bone".into()));
        }
        let mut scales = vec![[1.0f64; 4]; nb];
        for (i, o) in overrides.iter().enumerate() {
            for &b in &o.bones {
                let Some(s) = scales.get_mut(usize::from(b)) else {
                    return Err(PlantDynCookError::Input(format!(
                        "overrides[{i}] names bone {b}, the rig has {nb}"
                    )));
                };
                s[0] *= f64::from(o.stiffness_scale);
                s[1] *= f64::from(o.mass_scale);
                s[2] *= f64::from(o.damping_scale);
                s[3] *= f64::from(o.drag_scale);
            }
        }
        let e = preset.bending_modulus_pa;
        let pi = std::f64::consts::PI;
        let inertia = |r: f64| pi * r.powi(4) / 4.0;
        let mut bones: Vec<PhysicalBone> = Vec::with_capacity(nb);
        for (b, rb) in rig.bones.iter().enumerate() {
            let len = rb.length().max(1e-6);
            let r = rb.radius.max(1e-5);
            let dir = v3::normalize(v3::sub(rb.tip, rb.pivot));
            let (a0, a1) = perpendicular_axes(dir);
            let own_half = len / (2.0 * e * inertia(r));
            let compliance = match rb.parent {
                Some(p) if rb.continues_parent => {
                    let pb = &rig.bones[p];
                    own_half + pb.length().max(1e-6) / (2.0 * e * inertia(pb.radius.max(1e-5)))
                }
                _ => own_half,
            };
            let wood = preset.wood_density_kg_m3 * pi * r * r * len;
            let leaves = preset.leaf_areal_density_kg_m2 * rb.leaf_area;
            let mid = v3::scale(v3::add(rb.pivot, rb.tip), 0.5);
            let bone_area = 2.0 * r * len;
            let area = bone_area + rb.leaf_drag_area;
            let cop = if area > 0.0 {
                v3::scale(v3::add(v3::scale(mid, bone_area), rb.leaf_moment), 1.0 / area)
            } else {
                mid
            };
            let depth = rb.parent.map_or(0, |p| bones[p].depth + 1);
            bones.push(PhysicalBone {
                parent: rb.parent,
                continues_parent: rb.continues_parent,
                pivot: rb.pivot,
                tip: rb.tip,
                axes: [a0, a1],
                radius: r,
                capsule_radius: r + rb.leaf_envelope,
                mass: (wood + leaves) * scales[b][1],
                stiffness: scales[b][0] / compliance,
                drag_area: area * scales[b][3],
                center_of_pressure: cop,
                section_modulus: pi * r.powi(3) / 4.0,
                sample: 0,
                depth,
                damping_scale: scales[b][2],
            });
        }
        let sample_points = sample_points(&bones);
        for bone in &mut bones {
            let cop = bone.center_of_pressure;
            bone.sample = sample_points
                .iter()
                .enumerate()
                .map(|(s, p)| (v3::len(v3::sub(*p, cop)), s))
                .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
                .map_or(0, |(_, s)| s);
        }
        Ok(Self {
            bones,
            sample_points,
            preset: *preset,
        })
    }

    /// Degrees of freedom (`2B`).
    pub fn dofs(&self) -> usize {
        2 * self.bones.len()
    }

    /// Bone `b` and its ancestors, `b` first.
    pub fn chain(&self, b: usize) -> Vec<usize> {
        let mut out = vec![b];
        let mut cur = b;
        while let Some(p) = self.bones[cur].parent {
            out.push(p);
            cur = p;
        }
        out
    }

    /// The Jacobian of `point`, rigidly attached to bone `bone`, as sparse columns
    /// `(dof, ∂point/∂θ_dof)`.
    pub fn point_jacobian_sparse(&self, bone: usize, point: [f64; 3]) -> Vec<(usize, [f64; 3])> {
        let mut out = Vec::new();
        for j in self.chain(bone) {
            let r = v3::sub(point, self.bones[j].pivot);
            for (a, axis) in self.bones[j].axes.iter().enumerate() {
                out.push((2 * j + a, v3::cross(*axis, r)));
            }
        }
        out
    }

    /// The linear displacement of `point` (rigid on `bone`) for joint angles `theta`.
    pub fn point_displacement(&self, bone: usize, point: [f64; 3], theta: &[f64]) -> [f64; 3] {
        self.point_jacobian_sparse(bone, point)
            .into_iter()
            .fold([0.0; 3], |acc, (d, col)| v3::add(acc, v3::scale(col, theta[d])))
    }

    /// The mass matrix `M = Σ_b m_b J_bᵀ J_b` (row-major `2B × 2B`).
    pub fn mass_matrix(&self) -> Vec<f64> {
        let n = self.dofs();
        let mut m = vec![0.0; n * n];
        for (b, bone) in self.bones.iter().enumerate() {
            let cols = self.point_jacobian_sparse(b, bone.midpoint());
            for &(d1, c1) in &cols {
                for &(d2, c2) in &cols {
                    m[d1 * n + d2] += bone.mass * v3::dot(c1, c2);
                }
            }
        }
        m
    }

    /// The diagonal of `K` (each joint's stiffness on both of its axes).
    pub fn stiffness_diagonal(&self) -> Vec<f64> {
        self.bones
            .iter()
            .flat_map(|b| [b.stiffness, b.stiffness])
            .collect()
    }

    /// The generalized force of sample-point forces (newtons, one per sample point): each sample's
    /// force is shared among its bones by drag area and applied at their centers of pressure
    /// (`Σ_s P_sᵀ F_s`).
    pub fn sample_force(&self, forces: &[[f64; 3]]) -> Vec<f64> {
        let mut g = vec![0.0; self.dofs()];
        let areas = self.sample_areas();
        for (b, bone) in self.bones.iter().enumerate() {
            let Some(f) = forces.get(bone.sample) else {
                continue;
            };
            let share = if areas[bone.sample] > 0.0 {
                bone.drag_area / areas[bone.sample]
            } else {
                0.0
            };
            for (d, col) in self.point_jacobian_sparse(b, bone.center_of_pressure) {
                g[d] += share * v3::dot(col, *f);
            }
        }
        g
    }

    /// Total drag area lumped to each sample point.
    pub fn sample_areas(&self) -> Vec<f64> {
        let mut a = vec![0.0; self.sample_points.len()];
        for bone in &self.bones {
            a[bone.sample] += bone.drag_area;
        }
        a
    }

    /// The full static solve `θ = K⁻¹ g`.
    pub fn static_solve(&self, g: &[f64]) -> Vec<f64> {
        g.iter()
            .zip(self.stiffness_diagonal())
            .map(|(g, k)| g / k)
            .collect()
    }
}

/// Root, mid trunk, lower crown, upper crown on the vertical (+Y) above the first root: the crown
/// starts at the lowest lateral joint (half the height without one, kept within 10-90 %).
fn sample_points(bones: &[PhysicalBone]) -> Vec<[f64; 3]> {
    let root = bones[0].pivot;
    let height = bones
        .iter()
        .flat_map(|b| [b.tip[1], b.pivot[1]])
        .fold(0.0f64, |h, y| h.max(y - root[1]))
        .max(1e-3);
    let crown = bones
        .iter()
        .filter(|b| b.parent.is_some() && !b.continues_parent)
        .map(|b| b.pivot[1] - root[1])
        .fold(f64::INFINITY, f64::min);
    let crown = if crown.is_finite() { crown } else { 0.5 * height }.clamp(0.1 * height, 0.9 * height);
    [
        0.0,
        0.5 * crown,
        crown + (height - crown) / 3.0,
        crown + 2.0 * (height - crown) / 3.0,
    ]
    .map(|h| [root[0], root[1] + h, root[2]])
    .to_vec()
}

/// The modal model of a physical rig (spec 141 § 3.3), in `f64`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModalModel {
    /// Degrees of freedom (`2B`).
    pub n: usize,
    /// Angular frequencies `ω_k`, ascending.
    pub omega: Vec<f64>,
    /// Damping ratios `ζ_k`.
    pub zeta: Vec<f64>,
    /// Mass-normalized angle shapes, mode-major (`k * n + dof`).
    pub phi: Vec<f64>,
    /// Tip displacement shapes `d_k(b)`, mode-major (`k * B + b`).
    pub displacement: Vec<[f64; 3]>,
    /// Wind projections `W_k,s`, mode-major (`k * S + s`).
    pub wind: Vec<[f64; 3]>,
    /// Participation factors `Γ_k` per axis.
    pub participation: Vec<[f64; 3]>,
    /// Static residual `R_b,s` (`b * S + s`): rows the bone's two angles, columns the force axes.
    pub residual: Vec<[[f64; 3]; 2]>,
}

impl ModalModel {
    /// Solves the rig's generalized eigenproblem and keeps the lowest `modes` modes (all `2B` at
    /// most), with per-mode damping, the shapes, the wind projections, the participation factors
    /// and the static residual of the modes left out.
    ///
    /// # Errors
    ///
    /// [`PlantDynCookError::Eigen`] when the solve fails.
    pub fn analyze(rig: &PhysicalRig, modes: usize) -> Result<Self, PlantDynCookError> {
        let _span = tracing::trace_span!("plant_dynamics::modal_analysis", bones = rig.bones.len()).entered();
        let n = rig.dofs();
        let nb = rig.bones.len();
        let ns = rig.sample_points.len();
        let kd = rig.stiffness_diagonal();
        let mmat = rig.mass_matrix();
        let nk = modes.clamp(1, n);
        let pairs = lowest_generalized_eigen_diagonal(&kd, &mmat, n, nk).map_err(PlantDynCookError::Eigen)?;
        let omega: Vec<f64> = pairs.values[..nk].iter().map(|l| l.max(0.0).sqrt()).collect();
        let phi: Vec<f64> = pairs.vectors[..nk * n].to_vec();
        // Rayleigh-style damping anchored at ω_1 and 4 ω_1 (ζ(ω) = a / 2ω + b ω / 2 equal to the
        // preset's ζ at both), weighted per mode by each bone's share of the mode's strain energy
        // times the bone's damping scale.
        let z0 = rig.preset.damping_ratio;
        let (w1, wr) = (omega[0].max(1e-6), 4.0 * omega[0].max(1e-6));
        let (ra, rb) = (2.0 * z0 * w1 * wr / (w1 + wr), 2.0 * z0 / (w1 + wr));
        let zeta: Vec<f64> = (0..nk)
            .map(|k| {
                let w = omega[k].max(1e-6);
                let base = ra / (2.0 * w) + rb * w / 2.0;
                let shape = &phi[k * n..(k + 1) * n];
                let energy: f64 = (0..n).map(|d| kd[d] * shape[d] * shape[d]).sum();
                let weight = if energy > 0.0 {
                    (0..n)
                        .map(|d| kd[d] * shape[d] * shape[d] * rig.bones[d / 2].damping_scale)
                        .sum::<f64>()
                        / energy
                } else {
                    1.0
                };
                (base * weight).clamp(0.005, 1.0)
            })
            .collect();
        let tip_cols: Vec<Vec<(usize, [f64; 3])>> = (0..nb)
            .map(|b| rig.point_jacobian_sparse(b, rig.bones[b].tip))
            .collect();
        let mid_cols: Vec<Vec<(usize, [f64; 3])>> = (0..nb)
            .map(|b| rig.point_jacobian_sparse(b, rig.bones[b].midpoint()))
            .collect();
        // P_s as dense 3 × n blocks.
        let areas = rig.sample_areas();
        let mut proj = vec![[0.0f64; 3]; ns * n];
        for (b, bone) in rig.bones.iter().enumerate() {
            let s = bone.sample;
            if areas[s] <= 0.0 {
                continue;
            }
            let share = bone.drag_area / areas[s];
            for (d, col) in rig.point_jacobian_sparse(b, bone.center_of_pressure) {
                proj[s * n + d] = v3::add(proj[s * n + d], v3::scale(col, share));
            }
        }
        let mut displacement = Vec::with_capacity(nk * nb);
        let mut wind = Vec::with_capacity(nk * ns);
        let mut participation = Vec::with_capacity(nk);
        for k in 0..nk {
            let shape = &phi[k * n..(k + 1) * n];
            let apply = |cols: &[(usize, [f64; 3])]| {
                cols.iter()
                    .fold([0.0; 3], |acc, (d, col)| v3::add(acc, v3::scale(*col, shape[*d])))
            };
            for cols in &tip_cols {
                displacement.push(apply(cols));
            }
            for s in 0..ns {
                let block = &proj[s * n..(s + 1) * n];
                let w = block
                    .iter()
                    .zip(shape)
                    .fold([0.0; 3], |acc, (col, x)| v3::add(acc, v3::scale(*col, *x)));
                wind.push(w);
            }
            let gamma = mid_cols
                .iter()
                .zip(&rig.bones)
                .fold([0.0; 3], |acc, (cols, bone)| {
                    v3::add(acc, v3::scale(apply(cols), bone.mass))
                });
            participation.push(gamma);
        }
        // Static residual: for a unit force along each axis at each sample point,
        // (K⁻¹ − Σ_k φ_k φ_kᵀ / ω_k²) Pᵀ e_a.
        let mut residual = vec![[[0.0f64; 3]; 2]; nb * ns];
        for s in 0..ns {
            for axis in 0..3 {
                let g: Vec<f64> = proj[s * n..(s + 1) * n].iter().map(|col| col[axis]).collect();
                let mut theta: Vec<f64> = g.iter().zip(&kd).map(|(g, k)| g / k).collect();
                for (k, w) in omega.iter().enumerate() {
                    let shape = &phi[k * n..(k + 1) * n];
                    let w2 = w * w;
                    if w2 <= 0.0 {
                        continue;
                    }
                    let c = shape.iter().zip(&g).map(|(a, b)| a * b).sum::<f64>() / w2;
                    for (t, x) in theta.iter_mut().zip(shape) {
                        *t -= c * x;
                    }
                }
                for (b, entry) in residual.chunks_exact_mut(ns).enumerate() {
                    entry[s][0][axis] = theta[2 * b];
                    entry[s][1][axis] = theta[2 * b + 1];
                }
            }
        }
        Ok(Self {
            n,
            omega,
            zeta,
            phi,
            displacement,
            wind,
            participation,
            residual,
        })
    }

    /// Modes kept.
    pub fn modes(&self) -> usize {
        self.omega.len()
    }

    /// Angle shape `k` (length `2B`).
    pub fn shape(&self, k: usize) -> &[f64] {
        &self.phi[k * self.n..(k + 1) * self.n]
    }

    /// Joint angles (length `2B`) for modal coordinates `q` plus the static residual of
    /// sample-point forces `forces`: `Σ_k φ_k q_k + Σ_s R_s F_s`.
    pub fn angles(&self, q: &[f64], forces: &[[f64; 3]]) -> Vec<f64> {
        let mut theta = vec![0.0; self.n];
        for (k, qk) in q.iter().enumerate().take(self.modes()) {
            for (t, x) in theta.iter_mut().zip(self.shape(k)) {
                *t += x * qk;
            }
        }
        let ns = if self.n == 0 {
            0
        } else {
            self.residual.len() / (self.n / 2)
        };
        for (b, entry) in self.residual.chunks_exact(ns.max(1)).enumerate() {
            for (s, f) in forces.iter().enumerate().take(ns) {
                for (row, r) in entry[s].iter().enumerate() {
                    theta[2 * b + row] += v3::dot(*r, *f);
                }
            }
        }
        theta
    }
}
