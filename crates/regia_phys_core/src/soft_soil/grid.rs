// SPDX-License-Identifier: MPL-2.0
//! The sparse soil grid: cells, tiles, the tile budget and the grid's read access.

use std::collections::BTreeMap;

use crate::float::det_clamp;
use crate::linalg::{Vec3, sqrt};

use super::contact::Scratch;
use super::{SoilError, SoilParams};

/// Cells along one side of a tile, as a shift.
pub(super) const TILE_SHIFT: u32 = 4;
/// Cells in a tile.
pub(super) const TILE_CELLS: usize = 1 << (2 * TILE_SHIFT);
/// Mask of a cell's index along one side of its tile.
const LOCAL_MASK: u64 = (1 << TILE_SHIFT) - 1;
/// Added to a cell index before it is packed into a key, so keys order like the indices.
const BIAS: i64 = 1 << 30;
/// The largest cell index magnitude a grid holds.
pub(super) const MAX_INDEX: i32 = 1 << 28;
/// Bits of a tile's X index in a tile key.
const TILE_X_BITS: u32 = 27;
/// Samples along one side of the height block a new tile reads: its cells and one ring around them.
const BLOCK_SIDE: usize = (1 << TILE_SHIFT) + 2;
/// The largest squared ground gradient a cell normal is built from: keeps `normal.y` at 0.25 or more.
const MAX_GRADIENT_SQ: f32 = 15.0;
/// The largest undisturbed height magnitude a sampler may give, in meters.
const MAX_HEIGHT: f32 = 1.0e6;
/// The smallest `normal.y` of a cell.
pub(super) const MIN_NORMAL_Y: f32 = 0.2;

/// The key of the cell at `(ix, iz)`: tile Z, tile X, then Z and X inside the tile. Cells of one tile
/// are contiguous in key order, and a cell's `-X` and `-Z` neighbors always have smaller keys.
pub(super) const fn cell_key(ix: i32, iz: i32) -> u64 {
    let ux = (ix as i64 + BIAS) as u64;
    let uz = (iz as i64 + BIAS) as u64;
    ((uz >> TILE_SHIFT) << (TILE_X_BITS + 2 * TILE_SHIFT))
        | ((ux >> TILE_SHIFT) << (2 * TILE_SHIFT))
        | ((uz & LOCAL_MASK) << TILE_SHIFT)
        | (ux & LOCAL_MASK)
}

/// The cell indices of a cell key.
pub(super) const fn key_cell(key: u64) -> (i32, i32) {
    let ux = (((key >> (2 * TILE_SHIFT)) & ((1 << TILE_X_BITS) - 1)) << TILE_SHIFT) | (key & LOCAL_MASK);
    let uz = ((key >> (TILE_X_BITS + 2 * TILE_SHIFT)) << TILE_SHIFT) | ((key >> TILE_SHIFT) & LOCAL_MASK);
    ((ux as i64 - BIAS) as i32, (uz as i64 - BIAS) as i32)
}

/// The key of the tile a cell key lies in.
pub(super) const fn tile_of(key: u64) -> u64 {
    key >> (2 * TILE_SHIFT)
}

/// A cell key's index into its tile's cells.
pub(super) const fn local_of(key: u64) -> usize {
    (key & ((1 << (2 * TILE_SHIFT)) - 1)) as usize
}

/// Whether `key` is the key of a cell inside the index range of a grid.
pub(super) const fn key_in_range(key: u64) -> bool {
    if key >> (2 * TILE_X_BITS + 2 * TILE_SHIFT) != 0 {
        return false;
    }
    let (ix, iz) = key_cell(key);
    ix >= -MAX_INDEX && ix <= MAX_INDEX && iz >= -MAX_INDEX && iz <= MAX_INDEX
}

/// Whether `tile` is the key of a tile whose cells are all inside the index range of a grid.
pub(super) const fn tile_in_range(tile: u64) -> bool {
    if tile >> (2 * TILE_X_BITS) != 0 {
        return false;
    }
    key_in_range(tile << (2 * TILE_SHIFT)) && key_in_range((tile << (2 * TILE_SHIFT)) | 0xff)
}

/// The undisturbed ground a [`SoilGrid`] reads when it first touches a tile.
///
/// The sampler must be a pure function of `(x, z)` for the life of the grid: an evicted tile is read
/// again when a footprint returns, and a loaded grid must see the heights the saved one saw. A height
/// that is not finite is taken as `0`.
pub trait SoilSurface {
    /// Undisturbed ground height in meters at world `(x, z)`.
    fn height(&self, x: f32, z: f32) -> f32;
}

impl<F: Fn(f32, f32) -> f32> SoilSurface for F {
    fn height(&self, x: f32, z: f32) -> f32 {
        self(x, z)
    }
}

/// Level ground at one height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlatSurface(pub f32);

impl SoilSurface for FlatSurface {
    fn height(&self, _x: f32, _z: f32) -> f32 {
        self.0
    }
}

/// The undisturbed height `surface` gives at `(x, z)`, made usable: `0` for a height that is not
/// finite, and no farther than a thousand kilometers from zero so gradients stay finite.
pub(super) fn sample_height<S: SoilSurface + ?Sized>(surface: &S, x: f32, z: f32) -> f32 {
    let sampled = surface.height(x, z);
    if sampled.is_finite() {
        det_clamp(sampled, -MAX_HEIGHT, MAX_HEIGHT)
    } else {
        0.0
    }
}

/// One node of the soil grid. It owns the square of ground of one cell size around it.
///
/// All lengths are meters. `plastic` and `elastic` are measured along `normal`; `base`, `fill` and
/// `pending` are measured along world Y.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoilCell {
    /// Undisturbed ground height, as sampled when the tile was created.
    pub base: f32,
    /// Loose soil lying on the cell (negative where soil slid away), as a height.
    pub fill: f32,
    /// Displaced soil waiting for room: it could not be laid down because a footprint covers the cell
    /// and every cell around it. It is laid down as soon as room appears.
    pub pending: f32,
    /// Permanent sinkage along the normal.
    pub plastic: f32,
    /// Recoverable sinkage along the normal. Zero when no footprint presses on the cell.
    pub elastic: f32,
    /// The pressure in pascals at which the cell last yielded. Below it the cell loads and unloads on
    /// the elastic line.
    pub yield_pressure: f32,
    /// Slip of the surface on the cell since the footprint came down on it, in meters. Cleared when
    /// the footprint leaves.
    pub shear: Vec3,
    /// Unit ground normal of the undisturbed surface: the direction sinkage is measured along.
    pub normal: Vec3,
}

impl SoilCell {
    /// The height of the soil surface on this cell, in meters.
    pub fn height(&self) -> f32 {
        self.base + self.fill - (self.plastic + self.elastic) / self.normal.y
    }

    /// A cell of undisturbed ground.
    pub(super) const fn fresh(base: f32, normal: Vec3) -> Self {
        Self {
            base,
            fill: 0.0,
            pending: 0.0,
            plastic: 0.0,
            elastic: 0.0,
            yield_pressure: 0.0,
            shear: Vec3::ZERO,
            normal,
        }
    }
}

/// A fixed block of cells.
#[derive(Clone)]
pub(super) struct Tile {
    /// The tile's key.
    pub(super) key: u64,
    /// The step that last used the tile.
    pub(super) last_touch: u64,
    /// The cells, Z rows of X.
    pub(super) cells: [SoilCell; TILE_CELLS],
}

/// A remembered tile lookup: most lookups in a row hit the same tile.
#[derive(Clone, Copy)]
pub(super) struct Cursor {
    key: u64,
    slot: u32,
}

impl Cursor {
    /// A cursor that remembers nothing.
    pub(super) const fn new() -> Self {
        Self {
            key: u64::MAX,
            slot: 0,
        }
    }
}

/// How a [`SoilGrid`] is built.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoilGridConfig {
    /// The soil of the whole grid.
    pub params: SoilParams,
    /// Cell size in meters, `0.005..=1.0`. Default `0.05`.
    pub cell_size: f32,
    /// The tile budget, `1..=1_048_576`. A tile is 256 cells (about 12 KiB). When a new tile is needed
    /// and the budget is full, the tile that has been idle longest is dropped (ties: the smaller
    /// key), with the ruts and loose soil it held. Default `1024`.
    pub max_tiles: u32,
    /// Whether soil pressed out of a rut is moved to its borders and slides to the bulldozing angle.
    /// With `false` ruts only sink. Default `true`.
    pub displacement: bool,
    /// Sliding rounds per step, `0..=16`. Default `3`.
    pub relax_rounds: u32,
    /// The most cells that may be sliding at the end of a step, `64..=4_194_304`. Cells beyond it (the
    /// largest keys) stop until a footprint disturbs them again. Default `16384`.
    pub max_active: u32,
}

impl SoilGridConfig {
    /// The default grid for `params`.
    pub const fn new(params: SoilParams) -> Self {
        Self {
            params,
            cell_size: 0.05,
            max_tiles: 1024,
            displacement: true,
            relax_rounds: 3,
            max_active: 16384,
        }
    }

    /// Whether every value is inside its documented range.
    pub fn validate(&self) -> bool {
        self.params.validate() && self.shape_is_valid()
    }

    /// Whether the values other than the soil are inside their ranges.
    pub(super) fn shape_is_valid(&self) -> bool {
        self.cell_size.is_finite()
            && (0.005..=1.0).contains(&self.cell_size)
            && (1..=1 << 20).contains(&self.max_tiles)
            && self.relax_rounds <= 16
            && (64..=1 << 22).contains(&self.max_active)
    }
}

/// Soil volumes of a grid in cubic meters. Displacement keeps `raised + pending` equal to `sunk`
/// while no tile is evicted.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SoilVolume {
    /// Volume pressed down for good: the ruts.
    pub sunk: f64,
    /// Net volume of loose soil lying on cells: the berms, less what slid into ruts.
    pub raised: f64,
    /// Volume waiting under footprints for room.
    pub pending: f64,
}

/// A deterministic soft-soil grid. See the [module docs](super).
pub struct SoilGrid {
    pub(super) config: SoilGridConfig,
    /// Steps taken.
    pub(super) tick: u64,
    /// Tile key to slot in `tiles`.
    pub(super) index: BTreeMap<u64, u32>,
    /// Tile storage. A slot is reused when its tile is evicted, so slots never move.
    pub(super) tiles: Vec<Tile>,
    /// Keys of the cells still sliding, sorted, unique.
    pub(super) active: Vec<u64>,
    /// Keys of the cells in contact in the last step, sorted, unique.
    pub(super) prev_contacts: Vec<u64>,
    /// Work lists of the step; not state.
    pub(super) scratch: Scratch,
}

impl core::fmt::Debug for SoilGrid {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SoilGrid")
            .field("config", &self.config)
            .field("tick", &self.tick)
            .field("tiles", &self.index.len())
            .field("active", &self.active.len())
            .field("contacts", &self.prev_contacts.len())
            .finish_non_exhaustive()
    }
}

impl SoilGrid {
    /// An empty grid.
    ///
    /// # Errors
    /// [`SoilError::BadParams`] when the soil is outside its ranges, [`SoilError::BadConfig`] when
    /// another value is.
    pub fn new(config: SoilGridConfig) -> Result<Self, SoilError> {
        if !config.params.validate() {
            return Err(SoilError::BadParams);
        }
        if !config.shape_is_valid() {
            return Err(SoilError::BadConfig);
        }
        Ok(Self {
            config,
            tick: 0,
            index: BTreeMap::new(),
            tiles: Vec::new(),
            active: Vec::new(),
            prev_contacts: Vec::new(),
            scratch: Scratch::default(),
        })
    }

    /// The configuration the grid was built with.
    pub const fn config(&self) -> &SoilGridConfig {
        &self.config
    }

    /// Cell size in meters.
    pub const fn cell_size(&self) -> f32 {
        self.config.cell_size
    }

    /// Steps taken so far.
    pub const fn tick(&self) -> u64 {
        self.tick
    }

    /// Tiles the grid holds now.
    pub fn tile_count(&self) -> usize {
        self.index.len()
    }

    /// The cell at index `(ix, iz)`, whose node is at world `(ix * cell_size, iz * cell_size)`, or
    /// `None` while no tile holds it.
    pub fn cell(&self, ix: i32, iz: i32) -> Option<&SoilCell> {
        if !(-MAX_INDEX..=MAX_INDEX).contains(&ix) || !(-MAX_INDEX..=MAX_INDEX).contains(&iz) {
            return None;
        }
        let key = cell_key(ix, iz);
        let slot = *self.index.get(&tile_of(key))?;
        Some(&self.tiles.get(slot as usize)?.cells[local_of(key)])
    }

    /// The soil surface height at the node nearest to world `(x, z)`, or `None` while no tile holds
    /// it (the ground there is undisturbed: ask the surface sampler).
    pub fn height_at(&self, x: f32, z: f32) -> Option<f32> {
        let fx = (x / self.config.cell_size + 0.5).floor();
        let fz = (z / self.config.cell_size + 0.5).floor();
        let limit = MAX_INDEX as f32;
        let inside = fx >= -limit && fx <= limit && fz >= -limit && fz <= limit;
        if !inside {
            return None;
        }
        self.cell(fx as i32, fz as i32).map(SoilCell::height)
    }

    /// The soil volumes held by the grid's tiles.
    pub fn volume(&self) -> SoilVolume {
        let area = f64::from(self.config.cell_size) * f64::from(self.config.cell_size);
        let mut volume = SoilVolume::default();
        for &slot in self.index.values() {
            let Some(tile) = self.tiles.get(slot as usize) else {
                continue;
            };
            for cell in &tile.cells {
                volume.sunk += f64::from(cell.plastic / cell.normal.y) * area;
                volume.raised += f64::from(cell.fill) * area;
                volume.pending += f64::from(cell.pending) * area;
            }
        }
        volume
    }

    /// Forget every tile and start again at step zero. The configuration is kept.
    pub fn clear(&mut self) {
        self.tick = 0;
        self.index.clear();
        self.tiles.clear();
        self.active.clear();
        self.prev_contacts.clear();
    }

    /// The slot of the tile `tile`, if the grid holds it.
    pub(super) fn find(&self, cursor: &mut Cursor, tile: u64) -> Option<u32> {
        if cursor.key == tile {
            return Some(cursor.slot);
        }
        let slot = *self.index.get(&tile)?;
        *cursor = Cursor { key: tile, slot };
        Some(slot)
    }

    /// The slot of the tile `tile`, built from `surface` if the grid does not hold it. When the tile
    /// budget is full the tile idle longest is dropped first (ties: the smaller key); a tile used in
    /// this step is never dropped, so the result is `None` when every tile is in use. The flags
    /// report a creation and an eviction.
    pub(super) fn find_or_create<S: SoilSurface + ?Sized>(
        &mut self,
        surface: &S,
        tile: u64,
    ) -> (Option<u32>, bool, bool) {
        if let Some(&slot) = self.index.get(&tile) {
            return (Some(slot), false, false);
        }
        let mut evicted = false;
        let slot = if self.index.len() >= self.config.max_tiles as usize {
            let mut victim: Option<(u64, u64, u32)> = None;
            for (&key, &slot) in &self.index {
                let touch = self.tiles[slot as usize].last_touch;
                if touch < self.tick && victim.is_none_or(|(best, _, _)| touch < best) {
                    victim = Some((touch, key, slot));
                }
            }
            let Some((_, key, slot)) = victim else {
                return (None, false, false);
            };
            self.index.remove(&key);
            evicted = true;
            slot
        } else {
            self.tiles.len() as u32
        };
        let built = self.build_tile(surface, tile);
        if (slot as usize) < self.tiles.len() {
            self.tiles[slot as usize] = built;
        } else {
            self.tiles.push(built);
        }
        self.index.insert(tile, slot);
        (Some(slot), true, evicted)
    }

    /// A tile of undisturbed ground read from `surface`, marked as used in this step.
    fn build_tile<S: SoilSurface + ?Sized>(&self, surface: &S, tile: u64) -> Tile {
        let (ix0, iz0) = key_cell(tile << (2 * TILE_SHIFT));
        let cell = self.config.cell_size;
        let mut block = [0.0_f32; BLOCK_SIDE * BLOCK_SIDE];
        for (row, heights) in block.as_chunks_mut::<BLOCK_SIDE>().0.iter_mut().enumerate() {
            let z = (iz0 + row as i32 - 1) as f32 * cell;
            for (column, height) in heights.iter_mut().enumerate() {
                let x = (ix0 + column as i32 - 1) as f32 * cell;
                *height = sample_height(surface, x, z);
            }
        }
        let inv = 0.5 / cell;
        let mut cells = [SoilCell::fresh(0.0, Vec3::Y); TILE_CELLS];
        for (n, soil) in cells.iter_mut().enumerate() {
            let column = (n & LOCAL_MASK as usize) + 1;
            let row = (n >> TILE_SHIFT) + 1;
            let at = row * BLOCK_SIDE + column;
            let mut gx = (block[at + 1] - block[at - 1]) * inv;
            let mut gz = (block[at + BLOCK_SIDE] - block[at - BLOCK_SIDE]) * inv;
            let g2 = gx * gx + gz * gz;
            if g2 > MAX_GRADIENT_SQ {
                let s = sqrt(MAX_GRADIENT_SQ / g2);
                gx *= s;
                gz *= s;
            }
            let inv_len = 1.0 / sqrt(gx * gx + gz * gz + 1.0);
            *soil = SoilCell::fresh(block[at], Vec3::new(-gx * inv_len, inv_len, -gz * inv_len));
        }
        Tile {
            key: tile,
            last_touch: self.tick,
            cells,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_and_order_inside_a_tile() {
        for &(ix, iz) in &[
            (0, 0),
            (-1, -1),
            (15, 16),
            (-17, 31),
            (MAX_INDEX, -MAX_INDEX),
            (12345, -6789),
        ] {
            let key = cell_key(ix, iz);
            assert_eq!(key_cell(key), (ix, iz));
            assert!(key_in_range(key));
            assert!(cell_key(ix - 1, iz) < key);
            assert!(cell_key(ix, iz - 1) < key);
        }
        assert_eq!(tile_of(cell_key(0, 0)), tile_of(cell_key(15, 15)));
        assert_ne!(tile_of(cell_key(0, 0)), tile_of(cell_key(16, 0)));
        assert_eq!(local_of(cell_key(3, 2)), 2 * 16 + 3);
        assert!(!key_in_range(u64::MAX));
        assert!(!key_in_range(cell_key(MAX_INDEX, 0) + 1));
    }

    #[test]
    fn a_new_tile_reads_heights_and_normals() {
        let mut grid = SoilGrid::new(SoilGridConfig::new(SoilParams::LOAM)).expect("valid");
        let slope = |x: f32, _z: f32| 0.5 * x;
        let (slot, created, evicted) = grid.find_or_create(&slope, tile_of(cell_key(0, 0)));
        assert!(slot.is_some() && created && !evicted);
        let cell = *grid.cell(4, 4).expect("tile exists");
        assert!((cell.base - 0.5 * 4.0 * 0.05).abs() < 1.0e-6);
        assert!((cell.normal.length() - 1.0).abs() < 1.0e-6);
        assert!((cell.normal.x / cell.normal.y + 0.5).abs() < 1.0e-4);
        assert!(cell.normal.z.abs() < 1.0e-6);
        assert_eq!(grid.height_at(0.21, 0.19), Some(cell.height()));
        assert_eq!(grid.height_at(-5.0, 0.0), None);
    }

    #[test]
    fn a_wild_sampler_gives_usable_cells() {
        let mut grid = SoilGrid::new(SoilGridConfig::new(SoilParams::LOAM)).expect("valid");
        let wild = |x: f32, z: f32| if x > z { f32::NAN } else { 1.0e30 * (x + z) };
        grid.find_or_create(&wild, tile_of(cell_key(0, 0)));
        for iz in 0..16 {
            for ix in 0..16 {
                let cell = grid.cell(ix, iz).expect("tile exists");
                assert!(cell.base.is_finite() && cell.normal.is_finite());
                assert!(cell.normal.y >= MIN_NORMAL_Y);
            }
        }
    }

    #[test]
    fn the_budget_evicts_the_oldest_idle_tile() {
        let mut grid = SoilGrid::new(SoilGridConfig {
            max_tiles: 2,
            ..SoilGridConfig::new(SoilParams::LOAM)
        })
        .expect("valid");
        let flat = FlatSurface(0.0);
        let (a, b, c) = (
            tile_of(cell_key(0, 0)),
            tile_of(cell_key(16, 0)),
            tile_of(cell_key(32, 0)),
        );
        grid.tick = 1;
        grid.find_or_create(&flat, a);
        grid.tick = 2;
        grid.find_or_create(&flat, b);
        // Both tiles were used before step 3: the older one goes.
        grid.tick = 3;
        let (slot, created, evicted) = grid.find_or_create(&flat, c);
        assert!(slot.is_some() && created && evicted);
        assert!(grid.cell(0, 0).is_none() && grid.cell(16, 0).is_some() && grid.cell(32, 0).is_some());
        // `c` was built in step 3 and `b` is touched in it: nothing may go.
        let slot_b = grid.index[&b];
        grid.tiles[slot_b as usize].last_touch = 3;
        let (slot, created, evicted) = grid.find_or_create(&flat, a);
        assert!(slot.is_none() && !created && !evicted);
        assert_eq!(grid.tile_count(), 2);
    }

    #[test]
    fn bad_configs_are_refused() {
        let good = SoilGridConfig::new(SoilParams::DRY_SAND);
        assert!(good.validate());
        assert_eq!(
            SoilGrid::new(SoilGridConfig {
                cell_size: 0.0,
                ..good
            })
            .err(),
            Some(SoilError::BadConfig)
        );
        assert_eq!(
            SoilGrid::new(SoilGridConfig { max_tiles: 0, ..good }).err(),
            Some(SoilError::BadConfig)
        );
        assert_eq!(
            SoilGrid::new(SoilGridConfig {
                relax_rounds: 17,
                ..good
            })
            .err(),
            Some(SoilError::BadConfig)
        );
        let mut soil = SoilParams::DRY_SAND;
        soil.sinkage_exponent = f32::NAN;
        assert_eq!(
            SoilGrid::new(SoilGridConfig { params: soil, ..good }).err(),
            Some(SoilError::BadParams)
        );
    }
}
