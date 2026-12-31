// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/parameterize/area.rs (evening out of texel density inside a chart).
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

//! Evens out the texel density inside a chart by moving its inner vertices. The boundary stays, so
//! overlaps between charts and the area of a chart cannot change.

use regia_core::glam::DVec2;

use super::parameterize::Mapped;
use super::slim::{self, Frame, signed_area, stretch};

/// Largest ratio between the two stretches of a triangle that evening out may cause.
const STRETCH_RATIO: f64 = 2.5;
/// Weight of the smoothing term, which keeps triangles from gaining area by stretching one way.
const SMOOTHING: f64 = 0.125;

/// One triangle around a vertex.
struct Wedge {
    corners: [usize; 3],
    frame: Frame,
    max_ratio: f64,
    /// The other two corners in winding order, with their cotangent weights.
    left: (usize, f64),
    right: (usize, f64),
}

/// Allowed stretch ratio of a triangle: the limit, or its present one if that is larger.
fn stretch_limit(uvs: &[DVec2], corners: [usize; 3], frame: &Frame) -> f64 {
    let ([major, minor], _) = stretch(uvs, corners, frame);
    (major / minor).max(STRETCH_RATIO)
}

/// Moves one vertex so that the triangles around it come closer to their surface area. With the
/// other two corners fixed, the mapped area is linear in this one.
fn relax_vertex(uvs: &mut [DVec2], vertex: usize, fan: &[Wedge]) {
    let original = uvs[vertex];
    let mut step = DVec2::ZERO;
    let mut weight = 0.0;
    for wedge in fan {
        let (left, right) = (uvs[wedge.left.0], uvs[wedge.right.0]);
        let gradient = 0.5 * (right - left).perp();
        let area = signed_area(uvs, [vertex, wedge.left.0, wedge.right.0]);
        let error = (wedge.frame.area - area) / wedge.frame.area;
        let smooth = wedge.left.1 * (left - original) + wedge.right.1 * (right - original);
        step += error * gradient + SMOOTHING * smooth;
        weight += gradient.length_squared() / wedge.frame.area + SMOOTHING * (wedge.left.1 + wedge.right.1);
    }
    if weight <= 0.0 || !weight.is_finite() {
        return;
    }
    uvs[vertex] = original + step / weight;
    let spoiled = |wedge: &Wedge| {
        let ([major, minor], _) = stretch(uvs, wedge.corners, &wedge.frame);
        signed_area(uvs, wedge.corners) < 0.1 * wedge.frame.area || major > wedge.max_ratio * minor
    };
    if fan.iter().any(spoiled) {
        uvs[vertex] = original;
    }
}

/// Whether `candidate` covers the surface more evenly without notably more distortion.
fn improves(chart: &Mapped, candidate: &[DVec2], frames: &[Frame]) -> bool {
    let mut gain = 0.0;
    let mut energy_sum = 0.0;
    for (t, frame) in chart.disk.corners.iter().zip(frames) {
        let before = signed_area(&chart.uvs, *t);
        let after = signed_area(candidate, *t);
        if after <= 1e-10 {
            return false;
        }
        gain += (before - frame.area).abs() - (after - frame.area).abs();
        // A mean of two valid maps can still shear a triangle.
        let ([major, minor], energy) = stretch(candidate, *t, frame);
        if major / minor > stretch_limit(&chart.uvs, *t, frame) {
            return false;
        }
        energy_sum += frame.area * energy;
    }
    gain > 0.0 && energy_sum <= chart.mean * chart.area * 1.01
}

/// Evens out the density of one chart, or leaves it as it is.
pub(super) fn balance(chart: &mut Mapped) {
    let disk = &chart.disk;
    let count = chart.uvs.len();
    // Nothing to gain without inner vertices or on a map without distortion.
    if chart.defects || disk.boundary.len() == count || chart.mean < 2.0001 {
        return;
    }
    let frames = slim::frames(disk);
    if frames.iter().any(|frame| frame.area <= 0.0) {
        return;
    }
    let mut fixed = vec![false; count];
    for &v in &disk.boundary {
        fixed[v] = true;
    }
    let mut fans: Vec<Vec<Wedge>> = Vec::new();
    fans.resize_with(count, Vec::new);
    for (&corners, &frame) in disk.corners.iter().zip(&frames) {
        let max_ratio = stretch_limit(&chart.uvs, corners, &frame);
        for corner in 0..3 {
            let vertex = corners[corner];
            if fixed[vertex] {
                continue;
            }
            let (left, right) = (corners[(corner + 1) % 3], corners[(corner + 2) % 3]);
            let side = disk.positions[left] - disk.positions[right];
            let tip = disk.positions[vertex] - disk.positions[right];
            let left_weight = 0.25 * side.dot(tip) / frame.area;
            let right_weight = 0.25 * side.length_squared() / frame.area - left_weight;
            fans[vertex].push(Wedge {
                corners,
                frame,
                max_ratio,
                left: (left, left_weight),
                right: (right, right_weight),
            });
        }
    }
    let mut candidate = chart.uvs.clone();
    for _pass in 0..12 {
        for (vertex, fan) in fans.iter().enumerate() {
            relax_vertex(&mut candidate, vertex, fan);
        }
    }
    for _attempt in 0..3 {
        if improves(chart, &candidate, &frames) {
            chart.uvs = candidate;
            return;
        }
        for (uv, old) in candidate.iter_mut().zip(&chart.uvs) {
            *uv = 0.5 * (*uv + *old);
        }
    }
}

#[cfg(test)]
mod tests {
    use regia_core::glam::DVec3;

    use super::super::segment::Disk;
    use super::*;

    /// A unit square of four triangles whose middle vertex is mapped off center.
    fn square() -> Mapped {
        let corners = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0], [0.5, 0.5]].map(DVec2::from_array);
        let mut uvs = corners.to_vec();
        uvs[4] = DVec2::new(0.65, 0.4);
        let disk = Disk {
            faces: (0..4).collect(),
            positions: corners.iter().map(|p| DVec3::new(p.x, p.y, 0.0)).collect(),
            corners: vec![[0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]],
            boundary: (0..4).collect(),
        };
        let energy = |(t, frame): (&[usize; 3], &Frame)| frame.area * stretch(&uvs, *t, frame).1;
        let mean = disk.corners.iter().zip(&slim::frames(&disk)).map(energy).sum();
        Mapped {
            disk,
            uvs,
            mean,
            p95: mean,
            area: 1.0,
            defects: false,
            planar: false,
        }
    }

    #[test]
    fn density_evens_out_inside_a_fixed_outline() {
        let mut chart = square();
        let outline = chart.uvs[..4].to_vec();
        balance(&mut chart);
        assert_eq!(chart.uvs[..4], outline);
        for t in &chart.disk.corners {
            assert!((signed_area(&chart.uvs, *t) - 0.25).abs() < 1e-4);
        }
    }

    #[test]
    fn flips_and_shear_are_no_improvement() {
        let chart = square();
        let frames = slim::frames(&chart.disk);
        let mut candidate = chart.uvs.clone();
        candidate[4] = DVec2::splat(0.5);
        assert!(improves(&chart, &candidate, &frames));
        for uv in &mut candidate {
            uv.x += 2.0 * uv.y;
        }
        assert!(!improves(&chart, &candidate, &frames));
        candidate.clone_from(&chart.uvs);
        candidate[4] = DVec2::new(1.1, 0.5);
        assert!(!improves(&chart, &candidate, &frames));
    }

    #[test]
    fn a_chart_with_defects_is_left_alone() {
        let mut chart = square();
        chart.defects = true;
        let before = chart.uvs.clone();
        balance(&mut chart);
        assert_eq!(chart.uvs, before);
    }
}
