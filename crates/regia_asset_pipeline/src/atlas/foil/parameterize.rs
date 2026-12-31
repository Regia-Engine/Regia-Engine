// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/parameterize.rs (choice of map, distortion splits, developable strips).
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

//! Flattening of disks: a projection where the disk is flat, an unfolded strip where it has no inner
//! vertex, a free-boundary solve otherwise. Disks that come out too distorted are cut in two.

use std::collections::{BTreeMap, BinaryHeap, VecDeque};

use regia_core::glam::{DVec2, DVec3};

use super::mesh::{Surface, edge_key};
use super::segment::{Disk, QueueItem, cut_to_disks};
use super::slim::{self, Frame, TINY_AREA, lay_flat, signed_area, stretch};
use crate::atlas::parallel_map;

/// Mapped area at or below which a triangle counts as flipped, unless its surface is smaller still.
const FLIPPED_AREA: f64 = 1e-10;
/// Symmetric Dirichlet energy that 95 % of a chart's area must stay below. 2 is an isometry.
const ENERGY_P95_LIMIT: f64 = 4.2;
/// Limit of a chart's mean symmetric Dirichlet energy.
const ENERGY_MEAN_LIMIT: f64 = 3.2;
/// Charts below this face count are not cut for distortion alone.
const MIN_SPLIT_FACES: usize = 24;
/// Longest disk without inner vertices that is tried as an unfolded strip.
const MAX_STRIP_FACES: usize = 32;

/// A disk with its map to the plane, at the scale of the surface.
#[derive(Clone, Debug)]
pub(super) struct Mapped {
    pub disk: Disk,
    /// One position per vertex of the disk.
    pub uvs: Vec<DVec2>,
    /// Area-weighted mean of the symmetric Dirichlet energy.
    pub mean: f64,
    /// 95th percentile of the energy over the faces.
    pub p95: f64,
    /// Surface area.
    pub area: f64,
    /// The map has a flipped triangle or a boundary that crosses itself.
    pub defects: bool,
    /// The map is a projection of a flat disk.
    pub planar: bool,
}

/// Flattens all disks, cutting the ones that stay too distorted. The order of the result follows
/// from the input alone, not from `threads`.
pub(super) fn flatten_disks(
    surface: &Surface,
    disks: Vec<Disk>,
    cut_costs: &[f64],
    threads: usize,
) -> Vec<Mapped> {
    let mut done = Vec::new();
    let mut batch: Vec<(Disk, usize)> = disks.into_iter().map(|disk| (disk, 0)).collect();
    while !batch.is_empty() {
        let solved = parallel_map(batch.len(), threads, |i| {
            let mapped = flatten_disk(&batch[i].0, false);
            let depth = batch[i].1;
            if wants_split(&mapped, depth)
                && let Some((a, b)) = split_faces(surface, &mapped, cut_costs)
            {
                let mut parts = cut_to_disks(surface, &a, cut_costs);
                parts.extend(cut_to_disks(surface, &b, cut_costs));
                return Err(parts);
            }
            if mapped.defects {
                Ok(flatten_disk(&batch[i].0, true))
            } else {
                Ok(mapped)
            }
        });
        let mut next = Vec::new();
        for (result, (_, depth)) in solved.into_iter().zip(&batch) {
            match result {
                Ok(mapped) => done.push(mapped),
                Err(parts) => next.extend(parts.into_iter().map(|disk| (disk, depth + 1))),
            }
        }
        batch = next;
    }
    done
}

/// Whether a chart that was cut `depth` times already should be cut again.
fn wants_split(mapped: &Mapped, depth: usize) -> bool {
    let faces = mapped.disk.faces.len();
    let max_depth = match (mapped.defects, faces >= 12) {
        (true, true) => 12,
        (true, false) => 8,
        (false, _) => 4,
    };
    let distorted =
        faces >= MIN_SPLIT_FACES && (mapped.p95 > ENERGY_P95_LIMIT || mapped.mean > ENERGY_MEAN_LIMIT);
    depth < max_depth && faces >= 4 && (mapped.defects || distorted)
}

/// Distance of every face from `start` over the shared edges of a chart, by the cost of the edges.
fn face_distances(links: &[Vec<(usize, f64)>], start: usize) -> Vec<f64> {
    let mut distance = vec![f64::INFINITY; links.len()];
    distance[start] = 0.0;
    let mut queue = BinaryHeap::from([QueueItem {
        cost: 0.0,
        node: start,
    }]);
    while let Some(QueueItem { cost, node }) = queue.pop() {
        if cost > distance[node] {
            continue;
        }
        for &(next, weight) in &links[node] {
            let through = cost + weight;
            if through < distance[next] {
                distance[next] = through;
                queue.push(QueueItem {
                    cost: through,
                    node: next,
                });
            }
        }
    }
    distance
}

/// Divides the faces of a chart between the two ends of the path across its worst face. Edges that
/// are cheap to cut are short here, so the border between the halves settles on dear ones only where
/// it must.
fn split_faces(surface: &Surface, mapped: &Mapped, cut_costs: &[f64]) -> Option<(Vec<usize>, Vec<usize>)> {
    let faces = &mapped.disk.faces;
    let total = faces.len();
    let local: BTreeMap<usize, usize> = faces.iter().enumerate().map(|(i, &f)| (f, i)).collect();
    let links: Vec<Vec<(usize, f64)>> = faces
        .iter()
        .map(|&face| {
            (0..3)
                .filter_map(|corner| {
                    let next = local.get(&surface.neighbors[face][corner]?)?;
                    let cost = cut_costs[surface.face_edges[face][corner]];
                    Some((*next, cost.max(1e-6)))
                })
                .collect()
        })
        .collect();

    let mut worst = (0, -1.0);
    for (i, (t, frame)) in mapped
        .disk
        .corners
        .iter()
        .zip(&slim::frames(&mapped.disk))
        .enumerate()
    {
        let energy = stretch(&mapped.uvs, *t, frame).1;
        if frame.area > 0.0 && energy > worst.1 {
            worst = (i, energy);
        }
    }
    let farthest = |distance: &[f64]| {
        (0..total)
            .filter(|&i| distance[i].is_finite())
            .max_by(|&a, &b| distance[a].total_cmp(&distance[b]))
    };
    let end_a = farthest(&face_distances(&links, worst.0))?;
    let from_a = face_distances(&links, end_a);
    let end_b = farthest(&from_a)?;
    if end_a == end_b {
        return None;
    }
    let from_b = face_distances(&links, end_b);
    let (mut near_a, mut near_b): (Vec<usize>, Vec<usize>) =
        (0..total).partition(|&i| from_a[i] <= from_b[i]);
    if near_a.len().min(near_b.len()) < total / 5 {
        // The ends are too close to one side: divide by face count instead.
        let mut order: Vec<usize> = (0..total).collect();
        order.sort_by(|&a, &b| from_a[a].total_cmp(&from_a[b]));
        near_b = order.split_off((total / 2).max(1));
        near_a = order;
    }
    let global = |part: Vec<usize>| -> Vec<usize> { part.into_iter().map(|i| faces[i]).collect() };
    (!near_a.is_empty() && !near_b.is_empty()).then(|| (global(near_a), global(near_b)))
}

/// Flattens one disk. A `guarded` solve also refuses every step that makes the boundary cross itself.
pub(super) fn flatten_disk(disk: &Disk, guarded: bool) -> Mapped {
    if let [t] = disk.corners[..] {
        let flat = lay_flat(t.map(|v| disk.positions[v]));
        let mut uvs = vec![DVec2::ZERO; disk.positions.len()];
        for (v, uv) in t.into_iter().zip(flat) {
            uvs[v] = uv;
        }
        return Mapped {
            disk: disk.clone(),
            uvs,
            mean: 2.0,
            p95: 2.0,
            area: 0.5 * flat[1].x * flat[2].y,
            defects: false,
            planar: true,
        };
    }
    let frames = slim::frames(disk);
    if let Some(uvs) = project(disk, &frames) {
        let mapped = measured(disk, &frames, uvs, true);
        if !mapped.defects {
            return mapped;
        }
    }
    if disk.boundary.len() == disk.positions.len()
        && disk.corners.len() <= MAX_STRIP_FACES
        && let Some(uvs) = unfold_strip(disk, &frames)
    {
        return measured(disk, &frames, uvs, false);
    }

    let mut uvs = slim::circle_map(disk);
    let sum = |uvs: &[DVec2]| -> f64 { disk.corners.iter().map(|t| signed_area(uvs, *t)).sum() };
    if sum(&uvs) < 0.0 {
        for uv in &mut uvs {
            uv.y = -uv.y;
        }
    }
    rescale(disk, &frames, &mut uvs);
    let mut solid = disk.corners.iter().zip(&frames).filter(|(_, f)| f.area > 0.0);
    if solid.all(|(t, _)| signed_area(&uvs, *t) > 0.0) {
        slim::minimize(disk, &frames, &mut uvs, |uvs| {
            guarded && boundary_crosses(uvs, &disk.boundary)
        });
    }
    measured(disk, &frames, uvs, false)
}

/// Scales a map to the area of the surface.
fn rescale(disk: &Disk, frames: &[Frame], uvs: &mut [DVec2]) {
    let area: f64 = frames.iter().map(|f| f.area).sum();
    let mapped: f64 = disk.corners.iter().map(|t| signed_area(uvs, *t).abs()).sum();
    if area > 1e-14 && mapped > 1e-14 {
        let scale = (area / mapped).sqrt();
        for uv in uvs {
            *uv *= scale;
        }
    }
}

/// Scales a finished map and measures it.
fn measured(disk: &Disk, frames: &[Frame], mut uvs: Vec<DVec2>, planar: bool) -> Mapped {
    rescale(disk, frames, &mut uvs);
    let mut energies = Vec::with_capacity(frames.len());
    let (mut area, mut sum) = (0.0, 0.0);
    let mut flipped = false;
    for (t, frame) in disk.corners.iter().zip(frames).filter(|(_, f)| f.area > 0.0) {
        let energy = stretch(&uvs, *t, frame).1.min(1e4);
        area += frame.area;
        sum += frame.area * energy;
        energies.push(energy);
        // A NaN area is no upright one.
        let upright = signed_area(&uvs, *t) > FLIPPED_AREA.min(0.01 * frame.area);
        flipped |= !upright;
    }
    energies.sort_by(f64::total_cmp);
    let rank = (energies.len().saturating_sub(1) as f64 * 0.95).round() as usize;
    Mapped {
        disk: disk.clone(),
        mean: if area > TINY_AREA { sum / area } else { 2.0 },
        p95: energies.get(rank).copied().unwrap_or(2.0),
        area,
        defects: flipped || boundary_crosses(&uvs, &disk.boundary),
        planar,
        uvs,
    }
}

/// Projects a flat disk onto its plane. `None` if a face leans more than half a degree away from it.
fn project(disk: &Disk, frames: &[Frame]) -> Option<Vec<DVec2>> {
    let normals: Vec<DVec3> = disk
        .corners
        .iter()
        .zip(frames)
        .filter(|(_, frame)| frame.area > 0.0)
        .map(|(t, _)| {
            let [a, b, c] = t.map(|v| disk.positions[v]);
            (b - a).cross(c - a)
        })
        .collect();
    let (mean, length) = super::mesh::unit(normals.iter().sum());
    if length <= TINY_AREA {
        return None;
    }
    let limit = 0.5f64.to_radians().cos();
    if normals.iter().any(|n| n.dot(mean) < limit * n.length()) {
        return None;
    }
    let size = mean.abs();
    let axis = if size.x <= size.y && size.x <= size.z {
        DVec3::X
    } else if size.y <= size.z {
        DVec3::Y
    } else {
        DVec3::Z
    };
    let tangent = mean.cross(axis).normalize();
    let bitangent = mean.cross(tangent);
    Some(
        disk.positions
            .iter()
            .map(|p| DVec2::new(p.dot(tangent), p.dot(bitangent)))
            .collect(),
    )
}

/// Unfolds a disk without inner vertices triangle by triangle, which keeps every length. `None` if
/// the unfolded strip would cover itself.
fn unfold_strip(disk: &Disk, frames: &[Frame]) -> Option<Vec<DVec2>> {
    let mut sides: BTreeMap<_, Vec<(usize, usize)>> = BTreeMap::new();
    for (face, t) in disk.corners.iter().enumerate() {
        for corner in 0..3 {
            let key = edge_key(t[corner], t[(corner + 1) % 3]);
            sides.entry(key).or_default().push((face, corner));
        }
    }
    let mut placed: Vec<Option<DVec2>> = vec![None; disk.positions.len()];
    let first = disk.corners[0];
    for (v, uv) in first.into_iter().zip(lay_flat(first.map(|v| disk.positions[v]))) {
        placed[v] = Some(uv);
    }
    let mut reached = vec![false; disk.corners.len()];
    reached[0] = true;
    let mut queue = VecDeque::from([0]);
    while let Some(face) = queue.pop_front() {
        let t = disk.corners[face];
        for corner in 0..3 {
            let (a, b) = (t[corner], t[(corner + 1) % 3]);
            for &(next, side) in &sides[&edge_key(a, b)] {
                if reached[next] {
                    continue;
                }
                reached[next] = true;
                queue.push_back(next);
                let other = disk.corners[next];
                let tip = other[(side + 2) % 3];
                if placed[tip].is_some() {
                    return None;
                }
                let (uv_a, uv_b) = (placed[a]?, placed[b]?);
                let [pa, pb, pt] = [a, b, tip].map(|v| disk.positions[v]);
                let (along, length) = super::mesh::unit(pb - pa);
                if length <= TINY_AREA {
                    return None;
                }
                let x = (pt - pa).dot(along);
                let y = (pt - pa - x * along).length();
                // The neighbor runs along the shared edge backwards and lies on its other side.
                let y = if other[side] == b { -y } else { y };
                let axis = (uv_b - uv_a).normalize_or_zero();
                placed[tip] = Some(uv_a + x * axis + y * axis.perp());
            }
        }
    }
    let uvs: Vec<DVec2> = placed.into_iter().collect::<Option<_>>()?;
    let valid = |(t, frame): (&[usize; 3], &Frame)| frame.area <= 0.0 || signed_area(&uvs, *t) > TINY_AREA;
    if !reached.iter().all(|r| *r) || !disk.corners.iter().zip(frames).all(valid) {
        return None;
    }
    let flat: Vec<[DVec2; 3]> = disk.corners.iter().map(|t| t.map(|v| uvs[v])).collect();
    let clear = flat
        .iter()
        .enumerate()
        .all(|(i, a)| flat[..i].iter().all(|b| !triangles_overlap(a, b)));
    clear.then_some(uvs)
}

/// Whether two counter-clockwise triangles share area. Touching ones do not.
fn triangles_overlap(a: &[DVec2; 3], b: &[DVec2; 3]) -> bool {
    let separates = |a: &[DVec2; 3], b: &[DVec2; 3]| {
        (0..3).any(|i| {
            let (p, q) = (a[i], a[(i + 1) % 3]);
            b.iter().all(|c| (q - p).perp_dot(*c - p) <= 0.0)
        })
    };
    !separates(a, b) && !separates(b, a)
}

/// Whether two sides of the closed polygon through `boundary` cross.
fn boundary_crosses(uvs: &[DVec2], boundary: &[usize]) -> bool {
    if boundary.len() < 4 {
        return false;
    }
    let mut sides: Vec<[usize; 2]> = boundary
        .iter()
        .zip(boundary.iter().cycle().skip(1))
        .map(|(&a, &b)| [a, b])
        .collect();
    let left = |s: &[usize; 2]| uvs[s[0]].x.min(uvs[s[1]].x);
    sides.sort_by(|a, b| left(a).total_cmp(&left(b)));
    for (i, first) in sides.iter().enumerate() {
        let [a, b] = first.map(|v| uvs[v]);
        for second in &sides[i + 1..] {
            if left(second) > a.x.max(b.x) {
                break;
            }
            if second.iter().any(|v| first.contains(v)) {
                continue;
            }
            let [c, d] = second.map(|v| uvs[v]);
            if a.y.max(b.y) < c.y.min(d.y) || c.y.max(d.y) < a.y.min(b.y) {
                continue;
            }
            let (ab, cd) = (b - a, d - c);
            let slack = 1e-9 * ab.length() * cd.length();
            if ab.length() <= TINY_AREA || cd.length() <= TINY_AREA {
                continue;
            }
            let opposite = |s: f64, t: f64| (s > slack && t < -slack) || (s < -slack && t > slack);
            if opposite(ab.perp_dot(c - a), ab.perp_dot(d - a))
                && opposite(cd.perp_dot(a - c), cd.perp_dot(b - c))
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ring plate as a disk: slit from the outer to the inner circle, which is off center.
    fn slit_plate(height: impl Fn(DVec2) -> f64, tilt: f64) -> Disk {
        const SEGMENTS: usize = 32;
        let ring = |radius: f64, center: f64| {
            (0..=SEGMENTS).map(move |i| {
                let angle = std::f64::consts::TAU * i as f64 / SEGMENTS as f64;
                DVec2::new(center, 0.0) + radius * DVec2::from_angle(angle)
            })
        };
        let inner = SEGMENTS + 1;
        let (sin, cos) = tilt.to_radians().sin_cos();
        Disk {
            faces: (0..2 * SEGMENTS).collect(),
            positions: ring(1.0, 0.0)
                .chain(ring(0.4, 0.2))
                .map(|p| {
                    let z = height(p);
                    DVec3::new(p.x, p.y * cos - z * sin, p.y * sin + z * cos)
                })
                .collect(),
            corners: (0..SEGMENTS)
                .flat_map(|s| [[s, s + 1, inner + s + 1], [s, inner + s + 1, inner + s]])
                .collect(),
            boundary: (0..inner).chain((0..inner).rev().map(|i| inner + i)).collect(),
        }
    }

    #[test]
    fn strips_can_touch_but_cannot_fold_over_a_shared_corner() {
        let triangle = |points: [[f64; 2]; 3]| points.map(DVec2::from_array);
        let base = triangle([[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]);
        for over in [
            [[0.0, 0.0], [2.0, 0.1], [0.1, 2.0]],
            [[-1.0, 0.2], [2.0, 0.2], [2.0, 0.25]],
        ] {
            assert!(triangles_overlap(&base, &triangle(over)));
        }
        for beside in [
            [[0.0, 0.0], [0.0, 1.0], [-1.0, 0.0]],
            [[0.0, 0.0], [-1.0, 0.0], [0.0, -1.0]],
        ] {
            assert!(!triangles_overlap(&base, &triangle(beside)));
        }
    }

    #[test]
    fn a_flat_chart_with_a_hole_keeps_its_shape() {
        for tilt in [0.0, 37.0, 90.0] {
            let disk = slit_plate(|_| 0.0, tilt);
            let mapped = flatten_disk(&disk, false);
            assert!(mapped.planar && !mapped.defects);
            for (t, frame) in disk.corners.iter().zip(&slim::frames(&disk)) {
                let ([major, minor], _) = stretch(&mapped.uvs, *t, frame);
                assert!(major / minor < 1.001);
            }
        }
    }

    #[test]
    fn a_bent_chart_is_not_projected() {
        let disk = slit_plate(|p| 0.1 * p.length_squared(), 0.0);
        assert!(project(&disk, &slim::frames(&disk)).is_none());
    }
}
