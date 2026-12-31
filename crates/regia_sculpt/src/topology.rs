// SPDX-License-Identifier: MIT
// Portions ported from Synphonyte/mesh-graph @ c031ade789b8658b9778b2281100b52f868b58bd (MIT), src/ops/{subdivide,collapse}.rs
// https://github.com/Synphonyte/mesh-graph
// MIT License
//
// Copyright (c) 2025 Synphonyte
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use std::collections::{BTreeMap, BTreeSet};

use glam::Vec3;

use crate::{Error, MAX_TRIANGLES, MAX_VERTICES, Mesh, mesh::edge};

/// Hard operation limit for one adaptive-topology stamp.
const MAX_OPERATIONS: usize = 50_000;

#[derive(Default)]
pub(crate) struct TopologyReport {
    pub split: usize,
    pub collapsed: usize,
    pub unresolved: usize,
}

struct Working {
    positions: Vec<[f32; 3]>,
    masks: Vec<f32>,
    faces: Vec<Option<[u32; 3]>>,
    incident: Vec<BTreeSet<usize>>,
}

impl Working {
    fn new(mesh: &Mesh, masks: &[f32]) -> Self {
        let mut incident = vec![BTreeSet::new(); mesh.positions.len()];
        for (f, t) in mesh.triangles.iter().enumerate() {
            for &v in t {
                incident[v as usize].insert(f);
            }
        }
        Self {
            positions: mesh.positions.clone(),
            masks: masks.to_vec(),
            faces: mesh.triangles.iter().copied().map(Some).collect(),
            incident,
        }
    }
    fn point(&self, v: u32) -> Vec3 {
        Vec3::from_array(self.positions[v as usize])
    }
    fn replace(&mut self, id: usize, face: Option<[u32; 3]>) {
        if let Some(old) = self.faces[id] {
            for v in old {
                self.incident[v as usize].remove(&id);
            }
        }
        self.faces[id] = face;
        if let Some(new) = face {
            for v in new {
                self.incident[v as usize].insert(id);
            }
        }
    }
    fn add(&mut self, face: [u32; 3]) {
        let id = self.faces.len();
        self.faces.push(Some(face));
        for v in face {
            self.incident[v as usize].insert(id);
        }
    }
    fn edge_faces(&self, a: u32, b: u32) -> Vec<usize> {
        self.incident[a as usize]
            .intersection(&self.incident[b as usize])
            .copied()
            .collect()
    }
    fn neighbors(&self, a: u32) -> BTreeSet<u32> {
        self.incident[a as usize]
            .iter()
            .filter_map(|&f| self.faces[f])
            .flatten()
            .filter(|&v| v != a)
            .collect()
    }
    fn boundary(&self, a: u32) -> bool {
        self.neighbors(a)
            .iter()
            .any(|&b| self.edge_faces(a, b).len() == 1)
    }
    fn split(&mut self, a: u32, b: u32) -> Result<Option<u32>, Error> {
        let faces = self.edge_faces(a, b);
        if faces.is_empty() || faces.len() > 2 {
            return Ok(None);
        }
        if self.positions.len() >= MAX_VERTICES || self.faces.len() + faces.len() > MAX_TRIANGLES {
            return Err(Error::Limit("adaptive topology mesh size".into()));
        }
        let id = self.positions.len() as u32;
        self.positions
            .push(((self.point(a) + self.point(b)) * 0.5).to_array());
        self.masks
            .push((self.masks[a as usize] + self.masks[b as usize]) * 0.5);
        self.incident.push(BTreeSet::new());
        for f in faces {
            if let Some(t) = self.faces[f] {
                for i in 0..3 {
                    let (u, v, opposite) = (t[i], t[(i + 1) % 3], t[(i + 2) % 3]);
                    if edge(u, v) == edge(a, b) {
                        self.replace(f, Some([u, id, opposite]));
                        self.add([id, v, opposite]);
                        break;
                    }
                }
            }
        }
        Ok(Some(id))
    }
    fn collapse(&mut self, a: u32, b: u32, max2: f32) -> bool {
        let faces = self.edge_faces(a, b);
        if faces.is_empty() || faces.len() > 2 {
            return false;
        }
        let aring = self.neighbors(a);
        let bring = self.neighbors(b);
        let opposite: BTreeSet<_> = faces
            .iter()
            .filter_map(|&f| self.faces[f])
            .flatten()
            .filter(|&v| v != a && v != b)
            .collect();
        if aring.intersection(&bring).any(|v| !opposite.contains(v)) {
            return false;
        }
        if faces.len() == 2 && self.boundary(a) && self.boundary(b) {
            return false;
        }
        let center = (self.point(a) + self.point(b)) * 0.5;
        if aring
            .union(&bring)
            .any(|&v| v != a && v != b && center.distance_squared(self.point(v)) > max2)
        {
            return false;
        }
        let affected: Vec<_> = self.incident[a as usize]
            .union(&self.incident[b as usize])
            .copied()
            .collect();
        let mut replacements = Vec::new();
        for &f in &affected {
            if faces.contains(&f) {
                replacements.push((f, None));
                continue;
            }
            if let Some(t) = self.faces[f] {
                let old = t.map(|v| self.point(v));
                let new = t.map(|v| if v == a || v == b { center } else { self.point(v) });
                let old_n = (old[1] - old[0]).cross(old[2] - old[0]);
                let new_n = (new[1] - new[0]).cross(new[2] - new[0]);
                if new_n.length_squared() <= 1e-24 || old_n.dot(new_n) <= 0.0 {
                    return false;
                }
                replacements.push((f, Some(t.map(|v| if v == b { a } else { v }))));
            }
        }
        // A tetrahedron edge satisfies the vertex-link test but would leave duplicate faces.
        let mut unique = BTreeSet::new();
        for (_, t) in &replacements {
            if let Some(mut key) = *t {
                key.sort_unstable();
                if !unique.insert(key) {
                    return false;
                }
            }
        }
        self.positions[a as usize] = center.to_array();
        self.masks[a as usize] = (self.masks[a as usize] + self.masks[b as usize]) * 0.5;
        for (f, t) in replacements {
            self.replace(f, t);
        }
        true
    }
    fn finish(self) -> (Mesh, Vec<f32>) {
        let mut mapping = vec![u32::MAX; self.positions.len()];
        let mut positions = Vec::new();
        let mut masks = Vec::new();
        for (i, faces) in self.incident.iter().enumerate() {
            if !faces.is_empty() {
                mapping[i] = positions.len() as u32;
                positions.push(self.positions[i]);
                masks.push(self.masks[i]);
            }
        }
        let triangles = self
            .faces
            .into_iter()
            .flatten()
            .map(|t| t.map(|v| mapping[v as usize]))
            .collect();
        (Mesh { positions, triangles }, masks)
    }
}

fn in_region(a: Vec3, b: Vec3, center: Vec3, radius2: f32) -> bool {
    let d = b - a;
    let t = if d.length_squared() > 0.0 {
        ((center - a).dot(d) / d.length_squared()).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (a + d * t).distance_squared(center) <= radius2
}

/// Split longest edges and collapse shortest safe edges in deterministic index order.
#[tracing::instrument(skip_all)]
pub(crate) fn adapt(
    mesh: &Mesh,
    masks: &[f32],
    center: Vec3,
    radius: f32,
    detail: f32,
) -> Result<(Mesh, Vec<f32>, TopologyReport), Error> {
    if !detail.is_finite() || !(1e-5..=1e5).contains(&detail) {
        return Err(Error::InvalidInput("resolved detail size".into()));
    }
    let max2 = detail * detail;
    let min2 = max2 * 0.09;
    let r2 = radius * radius;
    let mut work = Working::new(mesh, masks);
    let mut report = TopologyReport::default();
    for _ in 0..16 {
        let mut edges = BTreeMap::new();
        for t in work.faces.iter().flatten() {
            for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                if in_region(work.point(a), work.point(b), center, r2) {
                    edges.insert(edge(a, b), work.point(a).distance_squared(work.point(b)));
                }
            }
        }
        let mut changed = false;
        let mut long: Vec<_> = edges
            .iter()
            .filter(|&(_, &d)| d > max2)
            .map(|(&e, &d)| (d, e))
            .collect();
        long.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, (a, b)) in long {
            if report.split + report.collapsed >= MAX_OPERATIONS {
                return Err(Error::Limit("adaptive topology operation budget".into()));
            }
            if work.point(a).distance_squared(work.point(b)) > max2 && work.split(a, b)?.is_some() {
                report.split += 1;
                changed = true;
            }
        }
        let mut short: Vec<_> = edges
            .into_iter()
            .filter(|&(_, d)| d < min2)
            .map(|(e, d)| (d, e))
            .collect();
        short.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        for (_, (a, b)) in short {
            if report.split + report.collapsed >= MAX_OPERATIONS {
                return Err(Error::Limit("adaptive topology operation budget".into()));
            }
            if work.point(a).distance_squared(work.point(b)) < min2 && work.collapse(a, b, max2) {
                report.collapsed += 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let (mesh, masks) = work.finish();
    let mut unresolved = BTreeSet::new();
    for t in &mesh.triangles {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            let d = mesh.point(a).distance_squared(mesh.point(b));
            if (d < min2 || d > max2) && in_region(mesh.point(a), mesh.point(b), center, r2) {
                unresolved.insert(edge(a, b));
            }
        }
    }
    report.unresolved = unresolved.len();
    mesh.validate()?;
    Ok((mesh, masks, report))
}
