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

use super::topology::{
    Point, Topology, add, compact, cross, dot, finish, key, length, mul, norm, normal, point, prepare, sub,
    unit,
};
use super::{
    AdaptiveRemeshParams, CurvatureParams, EditMesh, GenError, MAX_PROCESSING_VERTICES, ProcessingResult,
    ProcessingStats, UniformRemeshParams, curvature, invalid, positive,
};
use std::collections::BTreeSet;

/// Uniform split/collapse/valence-flip/tangential-relax remeshing, using pmp's
/// [4/5, 4/3] edge hysteresis. Boundaries, UV seams and material interfaces are locked.
/// Edge statistics include these locked edges, which may remain outside the band.
/// Errors: invalid geometry, nonpositive target, iterations outside 1..=16, output vertex limit.
pub fn uniform_remesh(mesh: &EditMesh, p: &UniformRemeshParams) -> Result<ProcessingResult, GenError> {
    positive(p.edge_length, "edge_length")?;
    let (m, _) = prepare(mesh, false)?;
    let targets = vec![p.edge_length; m.positions.len()];
    remesh(m, targets, p.iterations, p.project)
}

/// Adaptive remeshing with local target `sqrt(6*e/k - 3*e*e)` for `e < 1/k`,
/// otherwise `sqrt(3)*e`, clamped to min/max. Flat regions use max length. Curvature
/// is estimated on the initial mesh; new vertices interpolate the sizing field.
/// Errors: invalid geometry, invalid lengths/error, iteration or output limits.
pub fn adaptive_remesh(mesh: &EditMesh, p: &AdaptiveRemeshParams) -> Result<ProcessingResult, GenError> {
    positive(p.min_edge_length, "min_edge_length")?;
    positive(p.max_edge_length, "max_edge_length")?;
    positive(p.approx_error, "approx_error")?;
    if p.max_edge_length < p.min_edge_length {
        return Err(invalid("max_edge_length must be at least min_edge_length"));
    }
    let (m, _) = prepare(mesh, false)?;
    let c = curvature(&m, &CurvatureParams { smoothing_steps: 2 })?;
    let targets = c
        .values
        .iter()
        .map(|v| {
            let k = v.map_or(0., |v| v.min.abs().max(v.max.abs()));
            let e = p.approx_error;
            let h = if k == 0. {
                p.max_edge_length
            } else if e < 1. / k {
                (6. * e / k - 3. * e * e).sqrt()
            } else {
                3.0_f64.sqrt() * e
            };
            h.clamp(p.min_edge_length, p.max_edge_length)
        })
        .collect();
    remesh(m, targets, p.iterations, p.project)
}

fn remesh(
    mut m: EditMesh,
    mut targets: Vec<f64>,
    iterations: u32,
    project: bool,
) -> Result<ProcessingResult, GenError> {
    let _span = tracing::info_span!("geometry_remesh").entered();
    if !(1..=16).contains(&iterations) {
        return Err(invalid("iterations must be in 1..=16"));
    }
    let reference = m.clone();
    let mut stats = ProcessingStats::default();
    for _ in 0..iterations {
        for _ in 0..10 {
            let top = Topology::new(&m)?;
            let locked = top.protected(&m);
            let mut busy = BTreeSet::new();
            let mut count = 0;
            for (&(a, b), fs) in &top.edges {
                if locked[a as usize]
                    || locked[b as usize]
                    || busy.contains(&a)
                    || busy.contains(&b)
                    || length(&m, a, b) <= 4. / 3. * targets[a as usize].min(targets[b as usize])
                {
                    continue;
                }
                if m.positions.len() >= MAX_PROCESSING_VERTICES {
                    return Err(GenError::TooLarge {
                        what: "remeshing vertices",
                        value: m.positions.len() + 1,
                        limit: MAX_PROCESSING_VERTICES,
                    });
                }
                let v = m.positions.len() as u32;
                let mut p = mul(add(point(&m, a), point(&m, b)), 0.5);
                if project {
                    p = project_point(&reference, p);
                }
                m.positions.push(p.map(|x| x as f32));
                if !m.uvs.is_empty() {
                    m.uvs.push(std::array::from_fn(|i| {
                        0.5 * (m.uvs[a as usize][i] + m.uvs[b as usize][i])
                    }));
                }
                targets.push(0.5 * (targets[a as usize] + targets[b as usize]));
                for &(f, u, w) in fs {
                    let t = m.triangles[f];
                    let c = t
                        .into_iter()
                        .find(|&i| i != u && i != w)
                        .ok_or_else(|| invalid("missing split corner"))?;
                    m.triangles[f] = [u, v, c];
                    m.triangles.push([v, w, c]);
                    m.materials.push(m.materials[f]);
                }
                busy.insert(a);
                busy.insert(b);
                count += 1;
            }
            stats.splits += count;
            if count == 0 {
                break;
            }
        }
        // Collapse one edge at a time so the link condition always sees current topology.
        for _ in 0..MAX_PROCESSING_VERTICES {
            let top = Topology::new(&m)?;
            let locked = top.protected(&m);
            let mut candidate = None;
            for &(a, b) in top.edges.keys() {
                let h = targets[a as usize].min(targets[b as usize]);
                if locked[a as usize] || locked[b as usize] || length(&m, a, b) >= 0.8 * h {
                    continue;
                }
                let p = mul(add(point(&m, a), point(&m, b)), 0.5);
                if top.neighbors[a as usize]
                    .iter()
                    .chain(&top.neighbors[b as usize])
                    .any(|&v| {
                        v != a && v != b && norm(sub(point(&m, v), p)) > 4. / 3. * h.min(targets[v as usize])
                    })
                {
                    continue;
                }
                if collapse_legal(&m, &top, a, b, p) {
                    candidate = Some((a, b, p));
                    break;
                }
            }
            let Some((a, b, p)) = candidate else {
                break;
            };
            collapse(&mut m, a, b, p);
            targets[a as usize] = 0.5 * (targets[a as usize] + targets[b as usize]);
            stats.collapses += 1;
        }
        compact(&mut m, &mut targets);
        flip(&mut m, &mut stats)?;
        for _ in 0..3 {
            relax(&mut m, &reference, project)?;
        }
    }
    finish(m, stats, Some(&targets))
}

pub(super) fn collapse_legal(m: &EditMesh, top: &Topology, a: u32, b: u32, p: Point) -> bool {
    let common: BTreeSet<_> = top.neighbors[a as usize]
        .intersection(&top.neighbors[b as usize])
        .copied()
        .collect();
    let opposite: BTreeSet<_> = top.edges[&key(a, b)]
        .iter()
        .flat_map(|&(f, _, _)| m.triangles[f].into_iter().filter(move |&v| v != a && v != b))
        .collect();
    if common != opposite {
        return false;
    }
    let mut unique = BTreeSet::new();
    for &t in &m.triangles {
        if t.contains(&a) && t.contains(&b) {
            continue;
        }
        let out = t.map(|v| if v == b { a } else { v });
        let mut sorted = out;
        sorted.sort_unstable();
        if !unique.insert(sorted) {
            return false;
        }
        if t.contains(&a) || t.contains(&b) {
            let ps = t.map(|v| if v == a || v == b { p } else { point(m, v) });
            let nn = cross(sub(ps[1], ps[0]), sub(ps[2], ps[0]));
            let old = normal(m, t);
            if norm(nn) < norm(old) * 1e-6 || dot(unit(nn), unit(old)) < 0.2 {
                return false;
            }
        }
    }
    true
}
pub(super) fn collapse(m: &mut EditMesh, a: u32, b: u32, p: Point) {
    m.positions[a as usize] = p.map(|x| x as f32);
    if !m.uvs.is_empty() {
        m.uvs[a as usize] = std::array::from_fn(|i| 0.5 * (m.uvs[a as usize][i] + m.uvs[b as usize][i]));
    }
    let mut tris = Vec::new();
    let mut mats = Vec::new();
    for (&t, &mat) in m.triangles.iter().zip(&m.materials) {
        if t.contains(&a) && t.contains(&b) {
            continue;
        }
        tris.push(t.map(|v| if v == b { a } else { v }));
        mats.push(mat);
    }
    m.triangles = tris;
    m.materials = mats;
}
fn flip(m: &mut EditMesh, stats: &mut ProcessingStats) -> Result<(), GenError> {
    let top = Topology::new(m)?;
    let locked = top.protected(m);
    let mut busy = BTreeSet::new();
    for (&(a, b), fs) in &top.edges {
        if fs.len() != 2 || locked[a as usize] || locked[b as usize] {
            continue;
        }
        let (f, u, v) = fs[0];
        let g = fs[1].0;
        let c = m.triangles[f]
            .into_iter()
            .find(|&i| i != a && i != b)
            .ok_or_else(|| invalid("missing flip corner"))?;
        let d = m.triangles[g]
            .into_iter()
            .find(|&i| i != a && i != b)
            .ok_or_else(|| invalid("missing flip corner"))?;
        let verts = [a, b, c, d];
        if verts.iter().any(|i| locked[*i as usize] || busy.contains(i)) || top.edges.contains_key(&key(c, d))
        {
            continue;
        }
        let val = verts.map(|i| top.neighbors[i as usize].len() as i32 - 6);
        let before: i32 = val.iter().map(|v| v * v).sum();
        let after = (val[0] - 1).pow(2) + (val[1] - 1).pow(2) + (val[2] + 1).pow(2) + (val[3] + 1).pow(2);
        if after >= before {
            continue;
        }
        let t0 = [c, d, v];
        let t1 = [d, c, u];
        let n = add(normal(m, m.triangles[f]), normal(m, m.triangles[g]));
        if dot(unit(normal(m, t0)), unit(n)) < 0.2 || dot(unit(normal(m, t1)), unit(n)) < 0.2 {
            continue;
        }
        m.triangles[f] = t0;
        m.triangles[g] = t1;
        busy.extend(verts);
        stats.flips += 1;
    }
    Ok(())
}
fn relax(m: &mut EditMesh, reference: &EditMesh, project: bool) -> Result<(), GenError> {
    let top = Topology::new(m)?;
    let locked = top.protected(m);
    let mut next = m.positions.clone();
    for (i, out) in next.iter_mut().enumerate() {
        if locked[i] || top.neighbors[i].is_empty() {
            continue;
        }
        let p = point(m, i as u32);
        let mut center = [0.; 3];
        let mut n = [0.; 3];
        for &v in &top.neighbors[i] {
            center = add(center, point(m, v));
        }
        center = mul(center, 1. / top.neighbors[i].len() as f64);
        for &f in &top.faces[i] {
            n = add(n, normal(m, m.triangles[f]));
        }
        n = unit(n);
        let u = sub(center, p);
        let mut q = add(p, mul(sub(u, mul(n, dot(u, n))), 0.5));
        if project {
            q = project_point(reference, q);
        }
        *out = q.map(|x| x as f32);
    }
    // Backtrack the whole Jacobi step if any face would invert.
    for _ in 0..8 {
        let mut candidate = m.clone();
        candidate.positions = next.clone();
        if m.triangles
            .iter()
            .all(|&t| dot(unit(normal(m, t)), unit(normal(&candidate, t))) > 0.2)
        {
            m.positions = next;
            return Ok(());
        }
        for (out, &old) in next.iter_mut().zip(&m.positions) {
            *out = std::array::from_fn(|k| 0.5 * (out[k] + old[k]));
        }
    }
    Ok(())
}
fn project_point(m: &EditMesh, p: Point) -> Point {
    let mut best = p;
    let mut distance = f64::INFINITY;
    for &t in &m.triangles {
        let [a, b, c] = t.map(|v| point(m, v));
        let n = cross(sub(b, a), sub(c, a));
        let nn = dot(n, n);
        let q = sub(p, mul(n, dot(sub(p, a), n) / nn));
        let s0 = dot(cross(sub(b, a), sub(q, a)), n);
        let s1 = dot(cross(sub(c, b), sub(q, b)), n);
        let s2 = dot(cross(sub(a, c), sub(q, c)), n);
        if s0 >= 0. && s1 >= 0. && s2 >= 0. {
            let d = dot(sub(q, p), sub(q, p));
            if d < distance {
                distance = d;
                best = q;
            }
        }
        for (a, b) in [(a, b), (b, c), (c, a)] {
            let ab = sub(b, a);
            let s = (dot(sub(p, a), ab) / dot(ab, ab)).clamp(0., 1.);
            let q = add(a, mul(ab, s));
            let d = dot(sub(q, p), sub(q, p));
            if d < distance {
                distance = d;
                best = q;
            }
        }
    }
    best
}
