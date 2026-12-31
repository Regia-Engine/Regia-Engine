// SPDX-License-Identifier: MPL-2.0
//! Service 6: transform propagation, parents before children.
//!
//! Each unit is one root with a small hierarchy under it (hull, turret, barrel, attachments),
//! stored in topological order so a node's parent always comes earlier. Roots are independent,
//! so the batch item is one root subtree: within it, globals are composed in node order; across
//! subtrees there is no shared write. The digest folds every global translation in node order.

use glam::{Affine3A, Quat, Vec3, Vec3A};

use crate::{Digest, Exec, Kernel, Rng, Shape, ordered_map};

/// One root and its descendants.
#[derive(Debug, Clone)]
struct Subtree {
    /// Parent of each node within the subtree; `parent[0]` is unused (the root).
    parent: Vec<u16>,
    /// Local transforms.
    local: Vec<Affine3A>,
    /// Spin per tick of each node about its local up axis (turrets and rotors).
    spin: Vec<f32>,
    /// Composed global transforms.
    global: Vec<Affine3A>,
}

/// The transforms workload.
pub struct Transforms {
    subtrees: Vec<Subtree>,
    nodes: usize,
    rng: Rng,
}

impl Transforms {
    /// `shape.units` roots sharing `shape.transform_nodes` nodes, two to four levels deep.
    pub fn new(shape: &Shape, seed: u64) -> Self {
        let mut rng = Rng::new(seed ^ 0x06);
        let roots = shape.units.min(shape.transform_nodes).max(1);
        let extra = shape.transform_nodes.saturating_sub(roots);
        let subtrees: Vec<Subtree> = (0..roots)
            .map(|r| {
                let count = 1 + extra / roots + usize::from(r < extra % roots);
                let mut parent = vec![0u16];
                let mut depth = vec![0u8];
                for n in 1..count {
                    // Attach to an earlier node no deeper than level 2, so depth stays at most 3.
                    let mut p = rng.below(n);
                    while depth[p] > 2 {
                        p = rng.below(n);
                    }
                    parent.push(p as u16);
                    depth.push(depth[p] + 1);
                }
                let local = (0..count)
                    .map(|n| {
                        let t = if n == 0 {
                            Vec3::new(rng.range(-800.0, 800.0), 0.0, rng.range(-800.0, 800.0))
                        } else {
                            Vec3::new(rng.range(-2.0, 2.0), rng.range(0.0, 2.0), rng.range(-2.0, 2.0))
                        };
                        Affine3A::from_rotation_translation(
                            Quat::from_rotation_y(rng.range(0.0, std::f32::consts::TAU)),
                            t,
                        )
                    })
                    .collect();
                let spin = (0..count)
                    .map(|_| {
                        if rng.below(4) == 0 {
                            rng.range(-0.05, 0.05)
                        } else {
                            0.0
                        }
                    })
                    .collect();
                Subtree {
                    parent,
                    local,
                    spin,
                    global: vec![Affine3A::IDENTITY; count],
                }
            })
            .collect();
        Transforms {
            nodes: subtrees.iter().map(|s| s.local.len()).sum(),
            subtrees,
            rng,
        }
    }
}

/// Composes the subtree's globals in node order.
fn propagate(tree: &mut Subtree) {
    for n in 0..tree.local.len() {
        if tree.spin[n] != 0.0 {
            let spun = tree.local[n] * Affine3A::from_rotation_y(tree.spin[n]);
            tree.local[n] = spun;
        }
        tree.global[n] = if n == 0 {
            tree.local[0]
        } else {
            tree.global[usize::from(tree.parent[n])] * tree.local[n]
        };
    }
}

impl Kernel for Transforms {
    fn items(&self) -> usize {
        self.nodes
    }

    fn step(&mut self, _tick: u32, exec: Exec) -> Result<Digest, String> {
        // Roots move on the calling thread, as the simulation commit would.
        for tree in &mut self.subtrees {
            let step = Vec3::new(self.rng.range(-0.5, 0.5), 0.0, self.rng.range(-0.5, 0.5));
            tree.local[0].translation += Vec3A::from(step);
        }
        let exec = match exec {
            // Chunk by subtrees, not nodes.
            Exec::Parallel { chunk } => Exec::Parallel {
                chunk: (chunk * self.subtrees.len()).div_ceil(self.nodes.max(1)).max(1),
            },
            Exec::Serial => Exec::Serial,
        };
        ordered_map(&mut self.subtrees, exec, |_, tree| propagate(tree));
        let mut digest = Digest::default();
        for tree in &self.subtrees {
            for g in &tree.global {
                digest.push_f32(g.translation.x);
                digest.push_f32(g.translation.y);
                digest.push_f32(g.translation.z);
            }
        }
        Ok(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_count_matches_shape_and_parents_come_first() {
        let shape = Shape::for_units(200);
        let t = Transforms::new(&shape, 7);
        assert_eq!(t.nodes, shape.transform_nodes);
        for tree in &t.subtrees {
            for (n, &p) in tree.parent.iter().enumerate().skip(1) {
                assert!(usize::from(p) < n);
            }
        }
    }
}
