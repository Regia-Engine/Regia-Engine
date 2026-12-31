// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/join.rs (joining of sliver charts with a neighbor).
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

//! Joins charts of a few triangles with a neighbor where the joined chart is no worse than the two.

use super::mesh::Surface;
use super::parameterize::{Mapped, flatten_disk};
use super::segment::uncut_disk;
use super::slim::{self, TINY_AREA, signed_area, stretch};

/// Largest chart that is tried as the small side of a join.
const SMALL_FACES: usize = 4;
/// Largest share of the surface a small chart may have. Two faces of a folded sheet are few
/// triangles, but no slivers.
const SMALL_AREA_SHARE: f64 = 0.01;
/// Largest joined chart, which bounds the time of the trial solves.
const MAX_JOINED_FACES: usize = 384;
/// Neighbors tried per small chart.
const MAX_NEIGHBORS: usize = 3;

/// Joins small charts with neighbors, over the most visible border first.
pub(super) fn join_small_charts(surface: &Surface, charts: Vec<Mapped>, cut_costs: &[f64]) -> Vec<Mapped> {
    let area_limit = SMALL_AREA_SHARE * surface.areas.iter().sum::<f64>();
    let is_small = |chart: &Mapped| chart.disk.faces.len() <= SMALL_FACES && chart.area <= area_limit;
    let mut owner = vec![usize::MAX; surface.faces.len()];
    for (index, chart) in charts.iter().enumerate() {
        for &face in &chart.disk.faces {
            owner[face] = index;
        }
    }
    let mut order: Vec<usize> = (0..charts.len()).filter(|&i| is_small(&charts[i])).collect();
    order.sort_by_key(|&i| charts[i].disk.faces.len());
    let mut slots: Vec<Option<Mapped>> = charts.into_iter().map(Some).collect();
    for index in order {
        // An earlier join may have used this chart up or made it large.
        let Some(small) = slots[index].as_ref().filter(|chart| is_small(chart)) else {
            continue;
        };
        let mut borders: Vec<(usize, f64)> = small
            .disk
            .faces
            .iter()
            .flat_map(|&face| (0..3).map(move |corner| (face, corner)))
            .filter_map(|(face, corner)| {
                let target = owner[surface.neighbors[face][corner]?];
                let cost = cut_costs[surface.face_edges[face][corner]];
                (target != usize::MAX && target != index).then_some((target, cost))
            })
            .collect();
        borders.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut targets: Vec<usize> = Vec::new();
        for (target, _) in borders {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        let joined = targets.into_iter().take(MAX_NEIGHBORS).find_map(|target| {
            let joined = join(surface, small, slots[target].as_ref()?, cut_costs)?;
            Some((target, joined))
        });
        if let Some((target, joined)) = joined {
            for &face in &joined.disk.faces {
                owner[face] = target;
            }
            slots[index] = None;
            slots[target] = Some(joined);
        }
    }
    slots.into_iter().flatten().collect()
}

/// Sum of the differences between mapped and surface area over the faces of a chart.
fn area_error(surface: &Surface, chart: &Mapped) -> f64 {
    let faces = chart.disk.faces.iter().zip(&chart.disk.corners);
    faces
        .map(|(&face, corners)| (signed_area(&chart.uvs, *corners) - surface.areas[face]).abs())
        .sum()
}

/// Whether every triangle keeps its shape and area roughly. A mean over a large chart hides a
/// single badly stretched triangle.
fn shapes_hold(chart: &Mapped) -> bool {
    let frames = slim::frames(&chart.disk);
    chart.disk.corners.iter().zip(&frames).all(|(t, frame)| {
        let ([major, minor], _) = stretch(&chart.uvs, *t, frame);
        frame.area > 0.0 && major <= 2.5 * minor && (0.5..=2.0).contains(&(major * minor))
    })
}

/// The joined chart of `small` and `neighbor` if it is no worse than the two on its own.
fn join(surface: &Surface, small: &Mapped, neighbor: &Mapped, cut_costs: &[f64]) -> Option<Mapped> {
    let count = small.disk.faces.len() + neighbor.disk.faces.len();
    if count > MAX_JOINED_FACES || small.area <= TINY_AREA || neighbor.area <= TINY_AREA {
        return None;
    }
    let faces = [&neighbor.disk.faces[..], &small.disk.faces].concat();
    let joined = flatten_disk(&uncut_disk(surface, &faces, cut_costs)?, false);
    let slack = 1e-8 * joined.area;
    let energy = small.mean * small.area + neighbor.mean * neighbor.area;
    let error = area_error(surface, small) + area_error(surface, neighbor);
    let holds = !joined.defects
        && joined.mean * joined.area <= energy + slack
        && joined.p95 <= small.p95.max(neighbor.p95) + 1e-8
        && area_error(surface, &joined) <= error + slack
        && shapes_hold(&joined);
    holds.then_some(joined)
}

#[cfg(test)]
mod tests {
    use regia_core::glam::DVec3;

    use super::super::segment::cut_to_disks;
    use super::*;

    /// Two flat sheets of `n` by `n` cells that meet at `angle` degrees along one side.
    fn folded(angle: f64) -> Surface {
        let (sin, cos) = f64::to_radians(angle).sin_cos();
        let n = 10usize;
        let mut positions = Vec::new();
        for j in 0..=n {
            for i in 0..=n + 1 {
                // The last column is narrow and folded over.
                let x = i.min(n) as f64;
                let over = if i > n { 0.05 } else { 0.0 };
                positions.push(DVec3::new(x + over * cos, j as f64 * 10.0, over * sin));
            }
        }
        let row = n + 2;
        let faces: Vec<[usize; 3]> = (0..n)
            .flat_map(|j| (0..=n).map(move |i| j * row + i))
            .flat_map(|a| [[a, a + 1, a + row + 1], [a, a + row + 1, a + row]])
            .collect();
        Surface::from_faces(&positions, &faces)
    }

    fn charts(surface: &Surface, costs: &[f64]) -> Vec<Mapped> {
        // The first row's narrow cell is a chart of its own, next to the rest of the sheet.
        let (small, rest): (Vec<usize>, Vec<usize>) =
            (0..surface.faces.len()).partition(|f| [20, 21].contains(f));
        [small, rest]
            .iter()
            .flat_map(|faces| cut_to_disks(surface, faces, costs))
            .map(|disk| flatten_disk(&disk, false))
            .collect()
    }

    #[test]
    fn a_sliver_joins_a_flat_neighbor() {
        let surface = folded(0.0);
        let costs = vec![1.0; surface.edges.len()];
        let before = charts(&surface, &costs);
        assert_eq!(before.len(), 2);
        let after = join_small_charts(&surface, before, &costs);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].disk.faces.len(), surface.faces.len());
        assert!(!after[0].defects);
    }
}
