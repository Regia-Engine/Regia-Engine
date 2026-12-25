// SPDX-License-Identifier: MPL-2.0
//! The shared position snapshot (ADR-16193): rows the host publishes with
//! [`LuaMods::set_shared_rows`], read from the world once per fixed tick before any mod ticks, with
//! one [`DetSpatial`] index over them. Every mod reads the same snapshot through
//! `regia.shared_index()`: `regia.query_batch` asks against it, and its `position` and `group_sum`
//! methods read rows without a Lua table in between. Before it, each mod of a many-mod game read
//! every position into a table (`regia.positions`) and rebuilt its own index from that table
//! (`index:build`) every tick: the same host work once per mod, plus the table traffic.
//!
//! The snapshot is the world as it was when the tick began: a mod that moves an entity during the
//! tick does not see the move here, and neither does any other mod, so the answers do not depend on
//! the order the mods run in or on how many of them tick at the same time.

use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};
use std::time::Instant;

use mlua::{Lua, UserData, UserDataMethods, Value};
use regia_phys_core::broadphase::{BroadBody, BroadphaseConfig, FloorRule};
use regia_phys_core::spatial::{DetSpatial, SpatialRow};
use regia_phys_core::spatial_batch::SpatialBatch;

use super::query::{bad, charge, number};
use super::{BATCH_ENTITY_COST, LuaMods, MAX_INDEX_ROWS, ModRuntime, ModWorld, WORLD_OP_COST};
use crate::error::{LuaErrorCode, ModError};

/// Grid cell edge of the shared index when [`SharedRows::cell`] is left at its default, in metres.
pub const DEFAULT_SHARED_CELL: f32 = 32.0;
/// Mask bits `group_sum` keeps sums for: bits 0 to 63 of a row's mask.
const GROUP_BITS: usize = 64;

/// The rows the host publishes to every mod through `regia.shared_index()`
/// ([`LuaMods::set_shared_rows`]).
///
/// Row `i` (1-based in Lua: row `i + 1`) is entity `entities[i]`, in groups `masks[i]` (1 when
/// `masks` is shorter) with radius `radius`. A row whose entity is dead or has no position at the
/// start of a tick is not placed: no query finds it or asks from it, and `position` answers nil.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedRows {
    /// The entity of each row, as ECS entity bits.
    pub entities: Vec<u64>,
    /// The group mask of each row; a missing entry is 1. Mask 0 matches no query.
    pub masks: Vec<u64>,
    /// The radius of every row, in metres (0 or more).
    pub radius: f32,
    /// The index's grid cell edge, in metres (more than 0).
    pub cell: f32,
}

impl SharedRows {
    /// Rows for `entities`, every one in group 1, radius 0, the default cell
    /// ([`DEFAULT_SHARED_CELL`]).
    #[must_use]
    pub fn new(entities: Vec<u64>) -> Self {
        Self {
            entities,
            masks: Vec::new(),
            radius: 0.0,
            cell: DEFAULT_SHARED_CELL,
        }
    }

    /// The same rows with a group mask per row.
    #[must_use]
    pub fn with_masks(mut self, masks: Vec<u64>) -> Self {
        self.masks = masks;
        self
    }

    /// The same rows with radius `radius`.
    #[must_use]
    pub fn with_radius(mut self, radius: f32) -> Self {
        self.radius = radius;
        self
    }

    /// The same rows with grid cell edge `cell`.
    #[must_use]
    pub fn with_cell(mut self, cell: f32) -> Self {
        self.cell = cell;
        self
    }

    fn check(&self) -> Result<(), ModError> {
        let refuse = |message: String| Err(ModError::new(LuaErrorCode::BadValue, message));
        if self.entities.len() > MAX_INDEX_ROWS {
            return refuse(format!(
                "shared rows: at most {MAX_INDEX_ROWS} rows, got {}",
                self.entities.len()
            ));
        }
        if self.masks.len() > self.entities.len() {
            return refuse(format!(
                "shared rows: {} masks for {} rows",
                self.masks.len(),
                self.entities.len()
            ));
        }
        if !(self.radius.is_finite() && self.radius >= 0.0) {
            return refuse(format!(
                "shared rows: the radius must be finite and 0 or more, got {}",
                self.radius
            ));
        }
        if !(self.cell.is_finite() && self.cell > 0.0) {
            return refuse(format!(
                "shared rows: the cell must be finite and more than 0, got {}",
                self.cell
            ));
        }
        Ok(())
    }
}

/// What the shared snapshot holds and what building it cost ([`LuaMods::shared_stats`],
/// `lua.query_stats`).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct SharedStats {
    /// Rows the host published.
    pub rows: u64,
    /// Rows the last build placed (alive, with a finite position).
    pub placed: u64,
    /// Snapshots built: one per fixed tick while rows are published.
    pub builds: u64,
    /// Wall-clock milliseconds the last build took.
    pub last_ms: f64,
    /// Wall-clock milliseconds every build took.
    pub host_ms: f64,
}

/// The sum of the positions of the placed rows in one group, and how many there are.
#[derive(Debug, Clone, Copy, Default)]
struct GroupSum {
    sum: [f64; 3],
    count: u64,
}

/// One tick's rows and their index. Every mod's state holds the same cell; the host writes it
/// before the tick's mods run and they only read it.
pub(crate) struct SharedSnapshot {
    pub(super) index: DetSpatial,
    pub(super) rows: Vec<SpatialRow>,
    pub(super) placed: Vec<bool>,
    sums: Vec<GroupSum>,
    cell: f32,
    pub(super) built: bool,
    generation: u64,
    stats: SharedStats,
}

impl std::fmt::Debug for SharedSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedSnapshot")
            .field("rows", &self.rows.len())
            .field("built", &self.built)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

fn index_for(cell: f32) -> DetSpatial {
    DetSpatial::new(BroadphaseConfig {
        cell_size: cell,
        // Height-blind, like `regia.spatial_index`: a script query is a question on the ground plane.
        floor_rule: FloorRule::Never,
        ..BroadphaseConfig::default()
    })
}

impl Default for SharedSnapshot {
    fn default() -> Self {
        Self {
            index: index_for(DEFAULT_SHARED_CELL),
            rows: Vec::new(),
            placed: Vec::new(),
            sums: vec![GroupSum::default(); GROUP_BITS],
            cell: DEFAULT_SHARED_CELL,
            built: false,
            generation: 0,
            stats: SharedStats::default(),
        }
    }
}

/// The snapshot every mod of one host reads.
pub(crate) type SharedCell = Arc<RwLock<SharedSnapshot>>;

fn read(cell: &SharedCell) -> RwLockReadGuard<'_, SharedSnapshot> {
    cell.read().unwrap_or_else(PoisonError::into_inner)
}

impl SharedSnapshot {
    /// Reads every row's position from `world` and rebuilds the index and the group sums. The
    /// buffers keep their capacity, so a steady tick allocates nothing.
    fn rebuild(&mut self, rows: &SharedRows, world: &mut dyn ModWorld) {
        let start = Instant::now();
        if self.cell.to_bits() != rows.cell.to_bits() {
            self.index = index_for(rows.cell);
            self.cell = rows.cell;
        }
        self.rows.clear();
        self.placed.clear();
        self.sums.iter_mut().for_each(|s| *s = GroupSum::default());
        let mut placed_count = 0u64;
        for (slot, &entity) in rows.entities.iter().enumerate() {
            let at = world
                .position(entity)
                .map(|p| [p.x, p.y, p.z])
                .filter(|p| p.iter().all(|c| c.is_finite()));
            let (pos, group_mask) = match at {
                Some(pos) => {
                    let group_mask = rows.masks.get(slot).copied().unwrap_or(1);
                    // Added in row order in f64: the same sums a script adding the positions of a
                    // `regia.positions` table row by row gets, bit for bit.
                    let mut bits = group_mask;
                    while bits != 0 {
                        let bit = bits.trailing_zeros() as usize;
                        let sum = &mut self.sums[bit];
                        for (total, c) in sum.sum.iter_mut().zip(pos) {
                            *total += f64::from(c);
                        }
                        sum.count += 1;
                        bits &= bits - 1;
                    }
                    placed_count += 1;
                    (pos, group_mask)
                }
                // No group matches mask 0, so the row is never a hit.
                None => ([0.0; 3], 0),
            };
            self.rows.push(SpatialRow {
                slot,
                body: BroadBody::new(pos, rows.radius, [0.0, 0.0]),
                group_mask,
                flags: 0,
            });
            self.placed.push(at.is_some());
        }
        // Slots 0..len are a permutation by construction; a refusal is a host bug.
        self.built = match self.index.build(&self.rows) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(target: "regia_script_lua", "shared index: {e:?}");
                false
            }
        };
        self.generation += 1;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        self.stats.rows = rows.entities.len() as u64;
        self.stats.placed = placed_count;
        self.stats.builds += 1;
        self.stats.last_ms = ms;
        self.stats.host_ms += ms;
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.placed.clear();
        self.sums.iter_mut().for_each(|s| *s = GroupSum::default());
        self.built = false;
        self.stats.rows = 0;
        self.stats.placed = 0;
    }
}

impl LuaMods {
    /// Publishes `rows` to every mod through `regia.shared_index()`, or stops publishing (`None`).
    /// From the next [`call_tick`](Self::call_tick) on, each tick reads the rows' positions once,
    /// before any mod ticks, and builds one spatial index every mod shares (ADR-16193).
    ///
    /// # Errors
    /// `bad_value` for more than [`MAX_INDEX_ROWS`] rows, more masks than rows, or a radius or a
    /// cell that is not finite (or a cell of 0 or less). The published rows stay as they were.
    pub fn set_shared_rows(&mut self, rows: Option<SharedRows>) -> Result<(), ModError> {
        if let Some(rows) = &rows {
            rows.check()?;
        }
        if rows.is_none() {
            self.side
                .shared
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
        self.shared_rows = rows;
        Ok(())
    }

    /// The rows [`set_shared_rows`](Self::set_shared_rows) published.
    #[must_use]
    pub fn shared_rows(&self) -> Option<&SharedRows> {
        self.shared_rows.as_ref()
    }

    /// What the shared snapshot holds and what building it cost.
    #[must_use]
    pub fn shared_stats(&self) -> SharedStats {
        read(&self.side.shared).stats
    }

    /// Rebuilds the shared snapshot from `world`, when rows are published.
    pub(super) fn refresh_shared(&mut self, world: &mut dyn ModWorld) {
        let Some(rows) = &self.shared_rows else {
            return;
        };
        let _span = tracing::info_span!("lua_mods.shared_snapshot", rows = rows.entities.len()).entered();
        self.side
            .shared
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .rebuild(rows, world);
    }
}

/// A script's handle on the shared snapshot (`regia.shared_index()`). It holds its own query
/// scratch, so mods that tick at the same time never share a mutable buffer.
pub(crate) struct SharedIndex {
    pub(super) cell: SharedCell,
    pub(super) batch: SpatialBatch,
}

/// A 1-based row of `snapshot`, as a 0-based slot.
fn row_arg(snapshot: &SharedSnapshot, value: &Value) -> mlua::Result<usize> {
    let row = number(value, "the row")?;
    if row.fract() == 0.0 && row >= 1.0 && row <= snapshot.rows.len() as f64 {
        Ok(row as usize - 1)
    } else {
        Err(bad(format!(
            "the row must be a whole number from 1 to {}, got {row}",
            snapshot.rows.len()
        )))
    }
}

impl UserData for SharedIndex {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("count", |_, this, ()| Ok(read(&this.cell).rows.len()));
        methods.add_method("generation", |_, this, ()| Ok(read(&this.cell).generation));
        methods.add_method("position", |lua, this, row: Value| {
            charge(lua, BATCH_ENTITY_COST)?;
            let snapshot = read(&this.cell);
            let slot = row_arg(&snapshot, &row)?;
            if !snapshot.placed[slot] {
                return Ok((None, None, None));
            }
            let [x, y, z] = snapshot.rows[slot].body.pos;
            Ok((Some(f64::from(x)), Some(f64::from(y)), Some(f64::from(z))))
        });
        methods.add_method("group_sum", |lua, this, bit: Value| {
            charge(lua, WORLD_OP_COST)?;
            let n = number(&bit, "the group bit")?;
            if !(n.fract() == 0.0 && (0.0..GROUP_BITS as f64).contains(&n)) {
                return Err(bad(format!(
                    "the group bit must be a whole number from 0 to {}, got {n}",
                    GROUP_BITS - 1
                )));
            }
            let snapshot = read(&this.cell);
            let sum = snapshot.sums[n as usize];
            Ok((sum.sum[0], sum.sum[1], sum.sum[2], sum.count))
        });
    }
}

/// Adds `regia.shared_index` to the `regia` table.
pub(super) fn install(lua: &Lua, regia: &mlua::Table) -> mlua::Result<()> {
    regia.raw_set(
        "shared_index",
        lua.create_function(|lua, ()| {
            let Some(cell) = lua.app_data_ref::<ModRuntime>().map(|rt| Arc::clone(&rt.shared)) else {
                return Err(bad("regia.shared_index needs a mod state"));
            };
            lua.create_userdata(SharedIndex {
                cell,
                batch: SpatialBatch::new(),
            })
        })?,
    )
}
