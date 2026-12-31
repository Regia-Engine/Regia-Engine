// SPDX-License-Identifier: MPL-2.0
//! `apply` and `apply_threads` (spec 122 § 6.1, § 6.5, § 9).
//!
//! The calling thread plans the op, lists the touched bricks in ascending (volume, linear index), and makes the
//! uniform ones dense in that order. Workers write disjoint contiguous runs of that list; each voxel's new value
//! depends only on its old value and the op, so the run split never changes a value. The calling thread merges the
//! counts by addition and the state-term parts by XOR, then canonicalizes the bricks in ascending order.

use std::num::NonZeroUsize;
use std::sync::Arc;

use crate::field::{Slot, brick_index, local_index, uniform_slot, voxel_index};
use crate::hash::term;
use crate::shape::{csg, distance_at};
use crate::{
    BRICK_EDGE, BrickCoord, CsgMode, DenseBrick, MAX_OP_VOXELS, Op, OpError, VolumeId, Voxel, VoxelField,
};

/// What one `apply` changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpReport {
    /// The bricks whose voxels changed, ascending (volume, linear index).
    pub dirty: Vec<BrickCoord>,
    /// Voxels whose value changed.
    pub changed_voxels: u32,
    /// True when the frozen rim kept the op from writing part of its extent.
    pub clipped_by_rim: bool,
}

/// The lattice points one volume evaluates: the extent clipped to the editable range (inclusive bounds).
struct VolPlan {
    vi: usize,
    id: VolumeId,
    voxel_mm: i64,
    origin: [i64; 3],
    points: [u32; 3],
    lo: [u32; 3],
    hi: [u32; 3],
}

/// One touched brick and the dense copy the op writes.
struct Work {
    plan: usize,
    brick: [u32; 3],
    slot: usize,
    pool: u32,
    voxels: Arc<DenseBrick>,
    changed: bool,
}

/// `ceil(a / b)` for `b > 0`.
fn ceil_div(a: i64, b: i64) -> i64 {
    -((-a).div_euclid(b))
}

/// True when the op cannot change any voxel of a uniform brick (spec 122 § 6.3 with `q = ±DIST_CLAMP`).
fn uniform_is_unchanged(mode: CsgMode, slot: Slot) -> bool {
    match (mode, slot) {
        (CsgMode::Carve, Slot::Air) | (CsgMode::Fill(_), Slot::Solid(_)) | (CsgMode::Paint(_), Slot::Air) => {
            true
        }
        (CsgMode::Paint(f), Slot::Solid(m)) => f == m,
        _ => false,
    }
}

/// Writes one run of touched bricks; returns its changed-voxel count and its part of the state term.
fn write_run(op: &Op, plans: &[VolPlan], run: &mut [Work]) -> (u64, u64) {
    let mut count = 0u64;
    let mut acc = 0u64;
    for w in run {
        let p = &plans[w.plan];
        let base = w.brick.map(|b| b * BRICK_EDGE);
        let first = [0, 1, 2].map(|a| p.lo[a].max(base[a]) - base[a]);
        let last = [0, 1, 2].map(|a| p.hi[a].min(base[a] + BRICK_EDGE - 1) - base[a]);
        for z in first[2]..=last[2] {
            for y in first[1]..=last[1] {
                for x in first[0]..=last[0] {
                    let lattice = [base[0] + x, base[1] + y, base[2] + z];
                    let world = [0, 1, 2].map(|a| p.origin[a] + i64::from(lattice[a]) * p.voxel_mm);
                    let d = distance_at(&op.shape, world, p.voxel_mm);
                    let li = local_index([x, y, z]);
                    let old = w.voxels.voxel(li);
                    let (dist, material) = csg(op.mode, old.dist, old.material, d);
                    let new = Voxel { dist, material };
                    if new != old {
                        let brick = Arc::make_mut(&mut w.voxels);
                        brick.dist[li] = dist;
                        brick.material[li] = material;
                        let index = voxel_index(p.points, lattice);
                        acc ^= term(p.id, index, old) ^ term(p.id, index, new);
                        count += 1;
                        w.changed = true;
                    }
                }
            }
        }
    }
    (count, acc)
}

impl VoxelField {
    /// The evaluated range of every volume the op reaches, and whether the rim clipped the extent (spec 122 § 6.1).
    /// `only` limits the op to one volume and opens that volume's rim (an authored op, spec 122 § 11.2 item 5).
    fn plan(&self, op: &Op, only: Option<VolumeId>) -> Result<(Vec<VolPlan>, bool), OpError> {
        let (shape_lo, shape_hi) = op.shape.bounds_mm();
        let mut plans = Vec::new();
        let mut clipped = false;
        let mut total = 0u64;
        for (vi, spec) in self.specs.iter().enumerate() {
            let v = i64::from(spec.voxel_mm);
            let n = spec.points().map(i64::from);
            if only.is_some_and(|id| id != spec.id) {
                continue;
            }
            let rim = if only.is_some() { 0 } else { i64::from(spec.rim) };
            let origin = spec.origin_mm.map(i64::from);
            let mut reached = true;
            let mut editable = true;
            let mut lo = [0u32; 3];
            let mut hi = [0u32; 3];
            let mut axis_clipped = false;
            for a in 0..3 {
                let first = ceil_div(shape_lo[a] - 4 * v - origin[a], v);
                let last = (shape_hi[a] + 4 * v - origin[a]).div_euclid(v);
                let (in_lo, in_hi) = (first.max(0), last.min(n[a] - 1));
                let (ed_lo, ed_hi) = (first.max(rim), last.min(n[a] - 1 - rim));
                reached &= in_lo <= in_hi;
                editable &= ed_lo <= ed_hi;
                axis_clipped |= ed_lo > ed_hi || ed_lo != in_lo || ed_hi != in_hi;
                if ed_lo <= ed_hi {
                    // Both lie in [rim, n - 1 - rim], below 1024.
                    lo[a] = ed_lo as u32;
                    hi[a] = ed_hi as u32;
                }
            }
            if !reached {
                continue;
            }
            clipped |= axis_clipped;
            if editable {
                total += (0..3).map(|a| u64::from(hi[a] - lo[a] + 1)).product::<u64>();
                plans.push(VolPlan {
                    vi,
                    id: spec.id,
                    voxel_mm: v,
                    origin,
                    points: spec.points(),
                    lo,
                    hi,
                });
            }
        }
        if total > MAX_OP_VOXELS {
            return Err(OpError::TooLarge);
        }
        Ok((plans, clipped))
    }

    /// Applies one op on the calling thread (spec 122 § 6). Writes the dirty bricks and counts into `report`
    /// (cleared first; reuses its buffer). An op that reaches no volume's editable points is `Ok` with no dirty
    /// brick and no changed voxel (`clipped_by_rim` still says whether its extent reached a rim).
    pub fn apply(&mut self, op: &Op, report: &mut OpReport) -> Result<(), OpError> {
        self.apply_threads(op, NonZeroUsize::MIN, report)
    }

    /// `apply` with up to `threads` scoped worker threads (1 = the calling thread only). The field, the report and
    /// the state term are identical for every thread count (spec 122 § 9).
    pub fn apply_threads(
        &mut self,
        op: &Op,
        threads: NonZeroUsize,
        report: &mut OpReport,
    ) -> Result<(), OpError> {
        self.apply_planned(op, None, threads, report)
    }

    /// Applies one authored op to volume `volume` only, its rim included (spec 122 § 11.2 item 5). For a cook: the
    /// rim is what holds a run-time edit off the seam with the static world, so a caller that opens it checks the
    /// seam again. A volume the field does not have is no change.
    pub fn apply_authored(
        &mut self,
        volume: VolumeId,
        op: &Op,
        threads: NonZeroUsize,
        report: &mut OpReport,
    ) -> Result<(), OpError> {
        self.apply_planned(op, Some(volume), threads, report)
    }

    fn apply_planned(
        &mut self,
        op: &Op,
        only: Option<VolumeId>,
        threads: NonZeroUsize,
        report: &mut OpReport,
    ) -> Result<(), OpError> {
        report.dirty.clear();
        report.changed_voxels = 0;
        report.clipped_by_rim = false;
        op.validate()?;
        let (plans, clipped) = self.plan(op, only)?;
        report.clipped_by_rim = clipped;

        // Step 1 (calling thread): touched bricks in ascending (volume, linear index); uniform ones made dense.
        let mut work = Vec::new();
        for (pi, p) in plans.iter().enumerate() {
            let bricks = self.specs[p.vi].bricks;
            let (blo, bhi) = (p.lo.map(|c| c / BRICK_EDGE), p.hi.map(|c| c / BRICK_EDGE));
            for bz in blo[2]..=bhi[2] {
                for by in blo[1]..=bhi[1] {
                    for bx in blo[0]..=bhi[0] {
                        let slot = brick_index(bricks, [bx, by, bz]);
                        let (pool, voxels) = match Slot::unpack(self.slots[p.vi][slot]) {
                            Slot::Dense(i) => match self.pool[i as usize].take() {
                                Some(voxels) => (i, voxels),
                                None => continue,
                            },
                            uniform if uniform_is_unchanged(op.mode, uniform) => continue,
                            uniform => {
                                let value = match uniform {
                                    Slot::Solid(m) => Voxel::solid(m),
                                    Slot::Air | Slot::Dense(_) => Voxel::AIR,
                                };
                                let i = self.alloc(Arc::new(DenseBrick::uniform(value)));
                                self.slots[p.vi][slot] = Slot::Dense(i).pack();
                                match self.pool[i as usize].take() {
                                    Some(voxels) => (i, voxels),
                                    None => continue,
                                }
                            }
                        };
                        work.push(Work {
                            plan: pi,
                            brick: [bx, by, bz],
                            slot,
                            pool,
                            voxels,
                            changed: false,
                        });
                    }
                }
            }
        }

        // Step 2: contiguous runs, the first `len % threads` one brick longer.
        let runs = threads.get().min(work.len()).max(1);
        let (count, acc) = if runs == 1 {
            write_run(op, &plans, &mut work)
        } else {
            let (base, extra) = (work.len() / runs, work.len() % runs);
            let mut parts = Vec::with_capacity(runs);
            let mut rest: &mut [Work] = &mut work;
            for r in 0..runs {
                let (head, tail) = rest.split_at_mut(base + usize::from(r < extra));
                parts.push(head);
                rest = tail;
            }
            let plans = &plans;
            std::thread::scope(|scope| {
                let mut parts = parts.into_iter();
                let own = parts.next();
                let handles: Vec<_> = parts
                    .map(|part| scope.spawn(move || write_run(op, plans, part)))
                    .collect();
                let mut total = own.map_or((0, 0), |part| write_run(op, plans, part));
                for handle in handles {
                    match handle.join() {
                        Ok((c, a)) => {
                            total.0 += c;
                            total.1 ^= a;
                        }
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
                total
            })
        };

        // Step 3 (calling thread): merge, canonicalize in ascending order, report.
        self.acc ^= acc;
        report.changed_voxels = u32::try_from(count).unwrap_or(u32::MAX);
        for w in work {
            let p = &plans[w.plan];
            let slot = match uniform_slot(&w.voxels) {
                Some(uniform) => {
                    self.release(w.pool);
                    uniform
                }
                None => {
                    self.pool[w.pool as usize] = Some(w.voxels);
                    Slot::Dense(w.pool)
                }
            };
            self.slots[p.vi][w.slot] = slot.pack();
            if w.changed {
                // Brick coordinates are below 128.
                let [x, y, z] = w.brick.map(|c| c as u8);
                report.dirty.push(BrickCoord {
                    volume: p.id,
                    x,
                    y,
                    z,
                });
            }
        }
        Ok(())
    }
}
