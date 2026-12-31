// SPDX-License-Identifier: MPL-2.0
//! Batched spatial queries (ADR-16097): `regia.spatial_index()` makes an index a script fills from
//! flat arrays, and `regia.query_batch(index, spec, out)` answers many nearest, radius, sector or
//! line queries against it in one host call. The queries run as a [`SpatialBatch`] on the compute
//! pool in fixed chunks; the answers come back in input order and do not depend on the worker
//! count, so a lockstep or replayed game gets the same bits on every machine.
//!
//! The index lives in the userdata and every index of a mod shares one batch; both keep their
//! buffers between calls, and the answers go into tables the script passes back in, so a warm call allocates nothing on the
//! calling thread (the pool's task spawns aside; one worker spawns nothing).
//!
//! Under a memory cap every `Table::raw_set` from the host is a protected call, and in Lua 5.1 a
//! protected call makes a new C closure: two allocations per stored value. The answers are written
//! with the cap lifted instead ([`Uncapped`]); the call bounds what it may store
//! ([`MAX_LISTED_HITS`]) and checks the cap again when it is done.
//!
//! Rows and hits are on the Rust heap, which the memory cap does not count, so both have their own
//! bound: a mod's live indexes share [`MAX_MOD_INDEX_ROWS`], and a batch stops storing hits past what
//! the call may still use.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use mlua::{AnyUserData, Lua, LuaString, Table, UserData, UserDataMethods, Value};
use regia_phys_core::TaskExecutor;
use regia_phys_core::broadphase::{BroadBody, BroadphaseConfig, FloorRule};
use regia_phys_core::solver::tasks::MAX_WORKERS;
use regia_phys_core::spatial::{DetSpatial, SpatialRow};
use regia_phys_core::spatial_batch::{SpatialBatch, SpatialQuery};

use super::shared::SharedIndex;
use super::{BATCH_ENTITY_COST, MAX_BATCH_ENTITIES, ModRuntime, WORLD_OP_COST};
use crate::error::{HostError, LuaErrorCode};
use crate::value::lua_type;

/// Most rows one spatial index holds.
pub const MAX_INDEX_ROWS: usize = 65_536;
/// Most hits one `regia.query_batch` call lists in its `rows` and `measures` tables. A larger answer
/// is refused before anything is stored. The answers are stored with the mod's memory cap lifted
/// and checked against it afterwards, so this bounds how far one call can pass the cap.
pub const MAX_LISTED_HITS: usize = 65_536;
/// Most hits one `regia.query_batch` call counts when it lists none.
const MAX_COUNTED_HITS: usize = 1 << 20;
/// Most rows the live spatial indexes of one mod hold together. An index counts the most rows it
/// ever held, and at least [`MIN_INDEX_ROWS`].
const MAX_MOD_INDEX_ROWS: usize = 8 * MAX_INDEX_ROWS;
/// What a small index counts against [`MAX_MOD_INDEX_ROWS`]: its grid takes about this many rows'
/// memory whatever the row count.
const MIN_INDEX_ROWS: usize = 8192;
/// Bytes of a mod's heap one budget instruction pays to collect.
const COLLECT_BYTES_PER_INSTRUCTION: u64 = 256;
/// Budget instructions each row of `index:build` costs, on top of the call's base cost.
const ROW_COST: u64 = 2;
/// Budget instructions each hit of `regia.query_batch` costs, on top of the per-query cost.
const HIT_COST: u64 = 1;
/// Grid cell edge of an index made without a `cell` option, in metres.
const DEFAULT_CELL: f32 = 16.0;
/// The largest mask a Lua number holds exactly: bits 0 to 52.
const MAX_MASK: f64 = 9_007_199_254_740_991.0;

/// What one mod's spatial indexes and query batches did since the mod was built
/// (`LuaMod::query_counters`, `lua.query_stats`).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct QueryCounters {
    /// `index:build` calls.
    pub builds: u64,
    /// Rows the last build held.
    pub rows: u64,
    /// `regia.query_batch` calls.
    pub calls: u64,
    /// Queries those calls asked.
    pub queries: u64,
    /// What they found: one per query with a hit for `nearest` and `line`, one per row for
    /// `within` and `sector`.
    pub hits: u64,
    /// Most workers one call could use (the cap `LuaMods::set_query_workers` set, or the compute
    /// pool's threads plus the caller).
    pub workers: u64,
    /// Wall-clock milliseconds spent in builds and query batches.
    pub host_ms: f64,
}

/// The engine compute pool, capped at `cap` workers (0: every pool thread plus the caller).
struct PoolExecutor {
    cap: usize,
}

impl TaskExecutor for PoolExecutor {
    fn max_concurrency(&self) -> usize {
        match self.cap {
            0 => regia_core::tasks::ComputePool::get().thread_num() + 1,
            n => n,
        }
        .clamp(1, MAX_WORKERS)
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let workers = worker_count.clamp(1, self.max_concurrency());
        if workers <= 1 {
            f(0);
            return;
        }
        regia_core::tasks::scope(|scope| {
            for worker in 1..workers {
                scope.spawn(async move { f(worker) });
            }
            f(0);
        });
    }
}

/// The kinds of `regia.query_batch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Nearest,
    Within,
    Sector,
    Line,
}

impl Kind {
    const ALL: [(&'static str, Self); 4] = [
        ("nearest", Self::Nearest),
        ("within", Self::Within),
        ("sector", Self::Sector),
        ("line", Self::Line),
    ];

    /// Looks the name up in `kinds` (name to 1-based place in [`Self::ALL`]): reading a fresh
    /// string's bytes would clone its reference, which allocates.
    fn parse(value: &Value, kinds: &Table) -> mlua::Result<Self> {
        let Value::String(name) = value else {
            return Err(bad(format!(
                "`kind` must be \"nearest\", \"within\", \"sector\" or \"line\", got {}",
                lua_type(value)
            )));
        };
        let place = match kinds.raw_get::<Value>(value)? {
            Value::Integer(i) => usize::try_from(i).ok(),
            Value::Number(n) if n.fract() == 0.0 && n >= 1.0 => Some(n as usize),
            _ => None,
        };
        match place.and_then(|p| Self::ALL.get(p.wrapping_sub(1))) {
            Some(&(_, kind)) => Ok(kind),
            None => Err(bad(format!(
                "`kind` must be \"nearest\", \"within\", \"sector\" or \"line\", got \"{}\"",
                name.to_string_lossy()
            ))),
        }
    }

    /// One hit or none per query.
    fn single(self) -> bool {
        matches!(self, Self::Nearest | Self::Line)
    }
}

/// A script's spatial index (`regia.spatial_index`): rows from flat arrays, rebuilt in place.
pub(crate) struct SpatialIndex {
    index: DetSpatial,
    rows: Vec<SpatialRow>,
    /// Row `i` had a position at the last build.
    placed: Vec<bool>,
    built: bool,
    /// Rows this index holds of [`MAX_MOD_INDEX_ROWS`].
    held: usize,
    /// Rows every live index of the mod holds.
    mod_rows: Arc<AtomicUsize>,
}

impl Drop for SpatialIndex {
    fn drop(&mut self) {
        self.mod_rows.fetch_sub(self.held, Ordering::Relaxed);
    }
}

impl SpatialIndex {
    /// Takes room for `rows` rows from the mod's bound. Lua does not see the memory behind an
    /// index, so the ones the script dropped may still be waiting for a collection: when the room
    /// is short, one runs before the refusal.
    fn reserve(&mut self, lua: &Lua, rows: usize) -> mlua::Result<()> {
        let extra = rows.max(MIN_INDEX_ROWS).saturating_sub(self.held);
        let short = |used: &AtomicUsize| used.load(Ordering::Relaxed) + extra > MAX_MOD_INDEX_ROWS;
        if extra == 0 {
            return Ok(());
        }
        if short(&self.mod_rows) {
            charge(lua, lua.used_memory() as u64 / COLLECT_BYTES_PER_INSTRUCTION)?;
            lua.gc_collect()?;
            if short(&self.mod_rows) {
                return Err(bad(format!(
                    "a mod's spatial indexes hold at most {MAX_MOD_INDEX_ROWS} rows together (at least \
                     {MIN_INDEX_ROWS} each): build one index again instead of making new ones"
                )));
            }
        }
        self.mod_rows.fetch_add(extra, Ordering::Relaxed);
        self.held += extra;
        Ok(())
    }

    fn new(cell: f32, mod_rows: Arc<AtomicUsize>) -> Self {
        Self {
            index: DetSpatial::new(BroadphaseConfig {
                cell_size: cell,
                // Height-blind: a script query is a question on the ground plane.
                floor_rule: FloorRule::Never,
                ..BroadphaseConfig::default()
            }),
            rows: Vec::new(),
            placed: Vec::new(),
            built: false,
            held: 0,
            mod_rows,
        }
    }
}

impl UserData for SpatialIndex {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut(
            "build",
            |lua, this, (count, xyz, masks, radius): (Value, Value, Value, Value)| {
                build(lua, this, &count, &xyz, &masks, &radius)
            },
        );
        methods.add_method("count", |_, this, ()| Ok(this.rows.len()));
    }
}

pub(super) fn bad(message: impl Into<String>) -> mlua::Error {
    HostError::lua(LuaErrorCode::BadValue, message.into())
}

pub(super) fn number(value: &Value, what: &str) -> mlua::Result<f64> {
    match value {
        Value::Number(n) => Ok(*n),
        Value::Integer(n) => Ok(*n as f64),
        other => Err(bad(format!("{what} must be a number, got {}", lua_type(other)))),
    }
}

/// A finite number that fits an `f32`.
fn coordinate(value: &Value, what: &str) -> mlua::Result<f32> {
    let n = number(value, what)?;
    let f = n as f32;
    if f.is_finite() {
        Ok(f)
    } else {
        Err(bad(format!("{what} must be finite, got {n}")))
    }
}

/// A finite reach of 0 or more.
fn reach(value: &Value, what: &str) -> mlua::Result<f32> {
    let r = coordinate(value, what)?;
    if r >= 0.0 {
        Ok(r)
    } else {
        Err(bad(format!("{what} must be 0 or more, got {r}")))
    }
}

/// A whole number from 0 to 2^53 - 1.
fn mask(value: &Value, what: &str) -> mlua::Result<u64> {
    let n = number(value, what)?;
    if n.is_finite() && (0.0..=MAX_MASK).contains(&n) && n.fract() == 0.0 {
        Ok(n as u64)
    } else {
        Err(bad(format!(
            "{what} must be a whole number from 0 to 2^53 - 1, got {n}"
        )))
    }
}

fn table<'a>(value: &'a Value, what: &str) -> mlua::Result<&'a Table> {
    match value {
        Value::Table(t) => Ok(t),
        other => Err(bad(format!("{what} must be a table, got {}", lua_type(other)))),
    }
}

/// A table, or `None` for `nil`.
fn optional_table<'a>(value: &'a Value, what: &str) -> mlua::Result<Option<&'a Table>> {
    match value {
        Value::Nil => Ok(None),
        other => table(other, what).map(Some),
    }
}

/// Charges the running call's budget.
pub(crate) fn charge(lua: &Lua, instructions: u64) -> mlua::Result<()> {
    let budget = lua.app_data_ref::<ModRuntime>().map(|rt| rt.budget());
    match budget {
        Some(budget) => budget.charge(instructions),
        None => Ok(()),
    }
}

/// Adds to the mod's counters.
fn count(lua: &Lua, f: impl FnOnce(&mut QueryCounters)) {
    if let Some(mut rt) = lua.app_data_mut::<ModRuntime>() {
        f(&mut rt.query);
    }
}

/// Clears `t[len + 1 ..]`, the tail an earlier, longer answer left.
fn trim(t: &Table, len: usize) -> mlua::Result<()> {
    for i in len + 1..=t.raw_len() {
        t.raw_set(i, Value::Nil)?;
    }
    Ok(())
}

/// The mod's memory cap, lifted while the host stores answers into script tables and put back on
/// drop. With no cap mlua stores without a protected call, so a stored number allocates nothing.
/// The caller bounds what it stores and calls [`Self::restore`] to check the cap afterwards.
pub(super) struct Uncapped<'a> {
    lua: &'a Lua,
    /// The cap to put back; `None` when the state has no memory control or no cap.
    cap: Option<usize>,
}

impl<'a> Uncapped<'a> {
    pub(super) fn lift(lua: &'a Lua) -> Self {
        let cap = lua.set_memory_limit(0).ok().filter(|&cap| cap > 0);
        Self { lua, cap }
    }
    /// Puts the cap back; a state now over it fails the call with a memory error, as an
    /// allocation past the cap would have.
    pub(super) fn restore(mut self) -> mlua::Result<()> {
        let Some(cap) = self.cap.take() else {
            return Ok(());
        };
        self.lua.set_memory_limit(cap)?;
        let used = self.lua.used_memory();
        if used > cap {
            return Err(mlua::Error::MemoryError(format!(
                "storing the answers took the mod to {used} bytes, over its {cap} byte cap"
            )));
        }
        Ok(())
    }
}

impl Drop for Uncapped<'_> {
    fn drop(&mut self) {
        if let Some(cap) = self.cap.take()
            && let Err(e) = self.lua.set_memory_limit(cap)
        {
            tracing::warn!(target: "regia_script_lua", "restoring the memory cap: {e}");
        }
    }
}

fn milliseconds(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

/// `index:build(count, xyz [, masks [, radius]])`: row `i` (1-based) is at `xyz[3i - 2 .. 3i]`,
/// in groups `masks[i]` (default 1) with radius `radius` (a number for every row or a table per
/// row, default 0). A row whose x is `nil` has no position: no query finds it or asks from it.
fn build(
    lua: &Lua,
    this: &mut SpatialIndex,
    count_arg: &Value,
    xyz: &Value,
    masks: &Value,
    radius: &Value,
) -> mlua::Result<usize> {
    super::note_deprecated(lua, super::Deprecated::IndexBuild);
    let total = number(count_arg, "the row count")?;
    if !(total.fract() == 0.0 && (0.0..=MAX_INDEX_ROWS as f64).contains(&total)) {
        return Err(bad(format!(
            "the row count must be a whole number from 0 to {MAX_INDEX_ROWS}, got {total}"
        )));
    }
    let total = total as usize;
    charge(lua, WORLD_OP_COST + total as u64 * ROW_COST)?;
    this.reserve(lua, total)?;
    let start = Instant::now();
    let xyz = table(xyz, "the positions")?;
    let masks = optional_table(masks, "the masks")?;
    let (shared_radius, radii) = match radius {
        Value::Nil => (0.0, None),
        Value::Table(t) => (0.0, Some(t)),
        other => (reach(other, "the radius")?, None),
    };
    this.built = false;
    this.rows.clear();
    this.placed.clear();
    for i in 0..total {
        let at = i * 3;
        let x = xyz.raw_get::<Value>(at + 1)?;
        let placed = !matches!(x, Value::Nil);
        let (pos, group_mask, r) = if placed {
            let pos = [
                coordinate(&x, "a position")?,
                coordinate(&xyz.raw_get(at + 2)?, "a position")?,
                coordinate(&xyz.raw_get(at + 3)?, "a position")?,
            ];
            let group_mask = match masks {
                Some(t) => match t.raw_get::<Value>(i + 1)? {
                    Value::Nil => 1,
                    m => mask(&m, "a mask")?,
                },
                None => 1,
            };
            let r = match radii {
                Some(t) => match t.raw_get::<Value>(i + 1)? {
                    Value::Nil => 0.0,
                    r => reach(&r, "a radius")?,
                },
                None => shared_radius,
            };
            (pos, group_mask, r)
        } else {
            // No group matches mask 0, so the row is never a hit.
            ([0.0; 3], 0, 0.0)
        };
        this.rows.push(SpatialRow {
            slot: i,
            body: BroadBody::new(pos, r, [0.0, 0.0]),
            group_mask,
            flags: 0,
        });
        this.placed.push(placed);
    }
    // Slots 0..total are a permutation by construction; a refusal is a host bug, reported as such.
    this.index
        .build(&this.rows)
        .map_err(|e| HostError::lua(LuaErrorCode::Runtime, format!("spatial index: {e}")))?;
    this.built = true;
    let host_ms = milliseconds(start);
    count(lua, |c| {
        c.builds += 1;
        c.rows = total as u64;
        c.host_ms += host_ms;
    });
    Ok(total)
}

/// Where the queries of one call ask from.
enum Sources<'a> {
    /// 1-based rows of the index: the query point is the row's position and the row is never its
    /// own answer.
    Rows(&'a Table),
    /// Flat `x, z` pairs.
    Points(&'a Table),
}

/// The field names of a query spec, made once: looking up a name the script never wrote would
/// otherwise make a new Lua string on every call.
struct Keys {
    /// Kind name to 1-based place in `Kind::ALL`.
    kinds: Table,
    kind: LuaString,
    from: LuaString,
    at: LuaString,
    radius: LuaString,
    mask: LuaString,
    masks: LuaString,
    dirs: LuaString,
    cos_half: LuaString,
    to: LuaString,
    rows: LuaString,
    measures: LuaString,
}

impl Keys {
    fn new(lua: &Lua) -> mlua::Result<Self> {
        let kinds = lua.create_table()?;
        for (place, (name, _)) in Kind::ALL.iter().enumerate() {
            kinds.raw_set(*name, place + 1)?;
        }
        Ok(Self {
            kinds,
            kind: lua.create_string("kind")?,
            from: lua.create_string("from")?,
            at: lua.create_string("at")?,
            radius: lua.create_string("radius")?,
            mask: lua.create_string("mask")?,
            masks: lua.create_string("masks")?,
            dirs: lua.create_string("dirs")?,
            cos_half: lua.create_string("cos_half")?,
            to: lua.create_string("to")?,
            rows: lua.create_string("rows")?,
            measures: lua.create_string("measures")?,
        })
    }
}

/// `regia.query_batch(index, spec [, out])`; see `book/agents/lua-query-batch.md`.
fn query_batch(
    lua: &Lua,
    keys: &Keys,
    batch: &mut SpatialBatch,
    index: &Value,
    spec: &Value,
    out: Option<Table>,
) -> mlua::Result<(Table, f64)> {
    let Value::UserData(index) = index else {
        return Err(bad(format!(
            "the index must come from regia.spatial_index or regia.shared_index, got {}",
            lua_type(index)
        )));
    };
    if index.is::<SharedIndex>() {
        let shared = index
            .borrow::<SharedIndex>()
            .map_err(|_| bad("the shared index is in use"))?;
        let snapshot = shared.cell.read().unwrap_or_else(PoisonError::into_inner);
        let target = Target {
            spatial: &snapshot.index,
            rows: &snapshot.rows,
            placed: &snapshot.placed,
            batch,
            built: snapshot.built,
            unbuilt: "the shared index has no rows yet: the host publishes them (LuaMods::set_shared_rows) \
                      and builds them at the start of each tick",
        };
        return run_batch(lua, keys, target, spec, out);
    }
    let index = borrow_index(index)?;
    let target = Target {
        spatial: &index.index,
        rows: &index.rows,
        placed: &index.placed,
        batch,
        built: index.built,
        unbuilt: "the index has no rows yet: call index:build first",
    };
    run_batch(lua, keys, target, spec, out)
}

/// The index a query batch asks and the scratch it runs in.
struct Target<'a> {
    spatial: &'a DetSpatial,
    rows: &'a [SpatialRow],
    placed: &'a [bool],
    batch: &'a mut SpatialBatch,
    built: bool,
    /// The error when the index was never built.
    unbuilt: &'static str,
}

/// The body of [`query_batch`] once the index is known.
fn run_batch(
    lua: &Lua,
    keys: &Keys,
    target: Target<'_>,
    spec: &Value,
    out: Option<Table>,
) -> mlua::Result<(Table, f64)> {
    let Target {
        spatial,
        rows,
        placed,
        batch,
        built,
        unbuilt,
    } = target;
    let spec = table(spec, "the query spec")?;
    let kind = Kind::parse(&spec.raw_get(&keys.kind)?, &keys.kinds)?;
    let from = spec.raw_get::<Value>(&keys.from)?;
    let at = spec.raw_get::<Value>(&keys.at)?;
    let (sources, n) = match (optional_table(&from, "`from`")?, optional_table(&at, "`at`")?) {
        (Some(rows), None) => (Sources::Rows(rows), rows.raw_len()),
        (None, Some(points)) => {
            let len = points.raw_len();
            if len % 2 != 0 {
                return Err(bad(format!(
                    "`at` holds x, z pairs: its length must be even, got {len}"
                )));
            }
            (Sources::Points(points), len / 2)
        }
        _ => {
            return Err(bad(
                "the query spec needs exactly one of `from` (rows) and `at` (points)",
            ));
        }
    };
    if n > MAX_BATCH_ENTITIES {
        return Err(bad(format!(
            "a query batch takes at most {MAX_BATCH_ENTITIES} queries, got {n}"
        )));
    }
    charge(lua, WORLD_OP_COST + n as u64 * BATCH_ENTITY_COST)?;
    if !built {
        return Err(bad(unbuilt));
    }
    let start = Instant::now();
    let radius = match (kind, spec.raw_get::<Value>(&keys.radius)?) {
        // A line's radius is the half-width of the path: 0 is a line of fire.
        (Kind::Line, Value::Nil) => 0.0,
        (_, Value::Nil) => return Err(bad("the query spec needs a `radius`")),
        (_, r) => reach(&r, "`radius`")?,
    };
    let shared_mask = match spec.raw_get::<Value>(&keys.mask)? {
        Value::Nil => u64::MAX,
        m => mask(&m, "`mask`")?,
    };
    let masks = spec.raw_get::<Value>(&keys.masks)?;
    let masks = optional_table(&masks, "`masks`")?;
    // Borrowed, not cloned: the first clone of a reference allocates its shared count.
    let dirs = match kind {
        Kind::Sector => spec.raw_get::<Value>(&keys.dirs)?,
        _ => Value::Nil,
    };
    let dirs = match kind {
        Kind::Sector => Some(table(&dirs, "`dirs`")?),
        _ => None,
    };
    let cos_half = match kind {
        Kind::Sector => coordinate(&spec.raw_get(&keys.cos_half)?, "`cos_half`")?,
        _ => 0.0,
    };
    let targets = match kind {
        Kind::Line => spec.raw_get::<Value>(&keys.to)?,
        _ => Value::Nil,
    };
    let targets = match kind {
        Kind::Line => Some(table(&targets, "`to`")?),
        _ => None,
    };
    let rows_out = spec.raw_get::<Value>(&keys.rows)?;
    let rows_out = optional_table(&rows_out, "`rows`")?;
    let measures_out = spec.raw_get::<Value>(&keys.measures)?;
    let measures_out = optional_table(&measures_out, "`measures`")?;

    batch.clear();
    for q in 0..n {
        let (point, exclude, open) = match sources {
            Sources::Rows(list) => {
                let row = number(&list.raw_get(q + 1)?, "a `from` row")?;
                if !(row.fract() == 0.0 && row >= 1.0 && row <= rows.len() as f64) {
                    return Err(bad(format!(
                        "a `from` row must be a whole number from 1 to {}, got {row}",
                        rows.len()
                    )));
                }
                let slot = row as usize - 1;
                (rows[slot].body.pos, Some(slot), placed[slot])
            }
            Sources::Points(list) => {
                let x = coordinate(&list.raw_get(2 * q + 1)?, "an `at` coordinate")?;
                let z = coordinate(&list.raw_get(2 * q + 2)?, "an `at` coordinate")?;
                ([x, 0.0, z], None, true)
            }
        };
        let point = BroadBody::new(point, 0.0, [0.0, 0.0]);
        let mut query_mask = match masks {
            Some(t) => match t.raw_get::<Value>(q + 1)? {
                Value::Nil => shared_mask,
                m => mask(&m, "a `masks` entry")?,
            },
            None => shared_mask,
        };
        if !open {
            // A row without a position asks nothing: mask 0 matches no row.
            query_mask = 0;
        }
        let query = match kind {
            Kind::Nearest => SpatialQuery::nearest(point, radius, query_mask),
            Kind::Within => SpatialQuery::within(point, radius, query_mask),
            Kind::Sector => {
                let dirs = dirs.ok_or_else(|| bad("the query spec needs `dirs`"))?;
                let dir = [
                    coordinate(&dirs.raw_get(2 * q + 1)?, "a `dirs` entry")?,
                    coordinate(&dirs.raw_get(2 * q + 2)?, "a `dirs` entry")?,
                ];
                SpatialQuery::sector(point, dir, cos_half, radius, query_mask)
            }
            Kind::Line => {
                let to = targets.ok_or_else(|| bad("the query spec needs `to`"))?;
                let end = [
                    coordinate(&to.raw_get(2 * q + 1)?, "a `to` entry")?,
                    coordinate(&to.raw_get(2 * q + 2)?, "a `to` entry")?,
                ];
                SpatialQuery::segment_first(point, end, radius, query_mask)
            }
        };
        batch.push(match exclude {
            Some(slot) => query.excluding(slot),
            None => query,
        });
    }
    let workers = lua
        .app_data_ref::<ModRuntime>()
        .map_or(0, |rt| rt.query_workers.load(Ordering::Relaxed));
    let executor = PoolExecutor { cap: workers };
    let listing = !kind.single() && (rows_out.is_some() || measures_out.is_some());
    if kind.single() {
        batch.run(spatial, &executor);
    } else {
        let left = lua
            .app_data_ref::<ModRuntime>()
            .map_or(u64::MAX, |rt| rt.budget().left() / HIT_COST);
        let most = if listing {
            MAX_LISTED_HITS
        } else {
            usize::try_from(left).map_or(MAX_COUNTED_HITS, |left| left.min(MAX_COUNTED_HITS))
        };
        // Whether the count passes `most` does not depend on the order the workers count in, and
        // the hits kept are only read when it does not.
        let hits = AtomicUsize::new(0);
        batch.run_filtered(spatial, &executor, |_, _| {
            hits.load(Ordering::Relaxed) <= most && hits.fetch_add(1, Ordering::Relaxed) < most
        });
        if hits.into_inner() > most {
            if !listing && most < MAX_COUNTED_HITS {
                charge(lua, (left + 1) * HIT_COST)?;
            }
            let what = if listing { "lists" } else { "counts" };
            return Err(bad(format!(
                "a query batch {what} at most {most} hits, this one found more: ask fewer queries \
                 per call, a smaller radius or a narrower mask"
            )));
        }
    }
    let out = out.map_or_else(|| lua.create_table(), Ok)?;
    let uncapped = Uncapped::lift(lua);
    let mut total = 0usize;
    let mut listed = 0usize;
    for q in 0..n {
        if kind.single() {
            let hit = batch.first(q);
            out.raw_set(q + 1, hit.map_or(0, |h| h.slot + 1))?;
            if let Some(measures) = measures_out {
                measures.raw_set(q + 1, hit.map_or(0.0, |h| f64::from(h.measure)))?;
            }
            total += usize::from(hit.is_some());
        } else {
            let hits = batch.hits(q);
            out.raw_set(q + 1, hits.len())?;
            total += hits.len();
            if listing {
                for hit in hits {
                    listed += 1;
                    if let Some(rows_out) = rows_out {
                        rows_out.raw_set(listed, hit.slot + 1)?;
                    }
                    if let Some(measures) = measures_out {
                        measures.raw_set(listed, f64::from(hit.measure))?;
                    }
                }
            }
        }
    }
    trim(&out, n)?;
    if let Some(rows_out) = rows_out {
        trim(rows_out, if kind.single() { 0 } else { listed })?;
    }
    if let Some(measures) = measures_out {
        trim(measures, if kind.single() { n } else { listed })?;
    }
    uncapped.restore()?;
    charge(lua, total as u64 * HIT_COST)?;
    let host_ms = milliseconds(start);
    let concurrency = executor.max_concurrency() as u64;
    count(lua, |c| {
        c.calls += 1;
        c.queries += n as u64;
        c.hits += total as u64;
        c.workers = concurrency;
        c.host_ms += host_ms;
    });
    Ok((out, total as f64))
}

fn borrow_index(index: &AnyUserData) -> mlua::Result<mlua::UserDataRef<SpatialIndex>> {
    index
        .borrow::<SpatialIndex>()
        .map_err(|_| bad("the index must come from regia.spatial_index"))
}

/// Adds `regia.spatial_index` and `regia.query_batch` to the `regia` table.
pub(super) fn install(lua: &Lua, regia: &Table) -> mlua::Result<()> {
    let mod_rows = Arc::new(AtomicUsize::new(0));
    regia.raw_set(
        "spatial_index",
        lua.create_function(move |lua, options: Value| {
            let cell = match optional_table(&options, "the options")? {
                Some(options) => match options.raw_get::<Value>("cell")? {
                    Value::Nil => DEFAULT_CELL,
                    c => {
                        let c = reach(&c, "`cell`")?;
                        if c <= 0.0 {
                            return Err(bad("`cell` must be more than 0"));
                        }
                        c
                    }
                },
                None => DEFAULT_CELL,
            };
            lua.create_userdata(SpatialIndex::new(cell, Arc::clone(&mod_rows)))
        })?,
    )?;
    let keys = Keys::new(lua)?;
    let mut batch = SpatialBatch::new();
    regia.raw_set(
        "query_batch",
        lua.create_function_mut(move |lua, (index, spec, out): (Value, Value, Option<Table>)| {
            query_batch(lua, &keys, &mut batch, &index, &spec, out)
        })?,
    )
}
