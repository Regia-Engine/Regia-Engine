// SPDX-License-Identifier: MIT
// Portions ported from stephomi/sculptgl @ 8e45dafc0f7906e5238dfffc1a2df742bd25f29d (MIT), src/mesh/multiresolution/MeshResolution.js
// https://github.com/stephomi/sculptgl
// MIT License
//
// Copyright (c) 2019 Stéphane GINIER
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

use std::collections::BTreeMap;

use glam::Vec3;

use crate::{Error, MAX_TRIANGLES, MAX_VERTICES, Mesh, mesh::edge, undo::Snapshot};

#[derive(Clone, Debug)]
pub(crate) struct Level {
    pub mesh: Mesh,
    pub masks: Vec<f32>,
    pub parents: Vec<[u32; 2]>,
    pub displacement: Vec<[f32; 3]>,
}

impl Level {
    pub fn base(mesh: Mesh) -> Self {
        Self {
            masks: vec![0.0; mesh.positions.len()],
            mesh,
            parents: Vec::new(),
            displacement: Vec::new(),
        }
    }
}

/// Interpolatory 1-to-4 subdivision keeps old vertices and inserts shared edge midpoints.
#[tracing::instrument(skip_all)]
pub(crate) fn subdivide(lower: &Level) -> Result<Level, Error> {
    if lower.mesh.triangles.len() > MAX_TRIANGLES / 4 {
        return Err(Error::Limit("subdivision triangle count".into()));
    }
    let mut edges = BTreeMap::new();
    for &[a, b, c] in &lower.mesh.triangles {
        for (u, v) in [(a, b), (b, c), (c, a)] {
            edges.entry(edge(u, v)).or_insert(0);
        }
    }
    if lower.mesh.positions.len() + edges.len() > MAX_VERTICES {
        return Err(Error::Limit("subdivision vertex count".into()));
    }
    let mut mesh = Mesh {
        positions: lower.mesh.positions.clone(),
        triangles: Vec::with_capacity(lower.mesh.triangles.len() * 4),
    };
    let mut masks = lower.masks.clone();
    let mut parents: Vec<_> = (0..mesh.positions.len() as u32).map(|v| [v, v]).collect();
    for (&(a, b), id) in &mut edges {
        *id = mesh.positions.len() as u32;
        mesh.positions
            .push(((lower.mesh.point(a) + lower.mesh.point(b)) * 0.5).to_array());
        masks.push((lower.masks[a as usize] + lower.masks[b as usize]) * 0.5);
        parents.push([a, b]);
    }
    for &[a, b, c] in &lower.mesh.triangles {
        let ab = edges[&edge(a, b)];
        let bc = edges[&edge(b, c)];
        let ca = edges[&edge(c, a)];
        mesh.triangles
            .extend([[a, ab, ca], [ab, b, bc], [ca, bc, c], [ab, bc, ca]]);
    }
    Ok(Level {
        displacement: vec![[0.0; 3]; mesh.positions.len()],
        mesh,
        masks,
        parents,
    })
}

pub(crate) fn refresh_details(levels: &mut [Level]) {
    for i in 1..levels.len() {
        let (low, high) = levels.split_at_mut(i);
        let parent = &low[i - 1];
        let child = &mut high[0];
        for (v, &[a, b]) in child.parents.iter().enumerate() {
            let base = (parent.mesh.point(a) + parent.mesh.point(b)) * 0.5;
            child.displacement[v] = (child.mesh.point(v as u32) - base).to_array();
        }
    }
}

/// Restrict shared vertices downward and prolong only the edit delta upward.
/// Untouched positions are never reconstructed, preserving bit-exact level round trips.
pub(crate) fn propagate(levels: &mut [Level], edited: usize, before: &Snapshot) -> Vec<(usize, Snapshot)> {
    let mut original = levels[edited].mesh.clone();
    let mut original_masks = levels[edited].masks.clone();
    before.restore(&mut original, &mut original_masks);
    let mut undo = Vec::new();
    let mut delta: Vec<_> = levels[edited]
        .mesh
        .positions
        .iter()
        .zip(&original.positions)
        .map(|(&a, &b)| Vec3::from_array(a) - Vec3::from_array(b))
        .collect();
    let mut mask_delta: Vec<_> = levels[edited]
        .masks
        .iter()
        .zip(&original_masks)
        .map(|(&a, &b)| a - b)
        .collect();
    for i in (0..edited).rev() {
        let (low, high) = levels.split_at_mut(i + 1);
        let parent = &mut low[i];
        let child = &high[0];
        let mut snapshot = Snapshot::new(&parent.mesh);
        for v in 0..parent.mesh.positions.len() {
            if parent.mesh.positions[v] != child.mesh.positions[v] || parent.masks[v] != child.masks[v] {
                snapshot.vertex(&parent.mesh, &parent.masks, v);
                parent.mesh.positions[v] = child.mesh.positions[v];
                parent.masks[v] = child.masks[v];
            }
        }
        undo.push((i, snapshot));
    }
    for (i, child) in levels.iter_mut().enumerate().skip(edited + 1) {
        let mut next = Vec::with_capacity(child.parents.len());
        let mut next_masks = Vec::with_capacity(child.parents.len());
        let mut snapshot = Snapshot::new(&child.mesh);
        for (v, &[a, b]) in child.parents.iter().enumerate() {
            let d = (delta[a as usize] + delta[b as usize]) * 0.5;
            let m = (mask_delta[a as usize] + mask_delta[b as usize]) * 0.5;
            if d != Vec3::ZERO || m != 0.0 {
                snapshot.vertex(&child.mesh, &child.masks, v);
                child.mesh.positions[v] = (child.mesh.point(v as u32) + d).to_array();
                child.masks[v] = (child.masks[v] + m).clamp(0.0, 1.0);
            }
            next.push(d);
            next_masks.push(m);
        }
        delta = next;
        mask_delta = next_masks;
        undo.push((i, snapshot));
    }
    undo
}
