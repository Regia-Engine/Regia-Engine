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

use super::analysis::Differential;
use super::topology::{Topology, finish, prepare};
use super::{
    EditMesh, FairingObjective, FairingParams, GenError, ProcessingResult, ProcessingStats, invalid,
};

/// Solve `L x = 0` (area) or `L M^-1 L x = 0` (curvature) with Dirichlet
/// constraints. L is the initial cotangent stiffness and M the mixed Voronoi mass.
/// Curvature locks the boundary one-ring as a tangent constraint. UVs and materials survive.
///
/// Errors: invalid input, unconstrained connected component, solver nonconvergence,
/// non-finite result or collapsed/invalid output triangles. The input is unchanged on error.
pub fn fair(mesh: &EditMesh, params: &FairingParams) -> Result<ProcessingResult, GenError> {
    let _span = tracing::info_span!("geometry_fair").entered();
    if !(1..=4096).contains(&params.max_iterations)
        || !params.tolerance.is_finite()
        || !(1e-12..=1e-2).contains(&params.tolerance)
    {
        return Err(invalid("invalid fairing solver limits"));
    }
    let (m, ids) = prepare(mesh, false)?;
    let n = m.positions.len();
    let top = Topology::new(&m)?;
    let diff = Differential::new(&m);
    let mut locked = top.protected(&m);
    if params.objective == FairingObjective::Curvature {
        for (i, &b) in top.boundary.iter().enumerate() {
            if b {
                for &j in &top.neighbors[i] {
                    locked[j as usize] = true;
                }
            }
        }
    }
    for &i in &params.locked_vertices {
        let Some(&v) = ids.get(i as usize) else {
            return Err(invalid("locked vertex index out of range"));
        };
        locked[v as usize] = true;
    }
    let mut seen = vec![false; n];
    for i in 0..n {
        if seen[i] {
            continue;
        }
        let mut todo = vec![i];
        seen[i] = true;
        let mut constrained = false;
        while let Some(v) = todo.pop() {
            constrained |= locked[v];
            for &j in &top.neighbors[v] {
                let j = j as usize;
                if !seen[j] {
                    seen[j] = true;
                    todo.push(j);
                }
            }
        }
        if top.neighbors[i].is_empty() {
            locked[i] = true;
        } else if !constrained {
            return Err(invalid(
                "fairing needs a fixed vertex in every connected component",
            ));
        }
    }
    let apply = |x: &[f64]| {
        let mut y = diff.apply(x);
        if params.objective == FairingObjective::Curvature {
            for (v, &mass) in y.iter_mut().zip(&diff.mass) {
                *v = if mass > 0. { *v / mass } else { 0. };
            }
            y = diff.apply(&y);
        }
        y
    };
    let mut out = m.clone();
    let mut stats = ProcessingStats::default();
    for axis in 0..3 {
        let fixed: Vec<_> = m
            .positions
            .iter()
            .enumerate()
            .map(|(i, p)| if locked[i] { f64::from(p[axis]) } else { 0. })
            .collect();
        let mut b = apply(&fixed);
        for (i, v) in b.iter_mut().enumerate() {
            *v = if locked[i] { 0. } else { -*v };
        }
        let mut x: Vec<_> = m
            .positions
            .iter()
            .enumerate()
            .map(|(i, p)| if locked[i] { 0. } else { f64::from(p[axis]) })
            .collect();
        let ax = apply(&x);
        let mut r: Vec<_> = b
            .iter()
            .zip(ax)
            .enumerate()
            .map(|(i, (b, a))| if locked[i] { 0. } else { b - a })
            .collect();
        let mut p = r.clone();
        let mut rr = inner(&r, &r);
        let threshold = params.tolerance * params.tolerance * inner(&b, &b).max(rr).max(1e-30);
        let mut iterations = 0;
        while rr > threshold && iterations < params.max_iterations {
            let mut ap = apply(&p);
            for (i, v) in ap.iter_mut().enumerate() {
                if locked[i] {
                    *v = 0.;
                }
            }
            let pap = inner(&p, &ap);
            if pap <= 0. || !pap.is_finite() {
                return Err(invalid("fairing solver encountered a singular system"));
            }
            let alpha = rr / pap;
            for ((x, r), (p, ap)) in x.iter_mut().zip(&mut r).zip(p.iter().zip(ap)) {
                *x += alpha * p;
                *r -= alpha * ap;
            }
            let next = inner(&r, &r);
            let beta = next / rr;
            for (p, &r) in p.iter_mut().zip(&r) {
                *p = r + beta * *p;
            }
            rr = next;
            iterations += 1;
        }
        if rr > threshold || !rr.is_finite() {
            return Err(invalid(
                "fairing solver did not converge; increase max_iterations",
            ));
        }
        stats.solver_iterations += iterations as usize;
        for (i, pos) in out.positions.iter_mut().enumerate() {
            if !locked[i] {
                pos[axis] = x[i] as f32;
            }
        }
    }
    // Keep the original indices, including duplicate UV seam vertices, for position-only edits.
    let mut original = mesh.clone();
    for (i, &v) in ids.iter().enumerate() {
        original.positions[i] = out.positions[v as usize];
    }
    let mut result = finish(out, stats, None)?;
    result.stats.vertices = original.positions.len();
    result.mesh = original;
    Ok(result)
}
fn inner(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}
