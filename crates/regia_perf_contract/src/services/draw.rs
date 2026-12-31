// SPDX-License-Identifier: MPL-2.0
//! Service 5: draw-list build over persistent meshes and materials.
//!
//! Instances reference registered mesh and material ids; per frame their depth and visibility
//! change. Visible instances get a sort key: opaque by material then mesh, transparent after
//! every opaque, back to front. Ties break by instance index, so the order is total. The serial
//! run sorts all keys once; the parallel run sorts each chunk on the compute pool and merges the
//! sorted runs in key order on the calling thread. Both then cut the order into draws of
//! consecutive instances with the same mesh and material.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::{Digest, Exec, Kernel, Rng, Shape};

/// Fraction of instances drawn transparent (additive effects, glass).
const TRANSPARENT_PER_MILLE: usize = 100;

/// One instance.
#[derive(Debug, Clone, Copy)]
struct Instance {
    mesh: u32,
    material: u32,
    transparent: bool,
    depth: f32,
    visible: bool,
}

/// The draw-list workload.
pub struct DrawList {
    instances: Vec<Instance>,
    rng: Rng,
}

impl DrawList {
    /// `shape.instances` instances over `shape.meshes` meshes and `shape.materials` materials.
    pub fn new(shape: &Shape, seed: u64) -> Self {
        let mut rng = Rng::new(seed ^ 0x05);
        let instances = (0..shape.instances)
            .map(|_| Instance {
                mesh: rng.below(shape.meshes) as u32,
                material: rng.below(shape.materials) as u32,
                transparent: rng.below(1000) < TRANSPARENT_PER_MILLE,
                depth: rng.range(1.0, 2000.0),
                visible: true,
            })
            .collect();
        DrawList { instances, rng }
    }
}

/// The sort key of a visible instance, `None` when culled.
fn key(i: &Instance) -> Option<u64> {
    if !i.visible {
        return None;
    }
    Some(if i.transparent {
        // Positive depths order like their bits; invert for back to front.
        (1 << 63) | u64::from(u32::MAX - i.depth.to_bits())
    } else {
        (u64::from(i.material) << 32) | u64::from(i.mesh)
    })
}

/// `(key, index)` of every visible instance in `part`, sorted; `base` is the part's first index.
fn sorted_run(part: &[Instance], base: usize) -> Vec<(u64, u32)> {
    let mut run: Vec<(u64, u32)> = part
        .iter()
        .enumerate()
        .filter_map(|(j, inst)| key(inst).map(|k| (k, (base + j) as u32)))
        .collect();
    run.sort_unstable();
    run
}

impl Kernel for DrawList {
    fn items(&self) -> usize {
        self.instances.len()
    }

    fn step(&mut self, _tick: u32, exec: Exec) -> Result<Digest, String> {
        for inst in &mut self.instances {
            inst.depth = (inst.depth + self.rng.range(-4.0, 4.0)).clamp(1.0, 2000.0);
            inst.visible = self.rng.below(100) < 85;
        }
        let order: Vec<(u64, u32)> = match exec {
            Exec::Serial => sorted_run(&self.instances, 0),
            Exec::Parallel { chunk } => {
                let chunk = chunk.max(1);
                let runs = regia_core::tasks::par_chunks_mut(&mut self.instances, chunk, |c, part| {
                    sorted_run(part, c * chunk)
                });
                merge(runs)
            }
        };
        let mut digest = Digest::default();
        let mut current: Option<(u32, u32, u32, u32)> = None;
        for &(_, index) in &order {
            let inst = self.instances[index as usize];
            match current {
                Some((mesh, material, first, count)) if mesh == inst.mesh && material == inst.material => {
                    current = Some((mesh, material, first, count + 1));
                }
                _ => {
                    if let Some(draw) = current {
                        push_draw(&mut digest, draw);
                    }
                    current = Some((inst.mesh, inst.material, index, 1));
                }
            }
        }
        if let Some(draw) = current {
            push_draw(&mut digest, draw);
        }
        Ok(digest)
    }
}

/// Merges sorted runs into one sorted order.
fn merge(runs: Vec<Vec<(u64, u32)>>) -> Vec<(u64, u32)> {
    let total = runs.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    let mut heap = BinaryHeap::with_capacity(runs.len());
    for (r, run) in runs.iter().enumerate() {
        if let Some(&first) = run.first() {
            heap.push(Reverse((first, r, 0usize)));
        }
    }
    while let Some(Reverse((item, r, at))) = heap.pop() {
        out.push(item);
        if let Some(&next) = runs[r].get(at + 1) {
            heap.push(Reverse((next, r, at + 1)));
        }
    }
    out
}

fn push_draw(digest: &mut Digest, (mesh, material, first, count): (u32, u32, u32, u32)) {
    digest.push((u64::from(mesh) << 32) | u64::from(material));
    digest.push((u64::from(first) << 32) | u64::from(count));
}
