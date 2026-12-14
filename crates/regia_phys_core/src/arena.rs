// SPDX-License-Identifier: MPL-2.0
//! The generational slot arena: stable entity handles with a deterministic slot order.
//!
//! An [`EntityId`] is a slot index plus the generation the slot had when the entity was inserted.
//! Removing bumps the slot's generation, so a handle to a removed entity never resolves again, not
//! even after its slot is reused. Free slots are kept in a `BTreeSet` and reused lowest index first,
//! so every peer that applies the same inserts and removals hands out the same ids.
//!
//! A slot whose generation reaches [`RETIRED`] (`u32::MAX`) is never reused: the generation saturates
//! instead of wrapping, so an old handle can never match a later entity.
//!
//! [`Arena::plan_slots`] and [`SpawnPlan`] predict the ids a batch of spawns and removals would
//! produce without touching the arena (a client shows a predicted entity under the id the server
//! will give it).
//!
//! [`Arena::encode`] writes every slot in index order, free and retired ones included, so a restored
//! arena hands out the same ids as the original; [`Arena::decode`] refuses a slot count over the
//! caller's ceiling or past what the bytes can hold before allocating.
//!
//! ```
//! use regia_phys_core::arena::{Arena, EntityId};
//!
//! let mut arena = Arena::new();
//! let a = arena.insert("a").unwrap();
//! let b = arena.insert("b").unwrap();
//! assert_eq!(arena.remove(a), Some("a"));
//! let c = arena.insert("c").unwrap();
//! assert_eq!(c, EntityId { index: 0, generation: 1 });
//! assert_eq!(arena.get(a), None);
//! assert_eq!(arena.get(b), Some(&"b"));
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::snap::{Codec, Error, Marks, Reader, Writer};

/// A handle to an entity: slot `index` plus the `generation` the slot had when the entity was
/// inserted. Ordered by index, then generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntityId {
    /// Slot number.
    pub index: u32,
    /// Generation of the slot at insert time.
    pub generation: u32,
}

impl Codec for EntityId {
    fn encode(&self, w: &mut Writer) {
        w.put_id(*self);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        r.id()
    }
}

/// One arena slot; `entity` is `None` while the slot is free (or retired).
#[derive(Clone, Debug, PartialEq)]
pub struct Slot<T> {
    /// The slot's current generation.
    pub generation: u32,
    /// The entity in the slot.
    pub entity: Option<T>,
}

/// Generation of a slot that has been used up; it is never handed out again.
pub const RETIRED: u32 = u32::MAX;

/// Fewest bytes one encoded slot takes (its generation and the presence flag), the record size
/// [`Arena::decode`] checks a slot count against.
pub const MIN_SLOT_BYTES: usize = 5;

/// What a pending change does to the arena's slots, for planning ids ahead of a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotChange {
    /// A new entity takes a slot.
    Spawn,
    /// The entity leaves its slot.
    Remove(EntityId),
}

/// Every slot index is taken: the arena already holds `u32::MAX + 1` slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArenaFull;

impl fmt::Display for ArenaFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "more than u32::MAX entity slots")
    }
}

impl std::error::Error for ArenaFull {}

/// A count of inserts and removals, for caches derived from the arena. Not state: every two counts
/// compare equal, so arena equality never sees it.
#[derive(Clone, Copy, Debug, Default)]
struct Edits(u64);

impl PartialEq for Edits {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// Slot storage with generational handles. Free slots are reused lowest index first.
#[derive(Clone, Debug, PartialEq)]
pub struct Arena<T> {
    slots: Vec<Slot<T>>,
    /// Indices of the free slots: the empty slots that are not retired.
    free: BTreeSet<u32>,
    /// Removed entities, when capture is on; drained by [`Arena::take_removed`]. Not state.
    removed: Option<BTreeMap<EntityId, T>>,
    edits: Edits,
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Arena {
            slots: Vec::new(),
            free: BTreeSet::new(),
            removed: None,
            edits: Edits::default(),
        }
    }
}

fn index_of(i: usize) -> Option<u32> {
    u32::try_from(i).ok()
}

impl<T> Arena<T> {
    /// An empty arena.
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild an arena from raw slots (a restore), deriving the free set. Retired slots (empty at
    /// generation [`RETIRED`]) stay out of it.
    pub fn from_slots(slots: Vec<Slot<T>>) -> Self {
        let free = slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.entity.is_none() && s.generation != RETIRED)
            .filter_map(|(i, _)| index_of(i))
            .collect();
        Arena {
            slots,
            free,
            removed: None,
            edits: Edits::default(),
        }
    }

    /// Every slot in index order.
    pub fn slots(&self) -> &[Slot<T>] {
        &self.slots
    }

    /// The slots, consuming the arena.
    pub fn into_slots(self) -> Vec<Slot<T>> {
        self.slots
    }

    /// How many inserts and removals this arena has seen since it was built; a cache derived from
    /// the live set compares it to know when to rebuild. Not state (arena equality ignores it).
    pub fn edits(&self) -> u64 {
        self.edits.0
    }

    /// Number of live entities.
    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.entity.is_some()).count()
    }

    /// Whether no entity is live.
    pub fn is_empty(&self) -> bool {
        self.slots.iter().all(|s| s.entity.is_none())
    }

    /// Insert into the lowest free slot, or a new slot at generation 0.
    pub fn insert(&mut self, entity: T) -> Result<EntityId, ArenaFull> {
        if let Some(index) = self.free.pop_first() {
            self.edits.0 = self.edits.0.wrapping_add(1);
            let slot = &mut self.slots[index as usize];
            slot.entity = Some(entity);
            Ok(EntityId {
                index,
                generation: slot.generation,
            })
        } else {
            let index = index_of(self.slots.len()).ok_or(ArenaFull)?;
            self.edits.0 = self.edits.0.wrapping_add(1);
            self.slots.push(Slot {
                generation: 0,
                entity: Some(entity),
            });
            Ok(EntityId { index, generation: 0 })
        }
    }

    /// The ids the [`SlotChange::Spawn`]s among `changes` would receive, applied in order (a
    /// [`SlotChange::Remove`] of a live id frees its slot for a later spawn; a stale id changes
    /// nothing). The arena is not changed. Planning stops at the first spawn that finds no index.
    pub fn plan_slots(&self, changes: impl IntoIterator<Item = SlotChange>) -> Vec<EntityId> {
        let mut free = self.free.clone();
        // Slots the plan touched: (generation, live).
        let mut touched: BTreeMap<u32, (u32, bool)> = BTreeMap::new();
        let mut len = self.slots.len();
        let state = |index: u32, touched: &BTreeMap<u32, (u32, bool)>| {
            touched.get(&index).copied().or_else(|| {
                self.slots
                    .get(index as usize)
                    .map(|s| (s.generation, s.entity.is_some()))
            })
        };
        let mut out = Vec::new();
        for change in changes {
            match change {
                SlotChange::Spawn => {
                    let index = match free.pop_first() {
                        Some(index) => index,
                        None => match index_of(len) {
                            Some(index) => {
                                len += 1;
                                index
                            }
                            None => break,
                        },
                    };
                    let generation = state(index, &touched).map_or(0, |s| s.0);
                    touched.insert(index, (generation, true));
                    out.push(EntityId { index, generation });
                }
                SlotChange::Remove(id) if state(id.index, &touched) == Some((id.generation, true)) => {
                    let next = id.generation.saturating_add(1);
                    touched.insert(id.index, (next, false));
                    if next != RETIRED {
                        free.insert(id.index);
                    }
                }
                SlotChange::Remove(_) => {}
            }
        }
        out
    }

    /// An incremental planner over this arena's slots, for a batch that grows one change at a time.
    pub fn spawn_plan(&self) -> SpawnPlan {
        SpawnPlan {
            slots: self
                .slots
                .iter()
                .map(|s| (s.generation, s.entity.is_some()))
                .collect(),
            free: self.free.clone(),
        }
    }

    /// The entity `id` names, if it is live.
    pub fn get(&self, id: EntityId) -> Option<&T> {
        let slot = self.slots.get(id.index as usize)?;
        if slot.generation == id.generation {
            slot.entity.as_ref()
        } else {
            None
        }
    }

    /// The entity `id` names, mutable, if it is live.
    pub fn get_mut(&mut self, id: EntityId) -> Option<&mut T> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation == id.generation {
            slot.entity.as_mut()
        } else {
            None
        }
    }

    /// Whether `id` names a live entity.
    pub fn contains(&self, id: EntityId) -> bool {
        self.get(id).is_some()
    }

    /// Live entities and their ids, in ascending slot order.
    pub fn iter(&self) -> impl Iterator<Item = (EntityId, &T)> {
        self.slots.iter().enumerate().filter_map(|(i, s)| {
            let index = index_of(i)?;
            s.entity.as_ref().map(|e| {
                (
                    EntityId {
                        index,
                        generation: s.generation,
                    },
                    e,
                )
            })
        })
    }

    /// Live entities and their ids, mutable, in ascending slot order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (EntityId, &mut T)> {
        self.slots.iter_mut().enumerate().filter_map(|(i, s)| {
            let index = index_of(i)?;
            let generation = s.generation;
            s.entity.as_mut().map(|e| (EntityId { index, generation }, e))
        })
    }

    /// Live entities, mutable, in ascending slot order.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.slots.iter_mut().filter_map(|s| s.entity.as_mut())
    }

    /// Turn removal capture on or off. While on, [`Arena::remove`] keeps a copy of each removed
    /// entity for [`Arena::take_removed`] (a step's despawn callbacks). Turning it off drops what was
    /// kept.
    pub fn capture_removed(&mut self, on: bool) {
        self.removed = if on { Some(BTreeMap::new()) } else { None };
    }

    /// The entities removed since capture was turned on or last drained, by id; capture stays on.
    pub fn take_removed(&mut self) -> BTreeMap<EntityId, T> {
        match &mut self.removed {
            Some(map) => std::mem::take(map),
            None => BTreeMap::new(),
        }
    }

    /// Write the slot block: the slot count, then per slot its generation, a presence flag and the
    /// entity through `put`. Free and retired slots are written too, so a restore keeps the ids.
    pub fn encode(&self, w: &mut Writer, mut put: impl FnMut(&mut Writer, &T)) {
        w.put_len(self.slots.len());
        for slot in &self.slots {
            w.put_u32(slot.generation);
            match &slot.entity {
                None => w.put_u8(0),
                Some(e) => {
                    w.put_u8(1);
                    put(w, e);
                }
            }
        }
    }

    /// [`Arena::encode`] with a [`Marks`] cut after the count (`count_kind`) and after every slot
    /// (`slot_kind` of its index and slot).
    pub fn encode_marked<K>(
        &self,
        w: &mut Writer,
        marks: &mut Marks<K>,
        count_kind: K,
        mut slot_kind: impl FnMut(u32, &Slot<T>) -> K,
        mut put: impl FnMut(&mut Writer, &T),
    ) {
        w.put_len(self.slots.len());
        marks.cut(w, count_kind);
        for (i, slot) in self.slots.iter().enumerate() {
            w.put_u32(slot.generation);
            match &slot.entity {
                None => w.put_u8(0),
                Some(e) => {
                    w.put_u8(1);
                    put(w, e);
                }
            }
            marks.cut(w, slot_kind(index_of(i).unwrap_or(u32::MAX), slot));
        }
    }

    /// Read a slot block written by [`Arena::encode`]. A count over `max_slots` is
    /// `Invalid("too many entity slots")` and a count the unread bytes cannot hold at
    /// [`MIN_SLOT_BYTES`] each is `Truncated`, both before any slot is allocated.
    pub fn decode(
        r: &mut Reader<'_>,
        max_slots: usize,
        mut read: impl FnMut(&mut Reader<'_>) -> Result<T, Error>,
    ) -> Result<Self, Error> {
        let count = r.bounded_count(max_slots, MIN_SLOT_BYTES, "too many entity slots")?;
        let mut slots = Vec::with_capacity(count);
        for _ in 0..count {
            let generation = r.u32()?;
            let entity = if r.flag()? { Some(read(r)?) } else { None };
            slots.push(Slot { generation, entity });
        }
        Ok(Arena::from_slots(slots))
    }
}

impl<T: Clone> Arena<T> {
    /// Remove the entity `id` names, if it is live. The slot's generation goes up by one (saturating:
    /// a slot that reaches [`RETIRED`] is never reused) and the slot is freed.
    pub fn remove(&mut self, id: EntityId) -> Option<T> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        let entity = slot.entity.take()?;
        self.edits.0 = self.edits.0.wrapping_add(1);
        if let Some(removed) = &mut self.removed {
            removed.insert(id, entity.clone());
        }
        slot.generation = slot.generation.saturating_add(1);
        if slot.generation != RETIRED {
            self.free.insert(id.index);
        }
        Some(entity)
    }
}

/// Incremental id planning for one pending batch: slot metadata only, never entities. Discard it
/// when the batch is applied or the arena changes.
#[derive(Clone, Debug)]
pub struct SpawnPlan {
    slots: Vec<(u32, bool)>,
    free: BTreeSet<u32>,
}

impl SpawnPlan {
    /// Append one change; a [`SlotChange::Spawn`] returns the id it would receive (`None` when every
    /// index is taken). Follows the same slot changes as [`Arena::plan_slots`].
    pub fn push(&mut self, change: SlotChange) -> Option<EntityId> {
        match change {
            SlotChange::Spawn => {
                let index = match self.free.pop_first() {
                    Some(index) => index,
                    None => {
                        let index = index_of(self.slots.len())?;
                        self.slots.push((0, false));
                        index
                    }
                };
                let slot = &mut self.slots[index as usize];
                slot.1 = true;
                Some(EntityId {
                    index,
                    generation: slot.0,
                })
            }
            SlotChange::Remove(id) => {
                if let Some(slot) = self.slots.get_mut(id.index as usize)
                    && *slot == (id.generation, true)
                {
                    *slot = (id.generation.saturating_add(1), false);
                    if slot.0 != RETIRED {
                        self.free.insert(id.index);
                    }
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_at_the_last_generation_is_retired_not_wrapped() {
        let mut arena = Arena::from_slots(vec![Slot {
            generation: RETIRED - 1,
            entity: None,
        }]);
        let last = arena.insert(1u8).unwrap_or(EntityId {
            index: 9,
            generation: 9,
        });
        assert_eq!(
            last,
            EntityId {
                index: 0,
                generation: RETIRED - 1
            }
        );
        assert!(arena.remove(last).is_some());
        assert!(arena.get(last).is_none());
        // The retired slot is skipped: the next entity gets a new slot, never generation 0 of slot 0.
        let next = arena.insert(2).unwrap_or(EntityId {
            index: 9,
            generation: 9,
        });
        assert_eq!(
            next,
            EntityId {
                index: 1,
                generation: 0
            }
        );
        assert!(
            arena
                .get(EntityId {
                    index: 0,
                    generation: 0
                })
                .is_none()
        );
        // Restoring keeps it retired.
        let restored = Arena::from_slots(arena.slots().to_vec());
        assert_eq!(restored.len(), 1);
        assert!(!restored.free.contains(&0));
    }

    #[test]
    fn incremental_planning_keeps_retired_slots_and_stale_handles_out() {
        let arena = Arena::from_slots(vec![
            Slot {
                generation: RETIRED,
                entity: None,
            },
            Slot {
                generation: RETIRED - 1,
                entity: Some(()),
            },
            Slot {
                generation: 4,
                entity: None,
            },
        ]);
        let mut plan = arena.spawn_plan();
        let remove = |generation| SlotChange::Remove(EntityId { index: 1, generation });
        let inputs = [
            remove(0),
            remove(RETIRED - 1),
            remove(RETIRED - 1),
            SlotChange::Spawn,
            SlotChange::Spawn,
        ];
        let planned: Vec<_> = inputs.iter().filter_map(|&i| plan.push(i)).collect();
        assert_eq!(
            planned,
            [
                EntityId {
                    index: 2,
                    generation: 4
                },
                EntityId {
                    index: 3,
                    generation: 0
                }
            ]
        );
        assert_eq!(arena.plan_slots(inputs), planned);
        assert_eq!(arena.len(), 1);
    }

    #[test]
    fn plan_slots_predicts_what_the_changes_then_do() {
        let mut arena = Arena::new();
        let a = arena.insert(0u8).unwrap_or(EntityId {
            index: 9,
            generation: 9,
        });
        let b = arena.insert(0u8).unwrap_or(EntityId {
            index: 9,
            generation: 9,
        });
        let changes = [
            SlotChange::Spawn,
            SlotChange::Remove(a),
            SlotChange::Spawn,
            SlotChange::Remove(a),
            SlotChange::Spawn,
            SlotChange::Remove(b),
            SlotChange::Spawn,
        ];
        let planned = arena.plan_slots(changes);
        // Apply the same changes for real and compare.
        let mut real = arena.clone();
        let mut got = Vec::new();
        for c in changes {
            match c {
                SlotChange::Spawn => got.extend(real.insert(1).ok()),
                SlotChange::Remove(id) => {
                    real.remove(id);
                }
            }
        }
        assert_eq!(planned, got);
        assert_eq!(
            planned[1],
            EntityId {
                index: 0,
                generation: 1
            },
            "freed slot comes back one generation on"
        );
        assert_eq!(arena.len(), 2, "planning changes nothing");
    }

    #[test]
    fn removal_capture_keeps_removed_entities_until_drained() {
        let mut arena = Arena::new();
        let a = arena.insert("a").unwrap_or(EntityId {
            index: 9,
            generation: 9,
        });
        arena.capture_removed(true);
        assert_eq!(arena.remove(a), Some("a"));
        assert_eq!(arena.remove(a), None, "a stale id removes nothing");
        assert_eq!(
            arena.take_removed().into_iter().collect::<Vec<_>>(),
            vec![(a, "a")]
        );
        assert!(arena.take_removed().is_empty());
        assert_eq!(arena.edits(), 2);
    }

    #[test]
    fn slot_block_round_trips_and_refuses_a_hostile_count() {
        let mut arena = Arena::new();
        let a = arena.insert(7u8).unwrap_or(EntityId {
            index: 9,
            generation: 9,
        });
        arena.insert(8).ok();
        arena.remove(a);
        let mut w = Writer::new();
        arena.encode(&mut w, |w, v| w.put_u8(*v));
        let bytes = w.finish().unwrap_or_default();
        assert_eq!(bytes, [2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 8]);
        let back = Arena::decode(&mut Reader::new(&bytes), 2, |r| r.u8());
        assert_eq!(back.as_ref().map(|b| b.slots()), Ok(arena.slots()));
        assert_eq!(
            Arena::decode(&mut Reader::new(&bytes), 1, |r| r.u8()).err(),
            Some(Error::Invalid("too many entity slots"))
        );
        let hostile = [0xff, 0xff, 0x00, 0x00, 0, 0, 0, 0, 0];
        assert_eq!(
            Arena::decode(&mut Reader::new(&hostile), usize::MAX, |r| r.u8()).err(),
            Some(Error::Truncated)
        );
    }
}
