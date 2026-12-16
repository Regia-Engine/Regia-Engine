// SPDX-License-Identifier: MPL-2.0
//! Per-sample terrain region mask ([`RegionMask`] and [`TerrainRegionMask`]): limits later
//! terrain sculpt and paint strokes to the painted region.
//!
//! When no sample is painted (`!mask.is_active()`), strokes are unrestricted (`weight == 1.0`
//! everywhere). Once at least one sample is non-zero, each sample's brush coverage is multiplied
//! by `mask_byte / 255.0`, leaving samples where the mask is zero untouched bit for bit.

use glam::{IVec2, UVec2};
use regia_app::prelude::*;

use crate::brush::{StrokeSample, StrokeSource, StrokeTarget};
use crate::deform::DirtyRect;

/// Largest accepted region mask side in samples (matches the terrain heightmap limit).
pub const MAX_REGION_MASK_SIDE: u32 = 16_384;

/// A single-channel `0..=255` selection mask aligned with a terrain's sample grid.
///
/// An all-zero mask is inactive (`is_active() == false`) and leaves all strokes unrestricted.
/// Any non-zero mask restricts sculpt and paint strokes to the masked samples, scaling coverage
/// by `sample / 255.0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionMask {
    width: u32,
    height: u32,
    data: Vec<u8>,
    active_count: u64,
    /// Non-zero samples per row, kept in step with `data` so [`Self::bounds`] costs
    /// `O(width + height)` instead of a full-grid scan.
    row_counts: Vec<u32>,
    /// Non-zero samples per column (see `row_counts`).
    col_counts: Vec<u32>,
}

impl RegionMask {
    /// Creates an empty (inactive) region mask of `width × height` samples.
    ///
    /// Returns `None` when either dimension is 0 or exceeds [`MAX_REGION_MASK_SIDE`].
    #[must_use]
    pub fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 || width > MAX_REGION_MASK_SIDE || height > MAX_REGION_MASK_SIDE {
            return None;
        }
        let len = (width as usize).checked_mul(height as usize)?;
        Some(Self {
            width,
            height,
            data: vec![0; len],
            active_count: 0,
            row_counts: vec![0; height as usize],
            col_counts: vec![0; width as usize],
        })
    }

    /// Builds a region mask from raw row-major bytes (`data.len() == width * height`).
    #[must_use]
    pub fn from_bytes(width: u32, height: u32, data: Vec<u8>) -> Option<Self> {
        if width == 0 || height == 0 || width > MAX_REGION_MASK_SIDE || height > MAX_REGION_MASK_SIDE {
            return None;
        }
        let len = (width as usize).checked_mul(height as usize)?;
        if data.len() != len {
            return None;
        }
        let mut mask = Self {
            width,
            height,
            data,
            active_count: 0,
            row_counts: vec![0; height as usize],
            col_counts: vec![0; width as usize],
        };
        mask.recount();
        Some(mask)
    }

    /// Columns in the mask grid.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Rows in the mask grid.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Grid dimensions `(columns, rows)`.
    #[must_use]
    pub fn dimensions(&self) -> UVec2 {
        UVec2::new(self.width, self.height)
    }

    /// `true` when at least one sample is non-zero (strokes are restricted to the masked region).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active_count > 0
    }

    /// Number of samples whose mask value is greater than zero.
    #[must_use]
    pub fn masked_samples(&self) -> u64 {
        self.active_count
    }

    /// Raw row-major mask bytes.
    #[must_use]
    pub fn samples(&self) -> &[u8] {
        &self.data
    }

    /// Mask byte at `(col, row)`, or `0` outside the grid.
    #[must_use]
    pub fn get(&self, col: u32, row: u32) -> u8 {
        if col >= self.width || row >= self.height {
            return 0;
        }
        self.data
            .get(row as usize * self.width as usize + col as usize)
            .copied()
            .unwrap_or(0)
    }

    /// Sets the mask byte at `(col, row)`. Returns `true` when the stored value changed.
    pub fn set(&mut self, col: u32, row: u32, value: u8) -> bool {
        if col >= self.width || row >= self.height {
            return false;
        }
        let idx = row as usize * self.width as usize + col as usize;
        let Some(slot) = self.data.get_mut(idx) else {
            return false;
        };
        let old = *slot;
        if old == value {
            return false;
        }
        *slot = value;
        let (r, c) = (row as usize, col as usize);
        if old == 0 && value > 0 {
            self.active_count += 1;
            if let Some(n) = self.row_counts.get_mut(r) {
                *n += 1;
            }
            if let Some(n) = self.col_counts.get_mut(c) {
                *n += 1;
            }
        } else if old > 0 && value == 0 {
            self.active_count = self.active_count.saturating_sub(1);
            if let Some(n) = self.row_counts.get_mut(r) {
                *n = n.saturating_sub(1);
            }
            if let Some(n) = self.col_counts.get_mut(c) {
                *n = n.saturating_sub(1);
            }
        }
        true
    }

    /// Rebuilds `active_count` and the per-row / per-column occupancy from `data`.
    fn recount(&mut self) {
        self.row_counts.iter_mut().for_each(|n| *n = 0);
        self.col_counts.iter_mut().for_each(|n| *n = 0);
        let mut active = 0u64;
        for (row, row_count) in self
            .data
            .chunks(self.width as usize)
            .zip(self.row_counts.iter_mut())
        {
            for (&v, col_count) in row.iter().zip(self.col_counts.iter_mut()) {
                if v > 0 {
                    *row_count += 1;
                    *col_count += 1;
                    active += 1;
                }
            }
        }
        self.active_count = active;
    }

    /// Effective stroke weight in `0.0..=1.0` at `position`.
    ///
    /// Returns `1.0` everywhere when the mask is inactive (all zero). When active, returns
    /// `byte / 255.0` inside the grid and `0.0` outside.
    #[must_use]
    pub fn weight(&self, position: IVec2) -> f32 {
        if !self.is_active() {
            return 1.0;
        }
        if position.x < 0
            || position.y < 0
            || position.x as u32 >= self.width
            || position.y as u32 >= self.height
        {
            return 0.0;
        }
        f32::from(self.get(position.x as u32, position.y as u32)) / 255.0
    }

    /// Tight bounding rectangle of non-zero samples, or `None` when inactive.
    ///
    /// Reads the per-row and per-column occupancy counts, so it costs `O(width + height)` and is
    /// cheap enough for the per-frame viewport overlay.
    #[must_use]
    pub fn bounds(&self) -> Option<DirtyRect> {
        if !self.is_active() {
            return None;
        }
        let first = |counts: &[u32]| counts.iter().position(|&n| n > 0);
        let last = |counts: &[u32]| counts.iter().rposition(|&n| n > 0);
        Some(DirtyRect {
            col_start: first(&self.col_counts)? as u32,
            col_end: last(&self.col_counts)? as u32 + 1,
            row_start: first(&self.row_counts)? as u32,
            row_end: last(&self.row_counts)? as u32 + 1,
        })
    }

    /// Tight bounding rectangle found by scanning every sample (reference for [`Self::bounds`]).
    #[cfg(test)]
    fn scan_bounds(&self) -> Option<DirtyRect> {
        let mut rect: Option<DirtyRect> = None;
        for (r, row) in self.data.chunks(self.width as usize).enumerate() {
            for (c, &v) in row.iter().enumerate() {
                if v == 0 {
                    continue;
                }
                let (c, r) = (c as u32, r as u32);
                rect = Some(match rect {
                    None => DirtyRect {
                        col_start: c,
                        col_end: c + 1,
                        row_start: r,
                        row_end: r + 1,
                    },
                    Some(b) => DirtyRect {
                        col_start: b.col_start.min(c),
                        col_end: b.col_end.max(c + 1),
                        row_start: b.row_start.min(r),
                        row_end: b.row_end.max(r + 1),
                    },
                });
            }
        }
        rect
    }

    /// Inverts every sample (`v -> 255 - v`).
    pub fn invert(&mut self) {
        for v in &mut self.data {
            *v = 255 - *v;
        }
        self.recount();
    }

    /// Clears every sample to `0` and returns the previously non-zero `(position, value)` pairs
    /// for exact undo restoration.
    pub fn clear(&mut self) -> Vec<(IVec2, u8)> {
        if !self.is_active() {
            return Vec::new();
        }
        let mut prev = Vec::new();
        for r in 0..self.height {
            let row_start = r as usize * self.width as usize;
            for c in 0..self.width {
                let slot = &mut self.data[row_start + c as usize];
                if *slot > 0 {
                    prev.push((IVec2::new(c as i32, r as i32), *slot));
                    *slot = 0;
                }
            }
        }
        self.active_count = 0;
        self.row_counts.iter_mut().for_each(|n| *n = 0);
        self.col_counts.iter_mut().for_each(|n| *n = 0);
        prev
    }

    /// Sets every sample inside the rectangle `[col..col+w, row..row+h]` to `value`, returning
    /// the changed samples for undo.
    pub fn set_rect(&mut self, col: u32, row: u32, w: u32, h: u32, value: u8) -> Vec<StrokeSample<u8>> {
        let col_end = col.saturating_add(w).min(self.width);
        let row_end = row.saturating_add(h).min(self.height);
        let mut changed = Vec::new();
        for r in row.min(self.height)..row_end {
            for c in col.min(self.width)..col_end {
                let before = self.get(c, r);
                if self.set(c, r, value) {
                    changed.push(StrokeSample {
                        position: IVec2::new(c as i32, r as i32),
                        before,
                        after: value,
                    });
                }
            }
        }
        changed
    }
}

impl StrokeSource<u8> for RegionMask {
    fn size(&self) -> UVec2 {
        self.dimensions()
    }

    fn read(&self, position: IVec2) -> Option<u8> {
        if position.x < 0
            || position.y < 0
            || position.x as u32 >= self.width
            || position.y as u32 >= self.height
        {
            return None;
        }
        Some(self.get(position.x as u32, position.y as u32))
    }
}

impl StrokeTarget<u8> for RegionMask {
    fn write(&mut self, position: IVec2, value: u8) {
        if position.x >= 0 && position.y >= 0 {
            self.set(position.x as u32, position.y as u32, value);
        }
    }
}

/// ECS component holding a terrain entity's session region mask.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct TerrainRegionMask(pub RegionMask);

/// One undoable edit to a [`RegionMask`].
#[derive(Clone, Debug, PartialEq)]
pub enum RegionMaskUndo {
    /// Per-sample changes from a mask brush stroke or rectangle fill.
    Samples(Vec<StrokeSample<u8>>),
    /// Self-inverting full-grid invert (`v -> 255 - v`).
    Invert,
    /// Clearing a mask, storing only the previously non-zero samples.
    Clear(Vec<(IVec2, u8)>),
}

impl RegionMaskUndo {
    /// `true` when this edit changed no samples.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Samples(s) => s.is_empty(),
            Self::Invert => false,
            Self::Clear(prev) => prev.is_empty(),
        }
    }

    /// Number of samples changed by this edit (for `Invert`, pass the grid sample count).
    #[must_use]
    pub fn changed(&self, total_samples: u64) -> u64 {
        match self {
            Self::Samples(s) => s.len() as u64,
            Self::Invert => total_samples,
            Self::Clear(prev) => prev.len() as u64,
        }
    }

    /// Reverts the edit on `mask`.
    pub fn undo(&self, mask: &mut RegionMask) {
        match self {
            Self::Samples(samples) => {
                for s in samples {
                    if s.position.x >= 0 && s.position.y >= 0 {
                        mask.set(s.position.x as u32, s.position.y as u32, s.before);
                    }
                }
            }
            Self::Invert => mask.invert(),
            Self::Clear(prev) => {
                for &(pos, val) in prev {
                    if pos.x >= 0 && pos.y >= 0 {
                        mask.set(pos.x as u32, pos.y as u32, val);
                    }
                }
            }
        }
    }

    /// Re-applies the edit on `mask`.
    pub fn redo(&self, mask: &mut RegionMask) {
        match self {
            Self::Samples(samples) => {
                for s in samples {
                    if s.position.x >= 0 && s.position.y >= 0 {
                        mask.set(s.position.x as u32, s.position.y as u32, s.after);
                    }
                }
            }
            Self::Invert => mask.invert(),
            Self::Clear(prev) => {
                for &(pos, _) in prev {
                    if pos.x >= 0 && pos.y >= 0 {
                        mask.set(pos.x as u32, pos.y as u32, 0);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_mask_is_inactive_and_unrestricted() {
        let mask = RegionMask::new(8, 8).expect("8x8 mask");
        assert!(!mask.is_active());
        assert_eq!(mask.masked_samples(), 0);
        assert_eq!(mask.bounds(), None);
        assert_eq!(mask.weight(IVec2::new(3, 3)), 1.0);
        assert_eq!(mask.weight(IVec2::new(99, 99)), 1.0);
        assert!(RegionMask::new(0, 8).is_none());
        assert!(RegionMask::new(MAX_REGION_MASK_SIDE + 1, 1).is_none());
    }

    #[test]
    fn active_mask_weights_invert_clear_and_undo_are_bit_exact() {
        let mut mask = RegionMask::new(8, 6).expect("mask");
        let rect_changes = mask.set_rect(2, 1, 3, 2, 255);
        assert_eq!(rect_changes.len(), 6);
        assert!(mask.is_active());
        assert_eq!(mask.masked_samples(), 6);
        assert_eq!(mask.weight(IVec2::new(2, 1)), 1.0);
        assert_eq!(mask.weight(IVec2::new(0, 0)), 0.0);
        assert_eq!(
            mask.bounds(),
            Some(DirtyRect {
                col_start: 2,
                col_end: 5,
                row_start: 1,
                row_end: 3,
            })
        );

        let before_invert = mask.clone();
        mask.invert();
        assert_eq!(mask.masked_samples(), 48 - 6);
        assert_eq!(mask.weight(IVec2::new(2, 1)), 0.0);
        assert_eq!(mask.weight(IVec2::new(0, 0)), 1.0);
        RegionMaskUndo::Invert.undo(&mut mask);
        assert_eq!(mask, before_invert);

        let clear_undo = RegionMaskUndo::Clear(mask.clear());
        assert!(!mask.is_active());
        assert_eq!(mask.masked_samples(), 0);
        clear_undo.undo(&mut mask);
        assert_eq!(mask, before_invert);
        clear_undo.redo(&mut mask);
        assert!(!mask.is_active());

        let rect_undo = RegionMaskUndo::Samples(rect_changes);
        rect_undo.redo(&mut mask);
        assert_eq!(mask, before_invert);
        rect_undo.undo(&mut mask);
        assert!(!mask.is_active());
    }

    #[test]
    fn occupancy_bounds_match_full_scan_through_every_edit() {
        let mut mask = RegionMask::new(37, 23).expect("mask");
        let mut state = 0x9e37_79b9_u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let check = |mask: &RegionMask| {
            assert_eq!(mask.bounds(), mask.scan_bounds());
            let active = mask.samples().iter().filter(|&&v| v > 0).count() as u64;
            assert_eq!(mask.masked_samples(), active);
        };
        for step in 0..400u32 {
            let (c, r) = (next() % 40, next() % 26);
            match step % 50 {
                17 => mask.invert(),
                33 => {
                    let undo = RegionMaskUndo::Clear(mask.clear());
                    check(&mask);
                    if next() % 2 == 0 {
                        undo.undo(&mut mask);
                    }
                }
                41 => {
                    let undo =
                        RegionMaskUndo::Samples(mask.set_rect(c, r, next() % 9 + 1, next() % 7 + 1, 0));
                    check(&mask);
                    undo.undo(&mut mask);
                }
                _ => {
                    let value = if next() % 3 == 0 {
                        0
                    } else {
                        (next() % 255 + 1) as u8
                    };
                    mask.set(c, r, value);
                }
            }
            check(&mask);
        }
        // Edge samples cleared one by one shrink the bounds exactly.
        let mut edge = RegionMask::new(16, 16).expect("mask");
        edge.set_rect(2, 3, 10, 8, 200);
        for c in 2..12 {
            edge.set(c, 3, 0);
            check(&edge);
        }
        assert_eq!(
            edge.bounds(),
            Some(DirtyRect {
                col_start: 2,
                col_end: 12,
                row_start: 4,
                row_end: 11,
            })
        );
        let rebuilt = RegionMask::from_bytes(16, 16, edge.samples().to_vec()).expect("from bytes");
        assert_eq!(rebuilt, edge);
        check(&rebuilt);
    }
}
