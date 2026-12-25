// SPDX-License-Identifier: MPL-2.0
//! GPU uniform table for project-wide shared material values (MAT-07, ADR-14897).
//!
//! All loaded shared parameter sets pack into one uniform buffer (`@group(2) @binding(9)` on the
//! material-graph bind group layout) of [`SHARED_PARAM_TABLE_SLOTS`] `vec4<f32>` entries (16 KiB,
//! within the downlevel uniform buffer limit on all platforms). Slot 0 is reserved as `[0.0; 4]`
//! so an unbound set reads a deterministic zero fallback.
//!
//! Each material graph carries up to [`MAX_SHARED_PARAM_SETS`] set base offsets in
//! `material.shared_bases: vec4<u32>`. Updating values inside a registered set marks only the
//! modified range dirty and uploads it once per frame with `queue.write_buffer`; steady frames
//! with no value edits perform zero uploads and rebuild no pipelines or bind groups.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::surface_graph::{MAX_SHARED_PARAM_SETS, SHARED_PARAM_TABLE_SLOTS};

/// Errors updating [`SharedParamTable`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SharedParamTableError {
    /// A set has more entries than the remaining slots in the 16 KiB shared-parameter table.
    #[error(
        "shared parameter set `{key}` needs {needed} slots, but only {available} remain in the {capacity}-slot table"
    )]
    TableFull {
        /// Set key that could not fit.
        key: String,
        /// Slots requested.
        needed: usize,
        /// Slots currently free.
        available: usize,
        /// Total usable slots (`SHARED_PARAM_TABLE_SLOTS - 1`).
        capacity: usize,
    },
}

/// Allocation record for one registered shared parameter set inside [`SharedParamTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct SetAllocation {
    /// 1-based starting slot in `SharedParamTable::values` (slot 0 is reserved zero).
    base: usize,
    /// Number of active slots (`<= capacity`).
    len: usize,
    /// Contiguous slot reservation owned by this set.
    capacity: usize,
}

/// CPU mirror and dirty-range tracker for the renderer's shared material parameter table.
#[derive(Clone, Debug)]
pub struct SharedParamTable {
    values: Vec<[f32; 4]>,
    sets: BTreeMap<String, SetAllocation>,
    /// Next free slot index (1-based; slot 0 is permanently `[0.0; 4]`).
    next_free: usize,
    /// Half-open `[start, end)` slot range waiting for GPU upload, or `None` when clean.
    dirty_range: Option<(usize, usize)>,
    /// Bumped whenever a set's base offset changes (material `shared_bases` re-resolve).
    layout_epoch: u64,
    /// Total `queue.write_buffer` uploads performed.
    upload_count: u64,
}

impl Default for SharedParamTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedParamTable {
    /// Creates an empty table with slot 0 reserved as zero.
    #[must_use]
    pub fn new() -> Self {
        Self {
            values: vec![[0.0; 4]; SHARED_PARAM_TABLE_SLOTS],
            sets: BTreeMap::new(),
            next_free: 1,
            dirty_range: None,
            layout_epoch: 0,
            upload_count: 0,
        }
    }

    /// Registers or updates the values of shared set `key`.
    ///
    /// If `key` is already registered and its existing reservation fits `values.len()`, its base
    /// offset stays unchanged (no material uniform updates needed) and only modified slots are
    /// marked dirty. Otherwise a new contiguous slice is allocated (repacking freed slots if
    /// needed) and [`Self::layout_epoch`] advances.
    ///
    /// # Errors
    ///
    /// Returns [`SharedParamTableError::TableFull`] if the total slots across all registered sets
    /// would exceed `SHARED_PARAM_TABLE_SLOTS - 1`.
    pub fn register_set(&mut self, key: &str, values: &[[f32; 4]]) -> Result<u32, SharedParamTableError> {
        let needed = values.len();
        if let Some(existing) = self.sets.get_mut(key)
            && needed <= existing.capacity
        {
            let base = existing.base;
            let old_len = existing.len;
            existing.len = needed;
            let mut changed_start: Option<usize> = None;
            let mut changed_end = 0usize;
            for (i, &val) in values.iter().enumerate() {
                let slot = base + i;
                if bits_differ(self.values[slot], val) {
                    self.values[slot] = val;
                    changed_start = Some(changed_start.map_or(slot, |s| s.min(slot)));
                    changed_end = changed_end.max(slot + 1);
                }
            }
            for i in needed..old_len {
                let slot = base + i;
                if bits_differ(self.values[slot], [0.0; 4]) {
                    self.values[slot] = [0.0; 4];
                    changed_start = Some(changed_start.map_or(slot, |s| s.min(slot)));
                    changed_end = changed_end.max(slot + 1);
                }
            }
            if let Some(start) = changed_start {
                self.mark_dirty_range(start, changed_end);
            }
            return Ok(u32::try_from(base).unwrap_or(0));
        }

        if self.next_free + needed > SHARED_PARAM_TABLE_SLOTS {
            self.compact(Some(key));
        }
        let usable = SHARED_PARAM_TABLE_SLOTS - 1;
        let available = SHARED_PARAM_TABLE_SLOTS.saturating_sub(self.next_free);
        if needed > available {
            return Err(SharedParamTableError::TableFull {
                key: key.to_string(),
                needed,
                available,
                capacity: usable,
            });
        }

        let base = self.next_free;
        self.next_free += needed;
        for (i, &val) in values.iter().enumerate() {
            self.values[base + i] = val;
        }
        if needed > 0 {
            self.mark_dirty_range(base, base + needed);
        }
        self.sets.insert(
            key.to_string(),
            SetAllocation {
                base,
                len: needed,
                capacity: needed,
            },
        );
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
        Ok(u32::try_from(base).unwrap_or(0))
    }

    /// Updates one entry slot inside an already-registered set.
    ///
    /// Returns `true` when the slot existed and its bit pattern changed (marking it dirty for the
    /// next frame's GPU upload), and `false` when the set or slot does not exist or already holds
    /// the same value.
    pub fn write_slot(&mut self, key: &str, slot: usize, value: [f32; 4]) -> bool {
        let Some(alloc) = self.sets.get(key) else {
            return false;
        };
        if slot >= alloc.len {
            return false;
        }
        let index = alloc.base + slot;
        if !bits_differ(self.values[index], value) {
            return false;
        }
        self.values[index] = value;
        self.mark_dirty_range(index, index + 1);
        true
    }

    /// Removes `key` from the table and zeros its slots. Returns `true` if it was present.
    pub fn remove_set(&mut self, key: &str) -> bool {
        let Some(alloc) = self.sets.remove(key) else {
            return false;
        };
        if alloc.len > 0 {
            for value in self.values.iter_mut().skip(alloc.base).take(alloc.len) {
                *value = [0.0; 4];
            }
            self.mark_dirty_range(alloc.base, alloc.base + alloc.len);
        }
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
        true
    }

    /// Base slot offset of `key`, or `None` when not registered.
    #[must_use]
    pub fn base_of(&self, key: &str) -> Option<u32> {
        self.sets.get(key).map(|a| u32::try_from(a.base).unwrap_or(0))
    }

    /// Resolves a material graph's up-to-4 set references to GPU base offsets (0 for unset or
    /// missing sets, which point at the reserved zero slot).
    #[must_use]
    pub fn resolve_bases(&self, sets: &[Option<Arc<str>>; MAX_SHARED_PARAM_SETS]) -> [u32; 4] {
        let mut out = [0u32; 4];
        for (slot, set_key) in sets.iter().enumerate() {
            if let Some(key) = set_key.as_deref()
                && let Some(base) = self.base_of(key)
            {
                out[slot] = base;
            }
        }
        out
    }

    /// Marks the entire populated table dirty (e.g. after recreating GPU buffers on shader hot-swap).
    pub fn mark_all_dirty(&mut self) {
        if self.next_free > 1 {
            self.mark_dirty_range(0, self.next_free);
        }
    }

    /// Whether any slot awaits GPU upload.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty_range.is_some()
    }

    /// Number of GPU uploads performed by [`Self::flush`].
    #[must_use]
    pub fn upload_count(&self) -> u64 {
        self.upload_count
    }

    /// Epoch incremented when any set's base offset changes.
    #[must_use]
    pub fn layout_epoch(&self) -> u64 {
        self.layout_epoch
    }

    /// Uploads the dirty slice (if any) through `write` (e.g. `TrackedQueue::write_buffer`) and
    /// clears the dirty range.
    ///
    /// Returns `true` when an upload occurred, `false` when no values changed since the last
    /// flush (zero GPU work on steady frames).
    pub fn flush_with(&mut self, write: impl FnOnce(u64, &[u8])) -> bool {
        let Some((start, end)) = self.dirty_range.take() else {
            return false;
        };
        let end = end.min(SHARED_PARAM_TABLE_SLOTS);
        if start >= end {
            return false;
        }
        let offset = (start * 16) as u64;
        write(offset, bytemuck::cast_slice(&self.values[start..end]));
        self.upload_count = self.upload_count.wrapping_add(1);
        true
    }

    /// Uploads the dirty slice (if any) to `buffer` and clears the dirty range.
    ///
    /// Returns `true` when an upload occurred, `false` when no values changed since the last
    /// flush (zero GPU work on steady frames).
    pub fn flush(&mut self, queue: &wgpu::Queue, buffer: &wgpu::Buffer) -> bool {
        self.flush_with(|offset, bytes| queue.write_buffer(buffer, offset, bytes))
    }

    /// Reads the CPU-mirrored value at `(key, slot)` (diagnostics and tests).
    #[must_use]
    pub fn read_slot(&self, key: &str, slot: usize) -> Option<[f32; 4]> {
        let alloc = self.sets.get(key)?;
        (slot < alloc.len).then(|| self.values[alloc.base + slot])
    }

    fn mark_dirty_range(&mut self, start: usize, end: usize) {
        self.dirty_range = Some(match self.dirty_range {
            Some((cur_start, cur_end)) => (cur_start.min(start), cur_end.max(end)),
            None => (start, end),
        });
    }

    /// Packs all live sets (optionally excluding `skip_key`, which is being reallocated) tightly
    /// starting at slot 1.
    fn compact(&mut self, skip_key: Option<&str>) {
        let mut next_values = vec![[0.0; 4]; SHARED_PARAM_TABLE_SLOTS];
        let mut cursor = 1usize;
        let mut rebuilt = BTreeMap::new();
        for (k, alloc) in &self.sets {
            if skip_key.is_some_and(|s| s == k) {
                continue;
            }
            let base = cursor;
            for i in 0..alloc.len {
                next_values[base + i] = self.values[alloc.base + i];
            }
            cursor += alloc.len;
            rebuilt.insert(
                k.clone(),
                SetAllocation {
                    base,
                    len: alloc.len,
                    capacity: alloc.len,
                },
            );
        }
        self.values = next_values;
        self.sets = rebuilt;
        self.next_free = cursor;
        self.mark_dirty_range(0, SHARED_PARAM_TABLE_SLOTS);
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
    }
}

fn bits_differ(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(b.iter()).any(|(x, y)| x.to_bits() != y.to_bits())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_write_and_dirty_tracking_skips_unchanged_values() {
        let mut table = SharedParamTable::new();
        assert!(!table.is_dirty());
        let base = table
            .register_set("weather", &[[0.25, 0.0, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0]])
            .expect("register");
        assert_eq!(base, 1);
        assert!(table.is_dirty());
        assert_eq!(table.read_slot("weather", 1), Some([1.0, 0.0, 0.0, 0.0]));

        // Simulate flush clearing the dirty range.
        table.dirty_range = None;
        // Writing the exact same value leaves the table clean.
        assert!(!table.write_slot("weather", 1, [1.0, 0.0, 0.0, 0.0]));
        assert!(!table.is_dirty());

        // Writing a new value marks only that slot dirty without moving the base.
        let epoch_before = table.layout_epoch();
        assert!(table.write_slot("weather", 1, [0.0, 1.0, 0.0, 0.0]));
        assert_eq!(table.layout_epoch(), epoch_before);
        assert_eq!(table.dirty_range, Some((2, 3)));
    }

    #[test]
    fn resolve_bases_maps_known_and_unknown_sets() {
        let mut table = SharedParamTable::new();
        let a = table.register_set("a", &[[1.0; 4]; 2]).expect("a");
        let b = table.register_set("b", &[[2.0; 4]; 3]).expect("b");
        let bases = table.resolve_bases(&[
            Some(Arc::from("b")),
            Some(Arc::from("missing")),
            Some(Arc::from("a")),
            None,
        ]);
        assert_eq!(bases, [b, 0, a, 0]);
    }

    #[test]
    fn table_full_returns_error_instead_of_panicking() {
        let mut table = SharedParamTable::new();
        let big = vec![[1.0; 4]; SHARED_PARAM_TABLE_SLOTS];
        assert!(matches!(
            table.register_set("too_big", &big),
            Err(SharedParamTableError::TableFull { .. })
        ));
    }
}
