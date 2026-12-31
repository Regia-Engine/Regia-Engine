// SPDX-License-Identifier: MIT
// Ported from pmp-library/pmp-library @ 1c0820b19bfbd6eb1e92859f5194e477e044c848 (MIT),
// https://github.com/pmp-library/pmp-library
// src/pmp/algorithms/{curvature,laplace,fairing,geodesics,hole_filling,remeshing,decimation}.cpp.
// Copyright 2011-2020 the Polygon Mesh Processing Library developers.
// Copyright 2011-2023 the Polygon Mesh Processing Library developers.
// Copyright 2020 Astrid Bunge, Philipp Herholz, Misha Kazhdan, Mario Botsch.
// MIT License
//
// Copyright (C) 2011-2026 the Polygon Mesh Processing Library developers.
// Copyright (C) 2001-2005 by Computer Graphics Group, RWTH Aachen
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of
// this software and associated documentation files (the "Software"), to deal in
// the Software without restriction, including without limitation the rights to
// use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
// FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
// COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
// IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
// CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

use super::{EditMesh, GenError, MAX_PROCESSING_VERTICES, ProcessingResult, ProcessingStats, invalid};
use std::collections::{BTreeMap, BTreeSet};

pub(super) type Point = [f64; 3];
pub(super) fn add(a: Point, b: Point) -> Point {
    std::array::from_fn(|i| a[i] + b[i])
}
pub(super) fn sub(a: Point, b: Point) -> Point {
    std::array::from_fn(|i| a[i] - b[i])
}
pub(super) fn mul(a: Point, s: f64) -> Point {
    a.map(|x| x * s)
}
pub(super) fn dot(a: Point, b: Point) -> f64 {
    (a[0] * b[0] + a[1] * b[1]) + a[2] * b[2]
}
pub(super) fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
pub(super) fn norm(a: Point) -> f64 {
    dot(a, a).sqrt()
}
pub(super) fn unit(a: Point) -> Point {
    let n = norm(a);
    if n > 0. { mul(a, 1. / n) } else { [0.; 3] }
}
pub(super) fn point(m: &EditMesh, i: u32) -> Point {
    m.positions[i as usize].map(f64::from)
}
pub(super) fn normal(m: &EditMesh, t: [u32; 3]) -> Point {
    cross(
        sub(point(m, t[1]), point(m, t[0])),
        sub(point(m, t[2]), point(m, t[0])),
    )
}
pub(super) fn key(a: u32, b: u32) -> (u32, u32) {
    (a.min(b), a.max(b))
}
pub(super) fn length(m: &EditMesh, a: u32, b: u32) -> f64 {
    norm(sub(point(m, a), point(m, b)))
}

type EdgeFaces = BTreeMap<(u32, u32), Vec<(usize, u32, u32)>>;

pub(super) struct Topology {
    pub edges: EdgeFaces,
    pub neighbors: Vec<BTreeSet<u32>>,
    pub faces: Vec<Vec<usize>>,
    pub boundary: Vec<bool>,
}
impl Topology {
    pub fn new(m: &EditMesh) -> Result<Self, GenError> {
        let n = m.positions.len();
        let mut out = Self {
            edges: BTreeMap::new(),
            neighbors: vec![BTreeSet::new(); n],
            faces: vec![Vec::new(); n],
            boundary: vec![false; n],
        };
        let mut unique = BTreeSet::new();
        for (f, &t) in m.triangles.iter().enumerate() {
            let mut sorted = t;
            sorted.sort_unstable();
            if sorted[0] == sorted[1]
                || sorted[1] == sorted[2]
                || norm(normal(m, t)) == 0.
                || !unique.insert(sorted)
            {
                return Err(invalid("degenerate or duplicate triangle"));
            }
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                out.edges.entry(key(a, b)).or_default().push((f, a, b));
                out.neighbors[a as usize].insert(b);
                out.neighbors[b as usize].insert(a);
                out.faces[a as usize].push(f);
            }
        }
        for (&(a, b), fs) in &out.edges {
            if fs.len() > 2 || (fs.len() == 2 && fs[0].1 == fs[1].1) {
                return Err(invalid("non-manifold or inconsistently oriented edge"));
            }
            if fs.len() == 1 {
                out.boundary[a as usize] = true;
                out.boundary[b as usize] = true;
            }
        }
        if m.uvs.is_empty() {
            // UV charts can meet at a corner without sharing an attribute edge. Geometric
            // fans are validated separately after positions are welded and UVs are omitted.
            for (v, faces) in out.faces.iter().enumerate() {
                let Some(&first) = faces.first() else {
                    continue;
                };
                let mut visited = BTreeSet::from([first]);
                let mut todo = vec![first];
                while let Some(f) = todo.pop() {
                    for &u in &m.triangles[f] {
                        if u as usize == v {
                            continue;
                        }
                        for &(g, _, _) in &out.edges[&key(v as u32, u)] {
                            if visited.insert(g) {
                                todo.push(g);
                            }
                        }
                    }
                }
                if visited.len() != faces.len() {
                    return Err(invalid("non-manifold vertex fan"));
                }
            }
        }
        Ok(out)
    }
    pub fn protected(&self, m: &EditMesh) -> Vec<bool> {
        let mut locked = self.boundary.clone();
        for (&(a, b), fs) in &self.edges {
            if fs.len() == 2 && m.materials[fs[0].0] != m.materials[fs[1].0] {
                locked[a as usize] = true;
                locked[b as usize] = true;
            }
        }
        locked
    }
}

// Equal attributes can share topology. Analysis omits UVs to see through texture seams.
pub(super) fn prepare(m: &EditMesh, analysis: bool) -> Result<(EditMesh, Vec<u32>), GenError> {
    m.validate()?;
    if !analysis {
        // Texture charts must not hide geometric non-manifold edges or vertex fans.
        prepare(m, true)?;
    }
    if m.positions.len() > MAX_PROCESSING_VERTICES {
        return Err(GenError::TooLarge {
            what: "processing vertices",
            value: m.positions.len(),
            limit: MAX_PROCESSING_VERTICES,
        });
    }
    let mut out = EditMesh::default();
    let mut map = BTreeMap::new();
    let mut ids = Vec::new();
    for (i, p) in m.positions.iter().enumerate() {
        let pkey = p.map(|v| if v == 0. { 0 } else { v.to_bits() });
        let uv = if analysis || m.uvs.is_empty() {
            None
        } else {
            Some(m.uvs[i])
        };
        let uvkey = uv.map(|p| p.map(|v| if v == 0. { 0 } else { v.to_bits() }));
        let id = *map.entry((pkey, uvkey)).or_insert_with(|| {
            let id = out.positions.len() as u32;
            out.positions.push(*p);
            if let Some(uv) = uv {
                out.uvs.push(uv);
            }
            id
        });
        ids.push(id);
    }
    out.triangles = m.triangles.iter().map(|t| t.map(|i| ids[i as usize])).collect();
    out.materials = m.materials.clone();
    Topology::new(&out)?;
    Ok((out, ids))
}

pub(super) fn finish(
    mesh: EditMesh,
    mut stats: ProcessingStats,
    targets: Option<&[f64]>,
) -> Result<ProcessingResult, GenError> {
    mesh.validate()?;
    prepare(&mesh, true)?;
    let top = Topology::new(&mesh)?;
    stats.vertices = mesh.positions.len();
    stats.triangles = mesh.triangles.len();
    stats.edges = top.edges.len();
    let mut sum = 0.;
    let mut min = f64::INFINITY;
    let mut max: f64 = 0.;
    for &(a, b) in top.edges.keys() {
        let l = length(&mesh, a, b);
        sum += l;
        min = min.min(l);
        max = max.max(l);
        if let Some(t) = targets {
            let h = t[a as usize].min(t[b as usize]);
            if l >= 0.8 * h && l <= 4. / 3. * h {
                stats.edges_in_band += 1;
            }
        }
    }
    if stats.edges > 0 {
        stats.mean_edge_length = sum / stats.edges as f64;
        stats.min_edge_length = min;
        stats.max_edge_length = max;
    }
    Ok(ProcessingResult { mesh, stats })
}

pub(super) fn compact(m: &mut EditMesh, targets: &mut Vec<f64>) {
    let mut used = vec![false; m.positions.len()];
    for t in &m.triangles {
        for &i in t {
            used[i as usize] = true;
        }
    }
    let mut ids = vec![0; m.positions.len()];
    let mut positions = Vec::new();
    let mut uvs = Vec::new();
    let mut ts = Vec::new();
    for (i, &keep) in used.iter().enumerate() {
        if keep {
            ids[i] = positions.len() as u32;
            positions.push(m.positions[i]);
            if !m.uvs.is_empty() {
                uvs.push(m.uvs[i]);
            }
            if !targets.is_empty() {
                ts.push(targets[i]);
            }
        }
    }
    for t in &mut m.triangles {
        *t = t.map(|v| ids[v as usize]);
    }
    m.positions = positions;
    m.uvs = uvs;
    *targets = ts;
}
