// SPDX-License-Identifier: MPL-2.0
//! Which ground every water carve owns, in the session and across saves (ADR-16677).
//!
//! Each terrain has one ordered stack of [`WaterCarve`]s, bottom first. A carve owns a sample
//! while the ground still holds what the stack wrote there; any other value is somebody else's
//! edit and is never written. Removing a carve from inside the stack hands its ground to the next
//! carve above, which is blended again from it, so the order of removal does not matter.
//!
//! `sync` compares what every live water wants with what the stacks hold and makes the
//! difference one step per water and terrain. The last steps are remembered, so an undo or a redo
//! that returns a water to an earlier shape puts back the exact earlier stack and heights.
//!
//! The stack of the level's terrain is saved as `<map>.terrain.watercarves`
//! (`save_water_carves`) and read back once per level and terrain. A file this build cannot
//! trust is left on disk as it is, and nothing is carved or restored on that terrain.

use std::collections::hash_map::Entry as Slot;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_scene::components::EntityGuid;
use regia_scene::level::LevelId;
use regia_scene::spline::Spline;
use regia_terrain::water_body::WaterBody;
use regia_terrain::{
    DirtyRect, PatchTarget, Terrain, TerrainMap, WaterCarve, WaterCarveSample, WaterCarves,
    load_water_carves, water_carves_path,
};

use super::{
    BuiltShape, CarveBlend, CarveError, CarveState, Source, WaterKind, WaterSplineDrag, WaterStatus,
    body_for, build_shape, clip, plan_carve, terrain_edits_allowed, terrain_under, water_kind, write_heights,
};
use crate::command::resolve_entity;
use crate::hierarchy_ops::world_affine;

/// The carves of one terrain, bottom first.
type Stack = Vec<Arc<WaterCarve>>;

/// Most steps one terrain remembers for undo and redo.
const MAX_HISTORY: usize = 128;
/// Most height writes the remembered steps of one terrain may hold together.
const MAX_HISTORY_WRITES: usize = 4 << 20;

/// The carve a water wants: on which terrain (bits) and from which shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Want {
    terrain: u64,
    source: [u8; 32],
}

/// The height of one sample a step reached, before and after it. Both are the same where the step
/// left the ground as it was.
#[derive(Debug, Clone, Copy)]
struct Write {
    index: u32,
    before: f32,
    after: f32,
}

/// One change of a stack, with the ground it reached.
#[derive(Debug)]
struct Change {
    owner: u128,
    before: Stack,
    after: Stack,
    writes: Vec<Write>,
}

/// The carves of one terrain and the steps that made them.
#[derive(Debug, Default)]
struct Ground {
    stack: Stack,
    past: Vec<Change>,
    future: Vec<Change>,
}

/// A carve file this build does not trust.
#[derive(Debug)]
struct RefusedFile {
    file: PathBuf,
    stamp: Option<(SystemTime, u64)>,
    code: &'static str,
    message: String,
}

/// The saved side of the level terrain's stack.
#[derive(Debug, Default)]
struct CarveFile {
    /// The level and terrain (bits) whose file was read.
    key: Option<(Option<LevelId>, u64)>,
    refused: Option<RefusedFile>,
    /// The file and the stack it holds.
    saved: Option<(PathBuf, Stack)>,
}

/// Session state of every water spline: what each was built from, its status, and the carves on
/// every terrain. The carves of the level's terrain are saved beside it (`save_water_carves`);
/// the derived [`WaterBody`] is saved in the level.
#[derive(Resource, Default)]
pub struct WaterSplines {
    seen: BTreeMap<u64, (Source, u32)>,
    status: BTreeMap<u64, WaterStatus>,
    owners: BTreeMap<u64, u128>,
    wants: BTreeMap<u64, Want>,
    grounds: BTreeMap<u64, Ground>,
    /// Owners that were alive at some point in this level's session.
    known: BTreeSet<u128>,
    file: CarveFile,
}

/// One water's pending change on one terrain.
struct Step {
    terrain: u64,
    owner: u128,
    /// The shape to carve; `None` only removes.
    source: Option<[u8; 32]>,
    /// The live water (bits) whose status this step decides.
    water: Option<u64>,
}

fn same(a: &[Arc<WaterCarve>], b: &[Arc<WaterCarve>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b))
}

fn find(stack: &[Arc<WaterCarve>], owner: u128) -> Option<&Arc<WaterCarve>> {
    stack.iter().find(|carve| carve.owner == owner)
}

fn source_of(stack: &[Arc<WaterCarve>], owner: u128) -> Option<[u8; 32]> {
    find(stack, owner).map(|carve| carve.source)
}

fn bits_eq(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits()
}

/// The heights of `terrain`, row-major.
fn heights(world: &World, terrain: Entity) -> Result<&[f32], CarveError> {
    let terrain = world.get::<Terrain>(terrain).ok_or(CarveError::NoTerrain)?;
    Ok(terrain.map.heights())
}

/// The live terrain entity recorded as `bits`.
fn live_terrain(world: &World, bits: u64) -> Option<Entity> {
    resolve_entity(world, bits).filter(|e| world.get::<Terrain>(*e).is_some())
}

fn stamp(file: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(file).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Digest of everything the carve of `built` on `map` depends on besides the ground.
fn shape_source(map: &TerrainMap, built: &BuiltShape) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    let mut words = |values: &[f32]| {
        for value in values {
            hash.update(&value.to_bits().to_le_bytes());
        }
    };
    let settings = &built.settings;
    words(&[settings.falloff, settings.edge]);
    words(&map.world_to_grid(0.0, 0.0));
    words(&map.world_to_grid(1.0, 1.0));
    words(&[map.width() as f32, map.height() as f32]);
    if let super::WaterShape::Outline { level, .. } = &built.shape {
        words(&[*level]);
    }
    for sample in &built.resampled.samples {
        words(&sample.position.to_array());
        words(&[sample.width, sample.depth]);
    }
    hash.update(settings.kind.name().as_bytes());
    hash.update(settings.blend.name().as_bytes());
    *hash.finalize().as_bytes()
}

fn want_of(world: &mut World, built: &BuiltShape) -> Option<Want> {
    if built.settings.blend == CarveBlend::Off || built.settings.kind == WaterKind::OceanEdge {
        return None;
    }
    let terrain = terrain_under(world, built)?;
    let map = &world.get::<Terrain>(terrain)?.map;
    Some(Want {
        terrain: terrain.to_bits(),
        source: shape_source(map, built),
    })
}

/// Takes `owner`'s carve out of `stack` over ground holding `heights`, and returns the heights to
/// write. Carves above it are blended again from the ground it hands on.
fn take_out(stack: &mut Stack, owner: u128, heights: &[f32]) -> Vec<(u32, f32)> {
    let Some(at) = stack.iter().position(|carve| carve.owner == owner) else {
        return Vec::new();
    };
    let removed = stack.remove(at);
    let above: Vec<usize> = (at..stack.len())
        .filter(|k| clip(stack[*k].rect, removed.rect).is_some())
        .collect();
    let mut writes = Vec::new();
    let mut links: Vec<(usize, usize)> = Vec::new();
    for sample in removed.samples.iter().filter(|s| s.changed()) {
        let Some(live) = heights.get(sample.index as usize).copied() else {
            continue;
        };
        // Follow the written height up the stack: the ground is the stack's only when every
        // carve above started from what the one below it wrote.
        links.clear();
        let mut top = sample.written;
        let mut unbroken = true;
        for k in &above {
            let Some(p) = stack[*k].position(sample.index) else {
                continue;
            };
            let upper = stack[*k].samples[p];
            if unbroken && bits_eq(upper.base, top) {
                top = upper.written;
            } else {
                unbroken = false;
            }
            links.push((*k, p));
        }
        if !(unbroken && bits_eq(live, top)) {
            // The ground stays, but the next carve must not hand on a height that is gone.
            if let Some((k, p)) = links.first().copied()
                && bits_eq(stack[k].samples[p].base, sample.written)
            {
                Arc::make_mut(&mut stack[k]).samples[p].base = sample.base;
            }
            continue;
        }
        let mut give = sample.base;
        for (k, p) in links.iter().copied() {
            if bits_eq(stack[k].samples[p].base, give) {
                give = live;
                break;
            }
            let upper = Arc::make_mut(&mut stack[k]);
            let blend = upper.blend;
            let s = &mut upper.samples[p];
            s.base = give;
            s.written = blend.apply(give, s.target, s.weight);
            give = s.written;
        }
        if !bits_eq(give, live) {
            writes.push((sample.index, give));
        }
    }
    writes
}

/// Whether two carves both moved some sample.
fn overlap(a: &WaterCarve, b: &WaterCarve) -> bool {
    clip(a.rect, b.rect).is_some()
        && a.samples
            .iter()
            .any(|s| s.changed() && b.sample(s.index).is_some_and(|o| o.changed()))
}

/// Writes single samples through the terrain's edit path. Samples that already hold their value
/// cost nothing.
fn write_samples(world: &mut World, terrain: Entity, samples: &[(u32, f32)]) -> Result<(), CarveError> {
    if samples.is_empty() {
        return Ok(());
    }
    let map = &world.get::<Terrain>(terrain).ok_or(CarveError::NoTerrain)?.map;
    let width = map.width();
    let place = |index: u32| (index % width, index / width);
    let mut rect = DirtyRect {
        col_start: u32::MAX,
        col_end: 0,
        row_start: u32::MAX,
        row_end: 0,
    };
    for (index, _) in samples {
        let (col, row) = place(*index);
        rect.col_start = rect.col_start.min(col);
        rect.col_end = rect.col_end.max(col + 1);
        rect.row_start = rect.row_start.min(row);
        rect.row_end = rect.row_end.max(row + 1);
    }
    let cols = (rect.col_end - rect.col_start) as usize;
    let mut values = Vec::with_capacity(cols * (rect.row_end - rect.row_start) as usize);
    for row in rect.row_start..rect.row_end {
        let start = row as usize * width as usize + rect.col_start as usize;
        values.extend_from_slice(&map.heights()[start..start + cols]);
    }
    for (index, value) in samples {
        let (col, row) = place(*index);
        values[(row - rect.row_start) as usize * cols + (col - rect.col_start) as usize] = *value;
    }
    write_heights(world, terrain, rect, &values)
}

/// Brings a loaded stack in line with the ground. The cooked terrain rounds heights to 16 bits, so
/// a sample whose ground is the written height after that rounding takes the ground's exact value.
/// Carves the ground never received (their file was written and the terrain was not) are dropped.
fn settle(stack: Stack, map: &TerrainMap) -> Stack {
    let grid = PatchTarget::of(map);
    let heights = map.heights();
    let holds = |index: u32, value: f32| grid.quantize(heights[index as usize]) == grid.quantize(value);
    let moved = |base: f32, written: f32| grid.quantize(base) != grid.quantize(written);

    let mut ends: HashMap<u32, (f32, f32)> = HashMap::new();
    for sample in stack.iter().flat_map(|carve| &carve.samples) {
        match ends.entry(sample.index) {
            Slot::Occupied(mut slot) => slot.get_mut().1 = sample.written,
            Slot::Vacant(slot) => {
                slot.insert((sample.base, sample.written));
            }
        }
    }
    let mut any = false;
    let bare = ends
        .iter()
        .filter(|(_, (base, written))| moved(*base, *written))
        .all(|(index, (base, _))| {
            any = true;
            holds(*index, *base)
        });
    if any && bare {
        return Vec::new();
    }
    let mut stack = stack;
    while let Some(top) = stack.last() {
        let mut moves = top.samples.iter().filter(|s| moved(s.base, s.written)).peekable();
        if moves.peek().is_none() || !moves.all(|s| holds(s.index, s.base)) {
            break;
        }
        stack.pop();
    }

    let mut done: HashSet<u32> = HashSet::with_capacity(ends.len());
    for k in (0..stack.len()).rev() {
        for p in 0..stack[k].samples.len() {
            let WaterCarveSample { index, written, .. } = stack[k].samples[p];
            let live = heights[index as usize];
            if !done.insert(index)
                || bits_eq(live, written)
                || !bits_eq(live, grid.dequantize(grid.quantize(written)))
            {
                continue;
            }
            for lower in (0..=k).rev() {
                let Some(q) = stack[lower].position(index) else {
                    continue;
                };
                if !bits_eq(stack[lower].samples[q].written, written) {
                    break;
                }
                let sample = &mut Arc::make_mut(&mut stack[lower]).samples[q];
                sample.written = live;
                if !bits_eq(sample.base, written) {
                    break;
                }
                sample.base = live;
            }
        }
    }
    stack
}

impl Ground {
    /// How many of the last changes in `list` lead back to `owner` having the carve `source`,
    /// starting from the stack as it is.
    fn way_back(&self, list: &[Change], owner: u128, source: Option<[u8; 32]>) -> Option<usize> {
        let mut now = &self.stack;
        for (n, change) in list.iter().rev().enumerate() {
            if change.owner != owner || !same(&change.after, now) {
                return None;
            }
            if source_of(&change.before, owner) == source {
                return Some(n + 1);
            }
            now = &change.before;
        }
        None
    }

    /// Returns `owner` to the carve `source` by reversing remembered steps. Returns false, with
    /// nothing done, when none lead there or the ground they reached was edited since.
    fn replay(
        &mut self,
        world: &mut World,
        terrain: Entity,
        owner: u128,
        source: Option<[u8; 32]>,
    ) -> Result<bool, CarveError> {
        let (undo, count) = if let Some(n) = self.way_back(&self.past, owner, source) {
            (true, n)
        } else if let Some(n) = self.way_back(&self.future, owner, source) {
            (false, n)
        } else {
            return Ok(false);
        };
        let (from, to) = if undo {
            (&mut self.past, &mut self.future)
        } else {
            (&mut self.future, &mut self.past)
        };
        let live = heights(world, terrain)?;
        let mut ground: BTreeMap<u32, f32> = BTreeMap::new();
        for write in from.iter().rev().take(count).flat_map(|change| &change.writes) {
            let now = ground.get(&write.index).or(live.get(write.index as usize));
            if now.is_none_or(|now| !bits_eq(*now, write.after)) {
                return Ok(false);
            }
            ground.insert(write.index, write.before);
        }
        let samples: Vec<(u32, f32)> = ground
            .into_iter()
            .filter(|(index, value)| !bits_eq(live[*index as usize], *value))
            .collect();
        write_samples(world, terrain, &samples)?;
        for _ in 0..count {
            let Some(mut change) = from.pop() else { break };
            self.stack.clone_from(&change.before);
            std::mem::swap(&mut change.before, &mut change.after);
            for write in &mut change.writes {
                std::mem::swap(&mut write.before, &mut write.after);
            }
            to.push(change);
        }
        Ok(true)
    }

    /// Takes `owner`'s carve out and, with `built`, carves it again on top. A refused carve still
    /// gives the old ground back.
    fn change(
        &mut self,
        world: &mut World,
        terrain: Entity,
        owner: u128,
        built: Option<(&BuiltShape, [u8; 32])>,
        entity_of: &dyn Fn(u128) -> u64,
    ) -> Result<bool, CarveError> {
        let before = self.stack.clone();
        let mut writes: BTreeMap<u32, (f32, f32)> = BTreeMap::new();
        let mut stack = before.clone();
        if let Some(old) = find(&before, owner) {
            let live = heights(world, terrain)?;
            for sample in &old.samples {
                if let Some(now) = live.get(sample.index as usize) {
                    writes.insert(sample.index, (*now, *now));
                }
            }
            let samples = take_out(&mut stack, owner, live);
            for (index, after) in &samples {
                writes.entry(*index).and_modify(|w| w.1 = *after);
            }
            write_samples(world, terrain, &samples)?;
            self.stack.clone_from(&stack);
        }
        let carved = built.map_or(Ok(None), |(built, source)| {
            if !terrain_edits_allowed(world) {
                return Err(CarveError::NotAllowed);
            }
            let map = &world.get::<Terrain>(terrain).ok_or(CarveError::NoTerrain)?.map;
            let Some(carve) = plan_carve(map, built, owner, source)? else {
                return Ok(None);
            };
            if built.settings.blend != CarveBlend::Lower
                && let Some(other) = stack.iter().find(|other| overlap(&carve, other))
            {
                return Err(CarveError::Overlap {
                    other: entity_of(other.owner),
                });
            }
            let samples: Vec<(u32, f32)> = carve
                .samples
                .iter()
                .filter(|s| s.changed())
                .map(|s| (s.index, s.written))
                .collect();
            write_samples(world, terrain, &samples)?;
            for s in &carve.samples {
                writes
                    .entry(s.index)
                    .and_modify(|w| w.1 = s.written)
                    .or_insert((s.base, s.written));
            }
            Ok(Some(Arc::new(carve)))
        });
        let result = match carved {
            Ok(Some(carve)) => {
                self.stack.push(carve);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(err) => Err(err),
        };
        if !same(&before, &self.stack) {
            self.future.clear();
            self.past.push(Change {
                owner,
                before,
                after: self.stack.clone(),
                writes: writes
                    .into_iter()
                    .map(|(index, (before, after))| Write { index, before, after })
                    .collect(),
            });
            let mut held: usize = self.past.iter().map(|c| c.writes.len()).sum();
            let mut drop = 0;
            while self.past.len() - drop > MAX_HISTORY
                || (held > MAX_HISTORY_WRITES && self.past.len() - drop > 1)
            {
                held -= self.past[drop].writes.len();
                drop += 1;
            }
            self.past.drain(..drop);
        }
        result
    }
}

impl WaterSplines {
    /// The status of the water spline `bits`.
    #[must_use]
    pub fn status(&self, bits: u64) -> Option<&WaterStatus> {
        self.status.get(&bits)
    }

    /// The applied carve of the water spline `bits` and the terrain (bits) it is on.
    #[must_use]
    pub fn carve(&self, bits: u64) -> Option<(u64, &WaterCarve)> {
        let owner = *self.owners.get(&bits)?;
        let on = |terrain: &u64| Some((*terrain, &**find(&self.grounds.get(terrain)?.stack, owner)?));
        let wanted = self.wants.get(&bits).and_then(|want| on(&want.terrain));
        wanted.or_else(|| self.grounds.keys().find_map(on))
    }

    /// Gives every live water its owner id: its saved scene id, or for a second entity with the
    /// same id (one level placed twice) an id derived from it.
    fn identify(&mut self, world: &mut World, live: &[(Entity, Spline)]) {
        self.owners.clear();
        let mut taken = BTreeSet::new();
        for (entity, _) in live {
            let saved = world.get::<EntityGuid>(*entity).map(|id| id.0);
            let guid = saved.filter(|id| !id.is_nil()).unwrap_or_else(|| {
                let id = Guid::new_random();
                world.entity_mut(*entity).insert(EntityGuid(id));
                id
            });
            let mut owner = guid.as_u128();
            while owner == 0 || !taken.insert(owner) {
                let digest = blake3::hash(&owner.to_le_bytes());
                let mut low = [0; 16];
                low.copy_from_slice(&digest.as_bytes()[..16]);
                owner = u128::from_le_bytes(low);
            }
            self.owners.insert(entity.to_bits(), owner);
        }
    }

    /// Follows terrains that an undone delete brought back under a new entity id.
    fn follow_terrains(&mut self, world: &World) {
        let now = |bits: u64| live_terrain(world, bits).map_or(bits, |e| e.to_bits());
        if let Some((_, terrain)) = &mut self.file.key {
            *terrain = now(*terrain);
        }
        let moved: Vec<(u64, u64)> = self
            .grounds
            .keys()
            .map(|bits| (*bits, now(*bits)))
            .filter(|(from, to)| from != to)
            .collect();
        for (from, to) in &moved {
            if let Some(ground) = self.grounds.remove(from) {
                self.grounds.insert(*to, ground);
            }
        }
        if !moved.is_empty() {
            self.seen.clear();
        }
    }

    /// The carves on terrains that exist whose water was alive in this session and is gone, top
    /// first.
    fn gone(&self, world: &World) -> Vec<(u64, u128)> {
        let alive: BTreeSet<u128> = self.owners.values().copied().collect();
        self.grounds
            .iter()
            .filter(|(bits, ground)| !ground.stack.is_empty() && live_terrain(world, **bits).is_some())
            .flat_map(|(bits, ground)| {
                let owners = ground.stack.iter().rev().map(|carve| carve.owner);
                owners.map(move |owner| (*bits, owner))
            })
            .filter(|(_, owner)| self.known.contains(owner) && !alive.contains(owner))
            .collect()
    }

    /// Reads the open level's carve file once per level and terrain.
    fn follow_level(&mut self, world: &mut World) {
        let mut query = world.query_filtered::<Entity, With<Terrain>>();
        let Some(terrain) = query.iter(world).min_by_key(|e| e.to_bits()) else {
            return;
        };
        let level = world
            .get_resource::<crate::level_io::OpenLevel>()
            .map(|open| open.id);
        let key = (level, terrain.to_bits());
        if self.file.key == Some(key) {
            let changed = |refused: &RefusedFile| stamp(&refused.file) != refused.stamp;
            if !self.file.refused.as_ref().is_some_and(changed) {
                return;
            }
        } else {
            // The waters of the level that closed give their ground back before the new level's
            // record replaces theirs.
            for (bits, owner) in self.gone(world) {
                let on = live_terrain(world, bits);
                if let (Some(on), Some(ground)) = (on, self.grounds.get_mut(&bits))
                    && let Err(err) = ground.change(world, on, owner, None, &|_| 0)
                {
                    tracing::warn!(target: "regia_editor", "water carve: {err}");
                }
            }
            if self.file.key.is_some_and(|(before, _)| before != level) {
                let alive: BTreeSet<u128> = self.owners.values().copied().collect();
                self.grounds
                    .retain(|bits, _| live_terrain(world, *bits).is_some());
                for ground in self.grounds.values_mut() {
                    ground.stack.retain(|carve| alive.contains(&carve.owner));
                }
                self.known.clear();
            }
        }
        self.file = CarveFile {
            key: Some(key),
            ..CarveFile::default()
        };
        self.seen.clear();
        self.status.clear();
        for ground in self.grounds.values_mut() {
            ground.past.clear();
            ground.future.clear();
        }
        let ground = self.grounds.entry(key.1).or_default();
        let path = world
            .get_resource::<crate::level_io::OpenLevel>()
            .and_then(|open| open.path.clone());
        let (Some(path), true) = (path, ground.stack.is_empty()) else {
            return;
        };
        let file = water_carves_path(&crate::terrain_panel::side_file_base(world, &path));
        let Some(map) = world.get::<Terrain>(terrain).map(|t| &t.map) else {
            return;
        };
        let read_at = stamp(&file);
        match load_water_carves(&file, map) {
            Ok(Some(loaded)) => {
                ground.stack = settle(loaded.carves.clone(), map);
                let kept = ground.stack.len() == loaded.carves.len();
                if !kept {
                    tracing::warn!(target: "regia_editor", "{}: the saved ground does not hold {} of its carves; they are carved again", file.display(), loaded.carves.len() - ground.stack.len());
                }
                let saved = if kept { ground.stack.clone() } else { loaded.carves };
                self.file.saved = Some((file, saved));
            }
            Ok(None) => {}
            Err(err) => {
                let message = format!(
                    "{}: {err}; the file is left as it is and no water carves or restores this terrain",
                    file.display()
                );
                tracing::warn!(target: "regia_editor", "{message}");
                self.file.refused = Some(RefusedFile {
                    file,
                    stamp: read_at,
                    code: err.code(),
                    message,
                });
            }
        }
    }

    /// Rebuilds the body and the wanted carve of one water when its spline or placement changed.
    /// Returns whether it did.
    fn look(&mut self, world: &mut World, entity: Entity, spline: Spline) -> bool {
        let bits = entity.to_bits();
        let source = Source {
            affine: world_affine(world, entity),
            spline,
        };
        if let Some((seen, frames)) = self.seen.get_mut(&bits)
            && *seen == source
        {
            *frames = frames.saturating_add(1);
            return false;
        }
        let built = build_shape(&source.spline, &source.affine);
        // The derived body: written only when it differs, so a loaded scene stays as saved.
        match &built {
            Ok(b) => {
                let next = body_for(b, world.get::<WaterBody>(entity));
                if world.get::<WaterBody>(entity) != Some(&next) {
                    world.entity_mut(entity).insert(next);
                }
            }
            Err(_) => {
                if world.get::<WaterBody>(entity).is_some() {
                    world.entity_mut(entity).remove::<WaterBody>();
                }
            }
        }
        self.wants.remove(&bits);
        if let Some(want) = built.as_ref().ok().and_then(|b| want_of(world, b)) {
            self.wants.insert(bits, want);
        }
        let carve = self
            .status
            .get(&bits)
            .map_or(CarveState::Stale, |s| s.carve.clone());
        self.status.insert(
            bits,
            WaterStatus {
                error: built.as_ref().err().cloned(),
                warnings: built.as_ref().map(|b| b.warnings.clone()).unwrap_or_default(),
                carve,
                step_m: built.as_ref().map_or(0.0, |b| b.resampled.step_m),
            },
        );
        self.seen.insert(bits, (source, 0));
        true
    }

    /// Where the carve of the live water `bits` stands. Adds its steps when it has to change now.
    fn decide(
        &self,
        world: &World,
        bits: u64,
        changed: bool,
        force: bool,
        dragging: bool,
        steps: &mut Vec<Step>,
    ) -> CarveState {
        if dragging {
            return CarveState::Previewing;
        }
        let Some(owner) = self.owners.get(&bits).copied() else {
            return CarveState::Off;
        };
        let want = self
            .wants
            .get(&bits)
            .filter(|want| live_terrain(world, want.terrain).is_some());
        if let (Some(want), Some(refused)) = (want, &self.file.refused)
            && self.file.key.is_some_and(|(_, terrain)| terrain == want.terrain)
        {
            return CarveState::Refused(refused.code.to_owned(), refused.message.clone());
        }
        // Every terrain that holds a carve of this water it should not hold (any more).
        let mut wrong: Vec<u64> = Vec::new();
        let mut held = false;
        for (terrain, ground) in &self.grounds {
            let Some(source) = source_of(&ground.stack, owner) else {
                continue;
            };
            if want.is_some_and(|w| w.terrain == *terrain && w.source == source) {
                held = true;
            } else if live_terrain(world, *terrain).is_some() {
                wrong.push(*terrain);
            }
        }
        if wrong.is_empty() {
            if held {
                return CarveState::Applied;
            }
            if want.is_none() {
                return CarveState::Off;
            }
            let last = self.status.get(&bits).map(|s| &s.carve);
            if !changed && let Some(kept @ (CarveState::Off | CarveState::Refused(..))) = last {
                return kept.clone();
            }
        }
        if !force && self.seen.get(&bits).is_none_or(|(_, frames)| *frames == 0) {
            return CarveState::Stale;
        }
        for terrain in wrong {
            if want.is_none_or(|w| w.terrain != terrain) {
                steps.push(Step {
                    terrain,
                    owner,
                    source: None,
                    water: want.is_none().then_some(bits),
                });
            }
        }
        if let Some(want) = want
            && !held
        {
            steps.push(Step {
                terrain: want.terrain,
                owner,
                source: Some(want.source),
                water: Some(bits),
            });
        }
        CarveState::Applied
    }

    /// Carries out one step: by reversing remembered steps with `replay`, else by carving. Returns
    /// whether the step is done.
    fn run(&mut self, world: &mut World, step: &Step, replay: bool) -> bool {
        let Some(terrain) = live_terrain(world, step.terrain) else {
            return true;
        };
        let built = step.source.and_then(|source| {
            let (seen, _) = self.seen.get(&step.water?)?;
            Some((build_shape(&seen.spline, &seen.affine).ok()?, source))
        });
        let ground = self.grounds.entry(step.terrain).or_default();
        let result = if replay {
            if step.source.is_some() && !terrain_edits_allowed(world) {
                return false;
            }
            match ground.replay(world, terrain, step.owner, step.source) {
                Ok(false) => return false,
                Ok(true) => Ok(step.source.is_some()),
                Err(err) => Err(err),
            }
        } else {
            let owners = &self.owners;
            let entity_of = |owner: u128| {
                let found = owners.iter().find(|(_, o)| **o == owner);
                found.map_or(0, |(bits, _)| *bits)
            };
            let built = built.as_ref().map(|(built, source)| (built, *source));
            ground.change(world, terrain, step.owner, built, &entity_of)
        };
        let state = match result {
            Ok(true) => CarveState::Applied,
            Ok(false) | Err(CarveError::NoTerrain) => CarveState::Off,
            Err(err) => {
                tracing::warn!(target: "regia_editor", "water carve: {}: {err}", err.code());
                CarveState::Refused(err.code().to_owned(), err.to_string())
            }
        };
        if let Some(status) = step.water.and_then(|bits| self.status.get_mut(&bits)) {
            status.carve = state;
        }
        true
    }
}

/// Brings the water body and carve of every water spline up to date with its spline and
/// transform, and puts back the carves of bodies that are gone. With `force` a changed shape
/// re-carves at once; without it the carve waits until the shape held still for one call.
pub(super) fn sync(world: &mut World, force: bool) {
    let mut query = world.query::<(Entity, &Spline)>();
    let mut live: Vec<(Entity, Spline)> = query
        .iter(world)
        .filter(|(_, s)| water_kind(s).is_some())
        .map(|(e, s)| (e, s.clone()))
        .collect();
    live.sort_by_key(|(e, _)| e.to_bits());
    let mut state = world.remove_resource::<WaterSplines>().unwrap_or_default();
    state.identify(world, &live);
    state.follow_terrains(world);
    state.follow_level(world);
    let state_owners = &state.owners;
    state.seen.retain(|bits, _| state_owners.contains_key(bits));
    state.status.retain(|bits, _| state_owners.contains_key(bits));
    state.wants.retain(|bits, _| state_owners.contains_key(bits));

    let mut steps: Vec<Step> = state
        .gone(world)
        .into_iter()
        .map(|(terrain, owner)| Step {
            terrain,
            owner,
            source: None,
            water: None,
        })
        .collect();
    state.known.extend(state.owners.values().copied());
    let dragging = world
        .get_resource::<WaterSplineDrag>()
        .and_then(|d| d.active.as_ref().map(|a| a.entity));
    for (entity, spline) in live {
        let bits = entity.to_bits();
        let changed = state.look(world, entity, spline);
        let carve = state.decide(world, bits, changed, force, dragging == Some(entity), &mut steps);
        if let Some(status) = state.status.get_mut(&bits) {
            status.carve = carve;
        }
    }
    // Undo and redo first: one reversed step can uncover the next, in either order.
    loop {
        let left = steps.len();
        steps.retain(|step| !state.run(world, step, true));
        if steps.is_empty() || steps.len() == left {
            break;
        }
    }
    for step in &steps {
        state.run(world, step, false);
    }
    world.insert_resource(state);
}

/// A carve file a level save wrote; [`commit_water_carves_save`] marks it saved.
pub(crate) struct SavedCarves {
    file: PathBuf,
    /// The stack written; `None` when a refused file was copied as it is.
    stack: Option<Stack>,
}

/// Writes the carves of the level's terrain to `<map>.terrain.watercarves` beside `level` when they
/// changed since the last save. Changed waters are carved first, so the ground, the waters and the
/// record saved together agree. A refused file is never overwritten; a save under another name
/// takes a copy of it along.
///
/// # Errors
///
/// The carves cannot be encoded or the file cannot be written.
pub(crate) fn save_water_carves(world: &mut World, level: &Path) -> Result<Option<SavedCarves>, String> {
    super::refresh(world);
    let file = water_carves_path(&crate::terrain_panel::side_file_base(world, level));
    let Some(state) = world.get_resource::<WaterSplines>() else {
        return Ok(None);
    };
    if let Some(refused) = &state.file.refused {
        if refused.file == file {
            tracing::warn!(target: "regia_editor", "{}", refused.message);
            return Ok(None);
        }
        return match std::fs::read(&refused.file) {
            Ok(bytes) => {
                crate::level_io::write_atomic(&file, &bytes)?;
                Ok(Some(SavedCarves { file, stack: None }))
            }
            Err(err) => {
                tracing::warn!(target: "regia_editor", "{}: {err}; it is not copied", refused.file.display());
                Ok(None)
            }
        };
    }
    let Some((_, terrain)) = state.file.key else {
        return Ok(None);
    };
    let others: usize = state
        .grounds
        .iter()
        .filter(|(bits, _)| **bits != terrain && live_terrain(world, **bits).is_some())
        .map(|(_, ground)| ground.stack.len())
        .sum();
    if others > 0 {
        tracing::warn!(target: "regia_editor", "{others} water carves are on terrains the level does not save; their ground cannot be restored after a reload");
    }
    let Some(map) = live_terrain(world, terrain).and_then(|e| Some(&world.get::<Terrain>(e)?.map)) else {
        return Ok(None);
    };
    let stack = state
        .grounds
        .get(&terrain)
        .map(|g| g.stack.clone())
        .unwrap_or_default();
    let unchanged = state
        .file
        .saved
        .as_ref()
        .is_some_and(|(at, saved)| *at == file && same(saved, &stack));
    if unchanged || (stack.is_empty() && !file.exists()) {
        return Ok(None);
    }
    let carves = WaterCarves {
        carves: stack.clone(),
    };
    let bytes = carves.to_bytes(map).map_err(|e| e.to_string())?;
    crate::level_io::write_atomic(&file, &bytes)?;
    Ok(Some(SavedCarves {
        file,
        stack: Some(stack),
    }))
}

/// Records a written carve file as the saved state, once the level save it belongs to is stored.
pub(crate) fn commit_water_carves_save(world: &mut World, saved: SavedCarves) {
    let Some(mut state) = world.get_resource_mut::<WaterSplines>() else {
        return;
    };
    match saved.stack {
        Some(stack) => state.file.saved = Some((saved.file, stack)),
        None => {
            if let Some(refused) = &mut state.file.refused {
                refused.stamp = stamp(&saved.file);
                refused.file = saved.file;
            }
        }
    }
}
