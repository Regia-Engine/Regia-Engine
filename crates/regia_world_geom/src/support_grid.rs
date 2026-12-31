// SPDX-License-Identifier: MPL-2.0

//! Generic cooked support-grid collider: sparse XZ cells of walkable floor heights, disjoint
//! vertical wall spans, and carved door mouths (ADR-16861).
//!
//! Wraps [`crate::compat::onfoot::PilotGrid`] without forking its stamping or query arithmetic,
//! adding a parameterized cell size, deterministic cooking from raw triangles, floor rectangles,
//! wall boxes and door mouths, a bounds-checked binary codec with a BLAKE3 content hash, and
//! [`DetState`] / [`StateHash`] support. Building rosters and asset paths stay in the host game.

use std::collections::BTreeMap;

use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::state::{DetReader, DetState, DetStateError, DetWriter};
use thiserror::Error;

use crate::compat::onfoot::{DoorCut, MAX_STAMP_POINTS, MAX_WALL_SPANS, PilotCell, PilotGrid, WallSpan};

/// Magic header for a serialized [`CookedSupportGrid`] (`"RGSG"`).
pub const SUPPORT_GRID_MAGIC: [u8; 4] = *b"RGSG";

/// Binary format version of [`CookedSupportGrid`].
pub const SUPPORT_GRID_VERSION: u32 = 1;

/// Maximum cell count accepted when decoding a cooked support grid (bounds memory on corrupt input).
pub const MAX_COOKED_CELLS: usize = 1 << 22;

/// Maximum carved door cuts accepted when decoding a cooked support grid.
pub const MAX_COOKED_DOOR_CUTS: usize = 1 << 16;

/// Errors returned when cooking or decoding a [`CookedSupportGrid`].
#[derive(Clone, Debug, Error, PartialEq)]
pub enum SupportGridError {
    /// A cook parameter (`cell_m`, `floor_match_m`, `capsule_radius_m`, `skin_m`) is out of contract.
    #[error("invalid support-grid parameter `{name}`: {value}")]
    InvalidParam {
        /// Parameter name.
        name: &'static str,
        /// Rejected value.
        value: f32,
    },
    /// Input bytes did not start with [`SUPPORT_GRID_MAGIC`].
    #[error("bad support-grid magic")]
    BadMagic,
    /// Input version did not match [`SUPPORT_GRID_VERSION`].
    #[error("unsupported support-grid version {0}")]
    UnsupportedVersion(u32),
    /// Input ended before the declared payload was complete.
    #[error("unexpected end of support-grid bytes")]
    UnexpectedEof,
    /// Cell count, door-cut count or cook sample count exceeded the safety ceiling.
    #[error("support-grid count {count} exceeds limit {limit}")]
    CountLimit {
        /// Declared count. A cook stops counting at the first sample over the limit.
        count: usize,
        /// Maximum allowed count.
        limit: usize,
    },
    /// Cell coordinates were out of strict ascending order or duplicated.
    #[error("support-grid cells are not strictly sorted")]
    UnsortedCells,
    /// A cell or door cut contained non-finite, inverted, or out-of-range values.
    #[error("corrupt support-grid payload: {0}")]
    CorruptPayload(&'static str),
    /// Unconsumed trailing bytes remained after decoding.
    #[error("trailing bytes in support-grid payload")]
    TrailingBytes,
}

/// Generic geometry inputs for [`cook_support_grid`]. Building tables and asset loaders stay in
/// the host game.
pub struct SupportGridCookInput<'a> {
    /// Grid cell edge length, metres (must be finite and positive).
    pub cell_m: f32,
    /// Drawn floors within this vertical distance of `sim_floor` are dropped, metres (finite, >= 0).
    pub floor_match_m: f32,
    /// Capsule radius used when sizing carved door mouths, metres (finite, > 0).
    pub capsule_radius_m: f32,
    /// Capsule skin margin used when sizing carved door mouths, metres (finite, >= 0).
    pub skin_m: f32,
    /// Raw world- or local-space triangles (`[a, b, c]`) to classify into floors and walls.
    pub triangles: &'a [[[f32; 3]; 3]],
    /// Axis-aligned floor rectangles (`[min_x, max_x, min_z, max_z, y]`).
    pub floor_rects: &'a [[f32; 5]],
    /// Axis-aligned vertical wall boxes (`(min, max)`).
    pub wall_boxes: &'a [([f32; 3], [f32; 3])],
    /// Door leaf slabs (`(min, max)`) carved out of stamped wall spans.
    pub door_mouths: &'a [([f32; 3], [f32; 3])],
    /// Optional simulation floor callback `(x, z, y) -> floor_y` for dropping duplicate drawn floors.
    pub sim_floor: Option<&'a dyn Fn(f32, f32, f32) -> f32>,
}

/// A generic cooked support-grid collider: sparse cells of floors and disjoint wall spans, plus
/// merged door-mouth cuts, wrapping [`PilotGrid`] with its cell size.
#[derive(Clone, Debug, PartialEq)]
pub struct CookedSupportGrid {
    cell_m: f32,
    grid: PilotGrid,
}

impl CookedSupportGrid {
    /// Wrap an already-stamped [`PilotGrid`] built with `cell_m`.
    ///
    /// # Errors
    ///
    /// Returns [`SupportGridError::InvalidParam`] if `cell_m` is not finite and positive.
    pub fn from_pilot_grid(grid: PilotGrid, cell_m: f32) -> Result<Self, SupportGridError> {
        validate_positive("cell_m", cell_m)?;
        Ok(Self { cell_m, grid })
    }

    /// Cell edge length, metres.
    #[inline]
    #[must_use]
    pub const fn cell_m(&self) -> f32 {
        self.cell_m
    }

    /// Borrow the underlying [`PilotGrid`] directly (zero copy).
    #[inline]
    #[must_use]
    pub const fn as_pilot_grid(&self) -> &PilotGrid {
        &self.grid
    }

    /// Consume the wrapper and return the underlying [`PilotGrid`].
    #[inline]
    #[must_use]
    pub fn into_pilot_grid(self) -> PilotGrid {
        self.grid
    }

    /// Number of occupied cells.
    #[inline]
    #[must_use]
    pub fn cell_count(&self) -> usize {
        self.grid.cells.len()
    }

    /// True when the grid has no occupied cells.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.grid.cells.is_empty()
    }

    /// The carved door mouths recorded during cooking.
    #[inline]
    #[must_use]
    pub fn door_cuts(&self) -> &[DoorCut] {
        &self.grid.door_cuts
    }

    /// Serialize into canonical little-endian bytes (`RGSG` v1).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.grid.cells.len() * 24 + self.grid.door_cuts.len() * 25);
        out.extend_from_slice(&SUPPORT_GRID_MAGIC);
        out.extend_from_slice(&SUPPORT_GRID_VERSION.to_le_bytes());
        out.extend_from_slice(&self.cell_m.to_bits().to_le_bytes());
        out.extend_from_slice(&(self.grid.cells.len() as u32).to_le_bytes());
        for (&(ix, iz), cell) in &self.grid.cells {
            out.extend_from_slice(&ix.to_le_bytes());
            out.extend_from_slice(&iz.to_le_bytes());
            let spans = cell.spans();
            let flags = (u8::from(cell.has_floor)) | ((spans.len() as u8) << 1);
            out.push(flags);
            if cell.has_floor {
                out.extend_from_slice(&cell.floor_y.to_bits().to_le_bytes());
            }
            for s in spans {
                out.extend_from_slice(&s.lo.to_bits().to_le_bytes());
                out.extend_from_slice(&s.hi.to_bits().to_le_bytes());
            }
        }
        out.extend_from_slice(&(self.grid.door_cuts.len() as u32).to_le_bytes());
        for cut in &self.grid.door_cuts {
            out.push(u8::from(cut.x_wide));
            for v in [
                cut.leaf[0],
                cut.leaf[1],
                cut.thin[0],
                cut.thin[1],
                cut.y[0],
                cut.y[1],
            ] {
                out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
        }
        out
    }

    /// Decode a canonical byte slice produced by [`Self::to_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`SupportGridError`] on bad magic, unsupported version, truncation, unsorted cells,
    /// invalid floats/spans, count limit violation, or trailing bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SupportGridError> {
        let mut r = ByteCursor::new(bytes);
        let magic = r.take_array::<4>()?;
        if magic != SUPPORT_GRID_MAGIC {
            return Err(SupportGridError::BadMagic);
        }
        let version = r.u32()?;
        if version != SUPPORT_GRID_VERSION {
            return Err(SupportGridError::UnsupportedVersion(version));
        }
        let cell_m = r.f32()?;
        validate_positive("cell_m", cell_m)?;
        let cell_count = r.u32()? as usize;
        if cell_count > MAX_COOKED_CELLS {
            return Err(SupportGridError::CountLimit {
                count: cell_count,
                limit: MAX_COOKED_CELLS,
            });
        }
        let mut cells = BTreeMap::new();
        let mut prev_key: Option<(i32, i32)> = None;
        let mut span_buf = [WallSpan::default(); MAX_WALL_SPANS];
        for _ in 0..cell_count {
            let ix = r.i32()?;
            let iz = r.i32()?;
            let key = (ix, iz);
            if let Some(prev) = prev_key
                && key <= prev
            {
                return Err(SupportGridError::UnsortedCells);
            }
            prev_key = Some(key);
            let flags = r.u8()?;
            let has_floor = (flags & 1) != 0;
            let span_count = usize::from(flags >> 1);
            if span_count > MAX_WALL_SPANS {
                return Err(SupportGridError::CorruptPayload(
                    "span count exceeds MAX_WALL_SPANS",
                ));
            }
            let floor_y = if has_floor { r.f32()? } else { 0.0 };
            for slot in span_buf.iter_mut().take(span_count) {
                let lo = r.f32()?;
                let hi = r.f32()?;
                *slot = WallSpan { lo, hi };
            }
            let cell = PilotCell::from_validated(has_floor, floor_y, &span_buf[..span_count])
                .ok_or(SupportGridError::CorruptPayload("invalid floor or wall span"))?;
            cells.insert(key, cell);
        }
        let cut_count = r.u32()? as usize;
        if cut_count > MAX_COOKED_DOOR_CUTS {
            return Err(SupportGridError::CountLimit {
                count: cut_count,
                limit: MAX_COOKED_DOOR_CUTS,
            });
        }
        let mut door_cuts = Vec::with_capacity(cut_count);
        for _ in 0..cut_count {
            let x_wide = match r.u8()? {
                0 => false,
                1 => true,
                _ => return Err(SupportGridError::CorruptPayload("invalid door cut axis flag")),
            };
            let leaf = [r.f32()?, r.f32()?];
            let thin = [r.f32()?, r.f32()?];
            let y = [r.f32()?, r.f32()?];
            if !valid_range(leaf) || !valid_range(thin) || !valid_range(y) {
                return Err(SupportGridError::CorruptPayload("invalid door cut range"));
            }
            door_cuts.push(DoorCut {
                x_wide,
                leaf,
                thin,
                y,
            });
        }
        if !r.is_empty() {
            return Err(SupportGridError::TrailingBytes);
        }
        Ok(Self {
            cell_m,
            grid: PilotGrid {
                cells,
                door_cuts,
                span_cap_hits: 0,
                wall_span_cap: MAX_WALL_SPANS,
            },
        })
    }

    /// BLAKE3 digest of the canonical encoded bytes.
    #[must_use]
    pub fn content_hash(&self) -> [u8; 32] {
        *blake3::hash(&self.to_bytes()).as_bytes()
    }
}

/// Cook raw triangles, floor rectangles, wall boxes and door mouths into a [`CookedSupportGrid`].
///
/// Triangles are stamped first, then floor rectangles, then wall boxes, and finally door mouths
/// are carved in slice order. Uses [`PilotGrid`]'s exact stamping rules at `input.cell_m`.
///
/// # Errors
///
/// Returns [`SupportGridError::InvalidParam`] when any numeric parameter is non-finite or outside
/// its valid sign domain, and [`SupportGridError::CountLimit`] when the whole cook would visit more than
/// [`MAX_STAMP_POINTS`] half-cell samples (a cell far too small for the geometry, or geometry so far out
/// that half a cell is lost to rounding).
pub fn cook_support_grid(input: &SupportGridCookInput<'_>) -> Result<CookedSupportGrid, SupportGridError> {
    let _span = tracing::info_span!(
        "support_grid.cook",
        triangles = input.triangles.len(),
        floor_rects = input.floor_rects.len(),
        wall_boxes = input.wall_boxes.len(),
        door_mouths = input.door_mouths.len(),
    )
    .entered();
    validate_positive("cell_m", input.cell_m)?;
    validate_non_negative("floor_match_m", input.floor_match_m)?;
    validate_positive("capsule_radius_m", input.capsule_radius_m)?;
    validate_non_negative("skin_m", input.skin_m)?;

    let mut grid = PilotGrid::default();
    let mut budget = MAX_STAMP_POINTS;
    let over_limit = || SupportGridError::CountLimit {
        count: MAX_STAMP_POINTS as usize + 1,
        limit: MAX_STAMP_POINTS as usize,
    };
    for &tri in input.triangles {
        if !grid.stamp_triangle_within(
            tri,
            input.sim_floor,
            input.cell_m,
            input.floor_match_m,
            &mut budget,
        ) {
            return Err(over_limit());
        }
    }
    for &rect in input.floor_rects {
        if !grid.stamp_floor_rect_within(rect, input.cell_m, &mut budget) {
            return Err(over_limit());
        }
    }
    for &(min, max) in input.wall_boxes {
        if !grid.stamp_wall_box_within(min, max, input.cell_m, &mut budget) {
            return Err(over_limit());
        }
    }
    for &(min, max) in input.door_mouths {
        grid.clear_door_mouth_with(input.capsule_radius_m, input.skin_m, input.cell_m, min, max);
    }
    Ok(CookedSupportGrid {
        cell_m: input.cell_m,
        grid,
    })
}

impl StateHash for CookedSupportGrid {
    fn hash_into(&self, mix: &mut Mix) {
        self.cell_m.hash_into(mix);
        (self.grid.cells.len() as u64).hash_into(mix);
        for (&(ix, iz), cell) in &self.grid.cells {
            ix.hash_into(mix);
            iz.hash_into(mix);
            cell.has_floor.hash_into(mix);
            if cell.has_floor {
                cell.floor_y.hash_into(mix);
            }
            let spans = cell.spans();
            (spans.len() as u64).hash_into(mix);
            for s in spans {
                s.lo.hash_into(mix);
                s.hi.hash_into(mix);
            }
        }
        (self.grid.door_cuts.len() as u64).hash_into(mix);
        for cut in &self.grid.door_cuts {
            cut.x_wide.hash_into(mix);
            cut.leaf.hash_into(mix);
            cut.thin.hash_into(mix);
            cut.y.hash_into(mix);
        }
    }
}

impl DetState for CookedSupportGrid {
    const STATE_TAG: [u8; 8] = *b"supgrid\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let bytes = self.to_bytes();
        w.u32(bytes.len() as u32);
        for b in bytes {
            w.u8(b);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let len = r.u32()? as usize;
        let mut bytes = Vec::with_capacity(len.min(1 << 20));
        for _ in 0..len {
            bytes.push(r.u8()?);
        }
        Self::from_bytes(&bytes).map_err(|err| DetStateError::bad_value(format_args!("{err}")))
    }
}

fn validate_positive(name: &'static str, value: f32) -> Result<(), SupportGridError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(SupportGridError::InvalidParam { name, value })
    }
}

fn validate_non_negative(name: &'static str, value: f32) -> Result<(), SupportGridError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(SupportGridError::InvalidParam { name, value })
    }
}

fn valid_range(r: [f32; 2]) -> bool {
    r[0].is_finite() && r[1].is_finite() && r[0] <= r[1]
}

struct ByteCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], SupportGridError> {
        let end = self.pos.checked_add(N).ok_or(SupportGridError::UnexpectedEof)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(SupportGridError::UnexpectedEof)?;
        self.pos = end;
        let mut arr = [0u8; N];
        arr.copy_from_slice(slice);
        Ok(arr)
    }

    fn u8(&mut self) -> Result<u8, SupportGridError> {
        Ok(self.take_array::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32, SupportGridError> {
        Ok(u32::from_le_bytes(self.take_array::<4>()?))
    }

    fn i32(&mut self) -> Result<i32, SupportGridError> {
        Ok(i32::from_le_bytes(self.take_array::<4>()?))
    }

    fn f32(&mut self) -> Result<f32, SupportGridError> {
        Ok(f32::from_bits(self.u32()?))
    }
}
