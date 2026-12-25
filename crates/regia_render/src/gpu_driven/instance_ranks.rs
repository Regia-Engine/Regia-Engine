// SPDX-License-Identifier: MPL-2.0
//! Shadow instance lists packed from one per-frame order of the casters.
//!
//! A frame with paged sun shadows draws the same casters in many lists (one per cascade, page
//! and light face). [`InstanceRanks::build`] sorts every caster once by its batch key and stores
//! its packed object at that position, its rank. Any list is then a set of ranks: marking them
//! in a bitset and walking the bits in order gives the objects already grouped by batch key,
//! with no sort, hash or key compare per list. The result is what [`super::pack_instances`]
//! gives for the same list when the list keeps the casters' build order, which every caster list
//! does (they are filters of one caster list). [`KeptSort`] keeps the order itself from frame to
//! frame while the casters' batch keys stay as they are.

use super::{InstanceBatch, InstanceObject, InstanceSortKey, InstanceSrc, instance_sort_key};
use crate::frame::scratch::Reuse;
use crate::kept_sort::KeptSort;

/// The batch key of one run of ranks: `(double-sided, mesh, material, material graph)`.
type BatchKey = (bool, u64, u64, Option<u64>);

/// No rank: the id was not among the casters [`InstanceRanks::build`] saw.
const NO_RANK: u32 = u32::MAX;

/// Every shadow caster of a frame in batch order, and the scratch to pack lists of them.
#[derive(Default)]
pub(crate) struct InstanceRanks {
    /// The casters' keys; a key's last field is the caster's position in build order.
    keys: KeptSort<InstanceSortKey>,
    /// Packed objects in build order.
    built: Vec<InstanceObject>,
    /// Packed objects in rank order.
    objects: Vec<InstanceObject>,
    /// Caller's id of each caster in build order.
    ids: Vec<u32>,
    /// Rank by the caller's id ([`NO_RANK`] for an id that is no caster).
    rank_of: Vec<u32>,
    /// Batch number by rank.
    batch_of: Vec<u32>,
    /// Batch keys by batch number.
    batches: Vec<BatchKey>,
    /// One bit per rank, all clear between lists.
    marks: Vec<u64>,
}

impl InstanceRanks {
    /// Orders `casters` (`(id, source)`, ids below `id_count`, each at most once) for this
    /// frame's lists. The storage is kept from frame to frame, and so are the ranks while the
    /// same ids bring the same batch keys in the same order.
    pub(crate) fn build(&mut self, id_count: usize, casters: impl Iterator<Item = (usize, InstanceSrc)>) {
        self.keys.start();
        self.built.clear();
        let mut ids_changed = self.rank_of.len() != id_count;
        for (id, src) in casters {
            if id >= id_count {
                continue;
            }
            let position = self.built.len();
            match self.ids.get_mut(position) {
                Some(slot) => {
                    ids_changed |= *slot != id as u32;
                    *slot = id as u32;
                }
                None => {
                    ids_changed = true;
                    self.ids.push(id as u32);
                }
            }
            self.keys.push(instance_sort_key(&src, true, position as u32));
            self.built.push(InstanceObject::of(&src));
        }
        // A shorter or longer list differs in its keys too.
        self.ids.truncate(self.built.len());
        if self.keys.finish() || ids_changed {
            self.rank(id_count);
        }
        self.objects.clear();
        let built = &self.built;
        self.objects
            .extend(self.keys.sorted().iter().map(|key| built[key.4 as usize]));
        self.marks.clear();
        self.marks.resize(self.built.len().div_ceil(64), 0);
    }

    /// Numbers the sorted casters and their batches.
    fn rank(&mut self, id_count: usize) {
        self.rank_of.clear();
        self.rank_of.resize(id_count, NO_RANK);
        self.batch_of.clear();
        self.batches.clear();
        for (rank, &(double_sided, mesh, material, graph, position)) in self.keys.sorted().iter().enumerate()
        {
            let key = (double_sided, mesh, material, graph);
            if self.batches.last() != Some(&key) {
                self.batches.push(key);
            }
            self.batch_of.push(self.batches.len() as u32 - 1);
            self.rank_of[self.ids[position as usize] as usize] = rank as u32;
        }
    }

    /// Appends the casters named by `list` to `objects`, grouped into batches whose `start` is
    /// absolute in `objects`. An id that [`Self::build`] did not see is left out.
    pub(crate) fn pack(&mut self, list: &[usize], objects: &mut Vec<InstanceObject>) -> Vec<InstanceBatch> {
        for &id in list {
            let rank = self.rank_of.get(id).copied().unwrap_or(NO_RANK);
            debug_assert_ne!(rank, NO_RANK, "a shadow list names a draw that is no caster");
            if let Some(word) = self.marks.get_mut(rank as usize / 64) {
                *word |= 1 << (rank % 64);
            }
        }
        let mut batches: Vec<InstanceBatch> = Vec::new();
        let mut current = None;
        for (index, word) in self.marks.iter_mut().enumerate() {
            let mut bits = std::mem::take(word);
            while bits != 0 {
                let rank = index * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let batch = self.batch_of[rank];
                if current != Some(batch) {
                    current = Some(batch);
                    let (double_sided, mesh, material, graph) = self.batches[batch as usize];
                    batches.push(InstanceBatch {
                        mesh,
                        material,
                        double_sided,
                        graph,
                        start: objects.len() as u32,
                        count: 0,
                    });
                }
                if let Some(last) = batches.last_mut() {
                    last.count += 1;
                }
                objects.push(self.objects[rank]);
            }
        }
        batches
    }
}

impl Reuse for InstanceRanks {
    /// The ranks stay: [`InstanceRanks::build`] compares the next casters with them.
    fn reset(&mut self) {}

    fn room(&self) -> usize {
        self.keys.room()
            + self.built.capacity()
            + self.objects.capacity()
            + self.ids.capacity()
            + self.rank_of.capacity()
            + self.batch_of.capacity()
            + self.batches.capacity()
            + self.marks.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{InstanceSrc, pack_instances};
    use super::{InstanceRanks, KeptSort};

    /// A caster whose model names it, in one of a few batches.
    fn caster(i: usize) -> InstanceSrc {
        let h = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40;
        let mut model = [[0.0; 4]; 4];
        model[3][0] = i as f32;
        InstanceSrc {
            mesh: h % 5,
            material: h / 5 % 2,
            model,
            joint_base: i as u32,
            lod_dither: 0.25,
            double_sided: (h / 10).is_multiple_of(4),
            graph: (h / 40).is_multiple_of(6).then_some(h / 240 % 2),
        }
    }

    /// Every list packs to the same objects and batches as sorting that list on its own.
    #[test]
    fn ranked_lists_match_lists_sorted_one_by_one() {
        let all: Vec<InstanceSrc> = (0..300).map(caster).collect();
        // Ids are sparse: every third draw is no caster.
        let ids: Vec<usize> = (0..).filter(|i| i % 3 != 0).take(all.len()).collect();
        let id_count = ids.last().copied().unwrap_or(0) + 1;
        let mut ranks = InstanceRanks::default();
        for round in 0..2 {
            ranks.build(id_count, ids.iter().copied().zip(all.iter().copied()));
            let (mut objects, mut expected) = (Vec::new(), Vec::new());
            for step in [1usize, 2, 7, 64, 299, 1000] {
                let picked: Vec<usize> = (step % 3..all.len()).step_by(step).collect();
                let list: Vec<usize> = picked.iter().map(|&p| ids[p]).collect();
                let items: Vec<InstanceSrc> = picked.iter().map(|&p| all[p]).collect();
                let want = pack_instances(&items, true, None, &mut KeptSort::default(), &mut expected);
                let got = ranks.pack(&list, &mut objects);
                assert_eq!(got, want, "round {round}, step {step}");
            }
            assert!(ranks.pack(&[], &mut objects).is_empty());
            assert_eq!(
                bytemuck::cast_slice::<_, u8>(&objects),
                bytemuck::cast_slice::<_, u8>(&expected),
                "round {round}"
            );
        }
    }

    /// Casters that move keep their ranks; a caster that changes batch, id or place, joins or
    /// leaves is ranked again. The lists are right either way.
    #[test]
    fn ranks_are_kept_until_a_batch_key_or_an_id_changes() {
        let mut all: Vec<(usize, InstanceSrc)> = (0..90).map(|i| (i * 2, caster(i))).collect();
        let mut ranks = InstanceRanks::default();
        let mut check = |all: &[(usize, InstanceSrc)], id_count: usize| {
            ranks.build(id_count, all.iter().copied());
            let list: Vec<usize> = all.iter().map(|&(id, _)| id).step_by(3).collect();
            let items: Vec<InstanceSrc> = all.iter().map(|&(_, src)| src).step_by(3).collect();
            let (mut objects, mut expected) = (Vec::new(), Vec::new());
            let want = pack_instances(&items, true, None, &mut KeptSort::default(), &mut expected);
            assert_eq!(ranks.pack(&list, &mut objects), want);
            assert_eq!(
                bytemuck::cast_slice::<_, u8>(&objects),
                bytemuck::cast_slice::<_, u8>(&expected)
            );
            ranks.keys.sorts
        };
        assert_eq!(check(&all, 200), 1);
        for (_, src) in &mut all {
            src.model[3][1] += 1.0;
        }
        assert_eq!(check(&all, 200), 1, "a move keeps the ranks");
        all[7].1.material += 1;
        assert_eq!(check(&all, 200), 2, "another material");
        all[8].0 += 1;
        assert_eq!(check(&all, 200), 2, "another id ranks again without a sort");
        assert_eq!(check(&all, 180), 2, "another id range too");
        all.pop();
        assert_eq!(check(&all, 180), 3, "one caster less");
        all.swap(0, 1);
        assert_eq!(check(&all, 180), 4, "another order");
        all.push((178, caster(3)));
        assert_eq!(check(&all, 180), 5, "one caster more");
    }
}
