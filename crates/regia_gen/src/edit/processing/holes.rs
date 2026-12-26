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

use super::topology::{Topology, dot, finish, key, normal, prepare, unit};
use super::{EditMesh, GenError, HoleFillParams, MAX_HOLE_EDGES, ProcessingResult, ProcessingStats, invalid};
use std::collections::{BTreeMap, BTreeSet};

/// Fill each boundary loop within `max_edges` using Liepa's dynamic program: minimize
/// maximum normal disagreement, then sum of squared double triangle areas. Existing
/// chords are forbidden. No centroid fan or extrapolated boundary vertices are introduced.
/// By default the new patch is refined and curvature-faired with all existing geometry fixed.
///
/// Errors: invalid geometry, branching boundary, impossible triangulation, invalid parameters
/// or output limit. Attribute seams are recognized geometrically and are never filled.
pub fn fill_holes(mesh: &EditMesh, params: &HoleFillParams) -> Result<ProcessingResult, GenError> {
    let _span = tracing::info_span!("geometry_fill_holes").entered();
    if !(3..=MAX_HOLE_EDGES).contains(&params.max_edges) {
        return Err(invalid("max_edges must be in 3..=256"));
    }
    if params.material > 255 {
        return Err(invalid("material must be in 0..=255"));
    }
    if !(1..=10).contains(&params.refinement_iterations) {
        return Err(invalid("refinement_iterations must be in 1..=10"));
    }
    // Use welded geometry to distinguish holes from UV boundaries, while appending triangles
    // with the original boundary indices so existing texture coordinates remain untouched.
    let (geometry, ids) = prepare(mesh, true)?;
    let top = Topology::new(&geometry)?;
    let mut original_edges = BTreeMap::new();
    for (f, t) in mesh.triangles.iter().enumerate() {
        for k in 0..3 {
            original_edges.insert(
                (f, ids[t[k] as usize], ids[t[(k + 1) % 3] as usize]),
                (t[k], t[(k + 1) % 3]),
            );
        }
    }
    let mut next = BTreeMap::new();
    for fs in top.edges.values() {
        if fs.len() == 1 {
            let (f, a, b) = fs[0];
            if next.insert(b, (a, f)).is_some() {
                return Err(invalid("branching hole boundary"));
            }
        }
    }
    let mut visited = BTreeSet::new();
    let mut loops = Vec::new();
    for &start in next.keys() {
        if visited.contains(&start) {
            continue;
        }
        let mut vertices = Vec::new();
        let mut faces = Vec::new();
        let mut v = start;
        loop {
            if !visited.insert(v) {
                if v != start {
                    return Err(invalid("boundary does not close"));
                }
                break;
            }
            vertices.push(v);
            let Some(&(to, f)) = next.get(&v) else {
                return Err(invalid("open boundary chain"));
            };
            faces.push(f);
            v = to;
        }
        if vertices.len() <= params.max_edges {
            loops.push((vertices, faces));
        }
    }
    let (mut out, attribute_ids) = prepare(mesh, false)?;
    let mut stats = ProcessingStats::default();
    for (vertices, faces) in loops {
        let n = vertices.len();
        if n < 3 {
            return Err(invalid("hole has fewer than three edges"));
        }
        let mut weights = vec![vec![(f64::INFINITY, f64::INFINITY); n]; n];
        let mut splits = vec![vec![None; n]; n];
        for (i, row) in weights.iter_mut().enumerate().take(n - 1) {
            row[i + 1] = (0., 0.);
        }
        for span in 2..n {
            for i in 0..n - span {
                let j = i + span;
                for k in i + 1..j {
                    let tri = [vertices[i], vertices[k], vertices[j]];
                    let raw = normal(&geometry, tri);
                    let nn = unit(raw);
                    let area = dot(raw, raw);
                    if area == 0. {
                        continue;
                    }
                    let chord = |a: usize, b: usize| {
                        b != a + 1
                            && !(a == 0 && b == n - 1)
                            && top.edges.contains_key(&key(vertices[a], vertices[b]))
                    };
                    if chord(i, k) || chord(k, j) || chord(i, j) {
                        continue;
                    }
                    let neighbor = |a: usize, b: usize| {
                        if b == a + 1 {
                            Some(unit(normal(&geometry, geometry.triangles[faces[a]])))
                        } else {
                            splits[a][b].map(|s: usize| {
                                unit(normal(&geometry, [vertices[a], vertices[s], vertices[b]]))
                            })
                        }
                    };
                    let (Some(n0), Some(n1)) = (neighbor(i, k), neighbor(k, j)) else {
                        continue;
                    };
                    let mut angle = (1. - dot(nn, n0)).max(1. - dot(nn, n1));
                    if i == 0 && j == n - 1 {
                        angle = angle
                            .max(1. - dot(nn, unit(normal(&geometry, geometry.triangles[faces[n - 1]]))));
                    }
                    let cost = (
                        angle.max(weights[i][k].0).max(weights[k][j].0),
                        area + weights[i][k].1 + weights[k][j].1,
                    );
                    if cost < weights[i][j] {
                        weights[i][j] = cost;
                        splits[i][j] = Some(k);
                    }
                }
            }
        }
        if splits[0][n - 1].is_none() {
            return Err(invalid("no valid Liepa triangulation for hole"));
        }
        let originals: Vec<u32> = vertices
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let to = vertices[(i + 1) % n];
                attribute_ids[original_edges[&(faces[i], to, v)].1 as usize]
            })
            .collect();
        let old_faces = out.triangles.len();
        let old_vertices = out.positions.len();
        let target = vertices
            .iter()
            .enumerate()
            .map(|(i, &a)| super::topology::length(&geometry, a, vertices[(i + 1) % n]))
            .sum::<f64>()
            / n as f64;
        let mut todo = vec![(0, n - 1)];
        while let Some((i, j)) = todo.pop() {
            if j - i < 2 {
                continue;
            }
            let Some(k) = splits[i][j] else {
                return Err(invalid("incomplete hole triangulation"));
            };
            out.triangles.push([originals[i], originals[k], originals[j]]);
            out.materials.push(params.material);
            todo.push((k, j));
            todo.push((i, k));
        }
        stats.holes_filled += 1;
        if params.refine {
            out = super::hole_refine::refine(
                out,
                old_faces,
                old_vertices,
                target,
                params.refinement_iterations,
                &mut stats,
            )?;
        }
    }
    // Verify welded topology as well as the attribute topology.
    prepare(&out, true)?;
    finish(out, stats, None)
}
