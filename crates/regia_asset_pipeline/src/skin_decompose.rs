// SPDX-License-Identifier: BSD-3-Clause
// Ported from electronicarts/dem-bones @ 09b899b4158ebb59c0c7a7f58e996eef52be77e3
// https://github.com/electronicarts/dem-bones
// (BSD-3-Clause), include/DemBones/DemBones.h, ConvexLS.h and DemBonesExt.h.
// Copyright (c) 2019, Electronic Arts. All rights reserved.
// # BSD 3-Clause License
//
// Copyright (c) 2025 Electronic Arts Inc. All rights reserved.
//
// Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:
//
// 1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
//
// 2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.
//
// 3. Neither the name of Electronic Arts, Inc. ("EA") nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.
//
// 4. EA’s marks or logos, including SEED logos, may not be displayed or shared other than as part of a redistribution of this software, provided they are redistributed without modification. No other rights are provided for the use of these marks and logos.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//! Offline vertex-cache decomposition into rigid bones and sparse convex weights.
//!
//! One subject with stable vertex order is fitted by alternating rigid transformations
//! and nonnegative, sum-to-one weights. No importer, file writer or exporter is included.
//! See `docs/specs/skin-decomposition.md` for limits and output conventions.

use nalgebra::{DMatrix, DVector, Matrix3, Vector3};
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_core::math::{Mat4, Quat, Vec3};
use serde::{Deserialize, Serialize};

type Point = Vector3<f64>;

/// A sampled mesh deformation, in object space and stable vertex order.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VertexAnimation {
    /// Undeformed positions. Must contain at least three finite points.
    pub rest_positions: Vec<[f64; 3]>,
    /// Sampled absolute positions; every frame has exactly the rest vertex count.
    pub frames: Vec<Vec<[f64; 3]>>,
}

/// Bounded offline fitting controls.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecompositionOptions {
    /// Requested bones, 1..=64 and no more than vertex_count / 3.
    pub bone_count: usize,
    /// Alternating optimization iterations, 1..=1000.
    pub iterations: usize,
    /// Maximum nonzero influences per vertex, 1..=8.
    pub max_influences: usize,
}

impl Default for DecompositionOptions {
    fn default() -> Self {
        Self {
            bone_count: 4,
            iterations: 30,
            max_influences: 4,
        }
    }
}

/// One strictly positive influence; each vertex's list is sorted by bone index.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoneWeight {
    /// Index into the returned skeleton.
    pub bone: u32,
    /// Nonnegative weight; a vertex's weights sum to one.
    pub weight: f64,
}

/// Reconstruction measurements over every vertex of every input frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorStats {
    /// Root mean square Euclidean position error in input units.
    pub rmse: f64,
    /// Largest Euclidean position error in input units.
    pub max_error: f64,
    /// Rest-pose axis-aligned bounding-box diagonal in input units.
    pub mesh_extent: f64,
    /// RMSE divided by mesh_extent, or absolute RMSE for a zero-extent cache.
    pub normalized_rmse: f64,
    /// Number of alternating optimization iterations performed.
    pub iterations: usize,
}

/// In-memory output, using existing runtime skeleton and local-pose types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decomposition {
    /// Flat root bones with centroid bind positions and inverse binds.
    pub skeleton: Skeleton,
    /// Per-frame local bone transforms, aligned with the input frames.
    pub poses: Vec<Vec<LocalBind>>,
    /// Per-vertex sparse weights, aligned with rest_positions.
    pub weights: Vec<Vec<BoneWeight>>,
    /// Error measured from the returned f32 poses and inverse binds.
    pub stats: ErrorStats,
}

/// Invalid cache, excessive work, or a numerical failure.
#[derive(Debug, thiserror::Error)]
pub enum DecompositionError {
    /// A dimension, coordinate or option is invalid.
    #[error("invalid deformation cache: {0}")]
    InvalidInput(String),
    /// The request exceeds the bounded offline solver's allocation or work budget.
    #[error("decomposition limit exceeded: {0}")]
    Limit(String),
    /// A factorization or output conversion failed.
    #[error("decomposition numerical failure: {0}")]
    Numerical(String),
    /// The caller stopped the solver at an iteration boundary.
    #[error("decomposition cancelled")]
    Cancelled,
}

impl DecompositionError {
    /// Stable lowercase agent error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "decompose_invalid_input",
            Self::Limit(_) => "decompose_limit",
            Self::Numerical(_) => "decompose_numerical",
            Self::Cancelled => "decompose_cancelled",
        }
    }
}

/// Validate before allocating solver buffers. At most one million vertex/frame samples
/// and two billion estimated fitting work units are accepted.
pub fn validate(input: &VertexAnimation, options: DecompositionOptions) -> Result<(), DecompositionError> {
    let invalid = |message: &str| DecompositionError::InvalidInput(message.into());
    let n = input.rest_positions.len();
    if n < 3 || input.frames.is_empty() || input.frames.iter().any(|f| f.len() != n) {
        return Err(invalid(
            "need >=3 vertices, >=1 frame and identical frame vertex counts",
        ));
    }
    if options.bone_count == 0
        || options.bone_count > 64
        || options.bone_count > n / 3
        || !(1..=1000).contains(&options.iterations)
        || !(1..=8).contains(&options.max_influences)
    {
        return Err(invalid(
            "bones must be 1..=min(64, vertices/3), iterations 1..=1000, influences 1..=8",
        ));
    }
    let samples = n.saturating_mul(input.frames.len());
    let work = samples
        .saturating_mul(options.bone_count.saturating_pow(2))
        .saturating_mul(options.iterations);
    if samples > 1_000_000 || work > 2_000_000_000 {
        return Err(DecompositionError::Limit(
            "reduce frames, vertices, bones or iterations".into(),
        ));
    }
    if input
        .rest_positions
        .iter()
        .chain(input.frames.iter().flatten())
        .flatten()
        .any(|x| !x.is_finite() || x.abs() > 1e15)
    {
        return Err(invalid("coordinates must be finite and have magnitude <=1e15"));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Rigid {
    rotation: Matrix3<f64>,
    translation: Point,
}
impl Rigid {
    fn identity() -> Self {
        Self {
            rotation: Matrix3::identity(),
            translation: Point::zeros(),
        }
    }
    fn apply(self, p: Point) -> Point {
        self.rotation * p + self.translation
    }
}

struct Solver {
    rest: Vec<Point>,
    frames: Vec<Vec<Point>>,
    transforms: Vec<Vec<Rigid>>,
    weights: Vec<Vec<f64>>,
    bones: usize,
}

// Covariance fitting is qpT2m with the homogeneous row/column represented by
// explicit sums. The determinant correction excludes reflections.
fn rigid_fit(
    mass: f64,
    p_sum: Point,
    q_sum: Point,
    cross: Matrix3<f64>,
) -> Result<Rigid, DecompositionError> {
    if mass <= 1e-24 {
        return Ok(Rigid::identity());
    }
    let p = p_sum / mass;
    let q = q_sum / mass;
    let covariance = cross / mass - q * p.transpose();
    let svd = nalgebra::linalg::SVD::try_new(covariance, true, true, 1e-14, 100)
        .ok_or_else(|| DecompositionError::Numerical("rigid covariance did not converge".into()))?;
    let u = svd
        .u
        .ok_or_else(|| DecompositionError::Numerical("missing left singular vectors".into()))?;
    let vt = svd
        .v_t
        .ok_or_else(|| DecompositionError::Numerical("missing right singular vectors".into()))?;
    let mut d = Matrix3::identity();
    d[(2, 2)] = if (u * vt).determinant() < 0.0 { -1.0 } else { 1.0 };
    let rotation = u * d * vt;
    Ok(Rigid {
        rotation,
        translation: q - rotation * p,
    })
}

impl Solver {
    fn fit_labels(&mut self, labels: &[usize]) -> Result<(), DecompositionError> {
        for (frame, transforms) in self.frames.iter().zip(&mut self.transforms) {
            for (j, transform) in transforms.iter_mut().enumerate() {
                let mut mass = 0.0;
                let mut p = Point::zeros();
                let mut q = Point::zeros();
                let mut cross = Matrix3::zeros();
                for (i, &label) in labels.iter().enumerate() {
                    if label == j {
                        mass += 1.0;
                        p += self.rest[i];
                        q += frame[i];
                        cross += frame[i] * self.rest[i].transpose();
                    }
                }
                *transform = rigid_fit(mass, p, q, cross)?;
            }
        }
        Ok(())
    }

    fn vertex_error(&self, i: usize, j: usize) -> f64 {
        self.frames
            .iter()
            .zip(&self.transforms)
            .map(|(f, m)| (m[j].apply(self.rest[i]) - f[i]).norm_squared())
            .sum()
    }

    fn initialize_residual(&mut self) -> Result<Vec<usize>, DecompositionError> {
        let mut labels = vec![0; self.rest.len()];
        let mut active = 1;
        self.fit_labels(&labels)?;
        while active < self.bones {
            let mut errors = vec![0.0; active];
            let mut counts = vec![0; active];
            let mut centers = vec![Point::zeros(); active];
            for (i, &j) in labels.iter().enumerate() {
                counts[j] += 1;
                centers[j] += self.rest[i];
                errors[j] += self.vertex_error(i, j);
            }
            let cluster = (0..active)
                .filter(|&j| counts[j] >= 6)
                .max_by(|&a, &b| errors[a].total_cmp(&errors[b]).then_with(|| b.cmp(&a)));
            if let Some(cluster) = cluster {
                let center = centers[cluster] / counts[cluster] as f64;
                let seed = (0..labels.len())
                    .filter(|&i| labels[i] == cluster)
                    .max_by(|&a, &b| {
                        let score =
                            |i| self.vertex_error(i, cluster) * (self.rest[i] - center).norm_squared();
                        score(a).total_cmp(&score(b)).then_with(|| b.cmp(&a))
                    })
                    .ok_or_else(|| DecompositionError::Numerical("empty cluster".into()))?;
                let mut members: Vec<_> = (0..labels.len()).filter(|&i| labels[i] == cluster).collect();
                members.sort_by(|&a, &b| {
                    (self.rest[a] - self.rest[seed])
                        .norm_squared()
                        .total_cmp(&(self.rest[b] - self.rest[seed]).norm_squared())
                        .then_with(|| a.cmp(&b))
                });
                for &i in members.iter().take(members.len() / 2) {
                    labels[i] = active;
                }
            } else {
                // Several small clusters can jointly supply three seed vertices while
                // preserving at least three points for every existing rigid fit.
                let mut donated = 0;
                for label in &mut labels {
                    if counts[*label] > 3 && donated < 3 {
                        counts[*label] -= 1;
                        *label = active;
                        donated += 1;
                    }
                }
                if donated != 3 {
                    return Err(DecompositionError::Numerical(
                        "insufficient cluster seed points".into(),
                    ));
                }
            }
            active += 1;
            self.refine_labels(&mut labels, active)?;
        }
        self.fit_labels(&labels)?;
        Ok(labels)
    }

    fn refine_labels(&mut self, labels: &mut [usize], active: usize) -> Result<(), DecompositionError> {
        for _ in 0..20 {
            self.fit_labels(labels)?;
            let mut counts = vec![0; active];
            for &label in labels.iter() {
                counts[label] += 1;
            }
            let mut changed = false;
            for (i, label) in labels.iter_mut().enumerate() {
                let best = (0..active)
                    .min_by(|&a, &b| {
                        self.vertex_error(i, a)
                            .total_cmp(&self.vertex_error(i, b))
                            .then_with(|| a.cmp(&b))
                    })
                    .unwrap_or(*label);
                if best != *label && counts[*label] > 3 {
                    counts[*label] -= 1;
                    counts[best] += 1;
                    *label = best;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        self.fit_labels(labels)?;
        Ok(())
    }

    fn spatial_labels(&self) -> Vec<usize> {
        let mut centers = Vec::with_capacity(self.bones);
        let mut chosen = vec![false; self.rest.len()];
        let mut nearest: Vec<_> = self.rest.iter().map(|p| p.norm_squared()).collect();
        for _ in 0..self.bones {
            let seed = (0..self.rest.len())
                .filter(|&i| !chosen[i])
                .max_by(|&a, &b| nearest[a].total_cmp(&nearest[b]).then_with(|| b.cmp(&a)))
                .unwrap_or(0);
            chosen[seed] = true;
            centers.push(self.rest[seed]);
            for (distance, p) in nearest.iter_mut().zip(&self.rest) {
                *distance = distance.min((p - self.rest[seed]).norm_squared());
            }
        }
        let mut labels = vec![0; self.rest.len()];
        for _ in 0..20 {
            let previous = labels.clone();
            let mut counts = vec![0; self.bones];
            for (label, p) in labels.iter_mut().zip(&self.rest) {
                *label = centers
                    .iter()
                    .enumerate()
                    .min_by(|(a, ca), (b, cb)| {
                        (*p - *ca)
                            .norm_squared()
                            .total_cmp(&(*p - *cb).norm_squared())
                            .then_with(|| a.cmp(b))
                    })
                    .map_or(0, |(j, _)| j);
                counts[*label] += 1;
            }
            for (j, center) in centers.iter().enumerate() {
                while counts[j] < 3 {
                    let donor = (0..labels.len())
                        .filter(|&i| counts[labels[i]] > 3)
                        .min_by(|&a, &b| {
                            let cost = |i: usize| {
                                (self.rest[i] - *center).norm_squared()
                                    - (self.rest[i] - centers[labels[i]]).norm_squared()
                            };
                            cost(a).total_cmp(&cost(b)).then_with(|| a.cmp(&b))
                        });
                    if let Some(i) = donor {
                        counts[labels[i]] -= 1;
                        labels[i] = j;
                        counts[j] += 1;
                    } else {
                        break;
                    }
                }
            }
            centers.fill(Point::zeros());
            for (&label, p) in labels.iter().zip(&self.rest) {
                centers[label] += p;
            }
            for (center, &count) in centers.iter_mut().zip(&counts) {
                *center /= count.max(1) as f64;
            }
            if labels == previous {
                break;
            }
        }
        labels
    }

    fn initialize(&mut self) -> Result<(), DecompositionError> {
        let residual = self.initialize_residual()?;
        let residual_error: f64 = residual
            .iter()
            .enumerate()
            .map(|(i, &j)| self.vertex_error(i, j))
            .sum();
        let mut spatial = self.spatial_labels();
        self.refine_labels(&mut spatial, self.bones)?;
        let spatial_error: f64 = spatial
            .iter()
            .enumerate()
            .map(|(i, &j)| self.vertex_error(i, j))
            .sum();
        let labels = if spatial_error < residual_error {
            spatial
        } else {
            residual
        };
        self.fit_labels(&labels)?;
        for (weights, label) in self.weights.iter_mut().zip(labels) {
            weights[label] = 1.0;
        }
        Ok(())
    }

    fn update_transforms(&mut self) -> Result<(), DecompositionError> {
        for (frame, transforms) in self.frames.iter().zip(&mut self.transforms) {
            let mut reconstructed: Vec<Point> = self
                .rest
                .iter()
                .zip(&self.weights)
                .map(|(&p, w)| transforms.iter().zip(w).map(|(&m, &w)| m.apply(p) * w).sum())
                .collect();
            for _ in 0..5 {
                for (j, transform) in transforms.iter_mut().enumerate() {
                    let mut mass = 0.0;
                    let mut p_sum = Point::zeros();
                    let mut q_sum = Point::zeros();
                    let mut cross = Matrix3::zeros();
                    for (i, &p) in self.rest.iter().enumerate() {
                        let w = self.weights[i][j];
                        if w == 0.0 {
                            continue;
                        }
                        let q = frame[i] - reconstructed[i] + transform.apply(p) * w;
                        mass += w * w;
                        p_sum += p * (w * w);
                        q_sum += q * w;
                        cross += (q * p.transpose()) * w;
                    }
                    if mass <= 1e-24 {
                        continue;
                    }
                    let fitted = rigid_fit(mass, p_sum, q_sum, cross)?;
                    for (i, &p) in self.rest.iter().enumerate() {
                        reconstructed[i] += (fitted.apply(p) - transform.apply(p)) * self.weights[i][j];
                    }
                    *transform = fitted;
                }
            }
        }
        Ok(())
    }

    fn update_weights(&mut self, max_influences: usize) -> Result<(), DecompositionError> {
        for (i, &p) in self.rest.iter().enumerate() {
            let mut a = DMatrix::zeros(self.bones, self.bones);
            let b = DVector::zeros(self.bones);
            for (frame, transforms) in self.frames.iter().zip(&self.transforms) {
                // Removing the target eliminates the linear term on the simplex,
                // improving conditioning for caches far from the origin.
                let columns: Vec<_> = transforms.iter().map(|&m| m.apply(p) - frame[i]).collect();
                for (j, col) in columns.iter().enumerate() {
                    for (k, other) in columns.iter().enumerate().take(j + 1) {
                        a[(j, k)] += col.dot(other);
                        a[(k, j)] = a[(j, k)];
                    }
                }
            }
            for j in 0..self.bones {
                a[(j, j)] += 1e-14;
            }
            let all: Vec<_> = (0..self.bones).collect();
            let dense = convex_solve(&a, &b, &all)?;
            let mut selected = all;
            selected.sort_by(|&j, &k| dense[k].total_cmp(&dense[j]).then_with(|| j.cmp(&k)));
            selected.truncate(max_influences.min(self.bones));
            selected.sort_unstable();
            self.weights[i] = convex_solve(&a, &b, &selected)?;
        }
        Ok(())
    }
}

// Active-set convex least squares with the affine constraint as a KKT row.
// Boundary steps retain feasibility; reduced gradients admit a new free weight.
fn convex_solve(
    a: &DMatrix<f64>,
    b: &DVector<f64>,
    candidates: &[usize],
) -> Result<Vec<f64>, DecompositionError> {
    let n = a.nrows();
    let mut x = vec![0.0; n];
    let first = candidates
        .iter()
        .copied()
        .min_by(|&j, &k| {
            (a[(j, j)] - 2.0 * b[j])
                .total_cmp(&(a[(k, k)] - 2.0 * b[k]))
                .then_with(|| j.cmp(&k))
        })
        .ok_or_else(|| DecompositionError::Numerical("empty weight support".into()))?;
    x[first] = 1.0;
    let mut free = vec![first];
    for _ in 0..(candidates.len() * 8 + 8) {
        let size = free.len();
        let mut kkt = DMatrix::zeros(size + 1, size + 1);
        let mut rhs = DVector::zeros(size + 1);
        for (r, &j) in free.iter().enumerate() {
            rhs[r] = b[j];
            kkt[(r, size)] = 1.0;
            kkt[(size, r)] = 1.0;
            for (c, &k) in free.iter().enumerate() {
                kkt[(r, c)] = a[(j, k)];
            }
        }
        rhs[size] = 1.0;
        let solution = kkt
            .full_piv_lu()
            .solve(&rhs)
            .ok_or_else(|| DecompositionError::Numerical("singular weight system".into()))?;
        let mut alpha: f64 = 1.0;
        for (r, &j) in free.iter().enumerate() {
            if solution[r] < 0.0 {
                alpha = alpha.min(x[j] / (x[j] - solution[r]));
            }
        }
        for (r, &j) in free.iter().enumerate() {
            x[j] = (x[j] + alpha * (solution[r] - x[j])).max(0.0);
        }
        if alpha < 1.0 {
            free.retain(|&j| x[j] > 1e-14);
            continue;
        }
        let gradient = |j: usize| (0..n).map(|k| a[(j, k)] * x[k]).sum::<f64>() - b[j];
        let lambda = gradient(free[0]);
        let entering = candidates
            .iter()
            .copied()
            .filter(|j| !free.contains(j))
            .min_by(|&j, &k| gradient(j).total_cmp(&gradient(k)).then_with(|| j.cmp(&k)));
        if let Some(j) = entering
            && gradient(j) < lambda - 1e-13
        {
            free.push(j);
            free.sort_unstable();
        } else {
            break;
        }
    }
    let sum: f64 = x.iter().sum();
    if !sum.is_finite() || sum <= 0.0 {
        return Err(DecompositionError::Numerical("invalid weight sum".into()));
    }
    for weight in &mut x {
        *weight /= sum;
    }
    Ok(x)
}

/// Fit a vertex animation with deterministic serial updates.
///
/// Bone identity is a fit label, not a semantic joint. Equal inputs and options produce
/// identical output on the same executable/target; cross-platform bitwise equality is not promised.
pub fn decompose(
    input: &VertexAnimation,
    options: DecompositionOptions,
) -> Result<Decomposition, DecompositionError> {
    decompose_with_progress(input, options, |_, _| true)
}

/// Fit with a callback at initialization and iteration boundaries. Return false to cancel.
/// The callback receives completed iterations and the requested iteration count.
pub fn decompose_with_progress(
    input: &VertexAnimation,
    options: DecompositionOptions,
    mut progress: impl FnMut(usize, usize) -> bool,
) -> Result<Decomposition, DecompositionError> {
    let _span = tracing::info_span!(
        "skin_decompose",
        vertices = input.rest_positions.len(),
        frames = input.frames.len(),
        bones = options.bone_count
    )
    .entered();
    validate(input, options)?;
    if !progress(0, options.iterations) {
        return Err(DecompositionError::Cancelled);
    }
    let points: Vec<Point> = input.rest_positions.iter().map(|p| Point::from(*p)).collect();
    let center: Point = points.iter().copied().sum::<Point>() / points.len() as f64;
    let mut lo = points[0];
    let mut hi = points[0];
    for p in &points {
        lo = lo.inf(p);
        hi = hi.sup(p);
    }
    let extent = (hi - lo).norm();
    let scale = if extent > 0.0 { extent } else { 1.0 };
    let rest: Vec<_> = points.iter().map(|p| (p - center) / scale).collect();
    let frames = input
        .frames
        .iter()
        .map(|f| f.iter().map(|p| (Point::from(*p) - center) / scale).collect())
        .collect();
    let mut solver = Solver {
        weights: vec![vec![0.0; options.bone_count]; rest.len()],
        rest,
        frames,
        transforms: vec![vec![Rigid::identity(); options.bone_count]; input.frames.len()],
        bones: options.bone_count,
    };
    solver.initialize()?;
    for iteration in 0..options.iterations {
        solver.update_transforms()?;
        solver.update_weights(options.max_influences)?;
        if !progress(iteration + 1, options.iterations) {
            return Err(DecompositionError::Cancelled);
        }
    }
    output(input, solver, center, scale, extent, options.iterations)
}

fn output(
    input: &VertexAnimation,
    solver: Solver,
    center: Point,
    scale: f64,
    extent: f64,
    iterations: usize,
) -> Result<Decomposition, DecompositionError> {
    let to_vec = |p: Point| Vec3::new(p.x as f32, p.y as f32, p.z as f32);
    let mut skeleton = Skeleton::default();
    let mut bind_centers = Vec::new();
    for j in 0..solver.bones {
        let mut p = Point::zeros();
        let mut sum = 0.0;
        for (&rest, w) in solver.rest.iter().zip(&solver.weights) {
            let w = w[j].powi(4);
            p += rest * w;
            sum += w;
        }
        let p = if sum > 0.0 { p / sum } else { Point::zeros() };
        let bind = to_vec(p * scale + center);
        bind_centers.push(bind);
        skeleton.joint_names.push(format!("bone_{j}"));
        skeleton.parents.push(None);
        skeleton.bind_pose.push(LocalBind {
            translation: bind,
            ..Default::default()
        });
        skeleton.inverse_bind_matrices.push(Mat4::from_translation(-bind));
    }
    let poses: Vec<Vec<LocalBind>> = solver
        .transforms
        .iter()
        .map(|frame| {
            frame
                .iter()
                .zip(&bind_centers)
                .map(|(m, bind)| {
                    let rotation = Quat::from_mat3(&regia_core::math::Mat3::from_cols_array(&[
                        m.rotation[(0, 0)] as f32,
                        m.rotation[(1, 0)] as f32,
                        m.rotation[(2, 0)] as f32,
                        m.rotation[(0, 1)] as f32,
                        m.rotation[(1, 1)] as f32,
                        m.rotation[(2, 1)] as f32,
                        m.rotation[(0, 2)] as f32,
                        m.rotation[(1, 2)] as f32,
                        m.rotation[(2, 2)] as f32,
                    ]))
                    .normalize();
                    let translation =
                        to_vec(m.translation * scale + center - m.rotation * center) + rotation * *bind;
                    LocalBind {
                        translation,
                        rotation,
                        scale: Vec3::ONE,
                    }
                })
                .collect()
        })
        .collect();
    let weights: Vec<Vec<BoneWeight>> = solver
        .weights
        .iter()
        .map(|w| {
            w.iter()
                .enumerate()
                .filter(|(_, w)| **w > 0.0)
                .map(|(j, &weight)| BoneWeight {
                    bone: j as u32,
                    weight,
                })
                .collect()
        })
        .collect();
    let mut squared = 0.0;
    let mut max_error: f64 = 0.0;
    for (frame, pose) in input.frames.iter().zip(&poses) {
        let matrices: Vec<_> = pose
            .iter()
            .zip(&skeleton.inverse_bind_matrices)
            .map(|(b, inv)| Mat4::from_rotation_translation(b.rotation, b.translation) * *inv)
            .collect();
        for ((rest, target), w) in input.rest_positions.iter().zip(frame).zip(&weights) {
            let rest = to_vec(Point::from(*rest));
            let reconstructed: Vec3 = w
                .iter()
                .map(|w| matrices[w.bone as usize].transform_point3(rest) * w.weight as f32)
                .sum();
            let error = (Point::new(
                f64::from(reconstructed.x),
                f64::from(reconstructed.y),
                f64::from(reconstructed.z),
            ) - Point::from(*target))
            .norm();
            squared += error * error;
            max_error = max_error.max(error);
        }
    }
    let rmse = (squared / (input.frames.len() * input.rest_positions.len()) as f64).sqrt();
    if !rmse.is_finite() {
        return Err(DecompositionError::Numerical(
            "non-finite runtime reconstruction".into(),
        ));
    }
    let normalized_rmse = if extent > 0.0 { rmse / extent } else { rmse };
    Ok(Decomposition {
        skeleton,
        poses,
        weights,
        stats: ErrorStats {
            rmse,
            max_error,
            mesh_extent: extent,
            normalized_rmse,
            iterations,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convex_active_set_recovers_blends_and_excludes_negative_weights() {
        let a = DMatrix::identity(3, 3);
        let b = DVector::from_vec(vec![0.25, 0.75, -1.0]);
        let x = convex_solve(&a, &b, &[0, 1, 2]).expect("convex fit");
        assert!((x[0] - 0.25).abs() < 1e-12);
        assert!((x[1] - 0.75).abs() < 1e-12);
        assert_eq!(x[2], 0.0);
        let x = convex_solve(&a, &b, &[0, 2]).expect("restricted support");
        assert_eq!(x, [1.0, 0.0, 0.0]);
    }

    #[test]
    fn rigid_covariance_never_emits_a_reflection() {
        let reflection = Matrix3::from_diagonal(&Point::new(-1.0, 1.0, 1.0));
        let fit = rigid_fit(1.0, Point::zeros(), Point::zeros(), reflection).expect("fit");
        assert!((fit.rotation.determinant() - 1.0).abs() < 1e-12);
    }
}
