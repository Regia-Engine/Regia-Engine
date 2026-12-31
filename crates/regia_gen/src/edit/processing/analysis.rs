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

use super::topology::{Point, Topology, add, cross, dot, key, length, mul, norm, point, prepare, sub};
use super::{
    CurvatureParams, CurvatureResult, EditMesh, GenError, GeodesicParams, GeodesicResult, VertexCurvature,
    invalid,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};

pub(super) struct Differential {
    pub weights: BTreeMap<(u32, u32), f64>,
    pub mass: Vec<f64>,
    pub angles: Vec<f64>,
}
impl Differential {
    pub fn new(m: &EditMesh) -> Self {
        let n = m.positions.len();
        let mut out = Self {
            weights: BTreeMap::new(),
            mass: vec![0.; n],
            angles: vec![0.; n],
        };
        for &t in &m.triangles {
            let p = t.map(|i| point(m, i));
            let e = [sub(p[1], p[0]), sub(p[2], p[1]), sub(p[0], p[2])];
            let double_area = norm(cross(e[0], e[1]));
            let d = std::array::from_fn::<_, 3, _>(|i| -dot(e[i], e[(i + 2) % 3]));
            let cot = d.map(|v| v / double_area);
            for i in 0..3 {
                let v = t[i] as usize;
                out.angles[v] += corner_angle(double_area, d[i]);
                out.mass[v] += if d[i] < 0. {
                    0.25 * double_area
                } else if d[(i + 1) % 3] < 0. || d[(i + 2) % 3] < 0. {
                    0.125 * double_area
                } else {
                    0.125
                        * (dot(e[i], e[i]) * cot[(i + 2) % 3]
                            + dot(e[(i + 2) % 3], e[(i + 2) % 3]) * cot[(i + 1) % 3])
                };
                *out.weights
                    .entry(key(t[(i + 1) % 3], t[(i + 2) % 3]))
                    .or_default() += 0.5 * cot[i];
            }
        }
        out
    }
    pub fn apply(&self, x: &[f64]) -> Vec<f64> {
        let mut y = vec![0.; x.len()];
        for (&(a, b), &w) in &self.weights {
            let (a, b) = (a as usize, b as usize);
            let d = w * (x[a] - x[b]);
            y[a] += d;
            y[b] -= d;
        }
        y
    }
}
// Half-angle reduction bounds the series argument by tan(pi/8), so 25 terms
// put the truncation below f64 rounding without using a platform transcendental.
fn corner_angle(mut y: f64, mut x: f64) -> f64 {
    let obtuse = x < 0.;
    x = x.abs();
    let swapped = y > x;
    if swapped {
        std::mem::swap(&mut x, &mut y);
    }
    let r = y / x;
    let z = r / (1. + (1. + r * r).sqrt());
    let z2 = z * z;
    let mut term = z;
    let mut sum = 0.;
    for i in 0..25 {
        sum += term / f64::from(2 * i + 1);
        term *= -z2;
    }
    let mut a = 2. * sum;
    if swapped {
        a = std::f64::consts::FRAC_PI_2 - a;
    }
    if obtuse { std::f64::consts::PI - a } else { a }
}

fn principal(mean: f64, gaussian: f64) -> VertexCurvature {
    let s = (mean * mean - gaussian).max(0.).sqrt();
    VertexCurvature {
        mean,
        gaussian,
        min: mean - s,
        max: mean + s,
    }
}

/// Cotangent mean curvature, angle-deficit Gaussian curvature and principal values.
///
/// Boundary values interpolate from interior one-ring neighbors. Isolated vertices and
/// boundaries with no interior neighbor return None. Errors: invalid geometry, over 32768
/// vertices, or more than 16 smoothing steps.
pub fn curvature(mesh: &EditMesh, params: &CurvatureParams) -> Result<CurvatureResult, GenError> {
    let _span = tracing::info_span!("geometry_curvature").entered();
    if params.smoothing_steps > 16 {
        return Err(invalid("smoothing_steps must be at most 16"));
    }
    let (m, ids) = prepare(mesh, true)?;
    let top = Topology::new(&m)?;
    let diff = Differential::new(&m);
    let mut lap = vec![[0.; 3]; m.positions.len()];
    for (&(a, b), &w) in &diff.weights {
        let d = mul(sub(point(&m, a), point(&m, b)), w);
        lap[a as usize] = add(lap[a as usize], d);
        lap[b as usize] = sub(lap[b as usize], d);
    }
    let mut values: Vec<Option<VertexCurvature>> = diff
        .mass
        .iter()
        .enumerate()
        .map(|(i, &mass)| {
            if mass > 0. && !top.boundary[i] {
                Some(principal(
                    0.5 * norm(lap[i]) / mass,
                    (std::f64::consts::TAU - diff.angles[i]) / mass,
                ))
            } else {
                None
            }
        })
        .collect();
    let interior = values.clone();
    for (i, v) in values.iter_mut().enumerate() {
        if top.boundary[i] {
            *v = average(top.neighbors[i].iter().filter_map(|&j| interior[j as usize]));
        }
    }
    for _ in 0..params.smoothing_steps {
        let old = values.clone();
        for (i, v) in values.iter_mut().enumerate() {
            if let (Some(a), Some(b)) = (
                old[i],
                average(top.neighbors[i].iter().filter_map(|&j| old[j as usize])),
            ) {
                *v = Some(principal(
                    0.5 * (a.mean + b.mean),
                    0.5 * (a.gaussian + b.gaussian),
                ));
            }
        }
    }
    Ok(CurvatureResult {
        values: ids.into_iter().map(|i| values[i as usize]).collect(),
    })
}
fn average(values: impl Iterator<Item = VertexCurvature>) -> Option<VertexCurvature> {
    let (mut mean, mut gauss, mut n) = (0., 0., 0u32);
    for v in values {
        mean += v.mean;
        gauss += v.gaussian;
        n += 1;
    }
    (n > 0).then(|| principal(mean / f64::from(n), gauss / f64::from(n)))
}

#[derive(Clone, Copy, Debug)]
struct Front {
    distance: f64,
    vertex: u32,
}
impl PartialEq for Front {
    fn eq(&self, rhs: &Self) -> bool {
        self.distance == rhs.distance && self.vertex == rhs.vertex
    }
}
impl Eq for Front {}
impl PartialOrd for Front {
    fn partial_cmp(&self, rhs: &Self) -> Option<Ordering> {
        Some(self.cmp(rhs))
    }
}
impl Ord for Front {
    fn cmp(&self, rhs: &Self) -> Ordering {
        rhs.distance
            .total_cmp(&self.distance)
            .then_with(|| rhs.vertex.cmp(&self.vertex))
    }
}

/// Multi-source fast marching on triangle stencils. Acute stencils solve the Eikonal
/// quadratic; obtuse or noncausal stencils use edge distance. This is an approximation
/// of intrinsic distance, converging with refinement; no virtual-edge unfolding.
///
/// Errors: invalid geometry, empty/out-of-range sources, invalid cutoff or vertex limit.
pub fn geodesic(mesh: &EditMesh, params: &GeodesicParams) -> Result<GeodesicResult, GenError> {
    let _span = tracing::info_span!("geometry_geodesic").entered();
    let (m, ids) = prepare(mesh, true)?;
    if params.sources.is_empty() || params.sources.iter().any(|&i| i as usize >= ids.len()) {
        return Err(invalid("sources must name at least one existing vertex"));
    }
    if params.max_distance.is_some_and(|v| !v.is_finite() || v < 0.) {
        return Err(invalid("max_distance must be nonnegative and finite"));
    }
    let cutoff = params.max_distance.unwrap_or(f64::MAX);
    let top = Topology::new(&m)?;
    let mut dist = vec![f64::INFINITY; m.positions.len()];
    let mut accepted = vec![false; dist.len()];
    let mut front = BinaryHeap::new();
    for &source in &params.sources {
        let v = ids[source as usize];
        dist[v as usize] = 0.;
        front.push(Front {
            distance: 0.,
            vertex: v,
        });
    }
    while let Some(Front { distance, vertex: v }) = front.pop() {
        let vi = v as usize;
        if accepted[vi] || distance != dist[vi] {
            continue;
        }
        if distance > cutoff {
            break;
        }
        accepted[vi] = true;
        for &u in &top.neighbors[vi] {
            if accepted[u as usize] {
                continue;
            }
            let mut best = dist[u as usize].min(distance + length(&m, v, u));
            for &f in &top.faces[u as usize] {
                let t = m.triangles[f];
                let others: Vec<_> = t.into_iter().filter(|&i| i != u).collect();
                let (a, b) = (others[0], others[1]);
                if accepted[a as usize] && accepted[b as usize] {
                    best = best.min(triangle_distance(
                        point(&m, a),
                        point(&m, b),
                        point(&m, u),
                        dist[a as usize],
                        dist[b as usize],
                    ));
                }
            }
            if best < dist[u as usize] {
                dist[u as usize] = best;
                front.push(Front {
                    distance: best,
                    vertex: u,
                });
            }
        }
    }
    let distances: Vec<_> = ids
        .into_iter()
        .map(|i| {
            let d = dist[i as usize];
            (accepted[i as usize] && d <= cutoff).then_some(d)
        })
        .collect();
    let reached = distances.iter().flatten().count();
    Ok(GeodesicResult { distances, reached })
}
fn triangle_distance(mut a: Point, mut b: Point, c: Point, mut ta: f64, mut tb: f64) -> f64 {
    if ta > tb {
        std::mem::swap(&mut a, &mut b);
        std::mem::swap(&mut ta, &mut tb);
    }
    let ac = sub(a, c);
    let bc = sub(b, c);
    let la = norm(bc);
    let lb = norm(ac);
    let cosine = dot(ac, bc) / (la * lb);
    let fallback = (ta + lb).min(tb + la);
    if cosine < 0. {
        return fallback;
    }
    let u = tb - ta;
    let aa = la * la + lb * lb - 2. * la * lb * cosine;
    let bb = 2. * lb * u * (la * cosine - lb);
    let cc = lb * lb * (u * u - la * la * (1. - cosine * cosine));
    let dd = bb * bb - 4. * aa * cc;
    if dd > 0. && aa > 0. {
        let t = (-bb + dd.sqrt()) / (2. * aa);
        let q = lb * (t - u) / t;
        if u < t && la * cosine < q && (cosine == 0. || q < la / cosine) {
            return fallback.min(ta + t);
        }
    }
    fallback
}
