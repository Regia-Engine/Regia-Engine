// SPDX-License-Identifier: MPL-2.0

//! Deterministic id allocation for lockstep simulations.
//!
//! [`DetIdAllocator`] hands out ids in `1..=cap` (id `0` is never issued). A freed id goes to the
//! back of a FIFO free list and is reused before any fresh id, so the id a spawn gets depends only
//! on the order of earlier `alloc`/`free`/`reserve` calls, never on a hash, a clock or an address.
//! Two peers that make the same calls get the same ids.
//!
//! Every id carries a generation that goes up by one each time the id is freed. A
//! [`DetHandle`] (id plus generation) taken at spawn time stops matching once the entity is
//! removed, even after the id is handed to a new entity, so a stale reference is caught instead of
//! silently pointing at the newcomer.
//!
//! ```
//! use regia_detsim::ids::DetIdAllocator;
//!
//! let mut ids = DetIdAllocator::<u16>::new(64); // the cap is the host's setting
//! let a = ids.alloc_handle().unwrap();
//! let b = ids.alloc().unwrap();
//! ids.free(a.id);
//! let c = ids.alloc_handle().unwrap();
//! assert_eq!(c.id, a.id); // FIFO reuse
//! assert!(!ids.is_current(a)); // the old handle is stale
//! assert!(ids.is_current(c));
//! assert!(ids.is_live(b));
//! ```

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::state::{DetReader, DetState, DetStateError, DetWriter};

mod sealed {
    pub trait Sealed {}
    impl Sealed for u16 {}
    impl Sealed for u32 {}
}

/// An id width [`DetIdAllocator`] can issue: `u16` (a 16-bit wire id) or `u32`.
///
/// Sealed: only `u16` and `u32` implement it.
pub trait DetId: sealed::Sealed + Copy + Eq + Ord + core::hash::Hash + core::fmt::Debug {
    /// The largest id this width can carry.
    const MAX_ID: u32;
    /// The id 1 (the smallest cap).
    const ONE: Self;
    /// The [`crate::state::DetState::STATE_TAG`] of a [`DetIdAllocator`] of this width.
    const STATE_TAG: [u8; 8];
    /// The id as a `u32` (lossless).
    fn to_u32(self) -> u32;
    /// The id from a `u32`; `None` when it does not fit this width.
    fn from_u32(value: u32) -> Option<Self>;
}

impl DetId for u16 {
    const MAX_ID: u32 = u16::MAX as u32;
    const ONE: Self = 1;
    const STATE_TAG: [u8; 8] = *b"detids16";
    fn to_u32(self) -> u32 {
        u32::from(self)
    }
    fn from_u32(value: u32) -> Option<Self> {
        u16::try_from(value).ok()
    }
}

impl DetId for u32 {
    const MAX_ID: u32 = u32::MAX;
    const ONE: Self = 1;
    const STATE_TAG: [u8; 8] = *b"detids32";
    fn to_u32(self) -> u32 {
        self
    }
    fn from_u32(value: u32) -> Option<Self> {
        Some(value)
    }
}

/// An id together with the generation it had when it was issued.
///
/// Compare it with [`DetIdAllocator::is_current`]: it stops matching when the id is freed, and
/// stays stale after the id is reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DetHandle<I: DetId> {
    /// The id (`1..=cap`).
    pub id: I,
    /// How many times the id had been freed before this issue (wraps at `u32::MAX`).
    pub generation: u32,
}

/// The highest id [`DetIdAllocator::reserve`] grows the dense tables to (about 5 MB of them). An id
/// above it that the tables do not reach yet is kept as one entry of an ordered map instead.
const DENSE_RESERVE_MAX: usize = 1 << 20;

/// Set in the saved fresh cursor when a table of distant ids follows the generations. The cursor is
/// at most `2^32`, so the bit is free, and a reader that does not know it refuses the cursor.
const FAR_TABLE_FLAG: u64 = 1 << 63;

/// The state of a reserved id the dense tables do not reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FarId {
    live: bool,
    generation: u32,
}

/// Allocates and recycles ids in `1..=cap` with FIFO reuse and per-id generations.
///
/// See the [module docs](self). All operations are deterministic. Memory is not O(live ids): the live
/// and generation tables are dense through the highest id issued, or reserved up to `2^20`, and
/// freeing ids does not shrink them. A reserved id above that costs one map entry, whatever its
/// value, so neither a large cap nor a distant `u32` id allocates large tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetIdAllocator<I: DetId = u32> {
    cap: u32,
    cap_id: I,
    /// Next never-issued id. Advances until it passes `cap`; after that only the free list supplies
    /// ids. A `u64`, so it can pass `u32::MAX` (a partner game kept it in the id width and stalled there).
    next_fresh: u64,
    free: VecDeque<I>,
    /// `live[id]`: the id is issued or reserved. Grows on demand (index 0 is the reserved id 0).
    live: Vec<bool>,
    /// `generation[id]`: times the id has been freed. Same length as `live`.
    generation: Vec<u32>,
    /// Reserved ids past the dense tables, all above [`DENSE_RESERVE_MAX`]. An entry moves into the
    /// tables when the fresh cursor grows them over it, and stays after a free for its generation.
    far: BTreeMap<u32, FarId>,
    live_count: usize,
}

impl<I: DetId> DetIdAllocator<I> {
    /// An allocator for ids `1..=cap`. The cap is the host's setting (a lobby's entity budget); it
    /// is clamped to at least 1. With `u16` the cap is at most `u16::MAX` by type.
    pub fn new(cap: I) -> Self {
        let cap_id = if cap.to_u32() == 0 { I::ONE } else { cap };
        Self {
            cap: cap_id.to_u32(),
            cap_id,
            next_fresh: 1,
            free: VecDeque::new(),
            live: vec![false],
            generation: vec![0],
            far: BTreeMap::new(),
            live_count: 0,
        }
    }

    /// The largest id this allocator issues.
    pub fn cap(&self) -> I {
        self.cap_id
    }

    /// Ids currently issued or reserved.
    pub fn live_count(&self) -> usize {
        self.live_count
    }

    /// Freed ids waiting for reuse.
    pub fn free_count(&self) -> usize {
        self.free.len()
    }

    /// Issue an id: the oldest freed id, else the lowest never-issued id that is not reserved.
    /// `None` when every id in `1..=cap` is live.
    pub fn alloc(&mut self) -> Option<I> {
        while let Some(id) = self.free.pop_front() {
            if self.is_live(id) {
                // Stale free-list entry; skip (kept from the source, unreachable through this API).
                continue;
            }
            self.set_live(id.to_u32(), true);
            return Some(id);
        }
        // Walk fresh ids, skipping holes already claimed by `reserve`. `reserve` never advances the
        // cursor: sparse reserved high ids must leave the low ids available.
        while self.next_fresh <= u64::from(self.cap) {
            let raw = self.next_fresh as u32;
            self.next_fresh += 1;
            let slot = raw as usize;
            self.grow_to(slot);
            if self.live[slot] {
                continue;
            }
            self.set_live(raw, true);
            return I::from_u32(raw);
        }
        None
    }

    /// [`Self::alloc`], returning the id with its current generation.
    pub fn alloc_handle(&mut self) -> Option<DetHandle<I>> {
        let id = self.alloc()?;
        Some(DetHandle {
            id,
            generation: self.generation(id),
        })
    }

    /// Mark `id` free for reuse and bump its generation. No-op if the id is not live (0, past the
    /// cap, never issued, or already free).
    ///
    /// Call it only after the entity is gone from the sim, so it is not in the next snapshot.
    pub fn free(&mut self, id: I) {
        let raw = id.to_u32();
        if !self.is_live(id) {
            return;
        }
        self.set_live(raw, false);
        if let Some(generation) = self.generation.get_mut(raw as usize) {
            *generation = generation.wrapping_add(1);
        } else if let Some(far) = self.far.get_mut(&raw) {
            far.generation = far.generation.wrapping_add(1);
        }
        self.free.push_back(id);
    }

    /// Free the handle's id only if the handle is current. Returns whether it freed.
    pub fn free_handle(&mut self, handle: DetHandle<I>) -> bool {
        if !self.is_current(handle) {
            return false;
        }
        self.free(handle.id);
        true
    }

    /// True when `id` is issued or reserved.
    pub fn is_live(&self, id: I) -> bool {
        let raw = id.to_u32();
        if raw == 0 || raw > self.cap {
            return false;
        }
        match self.live.get(raw as usize) {
            Some(&live) => live,
            None => self.far.get(&raw).is_some_and(|far| far.live),
        }
    }

    /// True when the handle's id is live and has not been freed since the handle was taken.
    pub fn is_current(&self, handle: DetHandle<I>) -> bool {
        self.is_live(handle.id) && self.generation(handle.id) == handle.generation
    }

    /// How many times `id` has been freed (0 for an id never freed or out of range).
    pub fn generation(&self, id: I) -> u32 {
        let raw = id.to_u32();
        match self.generation.get(raw as usize) {
            Some(&generation) => generation,
            None => self.far.get(&raw).map_or(0, |far| far.generation),
        }
    }

    /// The live handle for `id`, or `None` when the id is not live.
    pub fn handle(&self, id: I) -> Option<DetHandle<I>> {
        self.is_live(id).then(|| DetHandle {
            id,
            generation: self.generation(id),
        })
    }

    /// Claim a specific id (a seat's fixed slot, a level-placed entity). Returns `false` if it is 0,
    /// past the cap or already live. Never advances the fresh cursor; drops the id from the free
    /// list if it was there.
    pub fn reserve(&mut self, id: I) -> bool {
        let raw = id.to_u32();
        if raw == 0 || raw > self.cap || self.is_live(id) {
            return false;
        }
        let slot = raw as usize;
        if slot <= DENSE_RESERVE_MAX {
            self.grow_to(slot);
        }
        self.set_live(raw, true);
        self.free.retain(|&free_id| free_id != id);
        true
    }

    /// Live ids in ascending order (a deterministic walk for hashing or snapshots).
    pub fn live_ids(&self) -> impl Iterator<Item = I> + '_ {
        let cap = self.cap as usize;
        self.live
            .iter()
            .enumerate()
            .skip(1)
            .take(cap)
            .filter(|(_, live)| **live)
            .map(|(slot, _)| slot as u32)
            // Every distant id is past the tables, so the walk stays ascending.
            .chain(self.far.iter().filter(|(_, far)| far.live).map(|(&raw, _)| raw))
            .filter_map(I::from_u32)
    }

    /// Grow the dense tables to hold `slot`, taking over the distant ids they now reach.
    fn grow_to(&mut self, slot: usize) {
        if self.live.len() <= slot {
            self.live.resize(slot + 1, false);
            self.generation.resize(slot + 1, 0);
            while let Some(entry) = self.far.first_entry() {
                let reached = *entry.key() as usize;
                if reached > slot {
                    break;
                }
                let far = entry.remove();
                self.live[reached] = far.live;
                self.generation[reached] = far.generation;
            }
        }
    }

    /// Set whether `raw` is live, in the tables or, past them, in the map of distant ids.
    fn set_live(&mut self, raw: u32, live: bool) {
        let entry = match self.live.get_mut(raw as usize) {
            Some(entry) => entry,
            None => {
                let far = self.far.entry(raw).or_insert(FarId {
                    live: false,
                    generation: 0,
                });
                &mut far.live
            }
        };
        if *entry != live {
            *entry = live;
            if live {
                self.live_count += 1;
            } else {
                self.live_count -= 1;
            }
        }
    }
}

/// Saves the whole allocator: the cap, the fresh cursor, the free list in FIFO order, the live bits
/// and every generation (DC-3.7a). The live count is recomputed on load. `load` refuses a cap of 0 or
/// past the width, a fresh cursor outside `1..=cap + 1`, bit and generation tables of different
/// lengths or longer than `cap + 1`, a live id 0, and a free list entry that is 0, never issued,
/// live, or listed twice: the invariants `alloc` and `free` index by.
///
/// Reserved ids past the dense tables follow the generations as ascending `(id, live, generation)`
/// rows, announced by the top bit of the fresh cursor. Without such ids the bit is clear and nothing
/// follows. `load` refuses an empty table, ids out of order, and an id that belongs in the tables.
impl<I: DetId> DetState for DetIdAllocator<I> {
    const STATE_TAG: [u8; 8] = I::STATE_TAG;
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.cap);
        let far_flag = if self.far.is_empty() { 0 } else { FAR_TABLE_FLAG };
        w.u64(self.next_fresh | far_flag);
        // The free list in FIFO order (a deque: one length over both of its halves).
        w.length(self.free.len());
        for id in &self.free {
            w.u32(id.to_u32());
        }
        w.bits(&self.live);
        w.seq(&self.generation, |w, g| w.u32(*g));
        if !self.far.is_empty() {
            w.length(self.far.len());
            for (&raw, far) in &self.far {
                w.u32(raw);
                w.bool(far.live);
                w.u32(far.generation);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let cap = r.u32()?;
        let cap_id = match I::from_u32(cap) {
            Some(id) if cap != 0 => id,
            _ => return Err(DetStateError::bad_value(format_args!("id cap {cap}"))),
        };
        let cursor = r.u64()?;
        let next_fresh = cursor & !FAR_TABLE_FLAG;
        if next_fresh == 0 || next_fresh > u64::from(cap) + 1 {
            return Err(DetStateError::bad_value(format_args!(
                "fresh cursor {next_fresh} with cap {cap}"
            )));
        }
        let free_raw = r.seq(|r| r.u32())?;
        let live = r.bits()?;
        let generation = r.seq(|r| r.u32())?;
        if live.is_empty() || live.len() != generation.len() || live.len() - 1 > cap as usize {
            return Err(DetStateError::bad_value(format_args!(
                "id tables of {} live bits and {} generations with cap {cap}",
                live.len(),
                generation.len()
            )));
        }
        if live[0] {
            return Err(DetStateError::bad_value("id 0 is live"));
        }
        let mut far = BTreeMap::new();
        if cursor & FAR_TABLE_FLAG != 0 {
            let first = live.len().max(DENSE_RESERVE_MAX + 1);
            let rows = r.seq(|r| {
                let raw = r.u32()?;
                let live = r.bool()?;
                let generation = r.u32()?;
                Ok((raw, FarId { live, generation }))
            })?;
            if rows.is_empty() {
                return Err(DetStateError::bad_value("an empty table of distant ids"));
            }
            for (raw, entry) in rows {
                let ascending = far.last_key_value().is_none_or(|(&last, _)| last < raw);
                if !ascending || raw > cap || (raw as usize) < first {
                    return Err(DetStateError::bad_value(format_args!("distant id {raw}")));
                }
                far.insert(raw, entry);
            }
        }
        let mut listed = vec![false; live.len()];
        let mut far_listed = BTreeSet::new();
        let mut free = VecDeque::with_capacity(free_raw.len());
        for raw in free_raw {
            let slot = raw as usize;
            let free_once = match live.get(slot) {
                Some(&live) => raw != 0 && !live && !std::mem::replace(&mut listed[slot], true),
                None => far.get(&raw).is_some_and(|far: &FarId| !far.live) && far_listed.insert(raw),
            };
            if !free_once {
                return Err(DetStateError::bad_value(format_args!("free list entry {raw}")));
            }
            let id =
                I::from_u32(raw).ok_or_else(|| DetStateError::bad_value(format_args!("free id {raw}")))?;
            free.push_back(id);
        }
        let live_count = live.iter().filter(|l| **l).count() + far.values().filter(|far| far.live).count();
        Ok(DetIdAllocator {
            cap,
            cap_id,
            next_fresh,
            free,
            live,
            generation,
            far,
            live_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise allocation and reuse with narrow integer storage.

    #[test]
    fn spawn_remove_spawn_returns_freed_id() {
        let mut alloc = DetIdAllocator::<u16>::new(16);
        let a = alloc.alloc().expect("first");
        let b = alloc.alloc().expect("second");
        assert_ne!(a, b);
        assert!(alloc.is_live(a));
        assert!(alloc.is_live(b));

        alloc.free(a);
        assert!(!alloc.is_live(a));
        assert!(alloc.is_live(b));

        let reused = alloc.alloc().expect("reuse");
        assert_eq!(reused, a, "freed id must be reused before fresh ids");
        assert!(alloc.is_live(reused));
        assert!(alloc.is_live(b));
        assert_ne!(reused, b, "two live entities never share an id");
    }

    #[test]
    fn two_live_entities_never_share_an_id() {
        let mut alloc = DetIdAllocator::<u16>::new(8);
        let mut live = Vec::new();
        for _ in 0..8 {
            let id = alloc.alloc().expect("within capacity");
            assert!(!live.contains(&id), "duplicate live id {id}");
            live.push(id);
        }
        assert!(alloc.alloc().is_none(), "at capacity");
        alloc.free(live[3]);
        let again = alloc.alloc().expect("after free");
        assert_eq!(again, live[3]);
        for (i, &id) in live.iter().enumerate() {
            if i == 3 {
                continue;
            }
            assert_ne!(again, id);
        }
    }

    #[test]
    fn reserve_sparse_peer_slot_does_not_steal_low_fresh_ids() {
        let mut alloc = DetIdAllocator::<u16>::new(2000);
        assert!(alloc.reserve(1001));
        assert!(alloc.reserve(1003));
        let scrap = alloc.alloc().expect("low fresh");
        assert_eq!(scrap, 1, "fresh alloc must fill below reserved peer slots");
        assert!(alloc.alloc().expect("second low fresh") < 1001);
        assert!(alloc.is_live(1001));
        assert!(alloc.is_live(1003));
        assert!(!alloc.reserve(1001), "already live");
    }

    // Regia's tests.

    #[test]
    fn exhausting_a_full_width_u16_cap_returns_none() {
        // A partner game's cursor saturated at u16::MAX and looped forever here.
        let mut alloc = DetIdAllocator::<u16>::new(u16::MAX);
        for expected in 1..=u16::MAX {
            assert_eq!(alloc.alloc(), Some(expected));
        }
        assert_eq!(alloc.alloc(), None);
        assert_eq!(alloc.alloc(), None, "a second call after exhaustion also returns");
        alloc.free(77);
        assert_eq!(alloc.alloc(), Some(77));
        assert_eq!(alloc.live_count(), usize::from(u16::MAX));
    }

    #[test]
    fn free_list_is_first_in_first_out() {
        let mut alloc = DetIdAllocator::<u32>::new(100);
        let ids: Vec<u32> = (0..10).filter_map(|_| alloc.alloc()).collect();
        for &id in &[ids[7], ids[2], ids[9], ids[0]] {
            alloc.free(id);
        }
        let reused: Vec<u32> = (0..5).filter_map(|_| alloc.alloc()).collect();
        assert_eq!(reused, vec![ids[7], ids[2], ids[9], ids[0], 11]);
    }

    #[test]
    fn a_freed_id_bumps_its_generation_and_stales_old_handles() {
        let mut alloc = DetIdAllocator::<u16>::new(4);
        let first = alloc.alloc_handle().expect("id");
        assert_eq!(first.generation, 0);
        assert!(alloc.is_current(first));
        assert!(alloc.free_handle(first));
        assert!(!alloc.free_handle(first), "a stale handle frees nothing");
        let second = alloc.alloc_handle().expect("reuse");
        assert_eq!(second.id, first.id);
        assert_eq!(second.generation, 1);
        assert!(!alloc.is_current(first));
        assert!(alloc.is_current(second));
        assert!(
            !alloc.free_handle(first),
            "the stale handle cannot free the newcomer"
        );
        assert!(alloc.is_live(second.id));
        assert_eq!(alloc.handle(second.id), Some(second));
    }

    #[test]
    fn reserve_takes_an_id_off_the_free_list() {
        let mut alloc = DetIdAllocator::<u32>::new(10);
        let a = alloc.alloc().expect("a");
        let b = alloc.alloc().expect("b");
        alloc.free(a);
        alloc.free(b);
        assert!(alloc.reserve(a));
        assert_eq!(alloc.free_count(), 1);
        assert_eq!(alloc.alloc(), Some(b));
        assert_eq!(alloc.alloc(), Some(3));
    }

    #[test]
    fn out_of_range_ids_are_ignored() {
        let mut alloc = DetIdAllocator::<u32>::new(5);
        assert!(!alloc.reserve(0));
        assert!(!alloc.reserve(6));
        alloc.free(0);
        alloc.free(6);
        alloc.free(3); // never issued
        assert_eq!(alloc.free_count(), 0);
        assert!(!alloc.is_live(0));
        assert_eq!(alloc.generation(99), 0);
        assert_eq!(alloc.cap(), 5);
        assert_eq!(DetIdAllocator::<u16>::new(0).cap(), 1, "cap clamps to 1");
    }

    #[test]
    fn a_u32_cap_far_above_the_ids_used_stays_small() {
        let mut alloc = DetIdAllocator::<u32>::new(u32::MAX);
        for expected in 1..=1000 {
            assert_eq!(alloc.alloc(), Some(expected));
        }
        assert!(alloc.live.len() <= 1001, "bitset grew to {}", alloc.live.len());
        assert!(alloc.reserve(u32::MAX));
        assert!(alloc.is_live(u32::MAX));
    }

    #[test]
    fn distant_reserved_ids_free_reuse_and_walk_like_near_ones() {
        let far = 3_000_000_000;
        let mut alloc = DetIdAllocator::<u32>::new(u32::MAX);
        assert!(alloc.reserve(u32::MAX));
        assert!(alloc.reserve(far));
        assert!(!alloc.reserve(far), "already live");
        assert_eq!(alloc.alloc(), Some(1), "a distant reserve leaves the low ids");
        assert_eq!(alloc.live_ids().collect::<Vec<_>>(), vec![1, far, u32::MAX]);
        assert_eq!(alloc.live_count(), 3);

        let old = alloc.handle(far).expect("live");
        assert!(alloc.free_handle(old));
        assert!(!alloc.is_live(far) && !alloc.is_current(old));
        assert_eq!((alloc.generation(far), alloc.free_count()), (1, 1));
        let again = alloc.alloc_handle().expect("reuse");
        assert_eq!(
            (again.id, again.generation),
            (far, 1),
            "freed ids are reused first"
        );
        alloc.free(far);
        assert!(alloc.reserve(far), "a freed distant id can be reserved");
        assert_eq!((alloc.generation(far), alloc.free_count()), (2, 0));
        assert_eq!(alloc.alloc(), Some(2));
        assert_eq!(alloc.live.len(), 3, "distant ids do not grow the tables");
    }

    #[test]
    fn the_fresh_cursor_takes_over_distant_ids_it_reaches() {
        let max = DENSE_RESERVE_MAX as u32;
        let mut alloc = DetIdAllocator::<u32>::new(max + 4);
        assert!(alloc.reserve(max + 1));
        assert!(alloc.reserve(max + 3));
        assert!(alloc.reserve(max + 4));
        alloc.free(max + 3);
        assert!(alloc.reserve(max + 3));
        assert_eq!((alloc.live.len(), alloc.far.len()), (1, 3));
        for expected in 1..=max {
            assert_eq!(alloc.alloc(), Some(expected));
        }
        assert_eq!(alloc.alloc(), Some(max + 2), "the cursor skips the reserved id");
        assert_eq!(alloc.far.len(), 2, "ids past the cursor stay in the map");
        assert_eq!(alloc.alloc(), None);
        assert!(alloc.far.is_empty());
        assert_eq!(alloc.generation(max + 3), 1, "the generation moved along");
        assert_eq!(alloc.live_count(), max as usize + 4);
        assert!(alloc.live_ids().eq(1..=max + 4));
    }

    #[test]
    fn a_near_reserve_keeps_the_dense_saved_form() {
        use crate::state::{restore, to_bytes};
        let mut near = DetIdAllocator::<u32>::new(u32::MAX);
        assert!(near.reserve(70));
        // Cap, cursor, empty free list, 71 live bits, 71 generations: the layout without distant ids.
        let mut want = DetWriter::new();
        want.u32(u32::MAX);
        want.u64(1);
        want.length(0);
        want.bits(&std::array::from_fn::<bool, 71, _>(|slot| slot == 70));
        want.seq(&[0u32; 71], |w, g| w.u32(*g));
        assert_eq!(to_bytes(&near).expect("bytes"), want.into_bytes().expect("bytes"));
        assert!(near.reserve(DENSE_RESERVE_MAX as u32));
        assert!(near.far.is_empty(), "ids up to 2^20 stay in the tables");

        let mut far = DetIdAllocator::<u32>::new(u32::MAX);
        for id in [5, u32::MAX, 2_000_000_000, 4_000_000_000] {
            assert!(far.reserve(id));
        }
        far.free(4_000_000_000);
        far.free(5);
        let frame = crate::state::snapshot(&far, 9).expect("snapshot");
        assert!(frame.len() < 512, "{} bytes for four ids", frame.len());
        let (_, mut back): (u64, DetIdAllocator<u32>) = restore(&frame).expect("restore");
        assert_eq!(back, far);
        assert_eq!(back.live_count(), 2);
        assert_eq!(back.alloc(), Some(4_000_000_000));
        assert_eq!(back.alloc(), Some(5));
        assert_eq!(back.alloc(), Some(1));
    }

    #[test]
    fn load_refuses_broken_tables_of_distant_ids() {
        const A: u32 = DENSE_RESERVE_MAX as u32 + 1;
        let load = |cap: u32, free: &[u32], rows: &[(u32, bool)]| {
            let mut w = DetWriter::new();
            w.u32(cap);
            w.u64(1 | FAR_TABLE_FLAG);
            w.seq(free, |w, id| w.u32(*id));
            w.bits(&[false]);
            w.seq(&[0u32], |w, g| w.u32(*g));
            w.seq(rows, |w, (id, live)| {
                w.u32(*id);
                w.bool(*live);
                w.u32(7);
            });
            let bytes = w.into_bytes().expect("body");
            let frame = crate::state::frame_bytes(
                crate::state::SnapshotKind::State,
                <DetIdAllocator<u32> as DetState>::STATE_TAG,
                1,
                0,
                &bytes,
            )
            .expect("frame");
            crate::state::restore::<DetIdAllocator<u32>>(&frame)
                .map(|(_, ids)| ids)
                .map_err(|e| e.code())
        };
        let good = load(u32::MAX, &[A], &[(A, false), (A + 1, true)]).expect("valid");
        assert_eq!((good.live_count(), good.generation(A)), (1, 7));
        for (what, cap, free, rows) in [
            ("no rows", u32::MAX, &[][..], &[][..]),
            ("past the cap", A, &[], &[(A + 1, true)]),
            ("an id the tables hold", u32::MAX, &[], &[(A - 1, true)]),
            ("out of order", u32::MAX, &[], &[(A + 1, true), (A, true)]),
            ("listed twice", u32::MAX, &[], &[(A, true), (A, true)]),
            ("a live id is free", u32::MAX, &[A], &[(A, true)]),
            ("free twice", u32::MAX, &[A, A], &[(A, false)]),
            ("free but never issued", u32::MAX, &[A + 1], &[(A, false)]),
        ] {
            assert_eq!(load(cap, free, rows).err(), Some("bad_value"), "{what}");
        }
    }

    #[test]
    fn live_ids_walk_in_ascending_order() {
        let mut alloc = DetIdAllocator::<u16>::new(50);
        assert!(alloc.reserve(40));
        for _ in 0..5 {
            let _ = alloc.alloc();
        }
        alloc.free(2);
        let live: Vec<u16> = alloc.live_ids().collect();
        assert_eq!(live, vec![1, 3, 4, 5, 40]);
        assert_eq!(alloc.live_count(), 5);
    }

    /// A partner-compatible call script: these exact ids, in this order, are what a partner game's allocator
    /// returns for the same calls (worked by hand from its source; same FIFO and fresh-cursor rules).
    #[test]
    fn a_scripted_call_sequence_issues_the_source_allocators_ids() {
        let mut alloc = DetIdAllocator::<u16>::new(6);
        let mut got = Vec::new();
        assert!(alloc.reserve(3));
        got.extend((0..3).map(|_| alloc.alloc())); // 1, 2, 4
        alloc.free(2);
        alloc.free(1);
        got.push(alloc.alloc()); // 2 (oldest free)
        assert!(alloc.reserve(1)); // off the free list
        got.extend((0..4).map(|_| alloc.alloc())); // 5, 6, None, None
        alloc.free(4);
        alloc.free(3);
        got.extend((0..3).map(|_| alloc.alloc())); // 4, 3, None
        let expected = [
            Some(1),
            Some(2),
            Some(4),
            Some(2),
            Some(5),
            Some(6),
            None,
            None,
            Some(4),
            Some(3),
            None,
        ];
        assert_eq!(got, expected);
    }
}
