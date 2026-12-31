// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/mesh.rs (edge pairing, pinch-vertex splitting, signed dihedral angles).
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

//! The surface the foil stages work on: welded faces with paired half-edges, scaled to unit size.

use std::collections::{BTreeMap, BTreeSet};

use regia_core::glam::DVec3;

use crate::atlas::mesh::Prepared;

/// A vertex pair in ascending order, naming an undirected edge.
pub(super) type EdgeKey = (usize, usize);

/// The undirected edge between two vertices.
pub(super) fn edge_key(a: usize, b: usize) -> EdgeKey {
    if a <= b { (a, b) } else { (b, a) }
}

/// Unit vector and length of `v`; the Y axis and 0 for a vector without a direction.
pub(super) fn unit(v: DVec3) -> (DVec3, f64) {
    let length = v.length();
    if length > 1e-12 {
        (v * (1.0 / length), length)
    } else {
        (DVec3::Y, 0.0)
    }
}

/// An undirected edge of a [`Surface`].
#[derive(Clone, Debug)]
pub(super) struct Edge {
    /// End vertices, ascending.
    pub vertices: [usize; 2],
    /// Length.
    pub length: f64,
    /// Midpoint.
    pub midpoint: DVec3,
    /// Mean normal of the paired faces, or the normal of the only face.
    pub normal: DVec3,
    /// Bend across the edge in degrees, positive where the surface is convex; 0 on a boundary.
    pub dihedral_deg: f64,
    /// Whether no two faces are paired across the edge.
    pub boundary: bool,
}

/// A triangle surface in which every edge joins at most two consistently wound faces and every
/// vertex has one fan of faces.
#[derive(Clone, Debug)]
pub(super) struct Surface {
    /// Vertex positions, centred and scaled so that the farthest vertex is at distance 1. The
    /// absolute tolerances of the later stages rely on that size.
    pub positions: Vec<DVec3>,
    /// Corners of each face; face `f` is working face `f` of the [`Prepared`] mesh.
    pub faces: Vec<[usize; 3]>,
    /// Edge from corner `i` to corner `(i + 1) % 3` of each face.
    pub face_edges: Vec<[usize; 3]>,
    /// Face across each of those edges.
    pub neighbors: Vec<[Option<usize>; 3]>,
    /// Unit face normals.
    pub normals: Vec<DVec3>,
    /// Face areas.
    pub areas: Vec<f64>,
    /// Undirected edges, in order of appearance in `faces`.
    pub edges: Vec<Edge>,
}

/// Centres the corners of `faces` on their bounding box and scales the farthest one to distance 1.
fn normalized_positions(m: &Prepared, faces: &[[usize; 3]]) -> Vec<DVec3> {
    let mut positions: Vec<DVec3> = m.positions.iter().map(|p| p.as_dvec3()).collect();
    let (mut lo, mut hi) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
    for &v in faces.iter().flatten() {
        lo = lo.min(positions[v]);
        hi = hi.max(positions[v]);
    }
    let center = (lo + hi) * 0.5;
    let radius = faces
        .iter()
        .flatten()
        .map(|&v| (positions[v] - center).length())
        .fold(0.0, f64::max);
    let scale = if radius > 0.0 { 1.0 / radius } else { 1.0 };
    for p in &mut positions {
        *p = (*p - center) * scale;
    }
    positions
}

/// Faces to pair across one edge, given its half-edges as `(face, corner, ascending)`: the two
/// opposite half-edges, or with more than two the opposite pair whose normals agree best.
fn best_pair(
    incidents: &[(usize, usize, bool)],
    normals: &[DVec3],
    areas: &[f64],
) -> Option<((usize, usize), (usize, usize))> {
    // Stacked copies of one face all run the same way. Checking that first keeps the pair search
    // below from going quadratic on them.
    let first_direction = incidents.first()?.2;
    if incidents.iter().all(|i| i.2 == first_direction) {
        return None;
    }
    let mut best = None;
    let mut best_score = f64::NEG_INFINITY;
    for (k, &(face_a, corner_a, ascending_a)) in incidents.iter().enumerate() {
        for &(face_b, corner_b, ascending_b) in &incidents[k + 1..] {
            if face_a == face_b || ascending_a == ascending_b {
                continue;
            }
            let score = normals[face_a].dot(normals[face_b]) + 0.1 * (areas[face_a] * areas[face_b]).sqrt();
            if score > best_score {
                best_score = score;
                best = Some(((face_a, corner_a), (face_b, corner_b)));
            }
        }
    }
    best
}

impl Surface {
    /// Builds the surface of the working faces of `m`.
    pub fn new(m: &Prepared) -> Self {
        let welded: Vec<[usize; 3]> = m
            .faces
            .iter()
            .map(|face| face.map(|v| m.weld[v as usize] as usize))
            .collect();
        let positions = normalized_positions(m, &welded);
        Self::from_faces(&positions, &welded)
    }

    /// Builds the surface of `faces` over `source` positions, which are used as they are.
    pub fn from_faces(source: &[DVec3], welded: &[[usize; 3]]) -> Self {
        let (normals, areas): (Vec<DVec3>, Vec<f64>) = welded
            .iter()
            .map(|&[a, b, c]| {
                let (normal, doubled) = unit((source[b] - source[a]).cross(source[c] - source[a]));
                (normal, 0.5 * doubled)
            })
            .unzip();

        let mut incidents: BTreeMap<EdgeKey, Vec<(usize, usize, bool)>> = BTreeMap::new();
        for (f, face) in welded.iter().enumerate() {
            for corner in 0..3 {
                let (a, b) = (face[corner], face[(corner + 1) % 3]);
                incidents
                    .entry(edge_key(a, b))
                    .or_default()
                    .push((f, corner, a <= b));
            }
        }
        let mut paired: Vec<[Option<usize>; 3]> = vec![[None; 3]; welded.len()];
        for around in incidents.values() {
            if let Some(((face_a, corner_a), (face_b, corner_b))) = best_pair(around, &normals, &areas) {
                paired[face_a][corner_a] = Some(face_b);
                paired[face_b][corner_b] = Some(face_a);
            }
        }

        let (positions, faces) = split_pinches(source, welded, &paired);
        Self::with_edges(positions, faces, normals, areas)
    }

    fn with_edges(
        positions: Vec<DVec3>,
        faces: Vec<[usize; 3]>,
        normals: Vec<DVec3>,
        areas: Vec<f64>,
    ) -> Self {
        let mut index_of: BTreeMap<EdgeKey, usize> = BTreeMap::new();
        let mut keys: Vec<EdgeKey> = Vec::new();
        let mut incidents: Vec<Vec<(usize, usize)>> = Vec::new();
        let mut face_edges = vec![[0usize; 3]; faces.len()];
        for (f, face) in faces.iter().enumerate() {
            for corner in 0..3 {
                let key = edge_key(face[corner], face[(corner + 1) % 3]);
                let index = *index_of.entry(key).or_insert_with(|| {
                    keys.push(key);
                    incidents.push(Vec::new());
                    keys.len() - 1
                });
                incidents[index].push((f, corner));
                face_edges[f][corner] = index;
            }
        }

        let mut neighbors = vec![[None; 3]; faces.len()];
        let mut edges = Vec::with_capacity(keys.len());
        for (&(a, b), around) in keys.iter().zip(&incidents) {
            let (pa, pb) = (positions[a], positions[b]);
            let mut edge = Edge {
                vertices: [a, b],
                length: (pb - pa).length(),
                midpoint: (pa + pb) * 0.5,
                normal: normals[around[0].0],
                dihedral_deg: 0.0,
                boundary: true,
            };
            if let [(face_a, corner_a), (face_b, corner_b)] = around[..] {
                let half_edge = |f: usize, corner: usize| (faces[f][corner], faces[f][(corner + 1) % 3]);
                let (start, end) = half_edge(face_a, corner_a);
                if half_edge(face_b, corner_b) == (end, start) {
                    let (na, nb) = (normals[face_a], normals[face_b]);
                    let direction = unit(positions[end] - positions[start]).0;
                    let sine = na.cross(nb).dot(direction);
                    let cosine = na.dot(nb).clamp(-1.0, 1.0);
                    edge.normal = unit(na + nb).0;
                    edge.dihedral_deg = sine.atan2(cosine).to_degrees();
                    edge.boundary = false;
                    neighbors[face_a][corner_a] = Some(face_b);
                    neighbors[face_b][corner_b] = Some(face_a);
                }
            }
            edges.push(edge);
        }
        Self {
            positions,
            faces,
            face_edges,
            neighbors,
            normals,
            areas,
            edges,
        }
    }
}

/// Gives every fan of paired faces around a vertex its own copy of the vertex, so that two sheets
/// touching at a point or along an unpaired edge come apart.
fn split_pinches(
    source: &[DVec3],
    welded: &[[usize; 3]],
    paired: &[[Option<usize>; 3]],
) -> (Vec<DVec3>, Vec<[usize; 3]>) {
    let mut faces_of: Vec<Vec<usize>> = vec![Vec::new(); source.len()];
    for (f, face) in welded.iter().enumerate() {
        for &v in face {
            faces_of[v].push(f);
        }
    }
    let mut positions = Vec::with_capacity(source.len());
    let mut faces = welded.to_vec();
    let mut stack = Vec::new();
    for (v, around) in faces_of.iter().enumerate() {
        let mut visited: BTreeSet<usize> = BTreeSet::new();
        for &seed in around {
            if !visited.insert(seed) {
                continue;
            }
            let copy = positions.len();
            positions.push(source[v]);
            stack.push(seed);
            while let Some(f) = stack.pop() {
                for corner in 0..3 {
                    if welded[f][corner] == v {
                        faces[f][corner] = copy;
                    }
                    if let Some(next) = paired[f][corner]
                        && welded[next].contains(&v)
                        && visited.insert(next)
                    {
                        stack.push(next);
                    }
                }
            }
        }
    }
    (positions, faces)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_third_face_on_an_edge_is_cut_loose() {
        // A flat quad and a fin standing on its diagonal.
        let positions = [
            DVec3::ZERO,
            DVec3::X,
            DVec3::new(1.0, 1.0, 0.0),
            DVec3::Y,
            DVec3::Z,
        ];
        let surface = Surface::from_faces(&positions, &[[0, 1, 2], [0, 2, 3], [0, 2, 4]]);
        let paired = surface.neighbors.iter().flatten().flatten().count();
        assert_eq!(paired, 2, "{:?}", surface.neighbors);
        assert!(surface.neighbors[2].iter().all(Option::is_none));
        assert_eq!(surface.positions.len(), 7, "the fin has its own three vertices");
    }

    #[test]
    fn dihedral_is_positive_on_a_ridge() {
        let positions = [
            DVec3::ZERO,
            DVec3::X,
            DVec3::new(0.0, 1.0, -1.0),
            DVec3::new(0.0, -1.0, -1.0),
        ];
        let surface = Surface::from_faces(&positions, &[[0, 1, 2], [1, 0, 3]]);
        let bent: Vec<f64> = surface
            .edges
            .iter()
            .filter(|e| !e.boundary)
            .map(|e| e.dihedral_deg)
            .collect();
        assert_eq!(bent.len(), 1);
        assert!((bent[0] - 90.0).abs() < 1e-9, "{bent:?}");
    }
}
