// SPDX-License-Identifier: MPL-2.0
//! Motion bounds per cluster (spec 141 § 8.1, ADR-10997): how far any vertex of a moving plant's
//! cluster can be from its rest position, so the cluster cull and the shadow cull grow a cluster's
//! sphere by what the plant moves instead of the worst-case `sway_reach` (calm plants by nothing).
//!
//! Two bounds, each containing every displaced vertex; a pass with the bone buffer writes the pose
//! bound, a pass without it the modal bound:
//!
//! - **The modal bound** (the spec's formula, cooked): `r_g = Σ_k |q_k| m_g,k + r_contact` per
//!   cluster group, from the cooked per-group, per-mode bounds `m_g,k`
//!   ([`super::ClusterGroupBounds`]). It needs only `q`, so a pass without the bone buffer (a T0
//!   plant with per-mode amplitude bounds, the shadow drift) can use it, but it pools each mode's
//!   worst vertex of the group and adds the modes in absolute value: 2.1-3.5x the true maximum on
//!   wind states (ADR-10974 item 12).
//! - **The pose bound** (run time, exact): the bone pass already rebuilds every bone's rigid
//!   transform `T_b(x) = R_b (x − p_b) + p'_b` for the tick (spec 141 § 4.4). The table built at
//!   load time ([`ClusterMotionTable`]) keeps, per cluster and per bone its vertices ride, both
//!   the sphere `(c, ρ)` and the oriented bounding box `(c, a_0, a_1, a_2)` of those vertices (a
//!   vertex that blends to its parent is in the parent's set too). The displacement `T_b(x) − x =
//!   (T_b(c) − c) + (R_b − I)(x − c)` is affine in `x`, so its Euclidean norm is convex and its
//!   maximum over the oriented box is attained at one of the box's eight corners `c ± a_0 ± a_1 ±
//!   a_2`. Taking the smaller of that eight-corner maximum and the sphere bound `|T_b(c) − c| +
//!   ‖R_b − I‖ ρ` (`‖R − I‖₂ = 2 sin(θ / 2) = sqrt(3 − tr R)`) keeps the bound tight even when a
//!   thin cluster's long axis aligns with the bone's rotation axis, while containing every vertex
//!   for any rotation (no small-angle assumption) and including every correction that is in the
//!   pose (the T2 contact correction, § 6.3), so `r_contact` is not added to it. A blended vertex
//!   moves by a convex combination of its two bones' displacements, so by at most the larger.
//!
//! Both then add the terms outside the bone poses: the flutter amplitude `r_flutter` of leaf
//! vertices (§ 4.2) and the shared world displacement field's local wave height (§ 5.7; the
//! plant's root rides the field and its rest frame tilts with the ground normal). The cull reads
//! the larger of the previous and the current tick's radius: the frame's vertex lies on the segment
//! between the two ticks' positions, which stays inside the ball that holds both.
//!
//! Original code (spec 141 § 8.1, § 17; the rotation norm is textbook linear algebra).

use super::cooked::PlantDynamics;
use super::pose::{BonePose, cross, dot, normalize, scale, sub};
use super::{NO_PARENT, PlantDynError};

/// The terms of a cluster radius that are not in the bone poses (spec 141 § 8.1, § 5.7).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MotionExtras {
    /// `r_contact`, metres: the contact correction outside the modal coordinates (added to the
    /// modal bound only; the pose bound already holds the corrected pose).
    pub contact_m: f32,
    /// `r_flutter`, metres: the leaf flutter amplitude `a_fl · I_u` (spec 141 § 4.2).
    pub flutter_m: f32,
    /// The shared world displacement field at the plant's root (spec 141 § 5.7): its height there,
    /// metres (0 while no wave runs). Leave it and [`Self::wave_tilt_rad`] at 0 when the poses
    /// already carry the root's displacement and tilt (the bone pass of `foliage_modal.wgsl` puts
    /// them in); they are for the bone-free modal bound.
    pub wave_height_m: f32,
    /// The tilt of the displaced ground normal at the root, radians (0 while no wave runs).
    pub wave_tilt_rad: f32,
}

impl MotionExtras {
    /// The radius the wave adds to a plant whose geometry lies within `reach_m` of its root:
    /// the root's travel plus the tilt's chord at that reach, `|D| + 2 sin(tilt / 2) · reach`.
    pub fn wave_radius(&self, reach_m: f64) -> f64 {
        let tilt = f64::from(self.wave_tilt_rad.abs()).min(std::f64::consts::PI);
        f64::from(self.wave_height_m.abs()) + 2.0 * (0.5 * tilt).sin() * reach_m.max(0.0)
    }
}

/// The sphere of the vertices of one cluster that ride one bone (rest positions, object space).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoneSphere {
    /// The bone.
    pub bone: u16,
    /// Center, object space.
    pub center: [f32; 3],
    /// Radius, metres (rounded up so it holds every vertex of the set in `f32`).
    pub radius: f32,
}

/// Per-cluster motion tables of one plant species, built when the plant loads (no format change:
/// they come from the meshlet clusters and the cooked vertex binding).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClusterMotionTable {
    /// The cooked group of each cluster (0 when the model has no group table).
    groups: Vec<u8>,
    /// Per cluster: the first sphere and the sphere count.
    ranges: Vec<[u32; 2]>,
    /// The bone spheres, cluster-major.
    spheres: Vec<BoneSphere>,
    /// Oriented bounding box half-extent vectors `[a0, a1, a2]` parallel to `spheres`, centered
    /// at each sphere's `center`.
    boxes: Vec<[[f64; 3]; 3]>,
    /// The largest distance of any vertex from the first bone's pivot (the wave tilt's lever).
    reach_m: f64,
}

/// `‖R − I‖₂` for a rotation matrix `R`: `2 sin(θ / 2) = sqrt(3 − tr R)`, with a margin for the
/// rounding of a composed `f64` rotation.
fn rotation_chord(r: &[[f64; 3]; 3]) -> f64 {
    let trace = r[0][0] + r[1][1] + r[2][2];
    (3.0 - trace).max(0.0).sqrt() * (1.0 + 1e-9) + 1e-12
}

fn length(a: [f64; 3]) -> f64 {
    dot(a, a).sqrt()
}

fn mat_vec(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [dot(m[0], v), dot(m[1], v), dot(m[2], v)]
}

/// Orthonormal eigenvectors of a 3×3 symmetric matrix via cyclic Jacobi rotations
/// (Golub & Van Loan, *Matrix Computations* § 8.4).
fn symmetric_eigenbasis(mut a: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut v = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..24 {
        let mut off = 0.0f64;
        for (p, q) in [(0usize, 1usize), (0, 2), (1, 2)] {
            let apq = a[p][q];
            off = off.max(apq.abs());
            if apq.abs() <= 1e-18 {
                continue;
            }
            let tau = (a[q][q] - a[p][p]) / (2.0 * apq);
            let t = if tau >= 0.0 {
                1.0 / (tau + (1.0 + tau * tau).sqrt())
            } else {
                -1.0 / (-tau + (1.0 + tau * tau).sqrt())
            };
            let c = 1.0 / (1.0 + t * t).sqrt();
            let s = t * c;
            let app = a[p][p] - t * apq;
            let aqq = a[q][q] + t * apq;
            a[p][p] = app;
            a[q][q] = aqq;
            a[p][q] = 0.0;
            a[q][p] = 0.0;
            let r = 3 - p - q;
            let arp = c * a[r][p] - s * a[r][q];
            let arq = s * a[r][p] + c * a[r][q];
            a[r][p] = arp;
            a[p][r] = arp;
            a[r][q] = arq;
            a[q][r] = arq;
            for row in &mut v {
                let vp = row[p];
                let vq = row[q];
                row[p] = c * vp - s * vq;
                row[q] = s * vp + c * vq;
            }
        }
        if off <= 1e-15 {
            break;
        }
    }
    // Columns of `v` are the eigenvectors; re-orthonormalize so basis drift cannot shrink the box.
    let e0 = normalize([v[0][0], v[1][0], v[2][0]]);
    let raw1 = [v[0][1], v[1][1], v[2][1]];
    let proj1 = dot(raw1, e0);
    let ortho1 = sub(raw1, scale(e0, proj1));
    let e1 = if length(ortho1) > 1e-12 {
        normalize(ortho1)
    } else {
        let h = if e0[0].abs() < 0.9 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 1.0, 0.0]
        };
        normalize(cross(e0, h))
    };
    let e2 = normalize(cross(e0, e1));
    [e0, e1, e2]
}

/// Fits an oriented bounding box and enclosing sphere with a shared `f32` center to `pts`.
/// Returns `(center_f32, sphere_radius_f32, obb_half_axes)`.
fn fit_bone_bounds(pts: &[[f64; 3]]) -> ([f32; 3], f32, [[f64; 3]; 3]) {
    if pts.is_empty() {
        return ([0.0; 3], 0.0, [[0.0; 3]; 3]);
    }
    let inv_n = 1.0 / pts.len() as f64;
    let mut mean = [0.0f64; 3];
    for p in pts {
        for (m, &x) in mean.iter_mut().zip(p) {
            *m += x;
        }
    }
    mean = scale(mean, inv_n);
    let mut cov = [[0.0f64; 3]; 3];
    for p in pts {
        let d = sub(*p, mean);
        for (row, &di) in cov.iter_mut().zip(&d) {
            for (cell, &dj) in row.iter_mut().zip(&d) {
                *cell += di * dj;
            }
        }
    }
    for row in &mut cov {
        for x in row.iter_mut() {
            *x *= inv_n;
        }
    }
    let basis = symmetric_eigenbasis(cov);
    let mut lo = [f64::MAX; 3];
    let mut hi = [f64::MIN; 3];
    for p in pts {
        for ((l, h), axis) in lo.iter_mut().zip(hi.iter_mut()).zip(&basis) {
            let proj = dot(*p, *axis);
            *l = l.min(proj);
            *h = h.max(proj);
        }
    }
    let mut center = [0.0f64; 3];
    for ((l, h), axis) in lo.iter().zip(&hi).zip(&basis) {
        let mid = 0.5 * (l + h);
        for (c, a) in center.iter_mut().zip(axis) {
            *c += mid * a;
        }
    }
    let center_f32 = center.map(|x| x as f32);
    let center = center_f32.map(f64::from);
    let mut half = [0.0f64; 3];
    let mut radius = 0.0f64;
    for p in pts {
        let d = sub(*p, center);
        radius = radius.max(length(d));
        for (h, axis) in half.iter_mut().zip(&basis) {
            *h = h.max(dot(d, *axis).abs());
        }
    }
    let axes = [0, 1, 2].map(|k| {
        if half[k] > 0.0 {
            scale(basis[k], half[k] * (1.0 + 1e-5) + 1e-7)
        } else {
            [0.0; 3]
        }
    });
    let radius_f32 = ((radius * (1.0 + 1e-6)) as f32 + 1e-7).max(0.0);
    (center_f32, radius_f32, axes)
}

/// Exact maximum of `|dc + s0*v0 + s1*v1 + s2*v2|` over `s0, s1, s2 in {-1, +1}`.
fn obb_corner_max(dc: [f64; 3], v: [[f64; 3]; 3]) -> f64 {
    let p01 = [v[0][0] + v[1][0], v[0][1] + v[1][1], v[0][2] + v[1][2]];
    let m01 = [v[0][0] - v[1][0], v[0][1] - v[1][1], v[0][2] - v[1][2]];
    let mut max_d2 = 0.0f64;
    for base in [
        [dc[0] + p01[0], dc[1] + p01[1], dc[2] + p01[2]],
        [dc[0] - p01[0], dc[1] - p01[1], dc[2] - p01[2]],
        [dc[0] + m01[0], dc[1] + m01[1], dc[2] + m01[2]],
        [dc[0] - m01[0], dc[1] - m01[1], dc[2] - m01[2]],
    ] {
        let plus = [base[0] + v[2][0], base[1] + v[2][1], base[2] + v[2][2]];
        let minus = [base[0] - v[2][0], base[1] - v[2][1], base[2] - v[2][2]];
        max_d2 = max_d2.max(dot(plus, plus)).max(dot(minus, minus));
    }
    if max_d2 == 0.0 {
        0.0
    } else {
        max_d2.sqrt() * (1.0 + 1e-9) + 1e-12
    }
}

impl ClusterMotionTable {
    /// Builds the table for `model` from the rest `positions` of its bound mesh and the vertex
    /// list of every meshlet cluster (`clusters[c]` indexes `positions`; the meshlet cooker's
    /// `vertices[offset..offset + count]`).
    ///
    /// # Errors
    ///
    /// [`PlantDynError::Invalid`] when a cluster names a vertex past `positions` or past the
    /// model's binding, when the cluster count differs from the cooked group table's, or when a
    /// binding names a bone the model does not have.
    pub fn new(
        model: &PlantDynamics,
        positions: &[[f32; 3]],
        clusters: &[&[u32]],
    ) -> Result<Self, PlantDynError> {
        let cooked = &model.cluster_groups.cluster_group;
        if !cooked.is_empty() && cooked.len() != clusters.len() {
            return Err(PlantDynError::Invalid(format!(
                "{} clusters given, the cooked group table has {}",
                clusters.len(),
                cooked.len()
            )));
        }
        Self::build(model, positions, clusters, cooked)
    }

    /// Builds a single-cluster table over every bound vertex of `positions` (used by the run time
    /// when a plant is drawn as a whole mesh rather than by meshlet cluster).
    ///
    /// # Errors
    ///
    /// [`PlantDynError::Invalid`] when a binding names a bone the model does not have.
    pub fn whole_mesh(model: &PlantDynamics, positions: &[[f32; 3]]) -> Result<Self, PlantDynError> {
        let count = positions.len().min(model.binding.len()) as u32;
        let all: Vec<u32> = (0..count).collect();
        Self::build(model, positions, &[&all], &[])
    }

    fn build(
        model: &PlantDynamics,
        positions: &[[f32; 3]],
        clusters: &[&[u32]],
        cooked: &[u8],
    ) -> Result<Self, PlantDynError> {
        let nb = model.bones.len();
        let mut table = Self::default();
        let root = model.bones.first().map_or([0.0; 3], |b| b.pivot.map(f64::from));
        // Per-bone scratch: the vertices of this cluster that ride the bone.
        let mut members: Vec<Vec<[f64; 3]>> = vec![Vec::new(); nb];
        let mut used: Vec<usize> = Vec::new();
        for (c, verts) in clusters.iter().enumerate() {
            for &v in *verts {
                let vi = v as usize;
                let p = positions.get(vi).ok_or_else(|| {
                    PlantDynError::Invalid(format!("cluster {c} names vertex {v} of {}", positions.len()))
                })?;
                let bind = model.binding.get(vi).ok_or_else(|| {
                    PlantDynError::Invalid(format!(
                        "cluster {c} names vertex {v}, the binding has {}",
                        model.binding.len()
                    ))
                })?;
                let b = usize::from(bind.bone);
                if b >= nb {
                    return Err(PlantDynError::Invalid(format!(
                        "vertex {v} is bound to bone {b} of {nb}"
                    )));
                }
                let p = p.map(f64::from);
                table.reach_m = table.reach_m.max(length(sub(p, root)));
                let parent = model.bones[b].parent;
                let mut push = |bone: usize, used: &mut Vec<usize>| {
                    if members[bone].is_empty() {
                        used.push(bone);
                    }
                    members[bone].push(p);
                };
                push(b, &mut used);
                if bind.parent_weight > 0 && parent != NO_PARENT && usize::from(parent) < nb {
                    push(usize::from(parent), &mut used);
                }
            }
            used.sort_unstable();
            let first = table.spheres.len() as u32;
            for &bone in &used {
                let pts = &members[bone];
                let (center_f32, radius_f32, axes) = fit_bone_bounds(pts);
                table.spheres.push(BoneSphere {
                    bone: bone as u16,
                    center: center_f32,
                    radius: radius_f32,
                });
                table.boxes.push(axes);
                members[bone].clear();
            }
            used.clear();
            table.ranges.push([first, table.spheres.len() as u32 - first]);
            table.groups.push(cooked.get(c).copied().unwrap_or(0));
        }
        Ok(table)
    }

    /// Clusters in the table.
    pub fn cluster_count(&self) -> usize {
        self.ranges.len()
    }

    /// The cooked group of cluster `cluster` (0 past the end).
    pub fn group(&self, cluster: usize) -> usize {
        self.groups.get(cluster).map_or(0, |g| usize::from(*g))
    }

    /// The bone spheres of cluster `cluster` (empty past the end).
    pub fn spheres(&self, cluster: usize) -> &[BoneSphere] {
        self.ranges.get(cluster).map_or(&[], |&[first, count]| {
            &self.spheres[first as usize..(first + count) as usize]
        })
    }

    /// The oriented box half-extent vectors parallel to [`Self::spheres`].
    pub(crate) fn boxes(&self, cluster: usize) -> &[[[f64; 3]; 3]] {
        self.ranges.get(cluster).map_or(&[], |&[first, count]| {
            &self.boxes[first as usize..(first + count) as usize]
        })
    }

    /// The largest rest distance of any vertex from the root bone's pivot, metres.
    pub fn reach_m(&self) -> f64 {
        self.reach_m
    }

    /// The pose bound of cluster `cluster` under bone transforms `poses` (the bone pass's output
    /// for one tick, [`PlantDynamics::pose`] on the CPU): the largest per-bone bound, each the
    /// smaller of the oriented box's eight-corner displacement maximum and the sphere bound
    /// `|T_b(c) − c| + ‖R_b − I‖ ρ`. A bone missing from `poses` counts as unbounded.
    pub fn pose_radius(&self, cluster: usize, poses: &[BonePose]) -> f64 {
        self.spheres(cluster)
            .iter()
            .zip(self.boxes(cluster))
            .map(|(s, axes)| match poses.get(usize::from(s.bone)) {
                Some(t) => {
                    let c = s.center.map(f64::from);
                    let dc = sub(t.transform(c), c);
                    let sphere = length(dc) + rotation_chord(&t.rotation) * f64::from(s.radius);
                    let v = axes.map(|a| sub(mat_vec(&t.rotation, a), a));
                    obb_corner_max(dc, v).min(sphere)
                }
                None => f64::INFINITY,
            })
            .fold(0.0f64, f64::max)
    }

    /// The pose bound of cluster `cluster` under a general affine joint palette (used while a
    /// tier cross-fade blends two palettes in matrix space).
    pub(crate) fn palette_radius(&self, cluster: usize, palette: &[crate::skin::JointMatrix]) -> f64 {
        self.spheres(cluster)
            .iter()
            .zip(self.boxes(cluster))
            .map(|(s, axes)| match palette.get(usize::from(s.bone)) {
                Some(jm) => {
                    let m = jm.m.map(|row| row.map(f64::from));
                    let lin = [
                        [m[0][0], m[0][1], m[0][2]],
                        [m[1][0], m[1][1], m[1][2]],
                        [m[2][0], m[2][1], m[2][2]],
                    ];
                    let t = [m[0][3], m[1][3], m[2][3]];
                    let c = s.center.map(f64::from);
                    let lc = mat_vec(&lin, c);
                    let dc = [lc[0] + t[0] - c[0], lc[1] + t[1] - c[1], lc[2] + t[2] - c[2]];
                    let v = axes.map(|a| sub(mat_vec(&lin, a), a));
                    obb_corner_max(dc, v)
                }
                None => f64::INFINITY,
            })
            .fold(0.0f64, f64::max)
    }

    /// How far any vertex of cluster `cluster` can have moved between the poses `drawn` and
    /// `now` (the shadow drift's exact form, spec 141 § 8.2): the largest per-bone drift, each
    /// the smaller of the oriented box's eight-corner maximum and `|T_now(c) − T_drawn(c)| +
    /// ‖R_now − R_drawn‖_F ρ`.
    pub fn pose_drift(&self, cluster: usize, now: &[BonePose], drawn: &[BonePose]) -> f64 {
        self.spheres(cluster)
            .iter()
            .zip(self.boxes(cluster))
            .map(
                |(s, axes)| match (now.get(usize::from(s.bone)), drawn.get(usize::from(s.bone))) {
                    (Some(a), Some(b)) => {
                        let c = s.center.map(f64::from);
                        let dc = sub(a.transform(c), b.transform(c));
                        let mut frob = 0.0;
                        for (ra, rb) in a.rotation.iter().zip(&b.rotation) {
                            for (x, y) in ra.iter().zip(rb) {
                                frob += (x - y) * (x - y);
                            }
                        }
                        let sphere = length(dc) + frob.sqrt() * f64::from(s.radius);
                        let v = axes.map(|ax| sub(mat_vec(&a.rotation, ax), mat_vec(&b.rotation, ax)));
                        obb_corner_max(dc, v).min(sphere)
                    }
                    _ => f64::INFINITY,
                },
            )
            .fold(0.0f64, f64::max)
    }

    /// The motion radius of cluster `cluster` for one tick (spec 141 § 8.1, § 5.7): with the
    /// tick's displayed bone poses (`poses`, the bone pass's output; T2 corrections included) the
    /// exact pose bound; without them (a pass with no bone buffer) the modal bound
    /// `Σ_k |q_k| m_g,k + r_contact`, unbounded when the model has no group table. Then the flutter amplitude and
    /// the wave's radius are added. The modal bound holds only within the cook's checked range
    /// (joint angles up to 0.5 rad, `ClusterGroupBounds`), so the two are not mixed: the pose bound
    /// holds for any pose.
    pub fn cluster_radius(
        &self,
        model: &PlantDynamics,
        cluster: usize,
        q: &[f64],
        poses: Option<&[BonePose]>,
        extras: &MotionExtras,
    ) -> f64 {
        let base = match poses {
            Some(p) => self.pose_radius(cluster, p),
            None if model.cluster_groups.mode_bounds.is_empty() => f64::INFINITY,
            None => model.group_radius(self.group(cluster), q) + f64::from(extras.contact_m.max(0.0)),
        };
        base + f64::from(extras.flutter_m.max(0.0)) + extras.wave_radius(self.reach_m)
    }

    /// The largest [`Self::cluster_radius`] over the plant's clusters: the instance's growth for
    /// the shadow caster box and the instance-level cull.
    pub fn instance_radius(
        &self,
        model: &PlantDynamics,
        q: &[f64],
        poses: Option<&[BonePose]>,
        extras: &MotionExtras,
    ) -> f64 {
        (0..self.cluster_count())
            .map(|c| self.cluster_radius(model, c, q, poses, extras))
            .fold(0.0f64, f64::max)
    }
}

/// The modal group radii of every cooked group, `r_g = Σ_k |q_k| m_g,k + r_contact + r_flutter`
/// plus the wave's radius at `reach_m` (spec 141 § 8.1 as written: what a pass without the bone
/// buffer writes; a T0 plant passes its per-mode amplitude bounds as `q`).
pub fn group_radii(model: &PlantDynamics, q: &[f64], extras: &MotionExtras, reach_m: f64) -> Vec<f64> {
    let extra = f64::from(extras.contact_m.max(0.0))
        + f64::from(extras.flutter_m.max(0.0))
        + extras.wave_radius(reach_m);
    (0..usize::from(model.cluster_groups.group_count))
        .map(|g| model.group_radius(g, q) + extra)
        .collect()
}

/// The radius the cull reads for a frame between two ticks (spec 141 § 8.1, "for the current and
/// previous tick"): the larger of the two, since the interpolated vertex lies between the ticks'
/// positions.
pub fn cull_radius(previous: f64, current: f64) -> f64 {
    previous.max(current)
}

/// The per-mode bound `m_k = max_g m_g,k` of the whole plant (spec 141 § 8.2's drift weight).
pub fn instance_mode_bounds(model: &PlantDynamics) -> Vec<f32> {
    let k = model.modes.len();
    let mut out = vec![0.0f32; k];
    for group in model.cluster_groups.mode_bounds.chunks(k.max(1)) {
        for (o, m) in out.iter_mut().zip(group) {
            *o = o.max(*m);
        }
    }
    out
}

/// The modal shadow drift `Σ_k |q_k − q_k^drawn| m_k` (spec 141 § 8.2) of a plant whose pages
/// were drawn at `drawn` and that is at `q` now; `mode_bounds` from [`instance_mode_bounds`].
/// Missing entries are 0.
pub fn modal_drift(q: &[f32], drawn: &[f32], mode_bounds: &[f32]) -> f32 {
    mode_bounds
        .iter()
        .enumerate()
        .map(|(k, m)| {
            let a = q.get(k).copied().unwrap_or(0.0);
            let b = drawn.get(k).copied().unwrap_or(0.0);
            (a - b).abs() * m
        })
        .sum()
}
