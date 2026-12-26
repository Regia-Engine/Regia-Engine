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
use super::topology::{Topology, add, dot, key, length, mul, normal, point, unit};
use super::{
    EditMesh, FairingObjective, FairingParams, GenError, MAX_PROCESSING_VERTICES, ProcessingStats, fair,
    invalid,
};
use std::collections::BTreeSet;

pub(super) fn refine(
    mut m: EditMesh,
    old_faces: usize,
    old_vertices: usize,
    target: f64,
    iterations: u32,
    stats: &mut ProcessingStats,
) -> Result<EditMesh, GenError> {
    let mut frozen = BTreeSet::new();
    for t in &m.triangles[..old_faces] {
        for k in 0..3 {
            frozen.insert(key(t[k], t[(k + 1) % 3]));
        }
    }
    for _ in 0..iterations {
        for _ in 0..10 {
            let top = Topology::new(&m)?;
            let mut busy = BTreeSet::new();
            let mut changed = false;
            for (&(a, b), faces) in &top.edges {
                if frozen.contains(&key(a, b))
                    || busy.contains(&a)
                    || busy.contains(&b)
                    || length(&m, a, b) <= 1.5 * target
                {
                    continue;
                }
                if m.positions.len() >= MAX_PROCESSING_VERTICES {
                    return Err(GenError::TooLarge {
                        what: "hole refinement vertices",
                        value: m.positions.len() + 1,
                        limit: MAX_PROCESSING_VERTICES,
                    });
                }
                let id = m.positions.len() as u32;
                m.positions
                    .push(mul(add(point(&m, a), point(&m, b)), 0.5).map(|x| x as f32));
                if !m.uvs.is_empty() {
                    m.uvs.push(std::array::from_fn(|k| {
                        0.5 * (m.uvs[a as usize][k] + m.uvs[b as usize][k])
                    }));
                }
                for &(f, u, v) in faces {
                    let c = m.triangles[f]
                        .into_iter()
                        .find(|&i| i != u && i != v)
                        .ok_or_else(|| invalid("missing hole split corner"))?;
                    m.triangles[f] = [u, id, c];
                    m.triangles.push([id, v, c]);
                    m.materials.push(m.materials[f]);
                }
                busy.insert(a);
                busy.insert(b);
                stats.splits += 1;
                changed = true;
            }
            if !changed {
                break;
            }
        }
        for _ in 0..MAX_PROCESSING_VERTICES {
            let top = Topology::new(&m)?;
            let mut choice = None;
            for &(a, b) in top.edges.keys() {
                if frozen.contains(&key(a, b)) || length(&m, a, b) >= 0.7 * target {
                    continue;
                }
                let (keep, remove) = if b as usize >= old_vertices {
                    (a, b)
                } else if a as usize >= old_vertices {
                    (b, a)
                } else {
                    continue;
                };
                if collapse_legal(&m, &top, keep, remove, point(&m, keep)) {
                    choice = Some((keep, remove));
                    break;
                }
            }
            let Some((a, b)) = choice else {
                break;
            };
            let p = point(&m, a);
            let uv = m.uvs.get(a as usize).copied();
            collapse(&mut m, a, b, p);
            if let Some(uv) = uv {
                m.uvs[a as usize] = uv;
            }
            stats.collapses += 1;
        }
        flip(&mut m, &frozen, stats)?;
        relax(&mut m, old_vertices, stats)?;
    }
    compact_new(&mut m, old_vertices);
    if m.positions.len() > old_vertices {
        let result = fair(
            &m,
            &FairingParams {
                objective: FairingObjective::Curvature,
                locked_vertices: (0..old_vertices as u32).collect(),
                ..Default::default()
            },
        )?;
        stats.solver_iterations += result.stats.solver_iterations;
        m = result.mesh;
    }
    Ok(m)
}

fn flip(
    m: &mut EditMesh,
    frozen: &BTreeSet<(u32, u32)>,
    stats: &mut ProcessingStats,
) -> Result<(), GenError> {
    for _ in 0..10 {
        let top = Topology::new(m)?;
        let mut busy = BTreeSet::new();
        let mut changed = false;
        for (&edge, faces) in &top.edges {
            if frozen.contains(&edge) || faces.len() != 2 {
                continue;
            }
            let (a, b) = edge;
            let (f, u, v) = faces[0];
            let g = faces[1].0;
            let c = m.triangles[f]
                .into_iter()
                .find(|&i| i != a && i != b)
                .ok_or_else(|| invalid("missing hole flip corner"))?;
            let d = m.triangles[g]
                .into_iter()
                .find(|&i| i != a && i != b)
                .ok_or_else(|| invalid("missing hole flip corner"))?;
            let vertices = [a, b, c, d];
            if vertices.iter().any(|i| busy.contains(i)) || top.edges.contains_key(&key(c, d)) {
                continue;
            }
            let val = vertices.map(|i| {
                top.neighbors[i as usize].len() as i32 - if top.boundary[i as usize] { 4 } else { 6 }
            });
            let before: i32 = val.iter().map(|v| v * v).sum();
            let after = (val[0] - 1).pow(2) + (val[1] - 1).pow(2) + (val[2] + 1).pow(2) + (val[3] + 1).pow(2);
            let cap = [c, d].iter().any(|&i| {
                let x = unit(super::topology::sub(point(m, a), point(m, i)));
                let y = unit(super::topology::sub(point(m, b), point(m, i)));
                dot(x, y) < -0.984_807_753_012_208
            });
            if after >= before && !cap {
                continue;
            }
            let t0 = [c, d, v];
            let t1 = [d, c, u];
            let n = unit(add(normal(m, m.triangles[f]), normal(m, m.triangles[g])));
            if dot(unit(normal(m, t0)), n) < 0.2 || dot(unit(normal(m, t1)), n) < 0.2 {
                continue;
            }
            m.triangles[f] = t0;
            m.triangles[g] = t1;
            busy.extend(vertices);
            stats.flips += 1;
            changed = true;
        }
        if !changed {
            break;
        }
    }
    Ok(())
}

fn relax(m: &mut EditMesh, old_vertices: usize, stats: &mut ProcessingStats) -> Result<(), GenError> {
    let top = Topology::new(m)?;
    let n = m.positions.len();
    let apply = |x: &[f64]| {
        let mut out = vec![0.; n];
        for (i, v) in out.iter_mut().enumerate().skip(old_vertices) {
            *v = top.neighbors[i].len() as f64 * x[i]
                - top.neighbors[i]
                    .iter()
                    .filter(|&&j| j as usize >= old_vertices)
                    .map(|&j| x[j as usize])
                    .sum::<f64>();
        }
        out
    };
    for axis in 0..3 {
        let mut b = vec![0.; n];
        let mut x = vec![0.; n];
        for i in old_vertices..n {
            b[i] = top.neighbors[i]
                .iter()
                .filter(|&&j| (j as usize) < old_vertices)
                .map(|&j| f64::from(m.positions[j as usize][axis]))
                .sum();
            x[i] = f64::from(m.positions[i][axis]);
        }
        let ax = apply(&x);
        let mut r: Vec<_> = b.iter().zip(ax).map(|(b, a)| b - a).collect();
        let mut p = r.clone();
        let mut rr = inner(&r, &r);
        let tolerance = 1e-20 * inner(&b, &b).max(rr).max(1e-30);
        let mut steps = 0;
        while rr > tolerance && steps < 2048 {
            let ap = apply(&p);
            let pap = inner(&p, &ap);
            if pap <= 0. || !pap.is_finite() {
                return Err(invalid("hole relaxation system is singular"));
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
            steps += 1;
        }
        if rr > tolerance || !rr.is_finite() {
            return Err(invalid("hole relaxation did not converge"));
        }
        stats.solver_iterations += steps;
        for (i, &x) in x.iter().enumerate().skip(old_vertices) {
            m.positions[i][axis] = x as f32;
        }
    }
    Ok(())
}
fn inner(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}
fn compact_new(m: &mut EditMesh, old_vertices: usize) {
    let mut used = vec![false; m.positions.len()];
    used[..old_vertices].fill(true);
    for t in &m.triangles {
        for &v in t {
            used[v as usize] = true;
        }
    }
    let mut ids = vec![0; m.positions.len()];
    let mut positions = Vec::new();
    let mut uvs = Vec::new();
    for (i, &keep) in used.iter().enumerate() {
        if keep {
            ids[i] = positions.len() as u32;
            positions.push(m.positions[i]);
            if !m.uvs.is_empty() {
                uvs.push(m.uvs[i]);
            }
        }
    }
    for t in &mut m.triangles {
        *t = t.map(|v| ids[v as usize]);
    }
    m.positions = positions;
    m.uvs = uvs;
}
