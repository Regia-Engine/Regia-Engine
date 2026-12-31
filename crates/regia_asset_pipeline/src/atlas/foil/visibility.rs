// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/visibility.rs (edge visibility sampling and the cut cost of an edge).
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

//! Cost of cutting each edge: cheap on creases and where few directions see the edge, so that
//! seams go where they show least.

use regia_core::glam::DVec3;

use super::bvh::TriangleBvh;
use super::mesh::{Edge, Surface, unit};
use crate::atlas::parallel_map;

/// Visibility rays per edge.
const RAYS_PER_EDGE: usize = 24;
/// Edges handed to a worker at a time; one edge is too little work for a hand-over.
const EDGES_PER_JOB: usize = 256;

/// Cosine-weighted directions over the +Z hemisphere on a golden-angle spiral.
fn hemisphere(count: usize) -> Vec<DVec3> {
    let golden_angle = std::f64::consts::PI * (3.0 - 5.0f64.sqrt());
    (0..count)
        .map(|i| {
            let offset = i as f64 + 0.5;
            let fraction = offset / count as f64;
            let phi = offset * golden_angle;
            let radius = fraction.sqrt();
            DVec3::new(radius * phi.cos(), radius * phi.sin(), (1.0 - fraction).sqrt())
        })
        .collect()
}

/// Share of `directions` around the edge normal that leave the surface unhindered.
fn visibility(edge: &Edge, bvh: &TriangleBvh, directions: &[DVec3]) -> f64 {
    let normal = unit(edge.normal).0;
    let reference = if normal.x.abs() < 0.8 { DVec3::X } else { DVec3::Y };
    let tangent = unit(normal.cross(reference)).0;
    let bitangent = normal.cross(tangent);
    let origin = (edge.midpoint + normal * 1e-4).as_vec3();
    let open = directions
        .iter()
        .filter(|d| {
            let world = tangent * d.x + bitangent * d.y + normal * d.z;
            // The surface fits a sphere of radius 1, so 4 reaches past all of it.
            !bvh.hits_any(origin, world.as_vec3(), 1e-4, 4.0)
        })
        .count();
    open as f64 / directions.len() as f64
}

/// Cost of cutting `edge`, seen by `visibility` (0 to 1) of the directions around it.
fn cut_cost(edge: &Edge, visibility: f64) -> f64 {
    let bend = edge.dihedral_deg.abs();
    let crease = if edge.boundary {
        0.05
    } else if bend >= 32.0 {
        0.14
    } else if edge.dihedral_deg <= -12.0 {
        0.24
    } else if bend >= 18.0 {
        0.48
    } else {
        1.20
    };
    edge.length.max(1e-6) * (0.30 + 0.70 * visibility) * crease
}

/// Cut cost of every edge of `surface`.
pub(super) fn cut_costs(surface: &Surface, threads: usize) -> Vec<f64> {
    let _span = tracing::debug_span!("atlas.foil.visibility", edges = surface.edges.len()).entered();
    let bvh = TriangleBvh::new(&surface.positions, &surface.faces);
    let directions = hemisphere(RAYS_PER_EDGE);
    let jobs: Vec<&[Edge]> = surface.edges.chunks(EDGES_PER_JOB).collect();
    parallel_map(jobs.len(), threads, |job| {
        jobs[job]
            .iter()
            .map(|edge| cut_cost(edge, visibility(edge, &bvh, &directions)))
            .collect::<Vec<f64>>()
    })
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_covered_edge_is_cheaper_to_cut() {
        // Two parallel quads, the upper one wide: rays from the lower diagonal mostly hit it.
        let quad = |half: f64, z: f64| {
            [[-half, -half], [half, -half], [half, half], [-half, half]].map(|[x, y]| DVec3::new(x, y, z))
        };
        let open: Vec<DVec3> = quad(0.2, 0.0).to_vec();
        let covered: Vec<DVec3> = quad(0.2, 0.0).into_iter().chain(quad(0.9, 0.1)).collect();
        let diagonal_cost = |positions: &[DVec3], faces: &[[usize; 3]]| {
            let surface = Surface::from_faces(positions, faces);
            let costs = cut_costs(&surface, 1);
            let index = surface.face_edges[0][2];
            assert!(!surface.edges[index].boundary);
            costs[index]
        };
        let bare = diagonal_cost(&open, &[[0, 1, 2], [0, 2, 3]]);
        let hidden = diagonal_cost(&covered, &[[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]]);
        assert!(hidden < 0.6 * bare, "hidden {hidden}, bare {bare}");
    }
}
