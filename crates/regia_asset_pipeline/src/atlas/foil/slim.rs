// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/parameterize.rs (triangle frames, convex start map, free-boundary SLIM solve).
// Copyright (c) 2026 CodePawl.
// MIT licence (see docs/ported-sources.toml):
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! Free-boundary flattening of a disk: a map onto a circle as the start, then symmetric Dirichlet
//! energy minimized with SLIM (Rabinovich et al. 2017, "Scalable Locally Injective Mappings").

use std::collections::BTreeSet;
use std::ops::Mul;

use regia_core::glam::{DMat2, DVec2, DVec3};

use super::mesh::{edge_key, unit};
use super::segment::Disk;

/// Surface area below which a triangle takes no part in the solve.
pub(super) const TINY_AREA: f64 = 1e-12;
/// SLIM steps.
const SLIM_STEPS: usize = 14;

/// A triangle laid flat in its own plane, for measuring a map of it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Frame {
    /// Inverse of the flat triangle's edge matrix.
    inverse: DMat2,
    /// Surface area; 0 for a triangle at or below [`TINY_AREA`].
    pub area: f64,
    /// Gradient of each corner's hat function.
    gradients: [DVec2; 3],
}

/// The triangle in its plane: first corner at the origin, first edge along X, counter-clockwise.
pub(super) fn lay_flat([a, b, c]: [DVec3; 3]) -> [DVec2; 3] {
    let (along, length) = unit(b - a);
    let height = (b - a).cross(c - a).length();
    if length <= 0.0 {
        return [DVec2::ZERO; 3];
    }
    [
        DVec2::ZERO,
        DVec2::new(length, 0.0),
        DVec2::new((c - a).dot(along), height / length),
    ]
}

/// Frames of all faces of a disk.
pub(super) fn frames(disk: &Disk) -> Vec<Frame> {
    disk.corners
        .iter()
        .map(|t| {
            let [_, b, c] = lay_flat(t.map(|v| disk.positions[v]));
            let area = 0.5 * b.x * c.y;
            if area <= TINY_AREA {
                return Frame {
                    inverse: DMat2::ZERO,
                    area: 0.0,
                    gradients: [DVec2::ZERO; 3],
                };
            }
            let g1 = DVec2::new(1.0 / b.x, -c.x / (b.x * c.y));
            let g2 = DVec2::new(0.0, 1.0 / c.y);
            Frame {
                inverse: DMat2::from_cols(DVec2::new(g1.x, g2.x), DVec2::new(g1.y, g2.y)),
                area,
                gradients: [-(g1 + g2), g1, g2],
            }
        })
        .collect()
}

/// Signed area of a mapped triangle.
pub(super) fn signed_area(uvs: &[DVec2], [a, b, c]: [usize; 3]) -> f64 {
    0.5 * (uvs[b] - uvs[a]).perp_dot(uvs[c] - uvs[a])
}

/// Jacobian of the map of one triangle.
fn jacobian(uvs: &[DVec2], [a, b, c]: [usize; 3], frame: &Frame) -> DMat2 {
    DMat2::from_cols(uvs[b] - uvs[a], uvs[c] - uvs[a]) * frame.inverse
}

/// Largest and smallest stretch of a triangle, and its symmetric Dirichlet energy per area (2 for
/// an isometry).
pub(super) fn stretch(uvs: &[DVec2], corners: [usize; 3], frame: &Frame) -> ([f64; 2], f64) {
    let j = jacobian(uvs, corners, frame);
    let frobenius = j.x_axis.length_squared() + j.y_axis.length_squared();
    let determinant = j.determinant().abs().max(1e-10);
    let root = (frobenius * frobenius - 4.0 * determinant * determinant)
        .max(0.0)
        .sqrt();
    let major = 0.5 * (frobenius + root);
    let minor = (determinant * determinant / major.max(1e-14)).max(1e-12);
    let energy = 0.5 * (major + 1.0 / major.max(1e-12) + minor + 1.0 / minor);
    ([major.sqrt(), minor.sqrt()], energy)
}

/// Off-diagonal sparsity of a symmetric matrix, by rows.
struct Rows {
    offsets: Vec<usize>,
    columns: Vec<usize>,
}

impl Rows {
    fn new(rows: impl IntoIterator<Item = BTreeSet<usize>>) -> Self {
        let mut offsets = vec![0];
        let mut columns = Vec::new();
        for row in rows {
            columns.extend(row);
            offsets.push(columns.len());
        }
        Self { offsets, columns }
    }

    /// Storage index of the entry at `row`, `column`.
    fn slot(&self, row: usize, column: usize) -> Option<usize> {
        let start = self.offsets[row];
        self.columns[start..self.offsets[row + 1]]
            .binary_search(&column)
            .ok()
            .map(|i| start + i)
    }
}

/// A symmetric positive definite system over 2D unknowns, with scalar or 2x2 entries.
struct System<'a, E> {
    rows: &'a Rows,
    diagonal: &'a [E],
    /// Inverses of `diagonal`, the preconditioner.
    inverse: &'a [E],
    /// Entries at the storage indices of `rows`.
    entries: &'a [E],
    rhs: &'a [DVec2],
}

impl<E: Copy + Mul<DVec2, Output = DVec2>> System<'_, E> {
    /// Writes the matrix times `x` to `out` and returns `x · out`.
    fn apply(&self, x: &[DVec2], out: &mut [DVec2]) -> f64 {
        let mut dot = 0.0;
        for (row, value) in out.iter_mut().enumerate() {
            let range = self.rows.offsets[row]..self.rows.offsets[row + 1];
            let mut sum = self.diagonal[row] * x[row];
            for (&column, &entry) in self.rows.columns[range.clone()].iter().zip(&self.entries[range]) {
                sum += entry * x[column];
            }
            *value = sum;
            dot += x[row].dot(sum);
        }
        dot
    }

    /// Improves `solution` with preconditioned conjugate gradients.
    fn solve(&self, solution: &mut [DVec2], max_steps: usize, tolerance: f64) {
        let size = solution.len();
        let mut product = vec![DVec2::ZERO; size];
        self.apply(solution, &mut product);
        let mut residual: Vec<DVec2> = self.rhs.iter().zip(&product).map(|(b, p)| *b - *p).collect();
        let mut conditioned: Vec<DVec2> = self.inverse.iter().zip(&residual).map(|(m, r)| *m * *r).collect();
        let mut direction = conditioned.clone();
        let dot = |a: &[DVec2], b: &[DVec2]| a.iter().zip(b).map(|(a, b)| a.dot(*b)).sum::<f64>();
        let mut energy = dot(&residual, &conditioned);
        let stop = tolerance * tolerance * dot(self.rhs, self.rhs).max(1e-16);
        for _step in 0..max_steps {
            if dot(&residual, &residual) <= stop || !energy.is_finite() || energy <= 1e-30 {
                break;
            }
            let curvature = self.apply(&direction, &mut product);
            if curvature <= 1e-30 || !curvature.is_finite() {
                break;
            }
            let alpha = energy / curvature;
            for i in 0..size {
                solution[i] += alpha * direction[i];
                residual[i] -= alpha * product[i];
                conditioned[i] = self.inverse[i] * residual[i];
            }
            let next = dot(&residual, &conditioned);
            if !next.is_finite() {
                break;
            }
            let beta = next / energy;
            for (d, c) in direction.iter_mut().zip(&conditioned) {
                *d = *c + beta * *d;
            }
            energy = next;
        }
    }
}

/// Maps the boundary to a circle by arc length and every inner vertex to a weighted mean of its
/// neighbors. By Tutte's theorem no triangle of a disk is flipped.
pub(super) fn circle_map(disk: &Disk) -> Vec<DVec2> {
    let count = disk.positions.len();
    let mut uvs = vec![DVec2::ZERO; count];
    if disk.boundary.len() < 3 {
        return uvs;
    }
    let distance = |a: usize, b: usize| (disk.positions[b] - disk.positions[a]).length();
    let mut on_boundary = vec![false; count];
    let mut arc = 0.0;
    let arcs: Vec<f64> = disk
        .boundary
        .iter()
        .zip(disk.boundary.iter().cycle().skip(1))
        .map(|(&a, &b)| {
            on_boundary[a] = true;
            let start = arc;
            arc += distance(a, b).max(1e-6);
            start
        })
        .collect();
    let radius = arc / std::f64::consts::TAU;
    for (&v, start) in disk.boundary.iter().zip(&arcs) {
        uvs[v] = radius * DVec2::from_angle(std::f64::consts::TAU * start / arc);
    }

    let mut around: Vec<Vec<(usize, f64)>> = vec![Vec::new(); count];
    let mut seen = BTreeSet::new();
    for t in &disk.corners {
        for corner in 0..3 {
            let (a, b) = (t[corner], t[(corner + 1) % 3]);
            if seen.insert(edge_key(a, b)) {
                let weight = 1.0 / distance(a, b).max(1e-5);
                around[a].push((b, weight));
                around[b].push((a, weight));
            }
        }
    }
    let inner: Vec<usize> = (0..count)
        .filter(|&v| !on_boundary[v] && !around[v].is_empty())
        .collect();
    if inner.is_empty() {
        return uvs;
    }
    let mut row_of = vec![usize::MAX; count];
    for (row, &v) in inner.iter().enumerate() {
        row_of[v] = row;
    }
    let is_inner = |v: usize| row_of[v] != usize::MAX;
    let rows = Rows::new(inner.iter().map(|&v| {
        let near = around[v].iter().map(|n| n.0).filter(|&n| is_inner(n));
        near.map(|n| row_of[n]).collect()
    }));
    let mut entries = vec![0.0; rows.columns.len()];
    let mut diagonal = Vec::with_capacity(inner.len());
    let mut rhs = vec![DVec2::ZERO; inner.len()];
    for (row, &v) in inner.iter().enumerate() {
        for &(near, weight) in &around[v] {
            if !is_inner(near) {
                rhs[row] += weight * uvs[near];
            } else if let Some(slot) = rows.slot(row, row_of[near]) {
                entries[slot] = -weight;
            }
        }
        diagonal.push(around[v].iter().map(|n| n.1).sum::<f64>());
    }
    let inverse: Vec<f64> = diagonal.iter().map(|d| 1.0 / d).collect();
    let mut solution = vec![DVec2::ZERO; inner.len()];
    let system = System {
        rows: &rows,
        diagonal: &diagonal,
        inverse: &inverse,
        entries: &entries,
        rhs: &rhs,
    };
    system.solve(&mut solution, 400, 1e-9);
    for (&v, &uv) in inner.iter().zip(&solution) {
        uvs[v] = uv;
    }
    // A few averaging passes put every inner vertex strictly inside its neighbors again.
    for _pass in 0..5 {
        for (row, &v) in inner.iter().enumerate() {
            let sum: DVec2 = around[v].iter().map(|&(near, weight)| weight * uvs[near]).sum();
            uvs[v] = sum * inverse[row];
        }
    }
    uvs
}

/// The rotation closest to `j`.
fn closest_rotation(j: DMat2) -> DMat2 {
    let axis = DVec2::new(j.x_axis.x + j.y_axis.y, j.x_axis.y - j.y_axis.x);
    let length = axis.length();
    if length <= 1e-12 {
        return DMat2::IDENTITY;
    }
    let axis = axis / length;
    DMat2::from_cols(axis, axis.perp())
}

/// Target rotation and squared weight matrix of the SLIM proxy energy at `j`.
fn proxy(j: DMat2) -> (DMat2, DMat2) {
    let rotation = closest_rotation(j);
    let scale = rotation.transpose() * j;
    let (s00, s11) = (scale.x_axis.x, scale.y_axis.y);
    let s01 = 0.5 * (scale.x_axis.y + scale.y_axis.x);
    // Eigenvectors and eigenvalues of the symmetric factor.
    let eigen = DMat2::from_angle(0.5 * (2.0 * s01).atan2(s00 - s11));
    let axes = rotation * eigen;
    let root = ((s00 - s11) * (s00 - s11) + 4.0 * s01 * s01).sqrt();
    // The squared weight `(s - 1/s^3) / (s - 1)`, divided out so that it holds at 1 as well.
    let weight = |s: f64| {
        let s = s.clamp(1e-4, 1e4);
        let cube = s * s * s;
        ((cube + s * s + s + 1.0) / (2.0 * cube)).min(1e5)
    };
    let weights = DVec2::new(weight(0.5 * (s00 + s11 + root)), weight(0.5 * (s00 + s11 - root)));
    (rotation, axes * DMat2::from_diagonal(weights) * axes.transpose())
}

/// Largest step along `delta`, up to 1, before a triangle collapses.
fn largest_step(uvs: &[DVec2], delta: &[DVec2], solved: &[([usize; 3], Frame)]) -> f64 {
    let mut step = 1.0f64;
    for (corners, frame) in solved {
        let j = jacobian(uvs, *corners, frame);
        let d = jacobian(delta, *corners, frame);
        // The determinant along the step is the quadratic a t^2 + b t + c.
        let c = j.determinant();
        if c <= 0.0 {
            continue;
        }
        let b = j.x_axis.perp_dot(d.y_axis) + d.x_axis.perp_dot(j.y_axis);
        let a = d.determinant();
        let roots = if a.abs() < 1e-15 {
            [-c / b, -c / b]
        } else {
            let root = (b * b - 4.0 * a * c).sqrt();
            [(-b - root) / (2.0 * a), (-b + root) / (2.0 * a)]
        };
        // A quadratic without a root gives NaN, which passes neither comparison.
        for t in roots {
            if t > 0.0 && t < step {
                step = t;
            }
        }
    }
    step.max(1e-6)
}

/// Minimizes the symmetric Dirichlet energy from `uvs`, which must have no flipped triangle. No step
/// flips a triangle, nor leads to a map that `rejected` refuses.
pub(super) fn minimize(
    disk: &Disk,
    frames: &[Frame],
    uvs: &mut Vec<DVec2>,
    rejected: impl Fn(&[DVec2]) -> bool,
) {
    let count = uvs.len();
    let solved: Vec<([usize; 3], Frame)> = disk
        .corners
        .iter()
        .zip(frames)
        .filter(|(_, frame)| frame.area > 0.0)
        .map(|(t, frame)| (*t, *frame))
        .collect();
    let total_area: f64 = solved.iter().map(|(_, frame)| frame.area).sum();
    if solved.is_empty() || count < 3 {
        return;
    }
    let energy_of = |uvs: &[DVec2]| -> f64 {
        solved
            .iter()
            .map(|(t, frame)| frame.area * stretch(uvs, *t, frame).1)
            .sum()
    };

    // Vertex 0 stays where it is, which takes the translation out of the system.
    let mut near = vec![BTreeSet::new(); count];
    for (t, _) in &solved {
        for (i, j) in [(0, 1), (1, 2), (2, 0)] {
            if t[i] != 0 && t[j] != 0 {
                near[t[i]].insert(t[j]);
                near[t[j]].insert(t[i]);
            }
        }
    }
    let rows = Rows::new(near);
    let slots: Vec<[[Option<usize>; 3]; 3]> = solved
        .iter()
        .map(|(t, _)| t.map(|row| t.map(|column| rows.slot(row, column))))
        .collect();

    // A slight pull towards the previous map keeps the system definite.
    let pull = 1e-7 * total_area / solved.len() as f64;
    let mut energy = energy_of(uvs);
    let mut entries = vec![DMat2::ZERO; rows.columns.len()];
    for _step in 0..SLIM_STEPS {
        let mut diagonal = vec![DMat2::from_diagonal(DVec2::splat(pull)); count];
        let mut rhs: Vec<DVec2> = uvs.iter().map(|uv| pull * *uv).collect();
        diagonal[0] = DMat2::IDENTITY;
        rhs[0] = uvs[0];
        entries.fill(DMat2::ZERO);
        for ((t, frame), slots) in solved.iter().zip(&slots) {
            let (rotation, weight) = proxy(jacobian(uvs, *t, frame));
            for i in (0..3).filter(|&i| t[i] != 0) {
                let gradient = frame.gradients[i];
                rhs[t[i]] += frame.area * (weight * (rotation * gradient));
                for j in 0..3 {
                    let block = weight * (frame.area * gradient.dot(frame.gradients[j]));
                    if i == j {
                        diagonal[t[i]] += block;
                    } else if t[j] == 0 {
                        rhs[t[i]] -= block * uvs[0];
                    } else if let Some(slot) = slots[i][j] {
                        entries[slot] += block;
                    }
                }
            }
        }
        let inverse: Vec<DMat2> = diagonal
            .iter()
            .map(|m| {
                if m.determinant().abs() <= 1e-18 {
                    DMat2::IDENTITY
                } else {
                    m.inverse()
                }
            })
            .collect();
        let mut solution = uvs.clone();
        let system = System {
            rows: &rows,
            diagonal: &diagonal,
            inverse: &inverse,
            entries: &entries,
            rhs: &rhs,
        };
        system.solve(&mut solution, 100, 1e-6);

        let delta: Vec<DVec2> = solution.iter().zip(&*uvs).map(|(s, uv)| *s - *uv).collect();
        if delta.iter().map(|d| d.length_squared()).sum::<f64>() <= 1e-16 * total_area {
            return;
        }
        let mut step = (0.85 * largest_step(uvs, &delta, &solved)).min(1.0);
        let mut gain = None;
        while step >= 1e-6 {
            let candidate: Vec<DVec2> = uvs.iter().zip(&delta).map(|(uv, d)| *uv + step * *d).collect();
            let candidate_energy = energy_of(&candidate);
            if candidate_energy < energy
                && solved.iter().all(|(t, _)| signed_area(&candidate, *t) > 1e-15)
                && !rejected(&candidate)
            {
                gain = Some((energy - candidate_energy) / energy.max(1.0));
                energy = candidate_energy;
                *uvs = candidate;
                break;
            }
            step *= 0.5;
        }
        if gain.is_none_or(|g| g < 1e-5) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A square grid over the unit square, bent by `height`.
    fn sheet(cells: usize, height: impl Fn(f64, f64) -> f64) -> Disk {
        let row = cells + 1;
        let positions = (0..row * row)
            .map(|i| {
                let (x, y) = ((i % row) as f64 / cells as f64, (i / row) as f64 / cells as f64);
                DVec3::new(x, y, height(x, y))
            })
            .collect();
        let corners: Vec<[usize; 3]> = (0..cells * cells)
            .flat_map(|i| {
                let a = i / cells * row + i % cells;
                [[a, a + 1, a + row + 1], [a, a + row + 1, a + row]]
            })
            .collect();
        let boundary = (0..cells)
            .chain((0..cells).map(|j| j * row + cells))
            .chain((1..row).rev().map(|i| cells * row + i))
            .chain((1..row).rev().map(|j| j * row))
            .collect();
        Disk {
            faces: (0..corners.len()).collect(),
            positions,
            corners,
            boundary,
        }
    }

    #[test]
    fn the_circle_map_flips_nothing() {
        let disk = sheet(8, |x, y| (6.0 * x).sin() * (5.0 * y).cos());
        let uvs = circle_map(&disk);
        assert!(disk.corners.iter().all(|t| signed_area(&uvs, *t) > 0.0));
    }

    #[test]
    fn a_rolled_sheet_unrolls() {
        // A quarter cylinder has a map without stretch.
        let mut disk = sheet(8, |_, _| 0.0);
        for p in &mut disk.positions {
            let angle = p.x * std::f64::consts::FRAC_PI_2;
            *p = DVec3::new(angle.sin(), p.y, angle.cos());
        }
        let frames = frames(&disk);
        let mut uvs = circle_map(&disk);
        let area: f64 = frames.iter().map(|f| f.area).sum();
        let mapped: f64 = disk.corners.iter().map(|t| signed_area(&uvs, *t)).sum();
        for uv in &mut uvs {
            *uv *= (area / mapped).sqrt();
        }
        minimize(&disk, &frames, &mut uvs, |_| false);
        for (t, frame) in disk.corners.iter().zip(&frames) {
            let ([major, minor], _) = stretch(&uvs, *t, frame);
            assert!(major < 1.02 && minor > 0.98, "stretch {major} to {minor}");
        }
    }
}
