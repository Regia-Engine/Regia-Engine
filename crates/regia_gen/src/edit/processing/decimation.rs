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

use super::remesh::{collapse, collapse_legal};
use super::topology::{Point, Topology, compact, dot, finish, normal, point, prepare, unit};
use super::{DecimateParams, EditMesh, GenError, ProcessingResult, ProcessingStats, invalid};

type Quadric = [f64; 10];
fn plane(n: Point, p: Point) -> Quadric {
    let [a, b, c] = n;
    let d = -dot(n, p);
    [
        a * a,
        a * b,
        a * c,
        a * d,
        b * b,
        b * c,
        b * d,
        c * c,
        c * d,
        d * d,
    ]
}
fn plus(a: Quadric, b: Quadric) -> Quadric {
    std::array::from_fn(|i| a[i] + b[i])
}
fn error(q: Quadric, p: Point) -> f64 {
    let [x, y, z] = p;
    (q[0] * x * x
        + 2. * q[1] * x * y
        + 2. * q[2] * x * z
        + 2. * q[3] * x
        + q[4] * y * y
        + 2. * q[5] * y * z
        + 2. * q[6] * y
        + q[7] * z * z
        + 2. * q[8] * z
        + q[9])
        .max(0.)
}

/// Endpoint quadric-error decimation. Original face-plane quadrics accumulate at
/// collapsed vertices. The minimum-error legal directed edge wins; vertex ids break ties.
/// Boundaries, UV seams, material interfaces, manifoldness and face orientation constrain
/// collapses. `stats.target_reached` explicitly reports an unreachable face target.
///
/// Errors: invalid geometry, target below four, negative/non-finite error bound or vertex limit.
pub fn decimate(mesh: &EditMesh, params: &DecimateParams) -> Result<ProcessingResult, GenError> {
    let _span = tracing::info_span!("geometry_decimate").entered();
    if params.target_triangles < 4 || params.max_error.is_some_and(|v| !v.is_finite() || v < 0.) {
        return Err(invalid("invalid decimation face target or max_error"));
    }
    let (mut m, _) = prepare(mesh, false)?;
    let mut quadrics = vec![[0.; 10]; m.positions.len()];
    for &t in &m.triangles {
        let q = plane(unit(normal(&m, t)), point(&m, t[0]));
        for v in t {
            quadrics[v as usize] = plus(quadrics[v as usize], q);
        }
    }
    let mut stats = ProcessingStats::default();
    while m.triangles.len() > params.target_triangles {
        let top = Topology::new(&m)?;
        let locked = top.protected(&m);
        let mut candidates = Vec::new();
        for &(a, b) in top.edges.keys() {
            if locked[a as usize] || locked[b as usize] {
                continue;
            }
            let q = plus(quadrics[a as usize], quadrics[b as usize]);
            for (keep, remove) in [(a, b), (b, a)] {
                let e = error(q, point(&m, keep));
                if e <= params.max_error.unwrap_or(f64::MAX) {
                    candidates.push((e, keep, remove));
                }
            }
        }
        candidates.sort_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let Some((_, a, b)) = candidates
            .into_iter()
            .find(|&(_, a, b)| collapse_legal(&m, &top, a, b, point(&m, a)))
        else {
            break;
        };
        let p = point(&m, a);
        let uv = m.uvs.get(a as usize).copied();
        collapse(&mut m, a, b, p);
        if let Some(uv) = uv {
            m.uvs[a as usize] = uv;
        }
        quadrics[a as usize] = plus(quadrics[a as usize], quadrics[b as usize]);
        stats.collapses += 1;
    }
    compact(&mut m, &mut Vec::new());
    stats.target_reached = m.triangles.len() <= params.target_triangles;
    finish(m, stats, None)
}
