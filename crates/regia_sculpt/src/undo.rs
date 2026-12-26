// SPDX-License-Identifier: MPL-2.0
use std::collections::BTreeMap;

use crate::Mesh;

const NODE_SIZE: usize = 128;

#[derive(Clone, Debug)]
struct VertexNode {
    positions: Vec<[f32; 3]>,
    masks: Vec<f32>,
}

/// Copy-on-write storage-node snapshots. New tails are removed by restoring the old lengths.
#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    vertices: BTreeMap<usize, VertexNode>,
    faces: BTreeMap<usize, Vec<[u32; 3]>>,
    vertex_len: usize,
    face_len: usize,
}

impl Snapshot {
    pub fn new(mesh: &Mesh) -> Self {
        Self {
            vertices: BTreeMap::new(),
            faces: BTreeMap::new(),
            vertex_len: mesh.positions.len(),
            face_len: mesh.triangles.len(),
        }
    }
    pub fn vertex(&mut self, mesh: &Mesh, masks: &[f32], id: usize) {
        if id >= self.vertex_len {
            return;
        }
        let node = id / NODE_SIZE;
        self.vertices.entry(node).or_insert_with(|| {
            let start = node * NODE_SIZE;
            let end = (start + NODE_SIZE).min(self.vertex_len);
            VertexNode {
                positions: mesh.positions[start..end].to_vec(),
                masks: masks[start..end].to_vec(),
            }
        });
    }
    pub fn difference(&mut self, old: &Mesh, old_masks: &[f32], new: &Mesh, new_masks: &[f32]) {
        for i in 0..old.positions.len() {
            if new.positions.get(i) != old.positions.get(i) || new_masks.get(i) != old_masks.get(i) {
                self.vertex(old, old_masks, i);
            }
        }
        for i in 0..old.triangles.len().min(self.face_len) {
            if new.triangles.get(i) != old.triangles.get(i) {
                let node = i / NODE_SIZE;
                self.faces.entry(node).or_insert_with(|| {
                    let end = ((node + 1) * NODE_SIZE)
                        .min(self.face_len)
                        .min(old.triangles.len());
                    old.triangles[node * NODE_SIZE..end].to_vec()
                });
            }
        }
    }
    pub fn restore(&self, mesh: &mut Mesh, masks: &mut Vec<f32>) {
        mesh.positions.resize(self.vertex_len, [0.0; 3]);
        masks.resize(self.vertex_len, 0.0);
        mesh.triangles.resize(self.face_len, [0; 3]);
        for (&node, data) in &self.vertices {
            let start = node * NODE_SIZE;
            mesh.positions[start..start + data.positions.len()].copy_from_slice(&data.positions);
            masks[start..start + data.masks.len()].copy_from_slice(&data.masks);
        }
        for (&node, faces) in &self.faces {
            let start = node * NODE_SIZE;
            mesh.triangles[start..start + faces.len()].copy_from_slice(faces);
        }
    }
    pub fn bytes(&self) -> usize {
        self.vertices
            .values()
            .map(|n| n.positions.len() * 16)
            .sum::<usize>()
            + self.faces.values().map(|n| n.len() * 12).sum::<usize>()
    }
    pub fn nodes(&self) -> usize {
        self.vertices.len() + self.faces.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appended_faces_changed_later_do_not_outgrow_the_original_snapshot() {
        let original = Mesh {
            positions: vec![[0.0; 3]; 4],
            triangles: vec![[0, 1, 2]],
        };
        let mut masks = vec![0.0; 4];
        let mut snapshot = Snapshot::new(&original);
        let mut grown = original.clone();
        grown.triangles.extend([[0, 2, 3]; NODE_SIZE + 1]);
        snapshot.difference(&original, &masks, &grown, &masks);
        let mut changed = grown.clone();
        changed.triangles[1] = [1, 2, 3];
        changed.triangles[NODE_SIZE] = [1, 2, 3];
        snapshot.difference(&grown, &masks, &changed, &masks);
        snapshot.restore(&mut changed, &mut masks);
        assert_eq!(changed, original);
    }
}
