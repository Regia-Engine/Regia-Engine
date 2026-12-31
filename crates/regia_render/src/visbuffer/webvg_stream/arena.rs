// SPDX-License-Identifier: MPL-2.0
//! 4 KiB-slot contiguous GPU page arena allocator with deterministic frame-counter LRU eviction
//! and protected-cut refusal (`docs/specs/147-web-virtual-geometry.md` § 4.3, ADR-15788).
//!
//! This arena is separate from the native visibility buffer's cluster arena (ADR-353) and
//! holds no WebGPU device handles. Callers pass an explicit monotonically increasing
//! `frame: u64` counter; the arena never reads a wall clock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::WebvgStreamError;

/// Granularity of every arena allocation slot in bytes (4 KiB).
pub const WEBVG_ARENA_SLOT_BYTES: u32 = 4096;

/// Default demo arena capacity for the mid-laptop tier (32 MiB = 8 192 slots, spec 147 § 4.3).
pub const WEBVG_ARENA_DEFAULT_LAPTOP_SLOTS: u32 = 8192;

/// Default demo arena capacity for the phone tier (16 MiB = 4 096 slots, spec 147 § 4.3).
pub const WEBVG_ARENA_DEFAULT_PHONE_SLOTS: u32 = 4096;

/// Number of contiguous 4 KiB slots needed to hold `decoded_bytes` (`ceil(decoded_bytes / 4096)`).
#[must_use]
pub const fn slots_for_decoded_bytes(decoded_bytes: u32) -> u32 {
    decoded_bytes.div_ceil(WEBVG_ARENA_SLOT_BYTES)
}

/// Set of page IDs protected from eviction: the current LOD cut plus every page holding its
/// DAG ancestors (spec 147 § 4.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebvgProtectedSet {
    pages: BTreeSet<u32>,
}

impl WebvgProtectedSet {
    /// Creates an empty protected set.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pages: BTreeSet::new(),
        }
    }

    /// Creates a protected set directly from an iterator of page IDs.
    #[must_use]
    pub fn from_pages(pages: impl IntoIterator<Item = u32>) -> Self {
        Self {
            pages: pages.into_iter().collect(),
        }
    }

    /// Builds a protected set containing every page in `cut` plus all transitive DAG ancestors
    /// discovered by calling `ancestors_of(page_id)`. Cycles in the ancestor graph are ignored
    /// via a visited set.
    #[must_use]
    pub fn from_cut_and_ancestors<F, I>(cut: impl IntoIterator<Item = u32>, ancestors_of: F) -> Self
    where
        F: Fn(u32) -> I,
        I: IntoIterator<Item = u32>,
    {
        let mut pages = BTreeSet::new();
        let mut queue = VecDeque::new();
        for page_id in cut {
            if pages.insert(page_id) {
                queue.push_back(page_id);
            }
        }
        while let Some(page_id) = queue.pop_front() {
            for ancestor in ancestors_of(page_id) {
                if pages.insert(ancestor) {
                    queue.push_back(ancestor);
                }
            }
        }
        Self { pages }
    }

    /// Adds `page_id` to the protected set. Returns `true` if newly inserted.
    pub fn insert(&mut self, page_id: u32) -> bool {
        self.pages.insert(page_id)
    }

    /// Returns `true` when `page_id` is protected from eviction.
    #[must_use]
    pub fn contains(&self, page_id: u32) -> bool {
        self.pages.contains(&page_id)
    }

    /// Number of protected pages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pages.len()
    }

    /// Returns `true` when no pages are protected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Iterates over protected page IDs in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.pages.iter().copied()
    }
}

/// Allocation record of one resident page in [`WebvgPageArena`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgArenaAllocation {
    /// Resident page identifier.
    pub page_id: u32,
    /// First 4 KiB slot index occupied by the page.
    pub first_slot: u32,
    /// Contiguous 4 KiB slots occupied (`slots_for_decoded_bytes(decoded_bytes)`).
    pub slot_count: u32,
    /// Byte offset inside the backing GPU storage buffer (`first_slot * 4096`).
    pub byte_offset: u64,
    /// Allocated capacity in bytes (`slot_count * 4096`).
    pub byte_capacity: u64,
    /// Exact decoded payload size in bytes before 4 KiB slot rounding.
    pub decoded_bytes: u32,
    /// Most recent caller-supplied frame counter on which this page was inserted or touched.
    pub last_frame: u64,
}

/// Outcome of [`WebvgPageArena::insert`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebvgArenaInsert {
    /// Placement of the inserted (or touched) page.
    pub allocation: WebvgArenaAllocation,
    /// Unprotected pages evicted in exact LRU order (`(frame, page_id)` ascending) to make room.
    pub evicted: Vec<u32>,
    /// `true` when `page_id` was already resident with matching `decoded_bytes` and only touched.
    pub already_resident: bool,
}

/// Occupancy and eviction counters for [`WebvgPageArena`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebvgArenaStats {
    /// Total 4 KiB slots in the arena.
    pub total_slots: u32,
    /// Currently allocated 4 KiB slots.
    pub used_slots: u32,
    /// Currently free 4 KiB slots.
    pub free_slots: u32,
    /// Total arena buffer capacity in bytes (`total_slots * 4096`).
    pub capacity_bytes: u64,
    /// Currently allocated bytes (`used_slots * 4096`).
    pub used_bytes: u64,
    /// Number of resident pages.
    pub resident_pages: u32,
    /// Cumulative unprotected pages evicted since arena creation.
    pub evictions: u64,
    /// Cumulative `webvg_arena_exhausted` refusals since arena creation.
    pub exhaustion_count: u64,
    /// Cumulative drops of protected pages (invariant: always `0`).
    pub protected_drops: u64,
}

/// Cloneable best-fit coalescing free list over `0..capacity` contiguous 4 KiB slots.
#[derive(Clone, Debug)]
struct SlotFreeList {
    free: BTreeMap<u32, u32>,
    capacity: u32,
    free_slots: u32,
}

impl SlotFreeList {
    fn new(capacity: u32) -> Self {
        let mut free = BTreeMap::new();
        if capacity > 0 {
            free.insert(0, capacity);
        }
        Self {
            free,
            capacity,
            free_slots: capacity,
        }
    }

    fn alloc(&mut self, len: u32) -> Option<u32> {
        if len == 0 {
            return Some(0);
        }
        let (&start, &have) = self
            .free
            .iter()
            .filter(|&(_, &have)| have >= len)
            .min_by_key(|&(&start, &have)| (have, start))?;
        self.free.remove(&start);
        if have > len {
            self.free.insert(start + len, have - len);
        }
        self.free_slots -= len;
        Some(start)
    }

    fn free(&mut self, start: u32, len: u32) {
        if len == 0 {
            return;
        }
        debug_assert!(start.checked_add(len).is_some_and(|end| end <= self.capacity));
        self.free_slots += len;
        let mut merged_start = start;
        let mut merged_len = len;
        if let Some((&prev_start, &prev_len)) = self.free.range(..merged_start).next_back()
            && prev_start + prev_len == merged_start
        {
            self.free.remove(&prev_start);
            merged_start = prev_start;
            merged_len += prev_len;
        }
        if let Some(&next_len) = self.free.get(&(merged_start + merged_len)) {
            self.free.remove(&(merged_start + merged_len));
            merged_len += next_len;
        }
        self.free.insert(merged_start, merged_len);
    }

    fn max_contiguous(&self) -> u32 {
        self.free.values().copied().max().unwrap_or(0)
    }
}

/// Pure 4 KiB-granular GPU page arena with LRU eviction and protected-cut refusal
/// (spec 147 § 4.3).
#[derive(Clone, Debug)]
pub struct WebvgPageArena {
    free: SlotFreeList,
    resident: BTreeMap<u32, WebvgArenaAllocation>,
    evictions: u64,
    exhaustion_count: u64,
    protected_drops: u64,
}

impl WebvgPageArena {
    /// Creates an empty arena of `slot_count` 4 KiB slots (`slot_count * 4096` bytes).
    #[must_use]
    pub fn new(slot_count: u32) -> Self {
        Self {
            free: SlotFreeList::new(slot_count),
            resident: BTreeMap::new(),
            evictions: 0,
            exhaustion_count: 0,
            protected_drops: 0,
        }
    }

    /// Creates an arena sized to the spec 147 § 4.3 mid-laptop default (32 MiB = 8 192 slots).
    #[must_use]
    pub fn laptop_default() -> Self {
        Self::new(WEBVG_ARENA_DEFAULT_LAPTOP_SLOTS)
    }

    /// Creates an arena sized to the spec 147 § 4.3 phone default (16 MiB = 4 096 slots).
    #[must_use]
    pub fn phone_default() -> Self {
        Self::new(WEBVG_ARENA_DEFAULT_PHONE_SLOTS)
    }

    /// Total 4 KiB slots configured for this arena.
    #[must_use]
    pub const fn slot_count(&self) -> u32 {
        self.free.capacity
    }

    /// Returns `true` if `page_id` is currently resident.
    #[must_use]
    pub fn contains(&self, page_id: u32) -> bool {
        self.resident.contains_key(&page_id)
    }

    /// Looks up the current allocation of `page_id`, if resident.
    #[must_use]
    pub fn get(&self, page_id: u32) -> Option<WebvgArenaAllocation> {
        self.resident.get(&page_id).copied()
    }

    /// Returns every resident `page_id` in ascending order.
    #[must_use]
    pub fn resident_page_ids(&self) -> Vec<u32> {
        self.resident.keys().copied().collect()
    }

    /// Updates `last_frame` for a resident page, returning its updated allocation if present.
    pub fn touch(&mut self, page_id: u32, frame: u64) -> Option<WebvgArenaAllocation> {
        let entry = self.resident.get_mut(&page_id)?;
        entry.last_frame = frame;
        Some(*entry)
    }

    /// Updates `last_frame` for every resident page in `page_ids`.
    pub fn touch_many(&mut self, page_ids: impl IntoIterator<Item = u32>, frame: u64) {
        for page_id in page_ids {
            let _ = self.touch(page_id, frame);
        }
    }

    /// Inserts `page_id` (requiring `ceil(decoded_bytes / 4096)` contiguous slots) at `frame`,
    /// evicting unprotected pages in ascending `(last_frame, page_id)` order if necessary.
    ///
    /// Never evicts any page in `protected`. If no sequence of unprotected evictions yields a
    /// contiguous run of the required slot count, returns [`WebvgStreamError::ArenaExhausted`]
    /// (`webvg_arena_exhausted`) without dropping any resident page (protected or unprotected).
    ///
    /// # Errors
    ///
    /// - [`WebvgStreamError::Decode`] when `decoded_bytes == 0`.
    /// - [`WebvgStreamError::ArenaExhausted`] when the protected set leaves insufficient
    ///   contiguous slots.
    pub fn insert(
        &mut self,
        page_id: u32,
        decoded_bytes: u32,
        frame: u64,
        protected: &WebvgProtectedSet,
    ) -> Result<WebvgArenaInsert, WebvgStreamError> {
        let _span = tracing::trace_span!("webvg_arena_insert", page_id, decoded_bytes, frame).entered();

        if decoded_bytes == 0 {
            return Err(WebvgStreamError::Decode {
                page_id,
                detail: "decoded_bytes must be non-zero".to_owned(),
            });
        }
        let needed_slots = slots_for_decoded_bytes(decoded_bytes);

        if let Some(existing) = self.resident.get_mut(&page_id)
            && existing.decoded_bytes == decoded_bytes
        {
            existing.last_frame = frame;
            return Ok(WebvgArenaInsert {
                allocation: *existing,
                evicted: Vec::new(),
                already_resident: true,
            });
        }

        if needed_slots > self.free.capacity {
            self.exhaustion_count += 1;
            return Err(WebvgStreamError::ArenaExhausted {
                page_id,
                needed_slots,
                max_contiguous_free_slots: self.free.max_contiguous(),
                total_slots: self.free.capacity,
            });
        }

        // Simulate allocation on a cloned free list before mutating live residency so an
        // exhaustion refusal drops nothing.
        let mut sim_free = self.free.clone();
        let replacing_existing = self.resident.get(&page_id).copied();
        if let Some(prev) = replacing_existing {
            sim_free.free(prev.first_slot, prev.slot_count);
        }

        let mut victims_to_evict = Vec::new();
        if sim_free.max_contiguous() < needed_slots {
            let mut candidates: Vec<WebvgArenaAllocation> = self
                .resident
                .values()
                .copied()
                .filter(|alloc| alloc.page_id != page_id && !protected.contains(alloc.page_id))
                .collect();
            candidates.sort_by_key(|alloc| (alloc.last_frame, alloc.page_id));

            for candidate in candidates {
                sim_free.free(candidate.first_slot, candidate.slot_count);
                victims_to_evict.push(candidate.page_id);
                if sim_free.max_contiguous() >= needed_slots {
                    break;
                }
            }
        }

        let Some(first_slot) = sim_free.alloc(needed_slots) else {
            self.exhaustion_count += 1;
            return Err(WebvgStreamError::ArenaExhausted {
                page_id,
                needed_slots,
                max_contiguous_free_slots: sim_free.max_contiguous(),
                total_slots: self.free.capacity,
            });
        };

        // Commit the validated plan.
        if let Some(prev) = replacing_existing {
            self.resident.remove(&prev.page_id);
            self.free.free(prev.first_slot, prev.slot_count);
        }
        for &victim_id in &victims_to_evict {
            debug_assert!(!protected.contains(victim_id));
            if let Some(victim) = self.resident.remove(&victim_id) {
                self.free.free(victim.first_slot, victim.slot_count);
                self.evictions += 1;
            }
        }
        let committed_slot = self.free.alloc(needed_slots);
        debug_assert_eq!(committed_slot, Some(first_slot));
        let slot = committed_slot.unwrap_or(first_slot);

        let allocation = WebvgArenaAllocation {
            page_id,
            first_slot: slot,
            slot_count: needed_slots,
            byte_offset: u64::from(slot) * u64::from(WEBVG_ARENA_SLOT_BYTES),
            byte_capacity: u64::from(needed_slots) * u64::from(WEBVG_ARENA_SLOT_BYTES),
            decoded_bytes,
            last_frame: frame,
        };
        self.resident.insert(page_id, allocation);

        Ok(WebvgArenaInsert {
            allocation,
            evicted: victims_to_evict,
            already_resident: false,
        })
    }

    /// Atomically reserves every `(page_id, decoded_bytes)` in `cut_pages` at `frame` while
    /// protecting both `protected` and every page in `cut_pages`.
    ///
    /// If the full cut cannot fit, restores the arena to its state prior to the call (dropping
    /// nothing protected), increments `exhaustion_count`, and returns
    /// [`WebvgStreamError::ArenaExhausted`] so the caller can coarsen the cut and retry.
    ///
    /// # Errors
    ///
    /// Propagates [`WebvgStreamError::Decode`] or [`WebvgStreamError::ArenaExhausted`].
    pub fn reserve_cut(
        &mut self,
        cut_pages: &[(u32, u32)],
        frame: u64,
        protected: &WebvgProtectedSet,
    ) -> Result<Vec<WebvgArenaInsert>, WebvgStreamError> {
        let _span = tracing::trace_span!("webvg_arena_reserve_cut", pages = cut_pages.len(), frame).entered();
        let mut combined_protected = protected.clone();
        for &(page_id, _) in cut_pages {
            combined_protected.insert(page_id);
        }

        let mut staging = self.clone();
        let mut results = Vec::with_capacity(cut_pages.len());
        for &(page_id, decoded_bytes) in cut_pages {
            match staging.insert(page_id, decoded_bytes, frame, &combined_protected) {
                Ok(outcome) => results.push(outcome),
                Err(err) => {
                    if matches!(err, WebvgStreamError::ArenaExhausted { .. }) {
                        self.exhaustion_count += 1;
                    }
                    return Err(err);
                }
            }
        }
        *self = staging;
        Ok(results)
    }

    /// Explicitly removes a single resident page and returns its freed slots to the arena.
    pub fn remove(&mut self, page_id: u32) -> Option<WebvgArenaAllocation> {
        let removed = self.resident.remove(&page_id)?;
        self.free.free(removed.first_slot, removed.slot_count);
        Some(removed)
    }

    /// Drops every resident page and resets the slot free list (used when disabling web virtual
    /// geometry via `render.set_webvg { enabled: false }`).
    pub fn clear(&mut self) {
        self.resident.clear();
        self.free = SlotFreeList::new(self.free.capacity);
    }

    /// Returns a snapshot of arena occupancy and eviction counters.
    #[must_use]
    pub fn stats(&self) -> WebvgArenaStats {
        let total_slots = self.free.capacity;
        let free_slots = self.free.free_slots;
        let used_slots = total_slots.saturating_sub(free_slots);
        WebvgArenaStats {
            total_slots,
            used_slots,
            free_slots,
            capacity_bytes: u64::from(total_slots) * u64::from(WEBVG_ARENA_SLOT_BYTES),
            used_bytes: u64::from(used_slots) * u64::from(WEBVG_ARENA_SLOT_BYTES),
            resident_pages: self.resident.len() as u32,
            evictions: self.evictions,
            exhaustion_count: self.exhaustion_count,
            protected_drops: self.protected_drops,
        }
    }

    /// Number of times a protected page was dropped (invariant: always `0`).
    #[must_use]
    pub const fn protected_drops(&self) -> u64 {
        self.protected_drops
    }
}
